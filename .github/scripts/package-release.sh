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
mkdir -p "$output" "$stage/$name/docs"

install -m 0755 "target/$target/guest-runtime/lasper-guest-runtime" "$stage/$name/"
install -m 0755 "target/$target/release/lasper-guest-test-client" "$stage/$name/"
install -m 0644 LICENSE "$stage/$name/"
install -m 0755 crates/guest-test-client/scripts/collect-diagnostics.sh "$stage/$name/"
install -m 0644 docs/getting-started.md "$stage/$name/docs/"
install -m 0644 docs/runtime.md "$stage/$name/docs/"
install -m 0644 docs/network-ipv4.md "$stage/$name/docs/"
printf '%s\n' "$revision" > "$stage/$name/REVISION"

cat > "$stage/$name/README.md" <<'EOF'
# Lasper Guest Runtime Bundle

This archive contains prebuilt static Linux binaries and user documentation for Lasper Guest Runtime. The included `lasper-guest-runtime` binary is the standard build without the optional `network-ipv4` feature; build from source if your container needs the built-in `host0` DHCPv4 client.

| Path | Description |
| --- | --- |
| `lasper-guest-runtime` | Static guest runtime executable (`no_std` static PIE). |
| `lasper-guest-test-client` | Static host CLI (`exec` and `shell`). |
| `collect-diagnostics.sh` | Read-only host diagnostic collection script. |
| `docs/getting-started.md` | Step-by-step `systemd-nspawn` setup and testing walkthrough. |
| `docs/runtime.md` | Guest runtime CLI, startup modes, environment variables, and exit codes. |
| `docs/network-ipv4.md` | Documentation for the optional `host0` DHCPv4 client. |
| `REVISION` | Source Git commit SHA for this archive. |

Start with [`docs/getting-started.md`](docs/getting-started.md).
EOF
chmod 0644 "$stage/$name/README.md"

tar -C "$stage" -czf "$output/$name.tar.gz" "$name"
cd "$output"
sha256sum "$name.tar.gz" > "$name.tar.gz.sha256"
