#!/usr/bin/env bash
# GitHub Actions、Gitee Go 与开发者使用的构建入口；服务器安装和在线更新不执行本脚本。
set -euo pipefail
# Go 模块默认走国内镜像；部署者可用 ELYSIAN_GOPROXY 或已有 GOPROXY 覆盖。
export GOPROXY="${ELYSIAN_GOPROXY:-${GOPROXY:-https://goproxy.cn|https://mirrors.aliyun.com/goproxy/|direct}}"
# Bun 依赖默认走 npmmirror；可用 ELYSIAN_BUN_REGISTRY 或已有 BUN_CONFIG_REGISTRY 覆盖。
export BUN_CONFIG_REGISTRY="${ELYSIAN_BUN_REGISTRY:-${BUN_CONFIG_REGISTRY:-https://registry.npmmirror.com}}"
# Serial package compilation limits concurrent compiler memory on supported 2 GiB hosts.
export GOFLAGS="${GOFLAGS:--trimpath -p=1}"
export GOMAXPROCS="${GOMAXPROCS:-2}"
export GOMEMLIMIT="${GOMEMLIMIT:-768MiB}"
usage() {
  echo '用法：build-release.sh [--web-only|--go-only|--rust-only] <源码目录> <产物目录> <提交标识>' >&2
  exit 1
}
mode=all
case "${1:-}" in
  --web-only|--go-only|--rust-only) mode="${1#--}"; shift ;;
  --*) usage ;;
esac
[ "$#" -eq 3 ] || usage
SOURCE_DIR="$1"
OUTPUT_DIR="$2"
BUILD_COMMIT="$3"
BUILD_RELEASE_TAG="${ELYSIAN_RELEASE_TAG:-}"
if [ -n "$BUILD_RELEASE_TAG" ] && { [[ "$BUILD_RELEASE_TAG" != v* ]] || ! git check-ref-format "refs/tags/$BUILD_RELEASE_TAG"; }; then
  echo '发布标签必须是有效的 v* 标签' >&2
  exit 1
fi
BUILD_STARTED_SECONDS=$SECONDS
rust_scratch=
cleanup() {
  if [ -n "$rust_scratch" ]; then rm -rf -- "$rust_scratch"; fi
  printf '发布构建 %s 用时：%s 秒\n' "$mode" "$((SECONDS - BUILD_STARTED_SECONDS))"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if [ "$mode" = rust-only ]; then
  [ -f "$SOURCE_DIR/apps/server-rust/Cargo.lock" ] || { echo '源码缺少 Rust 工作区锁文件' >&2; exit 1; }
  [[ "$BUILD_COMMIT" =~ ^[a-f0-9]{40}$ ]] || { echo 'Rust 发布构建需要完整提交标识' >&2; exit 1; }
  case "${ELYSIAN_RELEASE_ARCH:-}" in
    amd64) target=x86_64-unknown-linux-musl ;;
    arm64) target=aarch64-unknown-linux-musl ;;
    *) echo 'ELYSIAN_RELEASE_ARCH 必须为 amd64 或 arm64' >&2; exit 1 ;;
  esac
  web_dist="${ELYSIAN_WEB_DIST:-$SOURCE_DIR/apps/web/dist}"
  [ -f "$web_dist/index.html" ] || { echo '前端产物缺少 index.html' >&2; exit 1; }
  export ELYSIAN_WEB_DIST="$(cd "$web_dist" && pwd -P)"
  rust_scratch="$(mktemp -d "${TMPDIR:-/tmp}/elysian-rust-release.XXXXXXXX")"
  export CARGO_TARGET_DIR="$rust_scratch/target"
  export CARGO_INCREMENTAL=0 CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_PROFILE_RELEASE_STRIP=symbols
  export ELYSIAN_BUILD_COMMIT="$BUILD_COMMIT"
  export ELYSIAN_BUILD_TIME="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  export ELYSIAN_RELEASE_TAG="$BUILD_RELEASE_TAG"
  (
    cd "$SOURCE_DIR/apps/server-rust"
    host="$(rustc -vV | sed -n 's/^host: //p')"
    linker="$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld"
    cargo build --locked --release --target "$target" \
      --config "target.$target.linker='$linker'" \
      --config "target.$target.rustflags=['-C','linker-flavor=ld.lld']" \
      -p elysian-panel --bin elysian -p elysian-platform-helper --bin platform-helper
  )
  mkdir -p -- "$OUTPUT_DIR"
  install -m 0755 "$CARGO_TARGET_DIR/$target/release/elysian" "$CARGO_TARGET_DIR/$target/release/platform-helper" "$OUTPUT_DIR/"
  exit 0
fi

[ -f "$SOURCE_DIR/package.json" ] && [ -f "$SOURCE_DIR/bun.lock" ] && [ -f "$SOURCE_DIR/apps/server-go/go.mod" ] || { echo '源码缺少构建文件或锁文件' >&2; exit 1; }
cd "$SOURCE_DIR"
if [ "$mode" != go-only ]; then
  bun install --frozen-lockfile --registry="$BUN_CONFIG_REGISTRY"
  ELYSIAN_BUILD_COMMIT="$BUILD_COMMIT" ELYSIAN_DOCKER=1 bun run build
fi
[ -f apps/web/dist/index.html ] || { echo '前端产物缺少 index.html' >&2; exit 1; }
[ "$mode" != web-only ] || exit 0

mkdir -p "$OUTPUT_DIR"
rm -rf apps/server-go/web/dist
mkdir -p apps/server-go/web/dist
cp -a apps/web/dist/. apps/server-go/web/dist/
BUILD_TIME="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
cd apps/server-go
CGO_ENABLED=0 go build -trimpath -mod=readonly -buildvcs=false -ldflags="-s -w -X elysian/server/internal/panel.Commit=${BUILD_COMMIT} -X elysian/server/internal/panel.BuildTime=${BUILD_TIME} -X elysian/server/internal/panel.ReleaseTag=$BUILD_RELEASE_TAG" -o "$OUTPUT_DIR/elysian" ./cmd/elysian

CGO_ENABLED=0 go build -trimpath -mod=readonly -buildvcs=false -ldflags="-s -w" -o "$OUTPUT_DIR/platform-helper" ./cmd/platform-helper
