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

# 一个文件的总时限（含测速）。单次下载只受剩余总时限约束：卡住的连接由速度下限识别，
# 不用固定时限截断慢速但持续传输的大文件。
budget="${ELYSIAN_FETCH_BUDGET:-900}"
[[ "$budget" =~ ^[0-9]+$ ]] || budget=900
started=$SECONDS

download="$(mktemp "${destination}.download.XXXXXXXX")"
scratch="${download}.scratch"
probe_dir="$(mktemp -d "${TMPDIR:-/tmp}/fetch-verified.XXXXXX")"
trap 'rm -f "$download" "$scratch"; rm -rf "$probe_dir"' EXIT

curl_common=(--proto '=https' --proto-redir '=https' -fsSL --speed-limit 102400 --speed-time 15)

bytes() { if [ -f "$1" ]; then wc -c <"$1" | tr -d '[:space:]'; else echo 0; fi; }

verified() {
  python3 - "$digest" "$1" <<'PY'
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
}

urls=()
for url in "$@"; do
  case "$url" in
    https://*) urls+=("$url") ;;
    *) echo "拒绝非 HTTPS 下载地址：$url" >&2 ;;
  esac
done
[ "${#urls[@]}" -gt 0 ] || { echo '没有可用的 HTTPS 下载地址' >&2; exit 2; }

# 并行探测各地址几秒：测当前速度，并以 Range 请求是否得到 206 判断能否续传。
probe_seconds=5
probe_bytes=4194304
i=0
for url in "${urls[@]}"; do
  curl "${curl_common[@]}" --connect-timeout "$probe_seconds" --max-time "$probe_seconds" \
    -r "0-$((probe_bytes - 1))" -o /dev/null \
    -w '%{http_code} %{size_download} %{time_starttransfer} %{time_total}\n' \
    "$url" >"$probe_dir/$i" 2>/dev/null &
  i=$((i + 1))
done
wait

: >"$probe_dir/ranked"
i=0
for url in "${urls[@]}"; do
  read -r code size ttfb total <"$probe_dir/$i" || true
  speed="$(awk -v code="${code:-0}" -v size="${size:-0}" -v ttfb="${ttfb:-0}" -v total="${total:-0}" 'BEGIN {
    t = total - ttfb
    if ((code != 200 && code != 206) || size < 65536 || t <= 0) { print 0; exit }
    printf "%d", size / t
  }')"
  case "${code:-}" in
    200|206) answered=1 ;;
    *) answered=0 ;;
  esac
  if [ "${code:-}" = 206 ]; then resumable=1; label='可续传'; else resumable=0; label='不可续传'; fi
  if [ "$answered" = 1 ]; then
    printf '镜像测速：%d KB/s，%s：%s\n' "$((speed / 1024))" "$label" "$url"
  elif [ -z "${code:-}" ] || [ "${code:-}" = 000 ]; then
    printf '镜像测速：%d 秒内无应答：%s\n' "$probe_seconds" "$url"
  else
    printf '镜像测速：HTTP %s：%s\n' "${code:-}" "$url"
  fi
  printf '%d %015d %d %04d %s\n' "$answered" "$speed" "$resumable" "$i" "$url" >>"$probe_dir/ranked"
  i=$((i + 1))
done

# 按速度从快到慢排列，速度相同时保持清单原顺序；探测时没应答的地址排在最后，前面的都失败时再试。
ordered="$(sort -k1,1nr -k2,2nr -k4,4n "$probe_dir/ranked")"
# 有地址应答时各试两轮，全部无应答时只试一轮。
if grep -q '^1 ' "$probe_dir/ranked"; then passes=2; else passes=1; fi

bad=
for ((pass = 1; pass <= passes; pass++)); do
  while read -r answered speed resumable index url; do
    case " $bad " in *" $url "*) continue ;; esac
    remaining=$((budget - (SECONDS - started)))
    if [ "$remaining" -le 0 ]; then break 2; fi
    # 能续传的地址从已有进度接着下；不能续传的地址从零下到另一个文件，不破坏已有进度。
    options=("${curl_common[@]}" --connect-timeout 15 --max-time "$remaining")
    out="$download"
    if [ "$resumable" = 1 ]; then options+=(-C -); else out="$scratch"; rm -f "$scratch"; fi
    if curl "${options[@]}" "$url" -o "$out"; then
      if verified "$out"; then
        mv "$out" "$destination"
        exit 0
      fi
      echo "下载文件 SHA256 不匹配：$url" >&2
      rm -f "$out"
      bad="$bad $url"
    else
      echo "下载失败，尝试下一个地址：$url" >&2
    fi
    # 不能续传的地址留下的进度更长时，交给后面能续传的地址接着下。
    if [ -f "$scratch" ] && [ "$(bytes "$scratch")" -gt "$(bytes "$download")" ]; then
      mv -f "$scratch" "$download"
    fi
    rm -f "$scratch"
  done <<<"$ordered"
done

if [ $((SECONDS - started)) -ge "$budget" ]; then
  echo "下载总时限（${budget} 秒）已用完" >&2
fi
echo '所有下载地址均失败或未通过 SHA256 校验' >&2
exit 1
