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
  echo '用法：build-release.sh [--web-only|--go-only] <源码目录> <产物目录> <提交标识>' >&2
  exit 1
}
mode=all
case "${1:-}" in
  --web-only|--go-only) mode="${1#--}"; shift ;;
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
cleanup() {
  printf '发布构建 %s 用时：%s 秒\n' "$mode" "$((SECONDS - BUILD_STARTED_SECONDS))"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

go_source="$SOURCE_DIR/apps/server-go"
web_dist="$SOURCE_DIR/apps/web/dist"
[ -f "$SOURCE_DIR/package.json" ] && [ -f "$SOURCE_DIR/bun.lock" ] || { echo '源码缺少前端构建文件或锁文件' >&2; exit 1; }
if [ "$mode" != go-only ]; then
  (
    cd "$SOURCE_DIR"
    bun install --frozen-lockfile --registry="$BUN_CONFIG_REGISTRY"
    ELYSIAN_BUILD_COMMIT="$BUILD_COMMIT" ELYSIAN_DOCKER=1 bun run build
  )
fi
[ -f "$web_dist/index.html" ] || { echo '前端产物缺少 index.html' >&2; exit 1; }
[ "$mode" != web-only ] || exit 0
[ -f "$go_source/go.mod" ] || { echo '源码缺少 Go 模块文件' >&2; exit 1; }

mkdir -p "$OUTPUT_DIR"
OUTPUT_DIR="$(cd "$OUTPUT_DIR" && pwd -P)"
mkdir -p "$go_source/web/dist"
find "$go_source/web/dist" -mindepth 1 -maxdepth 1 ! -name .gitkeep -exec rm -rf -- {} +
cp -a "$web_dist/." "$go_source/web/dist/"
BUILD_TIME="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
cd "$go_source"
CGO_ENABLED=0 go build -trimpath -mod=readonly -buildvcs=false -ldflags="-s -w -X elysian/server/internal/panel.Commit=${BUILD_COMMIT} -X elysian/server/internal/panel.BuildTime=${BUILD_TIME} -X elysian/server/internal/panel.ReleaseTag=$BUILD_RELEASE_TAG" -o "$OUTPUT_DIR/elysian" ./cmd/elysian

CGO_ENABLED=0 go build -trimpath -mod=readonly -buildvcs=false -ldflags="-s -w" -o "$OUTPUT_DIR/platform-helper" ./cmd/platform-helper
