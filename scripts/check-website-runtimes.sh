#!/usr/bin/env bash
# 使用面板的 Rust 目录实现在线核对四种语言，退出时清理此次构建产物。
# 用法：bun run check:website-runtimes（或 bash scripts/check-website-runtimes.sh）。
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
BUILD_DIR="$(mktemp -d "${TMPDIR:-/tmp}/elysian-website-check.XXXXXXXX")"
trap 'rm -rf -- "$BUILD_DIR"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

cd "$REPO_ROOT/apps/server-rust"
CARGO_TARGET_DIR="$BUILD_DIR" CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 \
  cargo run --quiet --locked -p elysian-panel --bin websiteruntimecheck
