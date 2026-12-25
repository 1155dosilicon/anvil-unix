#!/usr/bin/env bash
# Build, check and package the release binary: package.sh <version> <output dir>
set -euo pipefail

version=$1
out=$2
# Newest glibc a release may require: Ubuntu 22.04's.
max_glibc=2.35

manifest=$(cargo metadata --no-deps --locked --format-version 1 |
  jq -r '.packages[] | select(.name == "anvil-cli") | .version')
if [[ $manifest != "$version" ]]; then
  echo "::error::asked for $version, but Cargo.toml says $manifest" >&2
  exit 1
fi

cargo build --release --locked --bin anvil-unix
target=$(cargo metadata --no-deps --locked --format-version 1 | jq -r .target_directory)
bin=$target/release/anvil-unix

needed=$(objdump -T "$bin" | grep -oE 'GLIBC_[0-9.]+' | sort -uV | tail -n 1)
needed=${needed#GLIBC_}
echo "needs glibc $needed (limit $max_glibc)"
if [[ -z $needed || $(printf '%s\n' "$needed" "$max_glibc" | sort -V | tail -n 1) != "$max_glibc" ]]; then
  echo "::error::the binary needs glibc '$needed', newer than $max_glibc" >&2
  exit 1
fi

# The binary must start, report this version and answer as an MCP server.
[[ $("$bin" --version) == "anvil-unix $version" ]]
"$bin" doctor --smoke-test
{
  echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}'
  echo '{"jsonrpc":"2.0","id":2,"method":"tools/list"}'
  echo '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"run_program","arguments":{"program":"true"}}}'
} | "$bin" mcp | jq -es --arg v "$version" '
  (map({(.id | tostring): .result}) | add) as $r
  | $r["1"].serverInfo.version == $v
    and ($r["2"].tools | length) > 0
    and $r["3"].isError == false' >/dev/null

mkdir -p "$out"
cp "$bin" "$out/anvil-unix-linux-x86_64"
tar -C "$(dirname "$bin")" --owner=0 --group=0 --numeric-owner \
  -czf "$out/anvil-unix-v$version-x86_64-unknown-linux-gnu.tar.gz" anvil-unix
(cd "$out" && sha256sum anvil-unix-linux-x86_64 anvil-unix-v*.tar.gz >SHA256SUMS && sha256sum -c SHA256SUMS)
