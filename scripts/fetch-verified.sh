#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -lt 3 ]; then
  echo '用法：fetch-verified.sh <sha256> <目标文件> <HTTPS 地址> [备用 HTTPS 地址…]' >&2
  exit 2
fi

digest="$1"
destination="$2"
shift 2
[[ "$digest" =~ ^[a-f0-9]{64}$ ]] || { echo '预期 SHA256 格式无效' >&2; exit 2; }

download="$(mktemp "${destination}.download.XXXXXXXX")"
cleanup() { rm -f "$download"; }
trap cleanup EXIT

for url in "$@"; do
  case "$url" in
    https://*) ;;
    *) echo "拒绝非 HTTPS 下载地址：$url" >&2; continue ;;
  esac
  if curl --proto '=https' --proto-redir '=https' -fsSL \
    --connect-timeout 15 --max-time 90 --retry 1 --retry-all-errors --retry-delay 2 \
    "$url" -o "$download"; then
    if python3 - "$digest" "$download" <<'PY'
import hashlib
import sys

expected, filename = sys.argv[1:]
digest = hashlib.sha256()
with open(filename, 'rb') as source:
    for chunk in iter(lambda: source.read(1024 * 1024), b''):
        digest.update(chunk)
actual = digest.hexdigest()
raise SystemExit(0 if actual == expected else 1)
PY
    then
      mv "$download" "$destination"
      exit 0
    fi
    echo "下载文件 SHA256 不匹配：$url" >&2
  else
    echo "下载失败，尝试下一个镜像：$url" >&2
  fi
  rm -f "$download"
done

echo '所有下载地址均失败或未通过 SHA256 校验' >&2
exit 1
