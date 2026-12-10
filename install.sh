#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
VENV_DIR="${ANNONA_VENV:-$HOME/.local/share/annona-venv}"
BIN_DIR="$HOME/.local/bin"

mkdir -p "$BIN_DIR"

if command -v uv >/dev/null 2>&1; then
  uv venv --allow-existing "$VENV_DIR"
  uv pip install --python "$VENV_DIR/bin/python" --reinstall "$SCRIPT_DIR"
else
  PYTHON_BIN="${PYTHON:-python3}"
  "$PYTHON_BIN" -m venv "$VENV_DIR"
  "$VENV_DIR/bin/pip" install --upgrade pip >/dev/null
  "$VENV_DIR/bin/pip" install --force-reinstall "$SCRIPT_DIR"
fi

for cmd in annona annona-mcp annona-daemon; do
  if [ -x "$VENV_DIR/bin/$cmd" ]; then
    ln -sf "$VENV_DIR/bin/$cmd" "$BIN_DIR/$cmd"
  fi
done

"$BIN_DIR/annona" doctor
