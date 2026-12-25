#!/usr/bin/env bash
# Install the tools the tests drive, on Ubuntu, and fail if any is missing.
# Tests skip themselves when a tool is absent, so a missing one would look like a pass.
set -euo pipefail

sudo=()
[[ $(id -u) -eq 0 ]] || sudo=(sudo)
"${sudo[@]}" apt-get update -qq
"${sudo[@]}" env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
  build-essential clang clangd clang-format clang-tidy lld mold lldb gdb valgrind strace \
  cmake ninja-build meson nasm pkg-config libc6-dbg jq

rustup toolchain install stable --profile minimal \
  --component rustfmt --component clippy --component rust-analyzer --component rust-src
rustup default stable

missing=0
for tool in clang clang++ clangd clang-format clang-tidy gcc g++ cmake ctest ninja make meson \
  pkg-config nasm ld.lld mold lldb gdb valgrind strace rustc cargo; do
  command -v "$tool" >/dev/null || { echo "::error::$tool is not installed"; missing=1; }
done
rust-analyzer --version
cargo clippy --version
exit "$missing"
