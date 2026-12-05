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
tools_started=$SECONDS
ci_apt=(apt-get)
if [ "$(id -u)" != 0 ]; then ci_apt=(sudo apt-get); fi
apt_missing=()
for package in ca-certificates curl unzip xz-utils python3 jq qemu-user-static; do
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
bash scripts/fetch-verified.sh 02aa270f183da276e5b5920b1dac44a63f1a49e55050ebde3aecc9eb82f93239 "$tools_dir/zig.tar.xz" \
  https://fs.liujiacai.net/zigbuilds/zig-x86_64-linux-0.15.2.tar.xz \
  https://ziglang.freetls.fastly.net/zig-x86_64-linux-0.15.2.tar.xz \
  https://zig.bcr.ist/zig-x86_64-linux-0.15.2.tar.xz \
  https://zig.chainsafe.dev/zig-x86_64-linux-0.15.2.tar.xz \
  https://zig.mirror.mschae23.de/zig/zig-x86_64-linux-0.15.2.tar.xz \
  https://mirror.bazel.build/ziglang.org/download/0.15.2/zig-x86_64-linux-0.15.2.tar.xz \
  https://zig.squirl.dev/zig-x86_64-linux-0.15.2.tar.xz \
  https://ziglang.org/download/0.15.2/zig-x86_64-linux-0.15.2.tar.xz
tar -xJf "$tools_dir/zig.tar.xz" -C "$tools_dir"
export PATH="$tools_dir/zig-x86_64-linux-0.15.2:$PATH"
export RUSTUP_HOME="$tools_dir/rustup" CARGO_HOME="$tools_dir/cargo"
export ELYSIAN_RUST_USE_ZIG=1
rustup_path=rustup/archive/1.29.1/x86_64-unknown-linux-gnu/rustup-init
rust_official=https://static.rust-lang.org
rust_sources=()
for rust_mirror in "${ELYSIAN_CI_RUST_MIRROR:-}" "${ELYSIAN_CI_RUST_FALLBACK_MIRROR:-}" "$rust_official"; do
  if [ -n "$rust_mirror" ]; then rust_sources+=("$rust_mirror"); fi
done
rustup_sources=()
for rust_mirror in "${rust_sources[@]}"; do
  rustup_sources+=("$rust_mirror/$rustup_path")
done
bash scripts/fetch-verified.sh dda7234360b7f578ca8b0ddcb80145646fa61a67c1720a5abc7051b35c9fcb71 "$tools_dir/rustup-init" \
  "${rustup_sources[@]}"
chmod +x "$tools_dir/rustup-init"
"$tools_dir/rustup-init" -y --profile minimal --default-toolchain none --no-modify-path
export PATH="$CARGO_HOME/bin:$PATH"
rust_channel="$(sed -nE 's/^[[:blank:]]*channel[[:blank:]]*=[[:blank:]]*"([^"]+)"[[:blank:]]*(#.*)?$/\1/p' apps/server-rust/rust-toolchain.toml)"
: "${rust_channel:?rust-toolchain.toml 缺少 Rust 工具链版本}"
mkdir "$tools_dir/rust-downloads"
for rust_mirror in "${rust_sources[@]}"; do
  # Keep incomplete installations isolated and reuse archives keyed by SHA256.
  RUSTUP_HOME="$(mktemp -d "$tools_dir/rustup-attempt.XXXXXX")"
  ln -s "$tools_dir/rust-downloads" "$RUSTUP_HOME/downloads"
  rust_install_timeout=180
  if [ "$rust_mirror" = "$rust_official" ]; then rust_install_timeout=300; fi
  printf '安装 Rust %s：%s（读取等待 25 秒，单源最多 %s 秒）\n' "$rust_channel" "$rust_mirror" "$rust_install_timeout"
  if RUSTUP_DIST_SERVER="$rust_mirror" RUSTUP_DOWNLOAD_TIMEOUT=25 RUSTUP_MAX_RETRIES=0 \
      timeout --kill-after=15s "$rust_install_timeout" rustup toolchain install \
        --no-self-update --profile minimal --component clippy \
        --target x86_64-unknown-linux-musl,aarch64-unknown-linux-musl -- "$rust_channel"; then
    break
  else
    rust_exit=$?
  fi
  printf 'Rust 工具链安装失败：%s（退出码 %s）\n' "$rust_mirror" "$rust_exit" >&2
  if [ "$rust_mirror" = "$rust_official" ]; then exit "$rust_exit"; fi
done
printf '系统依赖与构建工具准备耗时：%s 秒\n' "$((SECONDS - tools_started))"
output="$source_dir/out/gitee-release"
mkdir -p "$output"
bash scripts/build-release.sh --web-only "$source_dir" "$output" "$commit" &
web_pid=$!
cargo_started=$SECONDS
fetch_rust_crates() (
  cd apps/server-rust && cargo fetch --locked \
    --target x86_64-unknown-linux-gnu --target x86_64-unknown-linux-musl --target aarch64-unknown-linux-musl
)
if [ -n "${ELYSIAN_CI_CARGO_MIRROR:-}" ]; then
  cat >"$CARGO_HOME/config.toml" <<EOF
[source.crates-io]
replace-with = "gitee-ci-mirror"

[source.gitee-ci-mirror]
registry = "$ELYSIAN_CI_CARGO_MIRROR"
EOF
  if ! CARGO_HTTP_TIMEOUT=20 CARGO_NET_RETRY=1 fetch_rust_crates; then
    printf '%s\n' 'Cargo 镜像下载失败，切回 crates.io' >&2
    rm "$CARGO_HOME/config.toml"
    fetch_rust_crates
  fi
else
  fetch_rust_crates
fi
printf 'Cargo 锁定依赖下载耗时：%s 秒\n' "$((SECONDS - cargo_started))"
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
