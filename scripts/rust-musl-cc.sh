#!/usr/bin/env bash
set -euo pipefail
args=()
for arg in "$@"; do
  # cc-rs can supply a Rust target triple that Zig does not accept.
  case "$arg" in --target=*) continue ;; esac
  args+=("$arg")
done
case "${ELYSIAN_RUST_ZIG_TARGET:?}" in
  aarch64-linux-musl) args+=(-mno-outline-atomics) ;;
  x86_64-linux-musl) ;;
  *) exit 2 ;;
esac
exec zig cc -target "$ELYSIAN_RUST_ZIG_TARGET" -fno-sanitize=undefined "${args[@]}"
