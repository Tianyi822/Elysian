#!/usr/bin/env bash
# Runs in Gitee Go's Ubuntu GCC build environment, not on an installed panel host.
set -euo pipefail
[ "$(uname -s)/$(uname -m)" = Linux/x86_64 ] || { echo 'Gitee 构建需要 Linux x64 执行环境' >&2; exit 1; }
: "${ELYSIAN_GITEE_TOKEN:?请在流水线安全设置中注入 ELYSIAN_GITEE_TOKEN，不要写入 YAML}"
: "${GITEE_COMMIT:?缺少 Gitee 触发提交}"
: "${GITEE_BRANCH:?缺少 Gitee 触发标签}"
runtime="${ELYSIAN_RELEASE_RUNTIME:-go}"
case "$runtime" in go|rust) ;; *) echo 'ELYSIAN_RELEASE_RUNTIME 必须为 go 或 rust' >&2; exit 1 ;; esac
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
  local url="$1" file="$2" digest="$3"
  curl --proto '=https' --proto-redir '=https' -fsSL --connect-timeout 15 --max-time 300 "$url" -o "$file"
  printf '%s  %s\n' "$digest" "$file" | sha256sum -c -
}
fetch_checked https://registry.npmmirror.com/-/binary/bun/bun-v1.4.2/bun-linux-x64.zip "$tools_dir/bun.zip" 36368faef7527875d5ffa52e53cd48021741f2a83eb6208a8dd64068d422a913
unzip -q "$tools_dir/bun.zip" -d "$tools_dir"
export PATH="$tools_dir/bun-linux-x64:$PATH"
export ELYSIAN_BUN_REGISTRY=https://registry.npmmirror.com
if [ "$runtime" = rust ]; then
  fetch_checked https://ziglang.org/download/0.15.2/zig-x86_64-linux-0.15.2.tar.xz "$tools_dir/zig.tar.xz" 02aa270f183da276e5b5920b1dac44a63f1a49e55050ebde3aecc9eb82f93239
  tar -xJf "$tools_dir/zig.tar.xz" -C "$tools_dir"
  export PATH="$tools_dir/zig-x86_64-linux-0.15.2:$PATH"
  export RUSTUP_HOME="$tools_dir/rustup" CARGO_HOME="$tools_dir/cargo"
  export ELYSIAN_RUST_USE_ZIG=1
  curl --proto '=https' --proto-redir '=https' -fsSL --connect-timeout 15 --max-time 60 https://sh.rustup.rs -o "$tools_dir/rustup-init.sh"
  bash "$tools_dir/rustup-init.sh" -y --profile minimal --default-toolchain none --no-modify-path
  export PATH="$CARGO_HOME/bin:$PATH"
  (cd apps/server-rust && rustup show && rustup component add clippy \
    && rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl)
else
  fetch_checked https://golang.google.cn/dl/go1.27.4.linux-amd64.tar.gz "$tools_dir/go.tar.gz" 7226736c2339719cda28fbf3a54d71aa63bcefe376e98cef00034268dab24840
  tar -xzf "$tools_dir/go.tar.gz" -C "$tools_dir"
  export PATH="$tools_dir/go/bin:$PATH"
  export ELYSIAN_GOPROXY='https://goproxy.cn|https://mirrors.aliyun.com/goproxy/|direct'
  export GOPROXY="$ELYSIAN_GOPROXY" GOTOOLCHAIN=local
fi
output="$source_dir/out/gitee-release"
mkdir -p "$output"
bash scripts/build-release.sh --web-only "$source_dir" "$output" "$commit" &
web_pid=$!
if [ "$runtime" = go ]; then
  (cd apps/server-go && go test ./internal/platformhelper ./internal/panel ./internal/cli/...)
  (cd apps/server-go && go test ./internal/agent/harness/sessionstore/... -run 'Test(SessionStore|SQLiteCancelled|StoreRead|StoreWrite)')
else
  bash apps/server-rust/compat/verify-rust.sh
fi
python3 -B scripts/release-download.test.py
python3 -B scripts/publish-gitee.test.py
# Both architectures embed the same completed Web build.
wait "$web_pid" || { echo '前端构建失败，停止打包' >&2; exit 1; }
web_pid=
for arch in amd64 arm64; do
  artifacts="$tools_dir/packages/$arch"
  if [ "$runtime" = rust ]; then
    ELYSIAN_RELEASE_ARCH="$arch" ELYSIAN_RELEASE_TAG="$tag" bash scripts/build-release.sh --rust-only "$source_dir" "$artifacts" "$commit"
  else
    GOOS=linux GOARCH="$arch" ELYSIAN_RELEASE_TAG="$tag" bash scripts/build-release.sh --go-only "$source_dir" "$artifacts" "$commit"
  fi
  bun scripts/package-release.mjs "$source_dir" "$artifacts" "$commit" "$arch"
  if [ "$arch" = amd64 ]; then
    bash scripts/test-release-package.sh "$artifacts/elysian-linux-$arch" "$arch" "$runtime" "$tag"
    info="$("$artifacts/elysian" release-info)"
  else
    # Both binaries are static. QEMU needs no ARM libc or privileged binfmt.
    python3 -B scripts/release-download.py verify "$artifacts/elysian-linux-$arch" "$arch" "$commit"
    # Avoid the MADV_DONTNEED issue in older QEMU (golang/go#77572).
    info="$(qemu-aarch64-static -E GODEBUG=madvdontneed=0 "$artifacts/elysian" release-info)"
    [ "$(qemu-aarch64-static -E GODEBUG=madvdontneed=0 "$artifacts/platform-helper" socket /run/caddy/admin.sock)" = /run/caddy/admin.sock ]
  fi
  jq -e --arg commit "$commit" --arg arch "$arch" --arg runtime "$runtime" --arg tag "$tag" \
    '.commit == $commit and .arch == $arch and .os == "linux" and (.runtime // "go") == $runtime and ($runtime != "rust" or .releaseTag == $tag)' <<<"$info"
  cp "$artifacts/elysian-linux-$arch.tar.gz" "$artifacts/elysian-linux-$arch.tar.gz.sha256" "$output/"
done
python3 -B scripts/publish-gitee.py "$output" "$commit" "$tag"
