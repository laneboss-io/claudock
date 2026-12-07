#!/bin/bash
set -euo pipefail

usage() { echo "Usage: scripts/install-cli.sh [prefix-directory]"; }
if [ "$#" -eq 1 ] && { [ "$1" = --help ] || [ "$1" = -h ]; }; then
    usage
    exit 0
fi
if [ "$#" -gt 1 ] || { [ "$#" -eq 1 ] && { [ -z "$1" ] || [[ "$1" = -* ]]; }; }; then
    usage >&2
    exit 2
fi
if ! command -v cargo >/dev/null 2>&1; then
    echo "Claudock requires a Rust toolchain (cargo) to build the CLI. Install it from https://rustup.rs" >&2
    exit 1
fi

ROOT=$(cd "$(dirname "$0")/.." && pwd)
PREFIX=${1:-"$HOME/.local/bin"}

STAGE=$(mktemp -d "${TMPDIR:-/tmp}/claudock-cli.XXXXXX")
trap 'rm -rf "$STAGE"' EXIT

CARGO_TARGET_DIR="$STAGE/cargo-target" cargo build --release -p claudock-cli --manifest-path "$ROOT/Cargo.toml"
mkdir -p "$PREFIX"
install -m 755 "$STAGE/cargo-target/release/claudock" "$PREFIX/claudock"
echo "Installed: $PREFIX/claudock"
echo "Add the prefix directory to PATH if it is not already there."
