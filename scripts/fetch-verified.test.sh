#!/usr/bin/env bash
set -euo pipefail

test_root="$(mktemp -d)"
trap 'rm -rf "$test_root"' EXIT
mkdir "$test_root/bin" "$test_root/work"
export FETCH_TEST_ROOT="$test_root"
export FETCH_TEST_LOG="$test_root/urls"
export FETCH_TEST_MAXTIMES="$test_root/max-times"
export FETCH_TEST_CONTENT="$test_root/content"
export FETCH_TEST_PROBE="primary.example=200000 mirror.example=200000"
export FETCH_TEST_RANGE=
export FETCH_TEST_MODE=success
export FETCH_TEST_CHUNK=0 FETCH_TEST_CHUNKS= FETCH_TEST_HOST_MODES= FETCH_TEST_RATE=0 FETCH_TEST_BYTES=0
printf 'verified mirror content' >"$FETCH_TEST_CONTENT"
expected="$(python3 - "$FETCH_TEST_CONTENT" <<'PY'
import hashlib
import sys
from pathlib import Path

print(hashlib.sha256(Path(sys.argv[1]).read_bytes()).hexdigest())
PY
)"

cat >"$test_root/bin/curl" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
output=
url=
max_time=
resume=
while (($#)); do
  case "$1" in
    -o|--output) output="$2"; shift 2 ;;
    -C) resume="$2"; shift 2 ;;
    --max-time) max_time="$2"; shift 2 ;;
    https://*) url="$1"; shift ;;
    *) shift ;;
  esac
done
host="${url#https://}"
host="${host%%/*}"
total=0
if [ -f "$FETCH_TEST_CONTENT" ]; then total="$(wc -c <"$FETCH_TEST_CONTENT" | tr -d '[:space:]')"; fi
supports_range() { printf ' %s ' "$FETCH_TEST_RANGE" | grep -q " $host "; }
if [ "$output" = /dev/null ]; then
  # 探测：按 FETCH_TEST_PROBE（"主机=字节每秒"）汇报速度；FETCH_TEST_RANGE 里的主机回 206，测速为 0 视为无应答。
  printf 'probe %s\n' "$url" >>"$FETCH_TEST_LOG"
  speed=0
  for item in $FETCH_TEST_PROBE; do
    case "$item" in "$host="*) speed="${item#*=}" ;;
    esac
  done
  if [ "$speed" = 0 ]; then
    echo '000 0 0 5'
  elif supports_range; then
    echo "206 4194304 0.1 $(awk -v s="$speed" 'BEGIN { printf "%.3f", 0.1 + 4194304 / s }')"
  else
    echo "200 $((speed * 5)) 0.1 $(awk -v s="$speed" 'BEGIN { printf "%.3f", 5.1 }')"
  fi
  exit 0
fi
printf 'get %s %s\n' "${resume:+resume}" "$url" >>"$FETCH_TEST_LOG"
[ -z "$max_time" ] || printf '%s\n' "$max_time" >>"$FETCH_TEST_MAXTIMES"
if [ -n "$resume" ] && [ -f "$output" ] && [ -s "$output" ] && ! supports_range; then
  # 与真实 curl 一致：对不支持 Range 的服务器带着已有进度续传会失败。
  exit 56
fi
have=0
if [ -n "$resume" ] && [ -f "$output" ]; then have="$(wc -c <"$output" | tr -d '[:space:]')"; fi
mode="$FETCH_TEST_MODE"
for item in $FETCH_TEST_HOST_MODES; do
  case "$item" in "$host="*) mode="${item#*=}" ;;
  esac
done
case "$mode" in
  success)
    cp "$FETCH_TEST_CONTENT" "$output" ;;
  http-error)
    exit 22 ;;
  wrong-digest)
    printf 'unverified content' >"$output" ;;
  steady)
    if [ -n "$max_time" ] && ((max_time * FETCH_TEST_RATE < FETCH_TEST_BYTES)); then exit 28; fi
    cp "$FETCH_TEST_CONTENT" "$output" ;;
  partial)
    if [ -z "$resume" ]; then : >"$output"; have=0; fi
    take=$((total - have))
    chunk="$FETCH_TEST_CHUNK"
    for item in $FETCH_TEST_CHUNKS; do
      case "$item" in "$host="*) chunk="${item#*=}" ;;
      esac
    done
    [ "$take" -le "$chunk" ] || take="$chunk"
    if [ "$take" -gt 0 ]; then tail -c +"$((have + 1))" "$FETCH_TEST_CONTENT" | head -c "$take" >>"$output"; fi
    [ "$(wc -c <"$output" | tr -d '[:space:]')" -eq "$total" ] || exit 28 ;;
  flaky)
    if [ -f "$FETCH_TEST_ROOT/flaky.$host" ]; then cp "$FETCH_TEST_CONTENT" "$output"; else : >"$FETCH_TEST_ROOT/flaky.$host"; exit 28; fi ;;
  dead)
    exit 28 ;;
esac
SH
chmod +x "$test_root/bin/curl"
export PATH="$test_root/bin:$PATH"

destination="$test_root/work/tool.tar.xz"
# 第一个地址返回 HTTP 错误时换下一个地址。
FETCH_TEST_HOST_MODES=primary.example=http-error \
  bash scripts/fetch-verified.sh "$expected" "$destination" \
  https://primary.example/tool.tar.xz https://mirror.example/tool.tar.xz
cmp "$FETCH_TEST_CONTENT" "$destination"
[ "$(grep -c '^get ' "$FETCH_TEST_LOG")" = 2 ]

rm -f "$destination" "$FETCH_TEST_LOG"
FETCH_TEST_MODE=wrong-digest
if bash scripts/fetch-verified.sh "$expected" "$destination" \
  https://primary.example/tool.tar.xz https://mirror.example/tool.tar.xz >/dev/null 2>&1; then
  exit 1
fi
[ ! -e "$destination" ]
if find "$test_root/work" -type f | rg -q '\.download\.'; then exit 1; fi

rm -f "$FETCH_TEST_LOG"
# 模拟 Gitee 构建环境的实测链路：53,733,924 字节的文件持续以约 412 KB/s 传输，约 130 秒才能下完。
FETCH_TEST_MODE=steady
export FETCH_TEST_RATE=412065 FETCH_TEST_BYTES=53733924
bash scripts/fetch-verified.sh "$expected" "$destination" https://mirror.example/tool.tar.xz
cmp "$FETCH_TEST_CONTENT" "$destination"
if find "$test_root/work" -type f | rg -q '\.download\.'; then exit 1; fi

rm -f "$destination" "$FETCH_TEST_LOG"
# 测速更快的地址先下，一次下完就不再碰慢的地址。
FETCH_TEST_MODE=success
export FETCH_TEST_PROBE="primary.example=100000 mirror.example=400000"
bash scripts/fetch-verified.sh "$expected" "$destination" \
  https://primary.example/tool.tar.xz https://mirror.example/tool.tar.xz
cmp "$FETCH_TEST_CONTENT" "$destination"
[ "$(grep -c '^get ' "$FETCH_TEST_LOG")" = 1 ]
grep -q '^get  https://mirror.example/tool.tar.xz$' "$FETCH_TEST_LOG"

printf '下载镜像回退、SHA256 拒绝、低速持续传输和按测速排序验证通过\n'

rm -f "$destination" "$FETCH_TEST_LOG"
# 生成指定字节数的确定性内容并打印其 SHA256。
make_content() {
  python3 - "$1" "$2" <<'PY'
import hashlib
import sys

size, path = int(sys.argv[1]), sys.argv[2]
data = (bytes(range(256)) * (size // 256 + 1))[:size]
with open(path, "wb") as target:
    target.write(data)
print(hashlib.sha256(data).hexdigest())
PY
}
# 能续传的地址每次只送一段就断开，进度在地址之间接力直到下完。
export FETCH_TEST_CONTENT="$test_root/large" FETCH_TEST_MODE=partial
expected_large="$(make_content 60000 "$FETCH_TEST_CONTENT")"
export FETCH_TEST_CHUNK=30000 FETCH_TEST_RANGE="primary.example mirror.example"
bash scripts/fetch-verified.sh "$expected_large" "$destination" \
  https://primary.example/tool.tar.xz https://mirror.example/tool.tar.xz
cmp "$FETCH_TEST_CONTENT" "$destination"
[ "$(grep -c '^get resume ' "$FETCH_TEST_LOG")" = 2 ]

rm -f "$destination" "$FETCH_TEST_LOG"
# 不能续传的地址从零下到另一个文件，不破坏已有进度；更长的进度留给后面能续传的地址接着下。
expected_large="$(make_content 90000 "$FETCH_TEST_CONTENT")"
export FETCH_TEST_PROBE="primary.example=200000 mirror.example=200000 third.example=200000"
export FETCH_TEST_CHUNKS="primary.example=30000 mirror.example=10000 third.example=60000"
export FETCH_TEST_RANGE="primary.example third.example"
bash scripts/fetch-verified.sh "$expected_large" "$destination" \
  https://primary.example/tool.tar.xz https://mirror.example/tool.tar.xz https://third.example/tool.tar.xz
cmp "$FETCH_TEST_CONTENT" "$destination"
grep -q '^get  https://mirror.example/tool.tar.xz$' "$FETCH_TEST_LOG"
grep -q '^get resume https://third.example/tool.tar.xz$' "$FETCH_TEST_LOG"
if find "$test_root/work" -type f | rg -q '\.download\.'; then exit 1; fi

printf '跨镜像续传验证通过\n'

rm -f "$destination" "$FETCH_TEST_LOG"
# 第一轮每个地址都失败时再试一轮：地址只是暂时不通就能在第二轮下完。
FETCH_TEST_MODE=flaky
bash scripts/fetch-verified.sh "$expected_large" "$destination" \
  https://primary.example/tool.tar.xz https://mirror.example/tool.tar.xz
cmp "$FETCH_TEST_CONTENT" "$destination"
[ "$(grep -c '^get ' "$FETCH_TEST_LOG")" = 3 ]

rm -f "$destination" "$FETCH_TEST_LOG"
# 第一轮没下完但已有进度时，第二轮接着进度续传。
FETCH_TEST_MODE=partial
export FETCH_TEST_CHUNKS="primary.example=30000 mirror.example=30000" FETCH_TEST_RANGE="primary.example mirror.example"
bash scripts/fetch-verified.sh "$expected_large" "$destination" \
  https://primary.example/tool.tar.xz https://mirror.example/tool.tar.xz
cmp "$FETCH_TEST_CONTENT" "$destination"
[ "$(grep -c '^get resume ' "$FETCH_TEST_LOG")" = 3 ]
if find "$test_root/work" -type f | rg -q '\.download\.'; then exit 1; fi

printf '第二轮重试验证通过\n'

rm -f "$destination" "$FETCH_TEST_LOG" "$FETCH_TEST_MAXTIMES"
# 每次下载的时间上限不超过剩余的总时限，总时限用完后停止尝试。
FETCH_TEST_MODE=dead
if ELYSIAN_FETCH_BUDGET=5 bash scripts/fetch-verified.sh "$expected_large" "$destination" \
  https://mirror.example/tool.tar.xz >/dev/null 2>&1; then
  exit 1
fi
[ -s "$FETCH_TEST_MAXTIMES" ]
while read -r limit; do [ "$limit" -le 5 ] || exit 1; done <"$FETCH_TEST_MAXTIMES"

printf '总时限验证通过\n'

rm -f "$destination" "$FETCH_TEST_LOG"
# 探测时没应答的地址不丢弃：排在应答的地址之后，前面的都失败时再试。
FETCH_TEST_MODE=dead
export FETCH_TEST_PROBE="primary.example=0 mirror.example=400000"
export FETCH_TEST_HOST_MODES="primary.example=success mirror.example=dead"
bash scripts/fetch-verified.sh "$expected_large" "$destination" \
  https://primary.example/tool.tar.xz https://mirror.example/tool.tar.xz
cmp "$FETCH_TEST_CONTENT" "$destination"
grep -q '^get  https://primary.example/tool.tar.xz$' "$FETCH_TEST_LOG"

printf '探测无应答的地址仍会尝试验证通过\n'
