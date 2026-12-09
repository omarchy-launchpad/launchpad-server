#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

case "${1:-}" in
  x86_64-unknown-linux-musl) arch=x86_64 ;;
  aarch64-unknown-linux-musl) arch=arm64 ;;
  *) echo "Usage: $0 <x86_64|aarch64>-unknown-linux-musl" >&2; exit 2 ;;
esac

target=$1
version=$(cargo metadata --locked --no-deps --format-version 1 |
  python3 -c 'import json, sys; print(json.load(sys.stdin)["packages"][0]["version"])')
name="launchpad-server-v${version}-linux-${arch}"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

cargo build --locked --release --target "$target" --target-dir target
install -D -m 0755 "target/$target/release/launchpad-server" "$stage/$name/launchpad-server"
install -m 0644 README.md LICENSE "$stage/$name/"

mkdir -p dist
epoch=$(git log -1 --format=%ct)
tar --sort=name --mtime="@$epoch" --owner=0 --group=0 --numeric-owner \
  -C "$stage" -cf - "$name" | gzip -n > "dist/$name.tar.gz"

(
  cd dist
  sha256sum "$name.tar.gz" > "$name.tar.gz.sha256"
)
