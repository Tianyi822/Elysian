#!/usr/bin/env bash
# 在 Gitee Go 的 Ubuntu GCC 构建环境中运行，而非已安装的面板主机。
set -euo pipefail
[ "$(uname -s)/$(uname -m)" = Linux/x86_64 ] || { echo 'Gitee 构建需要 Linux x64 执行环境' >&2; exit 1; }
publish_token="${ELYSIAN_GITEE_TOKEN:-${GITEE_TOKEN:-}}"
: "${publish_token:?请在 Gitee 流水线安全设置中注入 ELYSIAN_GITEE_TOKEN}"
unset ELYSIAN_GITEE_TOKEN GITEE_TOKEN
: "${GITEE_COMMIT:?缺少 Gitee 触发提交}"
: "${GITEE_BRANCH:?缺少 Gitee 触发标签}"
commit="$(git rev-parse HEAD)"
tag="${GITEE_BRANCH#refs/tags/}"
[[ "$commit" =~ ^[a-f0-9]{40}$ ]] && [ "$commit" = "$GITEE_COMMIT" ] || { echo '源码与触发提交不符' >&2; exit 1; }
[[ "$tag" =~ ^v[0-9A-Za-z][0-9A-Za-z_.+-]{0,126}$ ]] && git check-ref-format "refs/tags/$tag" || { echo '仅允许 v* 标签发布' >&2; exit 1; }
git fetch --force --no-tags https://gitee.com/Chentyit/Elysian.git "+refs/tags/$tag:refs/tags/$tag"
[ "$(git rev-parse "refs/tags/$tag^{commit}")" = "$commit" ] || { echo '发版标签与完整提交不符' >&2; exit 1; }
ci_apt=(apt-get)
if [ "$(id -u)" != 0 ]; then ci_apt=(sudo apt-get); fi
if ! command -v python3 >/dev/null || [ ! -s /etc/ssl/certs/ca-certificates.crt ]; then
  "${ci_apt[@]}" update -qq
  "${ci_apt[@]}" install -y --no-install-recommends python3 ca-certificates
fi
# 只读等待 GitHub 同步正式版，固定 ID 后再构建。构建环境不持有发布令牌。
release_id="$(python3 -B scripts/publish-gitee.py "$tag" --commit "$commit" --wait-for-release --wait-seconds 120)"
[[ "$release_id" =~ ^[1-9][0-9]*$ ]] || { echo '未取得 Gitee 正式发行版 ID' >&2; exit 1; }
source_dir="$PWD"
tools_dir="$(mktemp -d /tmp/elysian-ci-tools.XXXXXX)"
web_pid=
cleanup() {
  # 即使验证失败，也保留工具直到后台构建退出。
  if [ -n "$web_pid" ]; then
    wait "$web_pid" || true
  fi
  rm -rf "$tools_dir"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
tools_started=$SECONDS
apt_missing=()
for package in curl unzip jq qemu-user-static ufw; do
  if [ "$(dpkg-query -W -f='${db:Status-Status}' "$package" 2>/dev/null)" != installed ]; then
    apt_missing+=("$package")
  fi
done
if [ -n "${apt_missing[*]:-}" ]; then
  ubuntu_codename="$(. /etc/os-release; if [ "$ID" = ubuntu ]; then printf '%s' "${VERSION_CODENAME:-}"; fi)"
  apt_options=(-o Acquire::Languages=none)
  apt_install=(install -y --no-install-recommends "${apt_missing[@]}")
  apt_mirror_ready=false
  if [ -n "${ELYSIAN_CI_APT_MIRROR:-}" ] && [ -n "$ubuntu_codename" ]; then
    printf 'deb [arch=amd64 signed-by=/usr/share/keyrings/ubuntu-archive-keyring.gpg] %s %s main universe\n' \
      "$ELYSIAN_CI_APT_MIRROR" "$ubuntu_codename" \
      "$ELYSIAN_CI_APT_MIRROR" "$ubuntu_codename-updates" \
      "$ELYSIAN_CI_APT_MIRROR" "$ubuntu_codename-security" >"$tools_dir/ubuntu.list"
    apt_mirror_options=("${apt_options[@]}" -o "Dir::Etc::sourcelist=$tools_dir/ubuntu.list" -o Dir::Etc::sourceparts=-
      -o APT::Get::List-Cleanup=false -o APT::Update::Error-Mode=any
      -o Acquire::Retries=0 -o Acquire::https::Timeout=15)
    if "${ci_apt[@]}" "${apt_mirror_options[@]}" update -qq &&
       "${ci_apt[@]}" "${apt_mirror_options[@]}" --download-only "${apt_install[@]}"; then
      apt_mirror_ready=true
      apt_options=("${apt_mirror_options[@]}")
    else
      printf '%s\n' 'Ubuntu 镜像下载失败，切回构建环境原有 APT 源' >&2
    fi
  fi
  if [ "$apt_mirror_ready" = false ]; then
    "${ci_apt[@]}" "${apt_options[@]}" update -qq
  fi
  "${ci_apt[@]}" "${apt_options[@]}" "${apt_install[@]}"
fi
bash scripts/fetch-verified.sh 36368faef7527875d5ffa52e53cd48021741f2a83eb6208a8dd64068d422a913 "$tools_dir/bun.zip" \
  https://registry.npmmirror.com/-/binary/bun/bun-v1.4.2/bun-linux-x64.zip \
  https://github.com/oven-sh/bun/releases/download/bun-v1.4.2/bun-linux-x64.zip
unzip -q "$tools_dir/bun.zip" -d "$tools_dir"
export PATH="$tools_dir/bun-linux-x64:$PATH"
export ELYSIAN_BUN_REGISTRY=https://registry.npmmirror.com
go_archive=go1.27.4.linux-amd64.tar.gz
bash scripts/fetch-verified.sh 7226736c2339719cda28fbf3a54d71aa63bcefe376e98cef00034268dab24840 "$tools_dir/$go_archive" \
  "https://golang.google.cn/dl/$go_archive" "https://go.dev/dl/$go_archive" "https://dl.google.com/go/$go_archive"
tar -xzf "$tools_dir/$go_archive" -C "$tools_dir"
export PATH="$tools_dir/go/bin:$PATH"
export GOTOOLCHAIN=local
export ELYSIAN_GOPROXY='https://goproxy.cn|https://mirrors.aliyun.com/goproxy/|direct'
export GOPROXY="$ELYSIAN_GOPROXY"
printf '系统依赖与构建工具准备耗时：%s 秒\n' "$((SECONDS - tools_started))"

output="$source_dir/out/gitee-release"
mkdir -p "$output"
bash scripts/build-release.sh --web-only "$source_dir" "$output" "$commit" &
web_pid=$!
(cd apps/server-go && go test ./internal/platformhelper ./internal/panel ./internal/cli/...)
(cd apps/server-go && go test ./internal/agent/harness/sessionstore/... -run 'Test(SessionStore|SQLiteCancelled|StoreRead|StoreWrite)')
python3 -B scripts/release-download.test.py GiteeDownloadTest
python3 -B scripts/publish-gitee.test.py
# 两个架构嵌入同一份已完成的 Web 构建产物。
wait "$web_pid" || { echo '前端构建失败，停止打包' >&2; exit 1; }
web_pid=
for arch in amd64 arm64; do
  artifacts="$tools_dir/packages/$arch"
  GOOS=linux GOARCH="$arch" ELYSIAN_RELEASE_TAG="$tag" bash scripts/build-release.sh --go-only "$source_dir" "$artifacts" "$commit"
  bun scripts/package-release.mjs "$source_dir" "$artifacts" "$commit" "$arch"
  if [ "$arch" = amd64 ]; then
    bash scripts/test-release-package.sh "$artifacts/elysian-linux-$arch" "$arch" go "$tag"
  else
    # 两个二进制都是静态的。QEMU 不需要 ARM libc 或特权 binfmt。
    python3 -B scripts/release-download.py verify "$artifacts/elysian-linux-$arch" "$arch" "$commit"
    qemu-aarch64-static -E GODEBUG=madvdontneed=0 "$artifacts/elysian-linux-$arch/elysian" release-info \
      | jq -e --arg commit "$commit" --arg arch "$arch" --arg tag "$tag" \
        '.commit == $commit and .arch == $arch and .os == "linux" and .runtime == "go" and .releaseTag == $tag'
    [ "$(qemu-aarch64-static -E GODEBUG=madvdontneed=0 "$artifacts/elysian-linux-$arch/platform-helper" socket /run/caddy/admin.sock)" = /run/caddy/admin.sock ]
  fi
  cp "$artifacts/elysian-linux-$arch.tar.gz" "$artifacts/elysian-linux-$arch.tar.gz.sha256" "$output/"
done
GITEE_TOKEN="$publish_token" python3 -B scripts/publish-gitee.py "$tag" --commit "$commit" \
  --packages-dir "$output" --release-id "$release_id"
