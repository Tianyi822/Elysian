#!/usr/bin/env bash
# 使用 gh 命令桩验证发布边界，不访问 GitHub。
set -euo pipefail
test_root="$(mktemp -d)"
trap 'rm -rf "$test_root"' EXIT
export RELEASE_PUBLISH_FIXTURE="$test_root"
export RELEASE_PUBLISH_MODE=success
mkdir -p "$test_root/assets" "$test_root/state"
for arch in amd64 arm64; do
  printf 'fixture-%s' "$arch" >"$test_root/assets/elysian-linux-$arch.tar.gz"
  (cd "$test_root/assets" && sha256sum "elysian-linux-$arch.tar.gz" >"elysian-linux-$arch.tar.gz.sha256")
done
gh() {
  local tag="$3" state="$RELEASE_PUBLISH_FIXTURE/state/$3"
  printf '%s\n' "$*" >>"$RELEASE_PUBLISH_FIXTURE/calls"
  case "$2" in
    view)
      [ -f "$state" ] || return 1
      if [ "$5" = isDraft ]; then cat "$state"; else
        printf '%s\n' elysian-linux-amd64.tar.gz elysian-linux-amd64.tar.gz.sha256
        if [ "$RELEASE_PUBLISH_MODE" != incomplete ]; then
          printf '%s\n' elysian-linux-arm64.tar.gz elysian-linux-arm64.tar.gz.sha256
        fi
      fi ;;
    create) printf true >"$state" ;;
    upload) [ "$RELEASE_PUBLISH_MODE" != upload-failure ] ;;
    edit) printf false >"$state" ;;
    *) return 1 ;;
  esac
}
export -f gh
commit=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
bash scripts/publish-release.sh "$test_root/assets" "$commit" v1-test >/dev/null
[ "$(cat "$test_root/state/build-$commit")" = false ]
[ "$(cat "$test_root/state/v1-test")" = false ]
[ "$(grep -c '^release upload ' "$test_root/calls")" = 2 ]
grep -Fq "release create build-$commit --target $commit" "$test_root/calls"
grep -Fq "release edit build-$commit --draft=false --prerelease --latest=false" "$test_root/calls"
bash scripts/publish-release.sh "$test_root/assets" "$commit" v1-test >/dev/null
[ "$(grep -c '^release upload ' "$test_root/calls")" = 2 ]
RELEASE_PUBLISH_MODE=upload-failure
if bash scripts/publish-release.sh "$test_root/assets" bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb '' >/dev/null 2>&1; then exit 1; fi
[ "$(cat "$test_root/state/build-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")" = true ]
RELEASE_PUBLISH_MODE=incomplete
if bash scripts/publish-release.sh "$test_root/assets" "$commit" '' >/dev/null 2>&1; then exit 1; fi
[ "$(grep -c '^release upload ' "$test_root/calls")" = 3 ]
printf '发布事务：首次双架构发布、精确重跑、上传失败保留草稿、已发布缺失拒绝覆盖，全部通过\n'

export FORMAL_FIXTURE="$test_root/formal"
export FORMAL_COMMIT="$commit"
export FORMAL_FAIL_NAME=elysian-linux-arm64.tar.gz
mkdir -p "$FORMAL_FIXTURE/local" "$FORMAL_FIXTURE/remote"
python3 -B - "$FORMAL_FIXTURE/local" <<'PY'
import importlib.util
import sys
from pathlib import Path

spec = importlib.util.spec_from_file_location('fixture', Path('scripts/release-download.test.py'))
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)
for arch in ['amd64', 'arm64']:
    (Path(sys.argv[1]) / f'elysian-linux-{arch}.tar.gz').write_bytes(fixture.archive(arch=arch))
PY
(
  cd "$FORMAL_FIXTURE/local"
  for arch in amd64 arm64; do
    name="elysian-linux-$arch.tar.gz"
    sha256sum "$name" >"$name.sha256"
  done
)

git() {
  case "$1" in
    check-ref-format) [ "$2" = refs/tags/v2-rust ] ;;
    rev-parse) printf '%s\n' "$FORMAL_COMMIT" ;;
    *) return 1 ;;
  esac
}
gh() {
  [ "$1" = release ] && [ "$3" = v2-rust ] || return 1
  printf '%s\n' "$2 ${4:-}" >>"$FORMAL_FIXTURE/calls"
  local remote="$FORMAL_FIXTURE/remote" state="$FORMAL_FIXTURE/state"
  case "$2" in
    view)
      [ -f "$state" ] || return 1
      find "$remote" -type f -exec basename {} \; |
        jq -Rn --argjson draft "$(cat "$state")" \
          '{isDraft:$draft,isPrerelease:false,tagName:"v2-rust",assets:[inputs|{name:.}]}' ;;
    create) printf true >"$state" ;;
    upload)
      local name="${4##*/}"
      [ "$name" != "$FORMAL_FAIL_NAME" ] && [ ! -e "$remote/$name" ] || return 1
      cp "$4" "$remote/$name" ;;
    download) cp "$remote/$5" "$7/$5" ;;
    edit) printf false >"$state" ;;
    *) return 1 ;;
  esac
}
export -f git gh
if bash scripts/publish-release.sh --formal-only "$FORMAL_FIXTURE/local" "$commit" v2-rust >/dev/null; then exit 1; fi
[ "$(cat "$FORMAL_FIXTURE/state")" = true ]
[ -f "$FORMAL_FIXTURE/remote/elysian-linux-amd64.tar.gz" ]
[ ! -e "$FORMAL_FIXTURE/remote/release-index.json" ]
FORMAL_FAIL_NAME=
bash scripts/publish-release.sh --formal-only "$FORMAL_FIXTURE/local" "$commit" v2-rust >/dev/null
[ "$(cat "$FORMAL_FIXTURE/state")" = false ]
[ "$(grep -c '^upload /.*amd64.tar.gz$' "$FORMAL_FIXTURE/calls")" = 1 ]
jq -e --arg commit "$commit" '.commit == $commit and (.artifacts | keys == ["amd64","arm64"])' \
  "$FORMAL_FIXTURE/remote/release-index.json" >/dev/null
before="$(grep -c '^upload ' "$FORMAL_FIXTURE/calls")"
bash scripts/publish-release.sh --formal-only "$FORMAL_FIXTURE/local" "$commit" v2-rust >/dev/null
[ "$(grep -c '^upload ' "$FORMAL_FIXTURE/calls")" = "$before" ]
printf '\n正式标签发布的中断重跑和双架构索引校验通过\n'
