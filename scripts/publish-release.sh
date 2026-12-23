#!/usr/bin/env bash
# 只有全部架构上传成功才发布；已发布的固定提交安装包不可覆盖。
set -euo pipefail
formal_only=0
if [ "${1:-}" = --formal-only ]; then
  formal_only=1
  shift
fi
[ "$#" = 3 ] || exit 1
output="$1"; commit="$2"; version_tag="$3"
[[ "$commit" =~ ^[a-f0-9]{40}$ ]] || exit 1

publish_formal() {
  if ! [[ "$version_tag" == v* ]] || ! git check-ref-format "refs/tags/$version_tag"; then
    echo '正式发布必须使用有效的 v* 标签' >&2
    return 1
  fi
  [ "$(git rev-parse --verify "refs/tags/$version_tag^{commit}")" = "$commit" ] || {
    echo '正式标签与安装包提交不一致' >&2
    return 1
  }
  local work state published name arch archive checksum hash size index_tmp tag_message notes_file
  work="$(mktemp -d "${TMPDIR:-/tmp}/elysian-github-release.XXXXXXXX")"
  # EXIT 在函数返回后运行，因此现在捕获目录路径。
  trap "rm -rf -- $(printf '%q' "$work")" EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  mkdir "$work/remote" "$work/check"
  notes_file="$work/release-notes.md"
  tag_message=""
  if [ "$(git cat-file -t "refs/tags/$version_tag" 2>/dev/null || true)" = tag ]; then
    tag_message="$(git for-each-ref "refs/tags/$version_tag" --format='%(contents)' 2>/dev/null || true)"
  fi
  {
    if [ -n "$tag_message" ]; then printf '%s\n\n' "$tag_message"; fi
    printf 'Linux amd64 / arm64 预编译安装包。提交：%s\n' "$commit"
    printf '\n'
    for arch in amd64 arm64; do
      name="elysian-linux-$arch.tar.gz"
      base="https://github.com/Tianyi822/Elysian/releases/download/$version_tag"
      printf '%s\n' "- [$arch 安装包]($base/$name) · [SHA256]($base/$name.sha256)"
    done
  } >"$notes_file"
  if ! state="$(gh release view "$version_tag" --json isDraft,isPrerelease,tagName,assets 2>/dev/null)"; then
    gh release create "$version_tag" --verify-tag --target "$commit" --title "$version_tag" \
      --notes-file "$notes_file" --draft --latest=false
    state="$(gh release view "$version_tag" --json isDraft,isPrerelease,tagName,assets)"
  fi
  jq -e --arg tag "$version_tag" '
    .tagName == $tag and (.isDraft | type == "boolean") and .isPrerelease == false
    and (.assets | map(.name) as $names |
      ($names | length) == ($names | unique | length) and
      all($names[]; test("^(elysian-linux-(amd64|arm64)\\.tar\\.gz(\\.sha256)?|release-index\\.json)$")))
  ' <<<"$state" >/dev/null
  published="$(jq '.isDraft | not' <<<"$state")"
  if [ "$published" = false ]; then
    gh release edit "$version_tag" --notes-file "$notes_file"
  fi
  jq -n --arg commit "$commit" \
    '{schema:"elysian-release-index/v1",repository:"Tianyi822/Elysian",commit:$commit,os:"linux",artifacts:{}}' >"$work/release-index.json"
  for arch in amd64 arm64; do
    name="elysian-linux-$arch.tar.gz"
    archive="$work/remote/$name"
    checksum="$work/$name.sha256"
    if jq -e --arg name "$name" 'any(.assets[]; .name == $name)' <<<"$state" >/dev/null; then
      gh release download "$version_tag" --pattern "$name" --dir "$work/remote"
    else
      [ "$published" = false ] || { echo '已发布版本缺少安装包' >&2; return 1; }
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
      [ "$published" = false ] || { echo '已发布版本缺少校验文件' >&2; return 1; }
      gh release upload "$version_tag" "$checksum"
    fi
    gh release download "$version_tag" --pattern "$name.sha256" --dir "$work/check"
    cmp "$checksum" "$work/check/$name.sha256"
    index_tmp="$work/index.tmp"
    jq --arg arch "$arch" --arg name "$name" --arg sha256 "$hash" --argjson size "$size" \
      '.artifacts[$arch] = {$name, $size, $sha256}' "$work/release-index.json" >"$index_tmp"
    mv -- "$index_tmp" "$work/release-index.json"
  done
  if ! jq -e 'any(.assets[]; .name == "release-index.json")' <<<"$state" >/dev/null; then
    [ "$published" = false ] || { echo '已发布版本缺少双架构就绪索引' >&2; return 1; }
    gh release upload "$version_tag" "$work/release-index.json"
  fi
  gh release download "$version_tag" --pattern release-index.json --dir "$work/check"
  cmp "$work/release-index.json" "$work/check/release-index.json"
  if [ "$published" = false ]; then
    gh release edit "$version_tag" --draft=false --prerelease=false --latest
  fi
}

if [ "$formal_only" = 1 ]; then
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
