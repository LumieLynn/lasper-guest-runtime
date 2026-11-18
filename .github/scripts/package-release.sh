#!/usr/bin/env bash

set -euo pipefail

target=${1:?usage: package-release.sh TARGET REVISION OUTPUT_DIR}
revision=${2:?missing commit revision}
output=${3:?missing output directory}

case "$target" in
  x86_64-unknown-linux-musl | aarch64-unknown-linux-musl) ;;
  *) echo "Unsupported release target: $target" >&2; exit 64 ;;
esac

name="lasper-guest-runtime-linux-${target%%-*}"
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
mkdir -p "$output" "$stage/$name"

install -m 0755 "target/$target/guest-runtime/lasper-guest-runtime" "$stage/$name/"
install -m 0755 "target/$target/release/lasper-guest-test-client" "$stage/$name/"
install -m 0644 LICENSE "$stage/$name/"
install -m 0644 crates/guest-test-client/README.md "$stage/$name/README.md"
install -m 0755 crates/guest-test-client/scripts/collect-diagnostics.sh "$stage/$name/"
printf '%s\n' "$revision" > "$stage/$name/REVISION"

tar -C "$stage" -czf "$output/$name.tar.gz" "$name"
cd "$output"
sha256sum "$name.tar.gz" > "$name.tar.gz.sha256"
