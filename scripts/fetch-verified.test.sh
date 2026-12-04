#!/usr/bin/env bash
set -euo pipefail

test_root="$(mktemp -d)"
trap 'rm -rf "$test_root"' EXIT
mkdir "$test_root/bin" "$test_root/work"
export FETCH_TEST_LOG="$test_root/urls"
export FETCH_TEST_CONTENT="$test_root/content"
export FETCH_TEST_MODE=success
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
while (($#)); do
  case "$1" in
    -o|--output) output="$2"; shift 2 ;;
    https://*) url="$1"; shift ;;
    *) shift ;;
  esac
done
printf '%s\n' "$url" >>"$FETCH_TEST_LOG"
if [[ "$url" == https://primary.example/* ]]; then
  exit 22
fi
if [ "$FETCH_TEST_MODE" = wrong-digest ]; then
  printf 'unverified content' >"$output"
else
  cp "$FETCH_TEST_CONTENT" "$output"
fi
SH
chmod +x "$test_root/bin/curl"
export PATH="$test_root/bin:$PATH"

destination="$test_root/work/tool.tar.xz"
bash scripts/fetch-verified.sh "$expected" "$destination" \
  https://primary.example/tool.tar.xz https://mirror.example/tool.tar.xz
cmp "$FETCH_TEST_CONTENT" "$destination"
[ "$(wc -l <"$FETCH_TEST_LOG" | tr -d '[:space:]')" = 2 ]

rm -f "$destination" "$FETCH_TEST_LOG"
FETCH_TEST_MODE=wrong-digest
if bash scripts/fetch-verified.sh "$expected" "$destination" \
  https://primary.example/tool.tar.xz https://mirror.example/tool.tar.xz >/dev/null 2>&1; then
  exit 1
fi
[ ! -e "$destination" ]
if find "$test_root/work" -type f | rg -q '\.download\.'; then exit 1; fi

printf '下载镜像回退、SHA256 拒绝和临时文件清理验证通过\n'
