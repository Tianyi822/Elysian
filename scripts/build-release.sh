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
web_dist="$(cd "$web_dist" && pwd)"
BUILD_TIME="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
cd "$go_source"
# 交叉编译时，打包工具必须使用构建主机架构。原始 dist 不参与正式程序内嵌。
mkdir -p web/build
find web/build -mindepth 1 -maxdepth 1 -exec rm -rf -- {} +
GOOS="$(go env GOHOSTOS)" GOARCH="$(go env GOHOSTARCH)" CGO_ENABLED=0 \
  go run -mod=readonly ./cmd/pack-web "$web_dist" web/build
# 旧版更新器只安装固定清单内的文件。独立编译同步程序，压缩后随面板交付。
helper="$OUTPUT_DIR/docker-firewall"
embed=cmd/elysian/build/docker-firewall.gz
mkdir -p "$(dirname "$embed")"
CGO_ENABLED=0 go build -trimpath -mod=readonly -buildvcs=false -ldflags="-s -w" -o "$helper" ./cmd/docker-firewall
python3 - "$helper" "$(go env GOOS)" "$(go env GOARCH)" <<'PY'
import sys
file, target, arch = sys.argv[1:]
with open(file, 'rb') as f:
    header = f.read(64)
if (target != 'linux' or len(header) != 64
        or header[:6] != b'\x7fELF\x02\x01' or int.from_bytes(header[16:18], 'little') != 2
        or int.from_bytes(header[18:20], 'little') != {'amd64': 62, 'arm64': 183}.get(arch)):
    sys.exit('Docker 防火墙程序大小或目标架构无效')
PY
gzip -nc -9 "$helper" > "$embed"
gzip -dc "$embed" | cmp - "$helper"
helper_sha="$(sha256sum "$helper" | cut -d' ' -f1)"
helper_size="$(wc -c < "$helper" | tr -d '[:space:]')"
CGO_ENABLED=0 go build -tags embedded_firewall,packed_web -trimpath -mod=readonly -buildvcs=false -ldflags="-s -w -X main.helperSHA256=$helper_sha -X main.helperBytes=$helper_size -X elysian/server/internal/panel.Commit=${BUILD_COMMIT} -X elysian/server/internal/panel.BuildTime=${BUILD_TIME} -X elysian/server/internal/panel.ReleaseTag=$BUILD_RELEASE_TAG" -o "$OUTPUT_DIR/elysian" ./cmd/elysian

CGO_ENABLED=0 go build -trimpath -mod=readonly -buildvcs=false -ldflags="-s -w" -o "$OUTPUT_DIR/platform-helper" ./cmd/platform-helper
