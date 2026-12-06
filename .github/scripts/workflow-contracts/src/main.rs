// SPDX-License-Identifier: MPL-2.0
//! Narrow, fail-closed workflow contracts for hyperpolymath/.github.
//!
//! This is not a replacement for `gh actions-lock --verify`. It catches the
//! estate-specific regressions that a syntactically valid lock can still hide:
//! moved reusable owners, non-immutable reusable pins, missing SPDX headers,
//! synthetic lock edges for remote reusable workflows, and inline notification
//! action SHAs that disagree with actions.lock.
//!
//! Exit codes:
//!   0  every inspected contract passed
//!   1  at least one contract violation
//!   2  not inspected (missing input, unreadable or duplicate-keyed YAML)
//!
//! Tooling only. Not part of any FFI or ABI.

use saphyr_parser::{Event, Parser, ScalarStyle};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::exit;

#[derive(Clone, Debug)]
enum Node {
    Scalar { value: String, line: usize, plain: bool },
    Seq(Vec<Node>),
    Map(Vec<(String, Node)>),
}

impl Node {
    /// A plain scalar that YAML 1.1 loaders read as null, bool or number is
    /// not a string; quoted scalars always are.
    fn as_str(&self) -> Option<&str> {
        match self {
            Node::Scalar { value, plain, .. } => {
                if *plain && !is_plain_string(value) {
                    None
                } else {
                    Some(value)
                }
            }
            _ => None,
        }
    }
    fn get(&self, key: &str) -> Option<&Node> {
        match self {
            Node::Map(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
}

fn is_plain_string(v: &str) -> bool {
    let l = v.to_ascii_lowercase();
    if v.is_empty() || matches!(l.as_str(), "~" | "null" | "true" | "false" | "yes" | "no" | "on" | "off") {
        return false;
    }
    let t = v.replace('_', "");
    !(t.parse::<f64>().is_ok() || t.parse::<i64>().is_ok() || t.starts_with("0x") && i64::from_str_radix(&t[2..], 16).is_ok())
}

struct Loader<'a> {
    parser: Parser<'a, saphyr_parser::StrInput<'a>>,
    anchors: HashMap<usize, Node>,
}

impl<'a> Loader<'a> {
    fn next(&mut self) -> Result<(Event<'a>, usize), String> {
        match self.parser.next() {
            Some(Ok((ev, span))) => Ok((ev, span.start.line())),
            Some(Err(e)) => Err(e.to_string()),
            None => Err("unexpected end of YAML events".to_string()),
        }
    }

    fn remember(&mut self, anchor: usize, node: &Node) {
        if anchor != 0 {
            self.anchors.insert(anchor, node.clone());
        }
    }

    fn node(&mut self, first: (Event<'a>, usize)) -> Result<Node, String> {
        let (ev, line) = first;
        match ev {
            Event::Scalar(value, style, anchor, _) => {
                let n = Node::Scalar {
                    value: value.into_owned(),
                    line,
                    plain: matches!(style, ScalarStyle::Plain),
                };
                self.remember(anchor, &n);
                Ok(n)
            }
            Event::Alias(id) => self
                .anchors
                .get(&id)
                .cloned()
                .ok_or_else(|| format!("line {line}: unknown alias")),
            Event::SequenceStart(anchor, _) => {
                let mut items = Vec::new();
                loop {
                    let e = self.next()?;
                    if matches!(e.0, Event::SequenceEnd) {
                        break;
                    }
                    items.push(self.node(e)?);
                }
                let n = Node::Seq(items);
                self.remember(anchor, &n);
                Ok(n)
            }
            Event::MappingStart(anchor, _) => {
                let mut items: Vec<(String, Node)> = Vec::new();
                loop {
                    let k = self.next()?;
                    if matches!(k.0, Event::MappingEnd) {
                        break;
                    }
                    let key_line = k.1;
                    let key = match self.node(k)? {
                        Node::Scalar { value, .. } => value,
                        _ => return Err(format!("line {key_line}: non-scalar mapping key")),
                    };
                    if items.iter().any(|(existing, _)| *existing == key) {
                        return Err(format!("line {key_line}: duplicate YAML key: {key:?}"));
                    }
                    let v = self.next()?;
                    let value = self.node(v)?;
                    items.push((key, value));
                }
                let n = Node::Map(items);
                self.remember(anchor, &n);
                Ok(n)
            }
            other => Err(format!("line {line}: unexpected YAML event {other:?}")),
        }
    }
}

/// Parse a single-document YAML text. An empty document is a null scalar.
fn parse_yaml(text: &str) -> Result<Node, String> {
    let mut loader = Loader { parser: Parser::new_from_str(text), anchors: HashMap::new() };
    let mut root: Option<Node> = None;
    loop {
        let (ev, line) = loader.next()?;
        match ev {
            Event::StreamStart | Event::DocumentEnd | Event::Nothing => {}
            Event::DocumentStart(_) => {
                if root.is_some() {
                    return Err("expected a single YAML document".to_string());
                }
                let first = loader.next()?;
                root = Some(if matches!(first.0, Event::DocumentEnd) {
                    Node::Scalar { value: String::new(), line, plain: true }
                } else {
                    loader.node(first)?
                });
            }
            Event::StreamEnd => break,
            other => return Err(format!("line {line}: unexpected YAML event {other:?}")),
        }
    }
    root.ok_or_else(|| "empty YAML stream".to_string())
}

fn load_yaml(path: &Path) -> (Node, String) {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => die(&format!("cannot inspect {}: {e}", path.display())),
    };
    match parse_yaml(&text) {
        Ok(n) => (n, text),
        Err(e) => die(&format!("cannot inspect {}: {e}", path.display())),
    }
}

fn die(message: &str) -> ! {
    eprintln!("ERROR: {message}");
    exit(2)
}

/// Every scalar `uses:` value with its 1-based line and key/index path.
fn iter_uses(node: &Node, path: &mut Vec<String>, out: &mut Vec<(String, usize, Vec<String>)>) {
    match node {
        Node::Map(items) => {
            for (key, value) in items {
                if key == "uses" {
                    if let Node::Scalar { value: v, line, .. } = value {
                        out.push((v.clone(), *line, path.clone()));
                    }
                }
                path.push(key.clone());
                iter_uses(value, path, out);
                path.pop();
            }
        }
        Node::Seq(items) => {
            for (i, item) in items.iter().enumerate() {
                path.push(i.to_string());
                iter_uses(item, path, out);
                path.pop();
            }
        }
        Node::Scalar { .. } => {}
    }
}

fn is_sha40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_name(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// `owner/repo/.github/workflows/<file>@<ref>` returns the ref.
fn remote_reusable_ref(v: &str) -> Option<&str> {
    let (left, git_ref) = v.split_once('@')?;
    let mut parts = left.splitn(3, '/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    let rest = parts.next()?;
    let file = rest.strip_prefix(".github/workflows/")?;
    if is_name(owner) && is_name(repo) && !file.is_empty() && !git_ref.is_empty() {
        Some(git_ref)
    } else {
        None
    }
}

/// `hyperpolymath/smtp-notify-action@vX.Y.Z` returns the tag.
fn smtp_tag(v: &str) -> Option<&str> {
    let tag = v.strip_prefix("hyperpolymath/smtp-notify-action@")?;
    let digits = tag.strip_prefix('v')?;
    let nums: Vec<&str> = digits.split('.').collect();
    if nums.len() == 3 && nums.iter().all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
        Some(tag)
    } else {
        None
    }
}

/// First `sha1-<40 hex>` in a line, if any.
fn inline_sha(line: &str) -> Option<&str> {
    let mut from = 0;
    while let Some(pos) = line[from..].find("sha1-") {
        let start = from + pos + 5;
        if let Some(candidate) = line.get(start..start + 40) {
            if is_sha40(candidate) {
                return Some(candidate);
            }
        }
        from = start;
    }
    None
}

fn is_lock_commit(s: &str) -> bool {
    s.strip_prefix("sha1-").is_some_and(is_sha40)
}

const LOCAL_SCANNER: &str = "./.github/workflows/secret-scanner-reusable.yml";
const VENDORED_SCANNER_PIN: &str = "8d1a2aab4211493cf42f147f2080f024605797dc";

fn run(root: &Path) -> i32 {
    let mut failures: Vec<String> = Vec::new();
    let wf_dir = root.join(".github").join("workflows");
    let lock_path = wf_dir.join("actions.lock");

    if !wf_dir.is_dir() {
        eprintln!("ERROR: no workflow directory: {}", wf_dir.display());
        return 2;
    }
    if !lock_path.is_file() {
        eprintln!("ERROR: no actions.lock: {}", lock_path.display());
        return 2;
    }

    let mut workflows: Vec<PathBuf> = match fs::read_dir(&wf_dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("yml") | Some("yaml")))
            .collect(),
        Err(e) => die(&format!("cannot read {}: {e}", wf_dir.display())),
    };
    workflows.sort();
    if workflows.is_empty() {
        eprintln!("ERROR: no workflow files");
        return 2;
    }

    let (lock, _) = load_yaml(&lock_path);
    if !matches!(lock, Node::Map(_)) {
        eprintln!("ERROR: actions.lock is not a mapping");
        return 2;
    }
    let (lock_workflows, dependencies) = match (lock.get("workflows"), lock.get("dependencies")) {
        (Some(w @ Node::Map(_)), Some(d @ Node::Map(_))) => (w, d),
        _ => {
            eprintln!("ERROR: actions.lock workflows/dependencies are not mappings");
            return 2;
        }
    };

    for wf in &workflows {
        let name = wf.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let rel = format!(".github/workflows/{name}");
        let text = match fs::read_to_string(wf) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("ERROR: cannot read {rel}: {e}");
                return 2;
            }
        };
        let lines: Vec<&str> = text.lines().collect();
        if lines.first().copied() != Some("# SPDX-License-Identifier: MPL-2.0") {
            failures.push(format!("{rel}: SPDX-License-Identifier must be the first line"));
        }

        let entry: Vec<Node> = match lock_workflows.get(&rel) {
            None => {
                failures.push(format!("{rel}: missing actions.lock workflows entry"));
                Vec::new()
            }
            Some(Node::Seq(items)) => items.clone(),
            Some(_) => {
                failures.push(format!("{rel}: actions.lock workflow entry is not a list"));
                Vec::new()
            }
        };

        let (doc, _) = load_yaml(wf);
        let mut uses = Vec::new();
        iter_uses(&doc, &mut Vec::new(), &mut uses);

        let mut has_step_use = false;
        let mut has_remote_reusable = false;
        for (value, line_no, path) in &uses {
            let in_steps = path.iter().any(|p| p == "steps");
            if in_steps {
                has_step_use = true;
            }
            if value.starts_with("hyperpolymath/standards/") {
                failures.push(format!("{rel}:{line_no}: pre-transfer hyperpolymath/standards coordinate: {value}"));
            }
            if let Some(local) = value.strip_prefix("./.github/workflows/") {
                if !root.join(".github").join("workflows").join(local).is_file() {
                    failures.push(format!("{rel}:{line_no}: local reusable workflow does not exist: {value}"));
                }
            }
            if value.contains("/.github/workflows/") && !value.starts_with("./") && !value.starts_with("$/") {
                has_remote_reusable = true;
                match remote_reusable_ref(value) {
                    None => failures.push(format!("{rel}:{line_no}: remote reusable must name an exact ref: {value}")),
                    Some(r) if !is_sha40(r) => failures.push(format!(
                        "{rel}:{line_no}: remote reusable must be pinned to a 40-hex commit: {value}"
                    )),
                    Some(_) => {}
                }
            }
        }

        // gh-actions-lock v0.4.0 does not follow remote job-level reusable
        // workflows. A synthetic through-ref under a reusable-only caller is
        // an unused pin and fails --verify. Keep the reviewed closure TSV as
        // the trust record, but do not put that edge in the caller lock entry.
        if has_remote_reusable && !has_step_use && !entry.is_empty() {
            failures.push(format!("{rel}: reusable-only workflow must have an empty actions.lock entry"));
        }

        for pin in &entry {
            match pin.as_str() {
                None => failures.push(format!("{rel}: non-string actions.lock pin: {pin:?}")),
                Some(p) if dependencies.get(p).is_none() => {
                    failures.push(format!("{rel}: actions.lock pin has no dependency record: {p}"))
                }
                Some(_) => {}
            }
        }

        if name == "secret-scanner.yml" {
            let scanner_uses: Vec<&str> = uses
                .iter()
                .filter(|(_, _, p)| p.iter().any(|x| x == "jobs") && !p.iter().any(|x| x == "steps"))
                .map(|(v, _, _)| v.as_str())
                .collect();
            if scanner_uses != [LOCAL_SCANNER] {
                failures.push(format!(
                    "{rel}: must call the local vendored scanner {LOCAL_SCANNER} (Actions allowlist blocks the remote standards reusable)"
                ));
            }
            let vendored = wf_dir.join("secret-scanner-reusable.yml");
            match fs::read_to_string(&vendored) {
                Err(_) => failures.push(format!("{rel}: vendored scanner missing: {}", vendored.display())),
                Ok(vtext) => {
                    if !vtext.contains(&format!("at {VENDORED_SCANNER_PIN}.")) {
                        failures.push(format!("{rel}: vendored scanner missing provenance pin {VENDORED_SCANNER_PIN}"));
                    }
                    if vtext.contains("ref: ${{ job.workflow_sha }}") {
                        failures.push(format!(
                            "{rel}: vendored scanner must pin standards baseline explicitly, not job.workflow_sha"
                        ));
                    }
                }
            }
        }

        if name == "push-email-notify.yml" {
            let mut smtp_count = 0;
            for (value, line_no, _path) in &uses {
                if !value.starts_with("hyperpolymath/smtp-notify-action@") {
                    continue;
                }
                smtp_count += 1;
                let Some(tag) = smtp_tag(value) else {
                    failures.push(format!("{rel}:{line_no}: smtp-notify-action must use an exact semver tag: {value}"));
                    continue;
                };
                let raw_line = lines.get(line_no - 1).copied().unwrap_or("");
                let Some(sha) = inline_sha(raw_line) else {
                    failures.push(format!("{rel}:{line_no}: missing inline sha1 pin comment"));
                    continue;
                };
                let key = format!("hyperpolymath/smtp-notify-action@{tag}");
                match dependencies.get(&key) {
                    Some(dep @ Node::Map(_)) => {
                        let commit = dep.get("commit").and_then(|c| c.as_str());
                        if commit != Some(&format!("sha1-{sha}")) {
                            failures.push(format!("actions.lock: {key} commit does not match inline sha1-{sha}"));
                        }
                    }
                    _ => failures.push(format!("actions.lock: missing dependency record for {key}")),
                }
                if !entry.iter().any(|p| p.as_str() == Some(value.as_str())) {
                    failures.push(format!("actions.lock: {rel} does not reference {value}"));
                }
            }
            if smtp_count == 0 {
                failures.push(format!("{rel}: missing smtp-notify-action uses line"));
            }
        }
    }

    if let Node::Map(deps) = dependencies {
        for (key, dep) in deps {
            if !matches!(dep, Node::Map(_)) {
                failures.push(format!("actions.lock: dependency {key} is not a mapping"));
                continue;
            }
            let commit = dep.get("commit");
            let valid = commit.and_then(|c| c.as_str()).is_some_and(is_lock_commit);
            if !valid {
                let shown = match commit {
                    Some(Node::Scalar { value, .. }) => format!("{value:?}"),
                    Some(_) => "<non-scalar>".to_string(),
                    None => "None".to_string(),
                };
                failures.push(format!("actions.lock: dependency {key} has invalid commit: {shown}"));
            }
            let key_sha = key.rsplit('@').next().unwrap_or("");
            let r = dep.get("ref").and_then(|r| r.as_str());
            if is_sha40(key_sha) && r == Some(key_sha) && dep.get("uses").is_none() {
                failures.push(format!("actions.lock: dependency {key} repeats its own SHA in ref"));
            }
        }
    }

    if !failures.is_empty() {
        for message in &failures {
            eprintln!("ERROR: {message}");
        }
        eprintln!("{} workflow contract failure(s)", failures.len());
        return 1;
    }
    println!("workflow contracts: OK");
    0
}

fn main() {
    let root = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    exit(run(&root));
}
