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
  echo '用法：build-release.sh [--web-only|--go-only|--rust-only|--go-rollback] <源码目录> <产物目录> <提交标识>' >&2
  exit 1
}
mode=all
case "${1:-}" in
  --web-only|--go-only|--rust-only|--go-rollback) mode="${1#--}"; shift ;;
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
build_scratch=
cleanup() {
  if [ -n "$build_scratch" ]; then rm -rf -- "$build_scratch"; fi
  printf '发布构建 %s 用时：%s 秒\n' "$mode" "$((SECONDS - BUILD_STARTED_SECONDS))"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if [ "$mode" = rust-only ]; then
  [ -f "$SOURCE_DIR/apps/server-rust/Cargo.lock" ] || { echo '源码缺少 Rust 工作区锁文件' >&2; exit 1; }
  [[ "$BUILD_COMMIT" =~ ^[a-f0-9]{40}$ ]] || { echo 'Rust 发布构建需要完整提交标识' >&2; exit 1; }
  case "${ELYSIAN_RELEASE_ARCH:-}" in
    amd64) target=x86_64-unknown-linux-musl; zig_target=x86_64-linux-musl ;;
    arm64) target=aarch64-unknown-linux-musl; zig_target=aarch64-linux-musl ;;
    *) echo 'ELYSIAN_RELEASE_ARCH 必须为 amd64 或 arm64' >&2; exit 1 ;;
  esac
  web_dist="${ELYSIAN_WEB_DIST:-$SOURCE_DIR/apps/web/dist}"
  [ -f "$web_dist/index.html" ] || { echo '前端产物缺少 index.html' >&2; exit 1; }
  export ELYSIAN_WEB_DIST="$(cd "$web_dist" && pwd -P)"
  build_scratch="$(mktemp -d "${TMPDIR:-/tmp}/elysian-rust-release.XXXXXXXX")"
  export CARGO_TARGET_DIR="$build_scratch/target"
  export CARGO_INCREMENTAL=0 CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_PROFILE_RELEASE_STRIP=symbols
  if [ "${ELYSIAN_RUST_USE_ZIG:-0}" = 1 ]; then
    export ELYSIAN_RUST_ZIG_TARGET="$zig_target"
    export ZIG_LOCAL_CACHE_DIR="$build_scratch/zig-local" ZIG_GLOBAL_CACHE_DIR="$build_scratch/zig-global"
    compiler="$(cd "$SOURCE_DIR/scripts" && pwd -P)/rust-musl-cc.sh"
    export "CC_${target//-/_}=$compiler" "AR_${target//-/_}=zig ar" "RANLIB_${target//-/_}=zig ranlib"
  fi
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

go_source="$SOURCE_DIR/apps/server-go"
web_dist="$SOURCE_DIR/apps/web/dist"
rollback_flags=
if [ "$mode" = go-rollback ]; then
  [[ "$BUILD_COMMIT" =~ ^[a-f0-9]{40}$ ]] && git -C "$SOURCE_DIR" cat-file -e "$BUILD_COMMIT^{commit}" \
    || { echo '应急 Go 构建需要独立的完整 Git 提交标识' >&2; exit 1; }
  case "${ELYSIAN_RELEASE_ARCH:-}" in
    amd64|arm64) export GOOS=linux GOARCH="$ELYSIAN_RELEASE_ARCH" ;;
    *) echo 'ELYSIAN_RELEASE_ARCH 必须为 amd64 或 arm64' >&2; exit 1 ;;
  esac
  build_scratch="$(mktemp -d "${TMPDIR:-/tmp}/elysian-go-rollback.XXXXXXXX")"
  bash "$SOURCE_DIR/apps/server-rust/compat/prepare-go-rollback.sh" "$build_scratch"
  go_source="$build_scratch/apps/server-go"
  web_dist="${ELYSIAN_WEB_DIST:-$web_dist}"
  export GOCACHE="$build_scratch/go-cache"
  rollback_flags='-X elysian/server/internal/agent/harness.continuousPolicies=freeze'
else
  [ -f "$SOURCE_DIR/package.json" ] && [ -f "$SOURCE_DIR/bun.lock" ] || { echo '源码缺少前端构建文件或锁文件' >&2; exit 1; }
  if [ "$mode" != go-only ]; then
    (
      cd "$SOURCE_DIR"
      bun install --frozen-lockfile --registry="$BUN_CONFIG_REGISTRY"
      ELYSIAN_BUILD_COMMIT="$BUILD_COMMIT" ELYSIAN_DOCKER=1 bun run build
    )
  fi
fi
[ -f "$web_dist/index.html" ] || { echo '前端产物缺少 index.html' >&2; exit 1; }
[ "$mode" != web-only ] || exit 0
[ -f "$go_source/go.mod" ] || { echo '源码缺少 Go 模块文件' >&2; exit 1; }

mkdir -p "$OUTPUT_DIR"
OUTPUT_DIR="$(cd "$OUTPUT_DIR" && pwd -P)"
rm -rf "$go_source/web/dist"
mkdir -p "$go_source/web/dist"
cp -a "$web_dist/." "$go_source/web/dist/"
BUILD_TIME="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
cd "$go_source"
CGO_ENABLED=0 go build -trimpath -mod=readonly -buildvcs=false -ldflags="-s -w -X elysian/server/internal/panel.Commit=${BUILD_COMMIT} -X elysian/server/internal/panel.BuildTime=${BUILD_TIME} -X elysian/server/internal/panel.ReleaseTag=$BUILD_RELEASE_TAG $rollback_flags" -o "$OUTPUT_DIR/elysian" ./cmd/elysian

CGO_ENABLED=0 go build -trimpath -mod=readonly -buildvcs=false -ldflags="-s -w" -o "$OUTPUT_DIR/platform-helper" ./cmd/platform-helper
