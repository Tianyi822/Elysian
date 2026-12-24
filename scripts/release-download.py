#!/usr/bin/env python3
"""安装器的 GitHub／Gitee 预编译下载与严格解包；不执行包内代码。"""
import argparse
import hashlib
import json
import os
import re
import shutil
import stat
import tarfile
import tempfile
import time
import urllib.error
import urllib.request
import urllib.parse
from pathlib import Path

REPO = 'Tianyi822/Elysian'
GITEE_REPO = 'Chentyit/Elysian'
INDEX_SCHEMA = 'elysian-release-index/v1'
LIMIT = 256 * 1024 * 1024
SCRIPTS = ['install.sh', 'install-release.sh', 'uninstall.sh', 'tui.sh', 'platform-lifecycle.sh',
           'docker-apt.sh', 'install-platform.mjs', 'release-download.py', 'README-deploy.md']
class GitHubRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, url):
        parsed = urllib.parse.urlsplit(url)
        if parsed.scheme != 'https' or parsed.netloc not in {'github.com', 'api.github.com', 'release-assets.githubusercontent.com', 'objects.githubusercontent.com'}:
            raise ValueError('GitHub 安装包重定向地址不允许')
        return super().redirect_request(req, fp, code, msg, headers, url)
class GiteeRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, url):
        parsed = urllib.parse.urlsplit(url)
        if parsed.scheme != 'https' or parsed.netloc not in {'gitee.com', 'foruda.gitee.com'} or parsed.username:
            raise ValueError('Gitee 安装包重定向地址不允许')
        return super().redirect_request(req, fp, code, msg, headers, url)
OPENER = urllib.request.build_opener(GitHubRedirect())
GITEE_OPENER = urllib.request.build_opener(GiteeRedirect())
def get(url):
    opener = GITEE_OPENER if urllib.parse.urlsplit(url).hostname == 'gitee.com' else OPENER
    return opener.open(urllib.request.Request(url, headers={'User-Agent': 'Elysian-installer', 'Accept': 'application/json' if opener is GITEE_OPENER else 'application/vnd.github+json'}), timeout=60)
def metadata(url):
    with get(url) as response:
        data = response.read((2 << 20) + 1)
    if len(data) > 2 << 20:
        raise ValueError('发布元数据过大')
    return json.loads(data)

def github_formal_release(row):
    return (isinstance(row, dict) and row.get('draft') is False
            and row.get('prerelease') is False and isinstance(row.get('tag_name'), str)
            and row['tag_name'].startswith('v') and len(row['tag_name']) <= 1024)

def github_tag_commit(tag):
    endpoint = f'https://api.github.com/repos/{REPO}/git/ref/tags/' + urllib.parse.quote(tag, safe='')
    for _ in range(8):
        obj = metadata(endpoint).get('object', {})
        sha = obj.get('sha', '')
        if not re.fullmatch(r'(?:[a-f0-9]{40}|[a-f0-9]{64})', sha):
            raise ValueError('GitHub 发版标签提交无效')
        if obj.get('type') == 'commit':
            return sha
        if obj.get('type') != 'tag':
            raise ValueError('GitHub 发版标签未指向提交')
        endpoint = f'https://api.github.com/repos/{REPO}/git/tags/{sha}'
    raise ValueError('GitHub 发版标签嵌套过深')

def github_asset(arch, requested):
    if requested and not re.fullmatch(r'(?:[a-f0-9]{40}|[a-f0-9]{64})', requested):
        raise ValueError('ELYSIAN_COMMIT 必须是完整的提交 SHA（40 或 64 位）')
    seen = set()
    for row in github_releases(requested):
        tag = row['tag_name']
        if tag in seen:
            continue
        seen.add(tag)
        commit = github_tag_commit(tag)
        if requested and commit != requested:
            continue
        assets = release_assets(row.get('assets', []))
        if 'release-index.json' in assets:
            base = f'https://github.com/{REPO}/releases/download/{urllib.parse.quote(tag, safe="")}/'
            try:
                asset = indexed_asset(arch, commit, base, assets, 'github')
            except ReleaseNotReady:
                continue
            if github_tag_commit(tag) != commit:
                raise ValueError('GitHub 发版标签与提交不一致')
            return commit, asset
        try:
            return commit, github_legacy_asset(arch, commit)
        except urllib.error.HTTPError as error:
            if error.code != 404:
                raise
    raise ValueError('暂无匹配且已就绪的 GitHub 正式安装包' if not requested else '指定提交没有对应的 GitHub 正式安装包')


def github_releases(requested):
    endpoint = f'https://api.github.com/repos/{REPO}/releases'
    if not requested:
        try:
            latest = metadata(endpoint + '/latest')
        except urllib.error.HTTPError as error:
            if error.code != 404:
                raise
        else:
            if not github_formal_release(latest):
                raise ValueError('GitHub 正式发版信息无效')
            yield latest
    for page in range(1, 101):
        rows = metadata(f'{endpoint}?per_page=100&page={page}')
        if not isinstance(rows, list):
            raise ValueError('GitHub 发布列表无效')
        yield from filter(github_formal_release, rows)
        if len(rows) < 100:
            return
    raise ValueError('GitHub 发布列表超出查询范围')


def github_legacy_asset(arch, commit):
    tag = 'build-' + commit
    release = metadata(f'https://api.github.com/repos/{REPO}/releases/tags/{tag}')
    if release.get('draft') or release.get('tag_name') != tag:
        raise ValueError('GitHub 预编译版本尚未发布')
    name = f'elysian-linux-{arch}.tar.gz'
    asset = release_assets(release.get('assets', [])).get(name)
    url = f'https://github.com/{REPO}/releases/download/{tag}/{name}'
    if not asset or not github_attachment(asset, url, LIMIT):
        raise ValueError('预编译安装包尚未就绪，或 GitHub 文件摘要无效；请等待 Actions 完成后重试')
    return asset


def github_attachment(asset, url, limit, digest=None):
    known = asset.get('digest')
    return (asset.get('browser_download_url') == url and asset.get('state') == 'uploaded'
            and type(asset.get('size')) is int and 0 < asset['size'] <= limit
            and isinstance(known, str) and re.fullmatch(r'sha256:[a-f0-9]{64}', known)
            and (digest is None or known == 'sha256:' + digest))


def release_assets(rows):
    if not isinstance(rows, list):
        raise ValueError('Release 附件列表无效')
    result = {}
    for row in rows:
        if not isinstance(row, dict):
            raise ValueError('Release 附件格式无效')
        name = row.get('name')
        if not isinstance(name, str) or name in result:
            raise ValueError('Release 附件名称无效或重名')
        result[name] = row
    return result

def gitee_releases():
    for page in range(1, 101):
        rows = metadata(f'https://gitee.com/api/v5/repos/{GITEE_REPO}/releases?direction=desc&per_page=100&page={page}')
        if not isinstance(rows, list):
            raise ValueError('Gitee 发布列表无效')
        yield from rows
        if len(rows) < 100:
            return
    raise ValueError('Gitee 发布列表超出查询范围')

def gitee_tag_commit(tag):
    for page in range(1, 101):
        rows = metadata(f'https://gitee.com/api/v5/repos/{GITEE_REPO}/tags?per_page=100&page={page}')
        if not isinstance(rows, list):
            raise ValueError('Gitee 标签列表无效')
        for row in rows:
            if row.get('name') == tag:
                sha = row.get('commit', {}).get('sha', '')
                if not re.fullmatch(r'(?:[a-f0-9]{40}|[a-f0-9]{64})', sha):
                    raise ValueError('Gitee 标签提交无效')
                return sha
        if len(rows) < 100:
            break
    raise ValueError('Gitee 发版标签不存在或超出查询范围')

class ReleaseNotReady(ValueError):
    pass

def gitee_asset(arch, requested):
    if requested and not re.fullmatch(r'(?:[a-f0-9]{40}|[a-f0-9]{64})', requested):
        raise ValueError('ELYSIAN_COMMIT 必须是完整的提交 SHA（40 或 64 位）')
    for row in gitee_releases():
        tag = row.get('tag_name') or ''
        if not tag.startswith('v') or row.get('prerelease') is not False:
            continue
        commit = gitee_tag_commit(tag)
        if requested and commit != requested:
            continue
        try:
            return gitee_release_asset(arch, commit, tag)
        except ReleaseNotReady:
            continue
    raise ReleaseNotReady('暂无匹配且已就绪的 Gitee 正式安装包；请等待 v* 标签流水线完成')


def gitee_checksum(asset, base, name):
    """读取人工补发的 .sha256 文件，返回与文件名绑定的摘要。"""
    url = base + name + '.sha256'
    if (asset.get('browser_download_url') != url or type(asset.get('size')) is not int
            or not 0 < asset['size'] <= 1024):
        raise ValueError('Gitee 校验文件地址或大小无效')
    with get(url) as response:
        body = response.read(1025)
    if len(body) != asset['size'] or len(body) > 1024:
        raise ValueError('Gitee 校验文件大小无效')
    try:
        line = body.decode('ascii')
    except UnicodeDecodeError:
        raise ValueError('Gitee 校验文件编码无效') from None
    match = re.fullmatch(r'([a-f0-9]{64})  (elysian-linux-(?:amd64|arm64)\.tar\.gz)\n', line)
    if not match or match.group(2) != name:
        raise ValueError('Gitee 校验文件内容无效')
    return match.group(1)


def gitee_manual_asset(arch, base, assets):
    """无索引时要求两套附件齐全，下载后再按标签提交核对包内清单。"""
    packages = {}
    for target in ['amd64', 'arm64']:
        name = f'elysian-linux-{target}.tar.gz'
        asset, checksum = assets.get(name), assets.get(name + '.sha256')
        if not asset or not checksum:
            raise ReleaseNotReady('Gitee 双架构安装包或 SHA256 文件不完整')
        if (asset.get('browser_download_url') != base + name or type(asset.get('size')) is not int
                or not 0 < asset['size'] <= 100000000):
            raise ValueError('Gitee 安装包地址或大小无效')
        packages[target] = dict(asset, digest='sha256:' + gitee_checksum(checksum, base, name))
    return packages[arch]


def gitee_release_asset(arch, commit, tag, prerelease=False):
    # 迁移可以显式核验旧预览版，但安装器只选择 v* 正式发行版。
    encoded_tag = urllib.parse.quote(tag, safe='')
    base = f'https://gitee.com/{GITEE_REPO}/releases/download/{encoded_tag}/'
    release = metadata(f'https://gitee.com/api/v5/repos/{GITEE_REPO}/releases/tags/{encoded_tag}')
    if release.get('tag_name') != tag or release.get('prerelease') is not prerelease or type(release.get('id')) is not int or release['id'] <= 0:
        raise ValueError('Gitee 发布信息无效')
    rows = metadata(f"https://gitee.com/api/v5/repos/{GITEE_REPO}/releases/{release['id']}/attach_files?per_page=100")
    assets = release_assets(rows)
    if 'release-index.json' in assets:
        asset = indexed_asset(arch, commit, base, assets, 'gitee')
    else:
        asset = gitee_manual_asset(arch, base, assets)
    if gitee_tag_commit(tag) != commit:
        raise ValueError('Gitee 发版标签与提交不一致')
    return commit, asset


def indexed_asset(arch, commit, base, assets, source):
    if 'release-index.json' not in assets:
        raise ReleaseNotReady('安装包尚未就绪，请等待流水线完成后重试')
    marker = assets['release-index.json']
    marker_url = base + 'release-index.json'
    if source == 'github':
        if not github_attachment(marker, marker_url, 64 << 10):
            raise ValueError('GitHub 发布索引附件无效')
    elif marker.get('browser_download_url') != marker_url or type(marker.get('size')) is not int or not 0 < marker['size'] <= 64 << 10:
        raise ValueError('Gitee 发布索引地址或大小无效')
    with get(marker['browser_download_url']) as response:
        body = response.read((64 << 10) + 1)
    if len(body) != marker['size'] or len(body) > 64 << 10:
        raise ValueError('发布索引大小无效')
    if source == 'github' and marker['digest'] != 'sha256:' + hashlib.sha256(body).hexdigest():
        raise ValueError('GitHub 发布索引 SHA256 校验失败')
    index = json.loads(body)
    if index.get('schema') != INDEX_SCHEMA or index.get('repository') != REPO or index.get('commit') != commit or index.get('os') != 'linux' or set(index.get('artifacts', {})) != {'amd64', 'arm64'}:
        raise ValueError('发布索引身份无效')
    limit = LIMIT if source == 'github' else 100000000
    for target in ['amd64', 'arm64']:
        item = index['artifacts'][target]
        name = f'elysian-linux-{target}.tar.gz'
        asset, checksum = assets.get(name), assets.get(name + '.sha256')
        if not asset or not checksum:
            raise ReleaseNotReady('双架构附件不完整')
        if item.get('name') != name or type(item.get('size')) is not int or not 0 < item['size'] <= limit or not re.fullmatch(r'[a-f0-9]{64}', item.get('sha256', '')) or asset.get('size') != item['size'] or asset.get('browser_download_url') != base + name or checksum.get('browser_download_url') != base + name + '.sha256' or type(checksum.get('size')) is not int or not 0 < checksum['size'] <= 1024:
            raise ValueError('安装包地址、大小或摘要无效')
        if source == 'github':
            expected = f"{item['sha256']}  {name}\n".encode()
            if (not github_attachment(asset, base + name, limit, item['sha256'])
                    or checksum['size'] != len(expected)
                    or not github_attachment(checksum, base + name + '.sha256', 1024, hashlib.sha256(expected).hexdigest())):
                raise ValueError('GitHub 安装包或校验文件与索引不一致')
    item = index['artifacts'][arch]
    return dict(assets[item['name']], digest='sha256:' + item['sha256'])

def download(output, arch, requested, source=None):
    source = source or os.environ.get('ELYSIAN_RELEASE_SOURCE', 'github')
    if source not in {'github', 'gitee'}:
        raise ValueError('ELYSIAN_RELEASE_SOURCE 只能为 github 或 gitee')
    commit, asset = (gitee_asset if source == 'gitee' else github_asset)(arch, requested)
    url = asset['browser_download_url']
    descriptor, archive_name = tempfile.mkstemp(prefix='elysian-release-', suffix='.tar.gz', dir=output.parent)
    archive = Path(archive_name)
    try:
        deadline = time.monotonic() + 600
        digest = hashlib.sha256()
        count = 0
        with os.fdopen(descriptor, 'wb') as target, get(url) as response:
            while chunk := response.read(1024 * 1024):
                if time.monotonic() > deadline:
                    raise ValueError('预编译安装包下载超时')
                count += len(chunk)
                if count > asset['size']:
                    raise ValueError('预编译安装包超出登记大小')
                digest.update(chunk)
                target.write(chunk)
        if count != asset['size'] or 'sha256:' + digest.hexdigest() != asset['digest']:
            raise ValueError('预编译安装包 SHA256 或大小校验失败')
        verify_archive(archive, output, arch, commit, deadline)
    finally:
        archive.unlink(missing_ok=True)
    return commit

def verify_archive(archive, output, arch, commit, deadline):
    with tarfile.open(archive, 'r|gz') as bundle:
        total = 0
        for number, member in enumerate(bundle, 1):
            if number > 5000 or time.monotonic() > deadline:
                raise ValueError('安装包文件过多或解包超时')
            parts = Path(member.name).parts
            total += member.size
            if member.name.startswith('/') or '\\' in member.name or '..' in parts or not parts or parts[0] != f'elysian-linux-{arch}' or not (member.isfile() or member.isdir()) or member.size < 0 or total > 1024**3:
                raise ValueError('安装包包含非法路径、链接或超限内容')
            relative = Path(*parts[1:])
            target = output / relative
            if member.isdir():
                target.mkdir(parents=True, exist_ok=True)
            elif relative != Path('.'):
                target.parent.mkdir(parents=True, exist_ok=True)
                with bundle.extractfile(member) as src, target.open('xb') as dest:
                    shutil.copyfileobj(src, dest)
    return verify(output, arch, commit)

def verify(directory, arch, commit=''):
    manifest_file = directory / 'release.json'
    info = manifest_file.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_size > 64 << 10:
        raise ValueError('安装包缺少有效发布清单')
    manifest = json.loads(manifest_file.read_text())
    sha = manifest.get('commit', '')
    if manifest.get('schema') != 'elysian-release/v1' or manifest.get('repository') != REPO or manifest.get('os') != 'linux' or manifest.get('arch') != arch or not re.fullmatch(r'(?:[a-f0-9]{40}|[a-f0-9]{64})', sha) or (commit and sha != commit):
        raise ValueError('安装包提交、平台或架构与目标不一致')
    for name in ['elysian', 'platform-helper'] + ['scripts/' + script for script in SCRIPTS]:
        file = directory / name
        digest = hashlib.sha256()
        if file.is_symlink() or not file.is_file():
            raise ValueError('安装包文件无效：' + name)
        with file.open('rb') as content:
            for chunk in iter(lambda: content.read(1024 * 1024), b''):
                digest.update(chunk)
        if digest.hexdigest() != manifest['files'].get(name):
            raise ValueError('安装包文件校验失败：' + name)
        if name.startswith('scripts/'):
            continue
        with file.open('rb') as content:
            header = content.read(20)
        if len(header) < 20 or header[:6] != b'\x7fELF\x02\x01' or int.from_bytes(header[18:20], 'little') != {'amd64': 62, 'arm64': 183}[arch]:
            raise ValueError('安装包不是对应架构的 Linux ELF：' + name)
    return sha

def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('operation', choices=['download', 'verify', 'verify-archive'])
    parser.add_argument('directory', type=Path)
    parser.add_argument('arch', choices=['amd64', 'arm64'])
    parser.add_argument('commit', nargs='?', default='')
    args = parser.parse_args()
    if args.operation == 'verify-archive':
        with tempfile.TemporaryDirectory(prefix='elysian-verify-release-') as temporary:
            print(verify_archive(args.directory, Path(temporary), args.arch, args.commit, time.monotonic() + 600))
        return
    args.directory.mkdir(parents=True, exist_ok=True)
    print(download(args.directory, args.arch, args.commit) if args.operation == 'download' else verify(args.directory, args.arch, args.commit))
if __name__ == '__main__':
    try:
        main()
    except Exception as error:
        raise SystemExit('预编译安装包准备失败：' + str(error))
