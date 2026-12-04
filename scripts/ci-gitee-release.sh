#!/usr/bin/env bash
# Runs in Gitee Go's Ubuntu GCC build environment, not on an installed panel host.
set -euo pipefail
[ "$(uname -s)/$(uname -m)" = Linux/x86_64 ] || { echo 'Gitee 构建需要 Linux x64 执行环境' >&2; exit 1; }
: "${ELYSIAN_GITEE_TOKEN:?请在流水线安全设置中注入 ELYSIAN_GITEE_TOKEN，不要写入 YAML}"
: "${GITEE_COMMIT:?缺少 Gitee 触发提交}"
: "${GITEE_BRANCH:?缺少 Gitee 触发标签}"
commit="$(git rev-parse HEAD)"
tag="${GITEE_BRANCH#refs/tags/}"
[[ "$commit" =~ ^[a-f0-9]{40}$ ]] && [ "$commit" = "$GITEE_COMMIT" ] || { echo '源码与触发提交不符' >&2; exit 1; }
[[ "$tag" == v* ]] && git check-ref-format "refs/tags/$tag" || { echo '仅允许 v* 标签发布' >&2; exit 1; }
if ! git rev-parse --verify "refs/tags/$tag^{commit}" >/dev/null 2>&1; then
  git fetch --no-tags https://gitee.com/Chentyit/Elysian.git "refs/tags/$tag:refs/tags/$tag"
fi
[ "$(git rev-parse "refs/tags/$tag^{commit}")" = "$commit" ] || { echo '发版标签与完整提交不符' >&2; exit 1; }
source_dir="$PWD"
tools_dir="$(mktemp -d /tmp/elysian-ci-tools.XXXXXX)"
web_pid=
cleanup() {
  # Keep the tools available until the background build exits, even on validation failure.
  if [ -n "$web_pid" ]; then
    wait "$web_pid" || true
  fi
  rm -rf "$tools_dir"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
if [ "$(id -u)" = 0 ]; then ci_root=(); else ci_root=(sudo); fi
"${ci_root[@]}" apt-get update -qq
"${ci_root[@]}" apt-get install -y --no-install-recommends ca-certificates curl unzip xz-utils python3 jq qemu-user-static
fetch_checked() {
  local digest="$1" file="$2"
  shift 2
  bash scripts/fetch-verified.sh "$digest" "$file" "$@"
}
fetch_checked 36368faef7527875d5ffa52e53cd48021741f2a83eb6208a8dd64068d422a913 "$tools_dir/bun.zip" \
  https://registry.npmmirror.com/-/binary/bun/bun-v1.4.2/bun-linux-x64.zip
unzip -q "$tools_dir/bun.zip" -d "$tools_dir"
export PATH="$tools_dir/bun-linux-x64:$PATH"
export ELYSIAN_BUN_REGISTRY=https://registry.npmmirror.com
fetch_checked 02aa270f183da276e5b5920b1dac44a63f1a49e55050ebde3aecc9eb82f93239 "$tools_dir/zig.tar.xz" \
  https://fs.liujiacai.net/zigbuilds/zig-x86_64-linux-0.15.2.tar.xz \
  https://zig.squirl.dev/zig-x86_64-linux-0.15.2.tar.xz \
  https://mirror.bazel.build/ziglang.org/download/0.15.2/zig-x86_64-linux-0.15.2.tar.xz \
  https://ziglang.org/download/0.15.2/zig-x86_64-linux-0.15.2.tar.xz
tar -xJf "$tools_dir/zig.tar.xz" -C "$tools_dir"
export PATH="$tools_dir/zig-x86_64-linux-0.15.2:$PATH"
export RUSTUP_HOME="$tools_dir/rustup" CARGO_HOME="$tools_dir/cargo"
export ELYSIAN_RUST_USE_ZIG=1
curl --proto '=https' --proto-redir '=https' -fsSL --connect-timeout 15 --max-time 60 https://sh.rustup.rs -o "$tools_dir/rustup-init.sh"
bash "$tools_dir/rustup-init.sh" -y --profile minimal --default-toolchain none --no-modify-path
export PATH="$CARGO_HOME/bin:$PATH"
(cd apps/server-rust && rustup show && rustup component add clippy \
  && rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl)
output="$source_dir/out/gitee-release"
mkdir -p "$output"
bash scripts/build-release.sh --web-only "$source_dir" "$output" "$commit" &
web_pid=$!
bash apps/server-rust/compat/verify-rust.sh
python3 -B scripts/release-download.test.py
python3 -B scripts/publish-gitee.test.py
# Both architectures embed the same completed Web build.
wait "$web_pid" || { echo '前端构建失败，停止打包' >&2; exit 1; }
web_pid=
for arch in amd64 arm64; do
  artifacts="$tools_dir/packages/$arch"
  ELYSIAN_RELEASE_ARCH="$arch" ELYSIAN_RELEASE_TAG="$tag" bash scripts/build-release.sh --rust-only "$source_dir" "$artifacts" "$commit"
  bun scripts/package-release.mjs "$source_dir" "$artifacts" "$commit" "$arch"
  if [ "$arch" = amd64 ]; then
    bash scripts/test-release-package.sh "$artifacts/elysian-linux-$arch" "$arch" rust "$tag"
  else
    # Both binaries are static. QEMU needs no ARM libc or privileged binfmt.
    python3 -B scripts/release-download.py verify "$artifacts/elysian-linux-$arch" "$arch" "$commit"
    qemu-aarch64-static "$artifacts/elysian-linux-$arch/elysian" release-info \
      | jq -e --arg commit "$commit" --arg arch "$arch" --arg tag "$tag" \
        '.commit == $commit and .arch == $arch and .os == "linux" and .runtime == "rust" and .releaseTag == $tag'
    [ "$(qemu-aarch64-static "$artifacts/elysian-linux-$arch/platform-helper" socket /run/caddy/admin.sock)" = /run/caddy/admin.sock ]
  fi
  cp "$artifacts/elysian-linux-$arch.tar.gz" "$artifacts/elysian-linux-$arch.tar.gz.sha256" "$output/"
done
python3 -B scripts/publish-gitee.py "$output" "$commit" "$tag"
