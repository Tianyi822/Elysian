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
export GH_REPO=Tianyi822/Elysian
export GITHUB_OUTPUT="$FORMAL_FIXTURE/github_output"
unset EXPECTED_RELEASE_ID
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
    check-ref-format) [ "$2" = refs/tags/v2-go ] ;;
    rev-parse) printf '%s\n' "$FORMAL_COMMIT" ;;
    cat-file) [ "$2" = -t ] && [ "$3" = refs/tags/v2-go ] && printf '%s\n' "${FORMAL_TAG_KIND:-tag}" ;;
    for-each-ref) [ "$2" = refs/tags/v2-go ] && printf 'v2-go 版本说明\n\n- 修复发布说明读取\n' ;;
    *) return 1 ;;
  esac
}
gh() {
  if [ "$1" = api ]; then
    [ "$2" = 'repos/{owner}/{repo}/git/ref/tags/v2-go' ] || return 1
    printf '%s\n' "${FORMAL_REMOTE_TAG:-$FORMAL_COMMIT}"
    return
  fi
  [ "$1" = release ] && [ "$3" = v2-go ] || return 1
  printf '%s\n' "$2 ${4:-}" >>"$FORMAL_FIXTURE/calls"
  local remote="$FORMAL_FIXTURE/remote" state="$FORMAL_FIXTURE/state" prev="" arg
  for arg in "$@"; do
    if [ "$prev" = --notes-file ]; then cp "$arg" "$FORMAL_FIXTURE/notes.md"; fi
    prev="$arg"
  done
  case "$2" in
    view)
      [ -f "$state" ] || return 1
      find "$remote" -type f -exec basename {} \; |
        jq -Rn --argjson draft "$(cat "$state")" --rawfile body "$FORMAL_FIXTURE/notes.md" \
          '{databaseId:123,isDraft:$draft,isPrerelease:false,isImmutable:false,body:$body,tagName:"v2-go",assets:[inputs|{name:.}]}' ;;
    create)
      [ ! -e "$state" ] && [[ "$*" != *--draft* && "$*" != *--prerelease* && "$*" == *--verify-tag* ]] || return 1
      printf false >"$state" ;;
    upload)
      local name="${4##*/}"
      [ "$(cat "$state")" = false ] || return 1
      [ "$name" != "$FORMAL_FAIL_NAME" ] && [ ! -e "$remote/$name" ] || return 1
      cp "$4" "$remote/$name" ;;
    download) cp "$remote/$5" "$7/$5" ;;
    edit)
      [[ "$*" != *--latest* ]] || return 1
      case "$*" in *--draft=false*) printf false >"$state" ;; esac ;;
    *) return 1 ;;
  esac
}
export -f git gh
# 补包不能临时创建发行版，远程标签漂移也不能发版。
if bash scripts/publish-release.sh --formal-only "$FORMAL_FIXTURE/local" "$commit" v2-go >/dev/null 2>&1; then exit 1; fi
if FORMAL_REMOTE_TAG=other bash scripts/publish-release.sh --source-only "$commit" v2-go >/dev/null 2>&1; then exit 1; fi
[ ! -e "$FORMAL_FIXTURE/state" ]
bash scripts/publish-release.sh --source-only "$commit" v2-go
[ "$(cat "$FORMAL_FIXTURE/state")" = false ]
[ "$(cat "$GITHUB_OUTPUT")" = release_id=123 ]
[ -z "$(find "$FORMAL_FIXTURE/remote" -type f)" ]
grep -Fq -- '- 修复发布说明读取' "$FORMAL_FIXTURE/notes.md"
grep -Fxq "提交：$commit" "$FORMAL_FIXTURE/notes.md"
if grep -q 'releases/download/' "$FORMAL_FIXTURE/notes.md"; then exit 1; fi
if EXPECTED_RELEASE_ID=456 bash scripts/publish-release.sh --formal-only "$FORMAL_FIXTURE/local" "$commit" v2-go >/dev/null 2>&1; then exit 1; fi
if grep -q '^upload ' "$FORMAL_FIXTURE/calls"; then exit 1; fi
export EXPECTED_RELEASE_ID=123
printf '构建期间补充的说明\n' >>"$FORMAL_FIXTURE/notes.md"
cp "$FORMAL_FIXTURE/notes.md" "$FORMAL_FIXTURE/before.md"
if bash scripts/publish-release.sh --formal-only "$FORMAL_FIXTURE/local" "$commit" v2-go >/dev/null; then exit 1; fi
[ "$(cat "$FORMAL_FIXTURE/state")" = false ]
cmp "$FORMAL_FIXTURE/before.md" "$FORMAL_FIXTURE/notes.md"
[ -f "$FORMAL_FIXTURE/remote/elysian-linux-amd64.tar.gz" ]
[ ! -e "$FORMAL_FIXTURE/remote/release-index.json" ]
FORMAL_FAIL_NAME=
bash scripts/publish-release.sh --formal-only "$FORMAL_FIXTURE/local" "$commit" v2-go >/dev/null
[ "$(cat "$FORMAL_FIXTURE/state")" = false ]
[ "$(grep -c '^upload /.*amd64.tar.gz$' "$FORMAL_FIXTURE/calls")" = 1 ]
grep '^upload ' "$FORMAL_FIXTURE/calls" | tail -1 | grep -q '/release-index.json$'
grep -Fxq '构建期间补充的说明' "$FORMAL_FIXTURE/notes.md"
[ "$(grep -c "提交：$commit" "$FORMAL_FIXTURE/notes.md")" = 1 ]
grep -Fq 'v2-go 版本说明' "$FORMAL_FIXTURE/notes.md"
grep -Fq -- '- 修复发布说明读取' "$FORMAL_FIXTURE/notes.md"
grep -Fq "Linux amd64 / arm64 预编译安装包。提交：$commit" "$FORMAL_FIXTURE/notes.md"
grep -Fq -- '- [amd64 安装包](https://github.com/Tianyi822/Elysian/releases/download/v2-go/elysian-linux-amd64.tar.gz) · [SHA256](https://github.com/Tianyi822/Elysian/releases/download/v2-go/elysian-linux-amd64.tar.gz.sha256)' "$FORMAL_FIXTURE/notes.md"
grep -Fq -- '- [arm64 安装包](https://github.com/Tianyi822/Elysian/releases/download/v2-go/elysian-linux-arm64.tar.gz) · [SHA256](https://github.com/Tianyi822/Elysian/releases/download/v2-go/elysian-linux-arm64.tar.gz.sha256)' "$FORMAL_FIXTURE/notes.md"
jq -e --arg commit "$commit" '.commit == $commit and (.artifacts | keys == ["amd64","arm64"])' \
  "$FORMAL_FIXTURE/remote/release-index.json" >/dev/null
before="$(grep -c '^upload ' "$FORMAL_FIXTURE/calls")"
cp "$FORMAL_FIXTURE/notes.md" "$FORMAL_FIXTURE/complete.md"
bash scripts/publish-release.sh --source-only "$commit" v2-go
bash scripts/publish-release.sh --formal-only "$FORMAL_FIXTURE/local" "$commit" v2-go >/dev/null
[ "$(grep -c '^upload ' "$FORMAL_FIXTURE/calls")" = "$before" ]
cmp "$FORMAL_FIXTURE/complete.md" "$FORMAL_FIXTURE/notes.md"
[ "$(grep -c '^create ' "$FORMAL_FIXTURE/calls")" = 1 ]
[ "$(grep -c '^edit ' "$FORMAL_FIXTURE/calls")" = 1 ]
mv "$FORMAL_FIXTURE/remote/elysian-linux-arm64.tar.gz" "$FORMAL_FIXTURE/missing.tar.gz"
if bash scripts/publish-release.sh --formal-only "$FORMAL_FIXTURE/local" "$commit" v2-go >/dev/null 2>&1; then exit 1; fi
[ "$(grep -c '^upload ' "$FORMAL_FIXTURE/calls")" = "$before" ]
# 遗留草稿与轻量标签也应先公开可读说明。
export FORMAL_FIXTURE="$test_root/draft"
mkdir -p "$FORMAL_FIXTURE/remote"
printf true >"$FORMAL_FIXTURE/state"
printf '旧草稿的失效链接' >"$FORMAL_FIXTURE/notes.md"
FORMAL_TAG_KIND=commit bash scripts/publish-release.sh --source-only "$commit" v2-go
[ "$(cat "$FORMAL_FIXTURE/state")" = false ]
[ "$(cat "$FORMAL_FIXTURE/notes.md")" = "提交：$commit" ]
printf '\n正式版先公开说明、中断补包、重跑和双架构索引校验通过\n'
