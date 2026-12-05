#!/usr/bin/env bash
# 为 Gitee 构建安装 Zig：优先从国内 PyPI 镜像下载官方发布的 wheel，拿不到时改用官方压缩包，
# 两种来源都装到 <工具目录>/zig。
set -euo pipefail
[ "$#" = 1 ] || { echo '用法：ci-install-zig.sh <工具目录>' >&2; exit 2; }
tools_dir="$1"
here="$(cd "$(dirname "$0")" && pwd)"
mkdir -p "$tools_dir"

# wheel 里的 zig 与官方 tar.xz 里的逐字节相同，解包后 lib 与可执行文件同在 ziglang 目录下。
if bash "$here/fetch-verified.sh" 806316453d1ede7174ed3fefb8e5348154629089c3bb5fe812dfd0e172fac130 "$tools_dir/zig.whl" \
    https://mirrors.aliyun.com/pypi/packages/db/81/f9f5c7fd68d80b8edff2a641a1c95ac4125356387d298374227040b8e1e8/ziglang-0.15.2-py3-none-manylinux_2_12_x86_64.manylinux2010_x86_64.musllinux_1_1_x86_64.whl \
    https://mirrors.cloud.tencent.com/pypi/packages/db/81/f9f5c7fd68d80b8edff2a641a1c95ac4125356387d298374227040b8e1e8/ziglang-0.15.2-py3-none-manylinux_2_12_x86_64.manylinux2010_x86_64.musllinux_1_1_x86_64.whl \
    https://mirrors.tuna.tsinghua.edu.cn/pypi/web/packages/db/81/f9f5c7fd68d80b8edff2a641a1c95ac4125356387d298374227040b8e1e8/ziglang-0.15.2-py3-none-manylinux_2_12_x86_64.manylinux2010_x86_64.musllinux_1_1_x86_64.whl; then
  unzip -q "$tools_dir/zig.whl" 'ziglang/*' -d "$tools_dir"
  rm -f "$tools_dir/zig.whl"
  mv "$tools_dir/ziglang" "$tools_dir/zig"
else
  echo 'PyPI 镜像下载 Zig 失败，改用官方镜像' >&2
  bash "$here/fetch-verified.sh" 02aa270f183da276e5b5920b1dac44a63f1a49e55050ebde3aecc9eb82f93239 "$tools_dir/zig.tar.xz" \
    https://fs.liujiacai.net/zigbuilds/zig-x86_64-linux-0.15.2.tar.xz \
    https://ziglang.freetls.fastly.net/zig-x86_64-linux-0.15.2.tar.xz \
    https://zig.bcr.ist/zig-x86_64-linux-0.15.2.tar.xz \
    https://zig.chainsafe.dev/zig-x86_64-linux-0.15.2.tar.xz \
    https://zig.mirror.mschae23.de/zig/zig-x86_64-linux-0.15.2.tar.xz \
    https://mirror.bazel.build/ziglang.org/download/0.15.2/zig-x86_64-linux-0.15.2.tar.xz \
    https://zig.squirl.dev/zig-x86_64-linux-0.15.2.tar.xz \
    https://ziglang.org/download/0.15.2/zig-x86_64-linux-0.15.2.tar.xz
  tar -xJf "$tools_dir/zig.tar.xz" -C "$tools_dir"
  rm -f "$tools_dir/zig.tar.xz"
  mv "$tools_dir/zig-x86_64-linux-0.15.2" "$tools_dir/zig"
fi
