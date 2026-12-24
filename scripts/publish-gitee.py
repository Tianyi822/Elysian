#!/usr/bin/env python3
"""GitHub 同步 Gitee 正式版标题和正文。Gitee 构建及人工补包只向已存在的发行版添加附件。"""
import hashlib
import importlib.util
import json
import os
import re
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

spec = importlib.util.spec_from_file_location('release_download', Path(__file__).with_name('release-download.py'))
download = importlib.util.module_from_spec(spec)
spec.loader.exec_module(download)
REPO = download.GITEE_REPO
API = 'https://gitee.com/api/v5/repos/' + REPO
MAX_FILE = 100000000
MAX_TOTAL = 1000000000
UPLOAD_TIMEOUT = 180
DEFAULT_UPLOAD_RETRIES = 2
MAX_UPLOAD_RETRIES = 4


class GiteeHTTPError(ValueError):
    def __init__(self, status):
        self.status = status
        self.retryable = status in {408, 429} or 500 <= status <= 599
        super().__init__(f'Gitee 发布请求失败：HTTP {status}')


class ReleasePending(ValueError):
    """同名标签或发行说明尚未到达。"""


class Publisher:
    def __init__(self, token=None):
        if token == '':
            raise ValueError('缺少安全环境变量 GITEE_TOKEN')
        self.token = token

    def request(self, path, fields=None, file=None, method=None):
        # GET 元数据是公开的。令牌只出现在请求体中，绝不出现在 URL 或日志里。
        body, headers = None, {'User-Agent': 'Elysian-release-publisher', 'Accept': 'application/json'}
        if not self.token and (method not in (None, 'GET') or fields is not None or file is not None):
            raise ValueError('只读查询不能修改 Gitee 发行版')
        if fields is not None or file is not None:
            fields = dict(fields or {}, access_token=self.token)
            if file:
                boundary = 'elysian-' + os.urandom(24).hex()
                parts = [f'--{boundary}\r\nContent-Disposition: form-data; name="{key}"\r\n\r\n{value}\r\n'.encode() for key, value in fields.items()]
                parts.extend([f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="{file.name}"\r\nContent-Type: application/octet-stream\r\n\r\n'.encode(), file.read_bytes(), f'\r\n--{boundary}--\r\n'.encode()])
                body = b''.join(parts)
                headers['Content-Type'] = 'multipart/form-data; boundary=' + boundary
            else:
                body = urllib.parse.urlencode(fields).encode()
                headers['Content-Type'] = 'application/x-www-form-urlencoded; charset=utf-8'
        req = urllib.request.Request(API + path, data=body, headers=headers, method=method)
        # 变更重定向绝不能把凭据转发到其他主机。
        class NoRedirect(urllib.request.HTTPRedirectHandler):
            def redirect_request(self, *args):
                raise ValueError('Gitee 发布 API 不允许重定向')
        try:
            with urllib.request.build_opener(NoRedirect()).open(req, timeout=UPLOAD_TIMEOUT if file else 60) as response:
                result = response.read((4 << 20) + 1)
                if len(result) > 4 << 20:
                    raise ValueError('Gitee 发布响应过大')
                return json.loads(result) if result.strip() else None
        except urllib.error.HTTPError as error:
            if error.code == 404 and req.get_method() == 'GET':
                return None
            raise GiteeHTTPError(error.code) from None

    def pages(self, path):
        for page in range(1, 101):
            rows = self.request(f'{path}{"&" if "?" in path else "?"}per_page=100&page={page}')
            if not isinstance(rows, list):
                raise ValueError('Gitee 列表响应无效')
            yield from rows
            if len(rows) < 100:
                return
        raise ValueError('Gitee 列表超出查询范围')

    def tag(self, tag, commit):
        for row in self.pages('/tags'):
            if row['name'] == tag:
                if row.get('commit', {}).get('sha') != commit:
                    raise ValueError('Gitee 现有标签指向其他提交，拒绝修改')
                return
        raise ReleasePending('请先将同一标签推送到 Gitee，再同步发行版')

    def release(self, tag, commit, expected_id=None):
        row = self.request('/releases/tags/' + urllib.parse.quote(tag, safe=''))
        if expected_id is not None and (not row or row.get('id') != expected_id):
            raise ValueError('Gitee 正式发行版已删除或 ID 变化，停止补包')
        if row is None:
            return None
        if (row.get('tag_name') != tag or row.get('prerelease') is not False
                or type(row.get('id')) is not int or row['id'] <= 0):
            raise ValueError('Gitee 现有 Release 身份不符，拒绝修改')
        body = row.get('body') or ''
        if '<!-- elysian-source/' in body and (body.count('<!-- elysian-source/') != 1
                or f'<!-- elysian-source/v1 {commit} -->' not in body):
            raise ValueError('已有源码记录与目标提交冲突')
        return row

    def attachments(self, release):
        rows = list(self.pages(f"/releases/{release['id']}/attach_files"))
        result = {row['name']: row for row in rows}
        if len(rows) != len(result):
            raise ValueError('Gitee Release 存在重名附件，拒绝继续')
        return result

    def upload(self, release, file):
        if not 0 < file.stat().st_size <= MAX_FILE:
            raise ValueError('附件超出 Gitee 单文件 100 MB 限额')
        self.request(f"/releases/{release['id']}/attach_files", file=file)

    def quota(self, needed):
        used = 0
        for release in self.pages('/releases'):
            used += sum(row['size'] for row in self.attachments(release).values())
        if used + needed > MAX_TOTAL:
            raise ValueError('Gitee 已知 Release 附件将超过仓库 1 GB 限额；保留历史，请人工处理额度')


def fetch_attachment(asset, expected_url, destination):
    if asset.get('browser_download_url') != expected_url or type(asset.get('size')) is not int or not 0 < asset['size'] <= MAX_FILE:
        raise ValueError('Gitee 已有附件地址或大小无效')
    digest = hashlib.sha256()
    count = 0
    with download.get(expected_url) as response, destination.open('xb') as output:
        while chunk := response.read(1 << 20):
            count += len(chunk)
            if count > asset['size']:
                raise ValueError('Gitee 已有附件超出登记大小')
            digest.update(chunk)
            output.write(chunk)
    if count != asset['size']:
        raise ValueError('Gitee 已有附件下载不完整')
    return digest.hexdigest()


def uploaded_attachment_matches(publisher, release, file):
    """超时后先回读附件，避免服务端已接收时重复上传同名文件。"""
    asset = publisher.attachments(release).get(file.name)
    if asset is None:
        return False
    base = f'https://gitee.com/{REPO}/releases/download/{urllib.parse.quote(release["tag_name"], safe="")}/'
    with tempfile.TemporaryDirectory(prefix='elysian-gitee-upload-check-') as temporary:
        remote = Path(temporary) / file.name
        digest = fetch_attachment(asset, base + file.name, remote)
        if digest != hashlib.sha256(file.read_bytes()).hexdigest():
            raise ValueError('Gitee 已有同名附件与待上传文件不同，拒绝覆盖')
    return True


def upload_with_retry(publisher, release, file):
    retries_text = os.environ.get('GITEE_UPLOAD_RETRY_TIMES', str(DEFAULT_UPLOAD_RETRIES))
    try:
        retries = int(retries_text)
    except ValueError:
        raise ValueError('GITEE_UPLOAD_RETRY_TIMES 必须是 0–4 的整数') from None
    if not 0 <= retries <= MAX_UPLOAD_RETRIES:
        raise ValueError('GITEE_UPLOAD_RETRY_TIMES 必须是 0–4 的整数')

    for attempt in range(retries + 1):
        try:
            if uploaded_attachment_matches(publisher, release, file):
                print(f'Gitee 附件已存在且内容一致：{file.name}')
                return
            publisher.upload(release, file)
            if uploaded_attachment_matches(publisher, release, file):
                return
            raise GiteeHTTPError(503)
        except (GiteeHTTPError, urllib.error.URLError, TimeoutError, OSError) as error:
            retryable = not isinstance(error, GiteeHTTPError) or error.retryable
            if not retryable or attempt >= retries:
                if isinstance(error, GiteeHTTPError):
                    reason = str(error)
                elif isinstance(error, urllib.error.URLError):
                    reason = f'网络错误：{error.reason}'
                else:
                    reason = f'{type(error).__name__}：{error}'
                raise ValueError(f'Gitee 上传 {file.name} 失败，已尝试 {attempt + 1} 次。{reason}。可重跑，脚本会先核验已存在附件') from None
            delay = min(2 ** (attempt + 1), 15)
            print(f'Gitee 上传 {file.name} 暂时失败，第 {attempt + 1} 次尝试后将回读并在 {delay} 秒后重试')
            time.sleep(delay)


def validate_archive(file, arch, commit):
    import time
    with tempfile.TemporaryDirectory(prefix='elysian-publish-verify-') as temporary:
        download.verify_archive(file, Path(temporary), arch, commit, time.monotonic() + 600)


def github_notes(tag, commit, row):
    """只同步 GitHub 的发行说明。自动生成的 GitHub 下载链接不能作为 Gitee 附件链接。"""
    if not download.github_formal_release(row) or row['tag_name'] != tag:
        raise ValueError('GitHub 正式发行版与标签不一致')
    title, body = row.get('name') or tag, row.get('body') or ''
    if not isinstance(title, str) or not isinstance(body, str) or '<!-- elysian-source/' in body:
        raise ValueError('GitHub 发行版标题、正文或源码标记无效')
    base = f'https://github.com/{download.REPO}/releases/download/{urllib.parse.quote(tag, safe="")}/'
    generated = {
        f'- [{arch} 安装包]({base}elysian-linux-{arch}.tar.gz) · [SHA256]({base}elysian-linux-{arch}.tar.gz.sha256)'
        for arch in ('amd64', 'arm64')
    }
    lines = body.splitlines()
    if generated.issubset(lines):
        footer = f'Linux amd64 / arm64 预编译安装包。提交：{commit}'
        lines = [f'提交：{commit}' if line == footer else line for line in lines if line not in generated]
    notes = '\n'.join(lines).strip('\n')
    marker = f'<!-- elysian-source/v1 {commit} -->'
    return title, '\n\n'.join(filter(None, [notes, marker]))


def sync_release(publisher, tag, commit, github):
    title, notes = github_notes(tag, commit, github)
    publisher.tag(tag, commit)
    existing = publisher.release(tag, commit)
    fields = dict(tag_name=tag, name=title, body=notes, prerelease='false')
    if existing is None:
        publisher.request('/releases', dict(fields, target_commitish=commit))
    elif existing.get('name') != title or existing.get('body') != notes:
        publisher.request(f"/releases/{existing['id']}", fields, method='PATCH')
    else:
        return existing
    current = publisher.release(tag, commit, existing['id'] if existing else None)
    if not current or current.get('name') != title or current.get('body') != notes:
        raise ReleasePending('Gitee 正式版说明同步结果未确认，请重试核对')
    publisher.tag(tag, commit)
    return current


def existing_release(publisher, tag, commit, expected_id=None):
    publisher.tag(tag, commit)
    release = publisher.release(tag, commit, expected_id)
    if release is None:
        raise ReleasePending('尚未找到 Gitee 正式版，请先从 GitHub 同步发行说明')
    return release


def wait_for_sync(action, seconds):
    """只等待标签、正式版可见或暂时网络故障。提交冲突与权限错误直接停止。"""
    deadline = time.monotonic() + seconds
    while True:
        try:
            return action()
        except (ReleasePending, GiteeHTTPError, urllib.error.URLError, TimeoutError, OSError) as error:
            if isinstance(error, GiteeHTTPError) and not error.retryable:
                raise
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise
            print('等待两站同名标签和 Gitee 发行说明同步…', file=sys.stderr)
            time.sleep(min(10, remaining))


def verify_release(release, commit, publisher, destination):
    """在不携带凭据的情况下回读全部公开字节，包括原始索引。"""
    tag = release['tag_name']
    base = f'https://gitee.com/{REPO}/releases/download/{urllib.parse.quote(tag, safe="")}/'
    assets = publisher.attachments(release)
    for arch in ['amd64', 'arm64']:
        _, asset = download.gitee_release_asset(arch, commit, tag, release['prerelease'])
        file = destination / asset['name']
        digest = fetch_attachment(asset, base + file.name, file)
        if 'sha256:' + digest != asset['digest']:
            raise ValueError('Gitee 已发布安装包 SHA256 校验失败')
        validate_archive(file, arch, commit)
        checksum = destination / (file.name + '.sha256')
        fetch_attachment(assets[checksum.name], base + checksum.name, checksum)
        if checksum.read_bytes() != f'{digest}  {file.name}\n'.encode():
            raise ValueError('Gitee 已发布校验文件与安装包不一致')
    marker = destination / 'release-index.json'
    fetch_attachment(assets[marker.name], base + marker.name, marker)


def local_index(output, commit):
    """发布前校验两个本地原包，并核对目录中随附的校验文件和索引。"""
    index = dict(schema=download.INDEX_SCHEMA, repository=download.REPO, commit=commit, os='linux', artifacts={})
    for arch in ('amd64', 'arm64'):
        name = f'elysian-linux-{arch}.tar.gz'
        file = output / name
        if not file.is_file() or not 0 < file.stat().st_size <= MAX_FILE:
            raise ValueError(f'{name} 缺失或超出单文件大小限制')
        validate_archive(file, arch, commit)
        digest = hashlib.sha256(file.read_bytes()).hexdigest()
        checksum = output / (name + '.sha256')
        if checksum.exists() and checksum.read_bytes() != f'{digest}  {name}\n'.encode():
            raise ValueError(f'{name} 与本地校验文件不一致')
        index['artifacts'][arch] = dict(name=name, size=file.stat().st_size, sha256=digest)
    marker = output / 'release-index.json'
    if marker.exists() and (marker.stat().st_size > 64 << 10 or json.loads(marker.read_bytes()) != index):
        raise ValueError('本地发布索引与标签或安装包不一致')
    return index


def publish_packages(output, commit, tag, publisher, expected_id=None):
    index = local_index(output, commit)
    release = existing_release(publisher, tag, commit, expected_id)
    existing_assets = publisher.attachments(release)
    if 'release-index.json' not in existing_assets:
        with tempfile.TemporaryDirectory(prefix='elysian-gitee-publish-') as temporary:
            files = []
            for item in index['artifacts'].values():
                name = item['name']
                checksum = Path(temporary) / (name + '.sha256')
                checksum.write_text(f"{item['sha256']}  {name}\n")
                files.extend([output / name, checksum])
            marker = output / 'release-index.json'
            if not marker.exists():
                marker = Path(temporary) / 'release-index.json'
                marker.write_text(json.dumps(index, sort_keys=True) + '\n')
            # 先检查已上传的同名附件，冲突时不再增加其他附件。
            for file in files:
                if file.name in existing_assets and not uploaded_attachment_matches(publisher, release, file):
                    raise ValueError('Gitee 附件列表已变化，请重新核对')
            missing = [file for file in files if file.name not in existing_assets]
            publisher.quota(sum(file.stat().st_size for file in missing) + marker.stat().st_size)
            for file in missing:
                upload_with_retry(publisher, release, file)
            # 索引最后上传，发布前再次核对标签和本次补包的发行版 ID。
            existing_release(publisher, tag, commit, release['id'])
            upload_with_retry(publisher, release, marker)
    with tempfile.TemporaryDirectory(prefix='elysian-gitee-readback-') as temporary:
        verify_release(release, commit, publisher, Path(temporary))
        for arch in ['amd64', 'arm64']:
            name = f'elysian-linux-{arch}.tar.gz'
            if (output / name).read_bytes() != (Path(temporary) / name).read_bytes():
                raise ValueError('已有发行版与原包内容冲突，拒绝覆盖')
    existing_release(publisher, tag, commit, release['id'])
    print(f'Gitee 安装包已核验：{tag} / {commit}')


def main():
    import argparse
    parser = argparse.ArgumentParser(description='同步 GitHub 发行说明，或向已有 Gitee 发行版补包')
    parser.add_argument('tag')
    parser.add_argument('--commit', help='要求本地标签指向指定完整提交')
    parser.add_argument('--release-id', type=int, help='只允许向构建前确认的 Gitee 正式版补包')
    parser.add_argument('--wait-seconds', type=int, default=0, help='等待跨站同步的秒数')
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--github-release', type=Path, help='从 GitHub Actions 读取正式版 API 响应并同步说明')
    mode.add_argument('--source-only', action='store_true', help='从 GitHub 公开 API 重新同步正式版说明')
    mode.add_argument('--wait-for-release', action='store_true', help='只读查询 Gitee 正式版 ID')
    mode.add_argument('--packages-dir', type=Path, help='只补传本地目录的安装包，不创建或编辑发行版')
    args = parser.parse_args()
    if args.release_id is not None and (args.release_id <= 0 or args.packages_dir is None):
        parser.error('--release-id 仅用于补包，且必须为正整数')
    if args.wait_seconds < 0 or (args.wait_seconds and args.packages_dir is not None):
        parser.error('--wait-seconds 仅用于说明同步或只读查询，且不能为负数')
    if not re.fullmatch(r'v[0-9A-Za-z][0-9A-Za-z_.+-]{0,126}', args.tag):
        raise ValueError('发版标签格式无效')
    ref = 'refs/tags/' + args.tag
    commit = subprocess.check_output(['git', 'rev-parse', '--verify', ref + '^{commit}'], text=True).strip()
    if not re.fullmatch(r'(?:[a-f0-9]{40}|[a-f0-9]{64})', commit) or (args.commit and args.commit != commit):
        raise ValueError('本地标签提交与指定值不同')
    if args.wait_for_release:
        reader = Publisher()
        release = wait_for_sync(lambda: existing_release(reader, args.tag, commit), args.wait_seconds)
        print(release['id'])
        return
    publisher = Publisher(os.environ.get('GITEE_TOKEN') or os.environ.get('ELYSIAN_GITEE_TOKEN', ''))
    if args.packages_dir is not None:
        if not args.packages_dir.is_dir():
            raise ValueError('本地包目录不存在或不是目录')
        publish_packages(args.packages_dir, commit, args.tag, publisher, args.release_id)
        return
    if args.github_release is not None:
        github = json.loads(args.github_release.read_bytes())
    else:
        if download.github_tag_commit(args.tag) != commit:
            raise ValueError('GitHub 标签与本地提交不一致')
        tag = urllib.parse.quote(args.tag, safe='')
        github = download.metadata(f'https://api.github.com/repos/{download.REPO}/releases/tags/{tag}')
    release = wait_for_sync(lambda: sync_release(publisher, args.tag, commit, github), args.wait_seconds)
    print(f"已同步 GitHub 发行说明至 Gitee：{args.tag} / {commit} / ID {release['id']}")


if __name__ == '__main__':
    try:
        main()
    except Exception as error:
        # 绝不回显 HTTP 请求、请求体或含凭据的异常。
        if isinstance(error, urllib.error.URLError):
            print(f'Gitee 发布网络错误：{error.reason}；保留已上传内容，可重跑核实', file=sys.stderr)
        elif isinstance(error, (ValueError, OSError)):
            print(str(error), file=sys.stderr)
        else:
            print('Gitee 发布结果未确认；保留现场，重跑会先核验已有产物', file=sys.stderr)
        sys.exit(1)
