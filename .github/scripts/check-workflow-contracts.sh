#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Wrapper for the YAML-aware workflow contract checker (Rust, tooling only).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if ! command -v cargo >/dev/null 2>&1; then
  echo "ERROR: cargo is required to build the workflow contract checker" >&2
  exit 2
fi
MANIFEST="$SCRIPT_DIR/workflow-contracts/Cargo.toml"
cargo build --release --quiet --locked --manifest-path "$MANIFEST" >&2 || {
  echo "ERROR: could not build the workflow contract checker" >&2
  exit 2
}
TARGET_DIR="${CARGO_TARGET_DIR:-$SCRIPT_DIR/workflow-contracts/target}"
exec "$TARGET_DIR/release/workflow-contracts" "$@"
