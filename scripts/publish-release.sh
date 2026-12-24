#!/usr/bin/env bash
# 正式标签先公开说明，构建完成后向同一发行版补传安装包，最后写入就绪索引。
set -euo pipefail
mode="${1:-}"
case "$mode" in
  --source-only) [ "$#" = 3 ] || exit 1; commit="$2"; version_tag="$3" ;;
  --formal-only) [ "$#" = 4 ] || exit 1; output="$2"; commit="$3"; version_tag="$4" ;;
  *) [ "$#" = 3 ] || exit 1; output="$1"; commit="$2"; version_tag="$3" ;;
esac
[[ "$commit" =~ ^[a-f0-9]{40}$ ]] || exit 1

verify_tag() {
  local tag_object remote_object
  tag_object="$(git rev-parse --verify "refs/tags/$version_tag")"
  remote_object="$(gh api "repos/{owner}/{repo}/git/ref/tags/$encoded_tag" --jq .object.sha)"
  [ "$tag_object" = "$remote_object" ] && [ "$(git rev-parse --verify "refs/tags/$version_tag^{commit}")" = "$commit" ] || {
    echo 'GitHub 远程标签、本地标签与发布提交不一致' >&2
    return 1
  }
}

release_state() {
  gh release view "$version_tag" --json databaseId,isDraft,isPrerelease,isImmutable,tagName,body,assets
}

verify_release() {
  jq -e --arg tag "$version_tag" --arg id "$release_id" '
    .tagName == $tag and .isPrerelease == false and (.isDraft | type == "boolean")
    and (.databaseId | tostring | test("^[1-9][0-9]*$")) and ($id == "" or (.databaseId | tostring) == $id)
    and (.assets | map(.name) |
      length == (unique | length) and
      all(.[]; test("^(elysian-linux-(amd64|arm64)\\.tar\\.gz(\\.sha256)?|release-index\\.json)$"))
      and (index("release-index.json") == null or length == 5))
  ' <<<"$state" >/dev/null || {
    echo 'GitHub 发行版身份不符、附件异常或已发布的索引缺少对应文件' >&2
    return 1
  }
}

publish_formal() {
  if ! [[ "$version_tag" == v* ]] || ! git check-ref-format "refs/tags/$version_tag"; then
    echo '正式发布必须使用有效的 v* 标签' >&2
    return 1
  fi
  local work state name arch archive checksum hash size index_tmp tag_message notes_file notes base
  local release_id="${EXPECTED_RELEASE_ID:-}" encoded_tag
  encoded_tag="$(jq -rn --arg tag "$version_tag" '$tag | @uri')"
  verify_tag
  work="$(mktemp -d "${TMPDIR:-/tmp}/elysian-github-release.XXXXXXXX")"
  # EXIT 在函数返回后运行，因此现在捕获目录路径。
  trap "rm -rf -- $(printf '%q' "$work")" EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  notes_file="$work/release-notes.md"
  if [ "$mode" = --source-only ]; then
    tag_message=""
    if [ "$(git cat-file -t "refs/tags/$version_tag")" = tag ]; then
      tag_message="$(git for-each-ref "refs/tags/$version_tag" --format='%(contents)')"
    fi
    {
      if [ -n "$tag_message" ]; then printf '%s\n\n' "$tag_message"; fi
      printf '提交：%s\n' "$commit"
    } >"$notes_file"
    if state="$(release_state 2>/dev/null)"; then
      verify_release
      release_id="$(jq -r .databaseId <<<"$state")"
      if jq -e '.isDraft' <<<"$state" >/dev/null; then
        # 旧流水线的草稿可能已写入尚不可用的下载链接。
        gh release edit "$version_tag" --draft=false --prerelease=false --notes-file "$notes_file"
      fi
    else
      gh release create "$version_tag" --verify-tag --target "$commit" --title "$version_tag" \
        --notes-file "$notes_file" --latest
    fi
  fi
  state="$(release_state)"
  verify_release
  jq -e '.isDraft == false' <<<"$state" >/dev/null || { echo '请先公开 GitHub 正式版' >&2; return 1; }
  if jq -e '.isImmutable and (.assets | length < 5)' <<<"$state" >/dev/null; then
    echo '此 GitHub 发行版已锁定，无法在发布后补传附件' >&2
    return 1
  fi
  release_id="$(jq -r .databaseId <<<"$state")"
  if [ "$mode" = --source-only ]; then
    if [ -n "${GITHUB_OUTPUT:-}" ]; then printf 'release_id=%s\n' "$release_id" >>"$GITHUB_OUTPUT"; fi
    return 0
  fi
  mkdir "$work/remote" "$work/check"
  jq -n --arg commit "$commit" \
    '{schema:"elysian-release-index/v1",repository:"Tianyi822/Elysian",commit:$commit,os:"linux",artifacts:{}}' >"$work/release-index.json"
  for arch in amd64 arm64; do
    name="elysian-linux-$arch.tar.gz"
    archive="$work/remote/$name"
    checksum="$work/$name.sha256"
    if jq -e --arg name "$name" 'any(.assets[]; .name == $name)' <<<"$state" >/dev/null; then
      gh release download "$version_tag" --pattern "$name" --dir "$work/remote"
    else
      size="$(wc -c <"$output/$name" | tr -d '[:space:]')"
      if [ "$size" -le 0 ] || [ "$size" -gt 268435456 ]; then return 1; fi
      (cd "$output" && sha256sum -c "$name.sha256")
      python3 -B scripts/release-download.py verify-archive "$output/$name" "$arch" "$commit"
      gh release upload "$version_tag" "$output/$name"
      gh release download "$version_tag" --pattern "$name" --dir "$work/remote"
      cmp "$output/$name" "$archive"
    fi
    size="$(wc -c <"$archive" | tr -d '[:space:]')"
    if [ "$size" -le 0 ] || [ "$size" -gt 268435456 ]; then return 1; fi
    python3 -B scripts/release-download.py verify-archive "$archive" "$arch" "$commit"
    hash="$(sha256sum "$archive" | cut -d ' ' -f 1)"
    printf '%s  %s\n' "$hash" "$name" >"$checksum"
    if ! jq -e --arg name "$name.sha256" 'any(.assets[]; .name == $name)' <<<"$state" >/dev/null; then
      gh release upload "$version_tag" "$checksum"
    fi
    gh release download "$version_tag" --pattern "$name.sha256" --dir "$work/check"
    cmp "$checksum" "$work/check/$name.sha256"
    index_tmp="$work/index.tmp"
    jq --arg arch "$arch" --arg name "$name" --arg sha256 "$hash" --argjson size "$size" \
      '.artifacts[$arch] = {$name, $size, $sha256}' "$work/release-index.json" >"$index_tmp"
    mv -- "$index_tmp" "$work/release-index.json"
  done
  verify_tag
  state="$(release_state)"
  verify_release
  jq -e '.isDraft == false and (.assets | length >= 4)' <<<"$state" >/dev/null
  if ! jq -e 'any(.assets[]; .name == "release-index.json")' <<<"$state" >/dev/null; then
    gh release upload "$version_tag" "$work/release-index.json"
  fi
  gh release download "$version_tag" --pattern release-index.json --dir "$work/check"
  cmp "$work/release-index.json" "$work/check/release-index.json"
  # 只替换脚本生成的提交尾注，保留构建期间人工编辑的说明。补包不变更 Latest。
  notes="$(jq -r --arg footer "提交：$commit" '
    (.body // "") | split("\n") | map(select(rtrimstr("\r") != $footer)) | join("\n")
  ' <<<"$state")"
  base="https://github.com/${GH_REPO:-Tianyi822/Elysian}/releases/download/$encoded_tag"
  if [[ "$notes" == *"$base/elysian-linux-"* ]]; then return 0; fi
  {
    if [ -n "$notes" ]; then printf '%s\n\n' "$notes"; fi
    printf 'Linux amd64 / arm64 预编译安装包。提交：%s\n\n' "$commit"
    for arch in amd64 arm64; do
      name="elysian-linux-$arch.tar.gz"
      printf '%s\n' "- [$arch 安装包]($base/$name) · [SHA256]($base/$name.sha256)"
    done
  } >"$notes_file"
  gh release edit "$version_tag" --notes-file "$notes_file"
}

if [ "$mode" = --source-only ] || [ "$mode" = --formal-only ]; then
  publish_formal
  exit
fi

(cd "$output" && sha256sum -c ./*.sha256)
publish() {
  local tag="$1" prerelease="$2" state
  if state="$(gh release view "$tag" --json isDraft --jq .isDraft 2>/dev/null)"; then
    if [ "$state" = false ]; then
      # 重跑不能修改已发布产物；同时确认首次发布确实完整。
      gh release view "$tag" --json assets --jq '.assets[].name' >"$output/existing-assets"
      for arch in amd64 arm64; do
        grep -Fxq "elysian-linux-$arch.tar.gz" "$output/existing-assets" || { echo '已发布版本缺少架构产物，拒绝覆盖' >&2; return 1; }
        grep -Fxq "elysian-linux-$arch.tar.gz.sha256" "$output/existing-assets" || { echo '已发布版本缺少 SHA256 文件，拒绝覆盖' >&2; return 1; }
      done
      return 0
    fi
  else
    gh release create "$tag" --target "$commit" --title "${tag}" --notes "Linux amd64 / arm64 预编译安装包，内嵌 Web 与 CLI。提交：${commit}" --draft --prerelease="$prerelease" --latest=false
  fi
  gh release upload "$tag" "$output"/*.tar.gz "$output"/*.sha256 --clobber
  if [ "$prerelease" = true ]; then
    gh release edit "$tag" --draft=false --prerelease --latest=false
  else
    gh release edit "$tag" --draft=false --prerelease=false --latest
  fi
}
publish "build-$commit" true
if [ -n "$version_tag" ]; then publish "$version_tag" false; fi
