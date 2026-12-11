#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="${ANNONA_BIN_DIR:-$HOME/.local/bin}"

if ! command -v cargo >/dev/null 2>&1; then
  echo "cargo is required: install Rust from https://rustup.rs" >&2
  exit 1
fi

mkdir -p "$BIN_DIR"

(cd "$SCRIPT_DIR" && cargo build --release --locked)

install -m 0755 "$SCRIPT_DIR/target/release/annona" "$BIN_DIR/annona.new"
mv -f "$BIN_DIR/annona.new" "$BIN_DIR/annona"

for cmd in annona-mcp annona-daemon; do
  ln -sfn annona "$BIN_DIR/$cmd"
done

"$BIN_DIR/annona" doctor
