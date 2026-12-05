#!/usr/bin/env bash
set -euo pipefail

test_root="$(mktemp -d)"
trap 'rm -rf "$test_root"' EXIT
mkdir "$test_root/bin" "$test_root/origin" "$test_root/scripts" "$test_root/src" "$test_root/work"
export FETCH_TEST_ROOT="$test_root" FETCH_TEST_LOG="$test_root/urls" FETCH_TEST_MISSING=

# 造两个「发布文件」：PyPI 的 wheel 与官方压缩包，各带一个会报告自己来源的假 zig 和一个 lib 文件。
wheel='ziglang-0.15.2-py3-none-manylinux_2_12_x86_64.manylinux2010_x86_64.musllinux_1_1_x86_64.whl'
tarball='zig-x86_64-linux-0.15.2.tar.xz'
mkdir -p "$test_root/src/ziglang/lib" "$test_root/src/zig-x86_64-linux-0.15.2/lib"
printf '#!/bin/sh\necho 0.15.2 wheel\n' >"$test_root/src/ziglang/zig"
printf '#!/bin/sh\necho 0.15.2 tarball\n' >"$test_root/src/zig-x86_64-linux-0.15.2/zig"
chmod +x "$test_root/src/ziglang/zig" "$test_root/src/zig-x86_64-linux-0.15.2/zig"
: >"$test_root/src/ziglang/lib/marker"
: >"$test_root/src/zig-x86_64-linux-0.15.2/lib/marker"
tar -cJf "$test_root/origin/$tarball" -C "$test_root/src" zig-x86_64-linux-0.15.2
python3 - "$test_root" "$wheel" "$tarball" <<'PY'
import hashlib
import sys
import zipfile
from pathlib import Path

root, wheel, tarball = sys.argv[1:]
source = Path(root, "src", "ziglang")
with zipfile.ZipFile(Path(root, "origin", wheel), "w") as archive:
    for path in sorted(source.rglob("*")):
        if path.is_file():
            archive.write(path, path.relative_to(Path(root, "src")).as_posix())
digests = [hashlib.sha256(Path(root, "origin", name).read_bytes()).hexdigest() for name in (wheel, tarball)]
Path(root, "digests").write_text("\n".join(digests) + "\n")
PY

# 把脚本复制到临时目录，将其中的 SHA256 换成假文件的摘要，下载与安装逻辑原样执行。
cp scripts/fetch-verified.sh "$test_root/scripts/"
python3 - scripts/ci-install-zig.sh "$test_root/scripts/ci-install-zig.sh" "$test_root/digests" <<'PY'
import re
import sys

source, target, digests_path = sys.argv[1:]
digests = iter(open(digests_path, encoding="utf-8").read().split())
text = re.sub(r"[0-9a-f]{64}", lambda _: next(digests), open(source, encoding="utf-8").read())
open(target, "w", encoding="utf-8").write(text)
PY

# curl 替身：按地址里的文件名提供 origin 目录下的文件，探测一律回 206，FETCH_TEST_MISSING 里的文件回 404。
cat >"$test_root/bin/curl" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
output= url=
while (($#)); do
  case "$1" in
    -o|--output) output="$2"; shift 2 ;;
    https://*) url="$1"; shift ;;
    *) shift ;;
  esac
done
name="${url##*/}"
if printf ' %s ' "$FETCH_TEST_MISSING" | grep -q " $name "; then
  if [ "$output" = /dev/null ]; then echo '404 0 0 0'; fi
  exit 22
fi
if [ "$output" = /dev/null ]; then
  echo '206 4194304 0.1 0.2'
  exit 0
fi
printf 'get %s\n' "$url" >>"$FETCH_TEST_LOG"
cp "$FETCH_TEST_ROOT/origin/$name" "$output"
SH
chmod +x "$test_root/bin/curl"
export PATH="$test_root/bin:$PATH"

# PyPI 镜像有 wheel 时只下载 wheel，安装目录是 <工具目录>/zig。
tools="$test_root/work/wheel"
bash "$test_root/scripts/ci-install-zig.sh" "$tools"
[ "$("$tools/zig/zig")" = '0.15.2 wheel' ]
[ -f "$tools/zig/lib/marker" ]
grep -q "^get .*/$wheel$" "$FETCH_TEST_LOG"
if grep -q "^get .*/$tarball$" "$FETCH_TEST_LOG"; then exit 1; fi
if find "$tools" -name '*.download.*' -o -name '*.whl' -o -name '*.tar.xz' | grep -q .; then exit 1; fi

printf 'PyPI 镜像安装 Zig 验证通过\n'

rm -f "$FETCH_TEST_LOG"
# PyPI 镜像都拿不到 wheel 时改用官方压缩包，安装目录不变。
export FETCH_TEST_MISSING="$wheel"
tools="$test_root/work/tarball"
bash "$test_root/scripts/ci-install-zig.sh" "$tools"
[ "$("$tools/zig/zig")" = '0.15.2 tarball' ]
[ -f "$tools/zig/lib/marker" ]
grep -q "^get .*/$tarball$" "$FETCH_TEST_LOG"
if find "$tools" -name '*.download.*' -o -name '*.whl' -o -name '*.tar.xz' | grep -q .; then exit 1; fi

printf '回退到官方镜像安装 Zig 验证通过\n'

rm -f "$FETCH_TEST_LOG"
# 两种来源都拿不到时以失败退出，不留下安装目录和下载中间文件。
export FETCH_TEST_MISSING="$wheel $tarball"
tools="$test_root/work/none"
if bash "$test_root/scripts/ci-install-zig.sh" "$tools" >/dev/null 2>&1; then exit 1; fi
[ ! -e "$tools/zig" ]
if find "$tools" -name '*.download.*' | grep -q .; then exit 1; fi

printf '两种来源都不可用时失败验证通过\n'
