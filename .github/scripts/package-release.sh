#!/usr/bin/env bash

set -euo pipefail

target=${1:?usage: package-release.sh TARGET REVISION OUTPUT_DIR [VARIANT]}
revision=${2:?missing commit revision}
output=${3:?missing output directory}
variant=${4-standard}

case "$target" in
  x86_64-unknown-linux-musl | aarch64-unknown-linux-musl) ;;
  *) echo "Unsupported release target: $target" >&2; exit 64 ;;
esac

name="lasper-guest-runtime-linux-${target%%-*}"
case "$variant" in
  standard) ;;
  network-ipv4 | pam-shell | pam-shell-network-ipv4) name+="-$variant" ;;
  *) echo "Unsupported runtime variant: $variant" >&2; exit 64 ;;
esac
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
mkdir -p "$output" "$stage/$name/docs"

install -m 0755 "target/$target/guest-runtime/lasper-guest-runtime" "$stage/$name/"
install -m 0755 "target/$target/release/lasper-guest-test-client" "$stage/$name/"
install -m 0644 LICENSE "$stage/$name/"
install -m 0755 crates/guest-test-client/scripts/collect-diagnostics.sh "$stage/$name/"
# Keep links between guides local. Source files live at the packaged revision.
local_link="](../"
source_link="](https://github.com/LumieLynn/lasper-guest-runtime/blob/$revision/"
for guide in docs/*.md; do
  content=$(<"$guide")
  printf '%s\n' "${content//"$local_link"/"$source_link"}" > "$stage/$name/$guide"
  chmod 0644 "$stage/$name/$guide"
done
printf '%s\n' "$revision" > "$stage/$name/REVISION"

printf '# Lasper Guest Runtime Bundle (%s)\n' "$variant" > "$stage/$name/README.md"
cat >> "$stage/$name/README.md" <<'EOF'

All variants support attached shells, detached commands and interactive login through the automatic wrapper. See [Choosing an archive](docs/getting-started.md#from-a-release-archive) for the optional features included in this build.

| Path | Description |
| --- | --- |
| `lasper-guest-runtime` | Static guest runtime executable (`no_std` static PIE). |
| `lasper-guest-test-client` | Static host CLI (`exec`, `shell`, `shell-attached`, `login`, and `session`). |
| `collect-diagnostics.sh` | Read-only host diagnostic collection script. |
| [Getting Started](docs/getting-started.md) | Configure `systemd-nspawn` and try the client. |
| [Runtime](docs/runtime.md) and [IPv4](docs/network-ipv4.md) | Choose a startup mode and configure optional networking. |
| [Execution Lifecycle](docs/execution-lifecycle.md), [Login](docs/login.md) and [PAM Shell](docs/pam-shell.md) | Choose a session lifetime and manage running processes. |
| [Development](docs/development.md) and [Memory Layout](docs/memory-layout.md) | Build and test a runtime variant from a source checkout. |
| [Client API](docs/client-api.md), [Wire Protocol](docs/wire-protocol.md), [Extensions](docs/protocol-extensions.md) and [Compatibility](docs/compatibility.md) | Integrate a host client and check feature availability. |
| `REVISION` | Source Git commit SHA for this archive. |

The guides are available offline. Links to source files open the corresponding revision on GitHub.
EOF
chmod 0644 "$stage/$name/README.md"

# Check local file references in the staged guides before building the archive.
for guide in "$stage/$name/README.md" "$stage/$name"/docs/*.md; do
  while IFS= read -r link; do
    path=${link:2:-1}
    path=${path%%#*}
    case "$path" in
      ""|http://*|https://*) continue ;;
    esac
    if [[ ! -f "${guide%/*}/$path" ]]; then
      echo "Missing bundle link in ${guide#"$stage/"}: $path" >&2
      exit 1
    fi
  done < <(grep -oE '\]\([^)]+\)' "$guide")
done

tar -C "$stage" -czf "$output/$name.tar.gz" "$name"
cd "$output"
sha256sum "$name.tar.gz" > "$name.tar.gz.sha256"
