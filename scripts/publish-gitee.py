#!/usr/bin/env python3
"""Gitee 单一正式发行版管理；附件不可覆盖，源码先行，双架构包校验后再公布索引。"""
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


class Publisher:
    def __init__(self, token):
        if not token:
            raise ValueError('缺少安全环境变量 GITEE_TOKEN')
        self.token = token

    def request(self, path, fields=None, file=None, method=None):
        # GET 元数据是公开的。令牌只出现在请求体中，绝不出现在 URL 或日志里。
        body, headers = None, {'User-Agent': 'Elysian-release-publisher', 'Accept': 'application/json'}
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

    def tag(self, tag, commit, create=False):
        for row in self.pages('/tags'):
            if row['name'] == tag:
                if row.get('commit', {}).get('sha') != commit:
                    raise ValueError('Gitee 现有标签指向其他提交，拒绝修改')
                return
        if not create:
            raise ValueError('触发标签尚未同步到 Gitee')
        self.request('/tags', {'tag_name': tag, 'refs': commit})
        self.tag(tag, commit)

    def release(self, tag, commit, prerelease, notes):
        path = '/releases/tags/' + urllib.parse.quote(tag, safe='')
        existing = self.request(path)
        if existing is None:
            self.request('/releases', dict(tag_name=tag, target_commitish=commit, name=tag,
                                          body=notes, prerelease=str(prerelease).lower()))
            existing = self.request(path)
        if not existing or existing.get('tag_name') != tag or existing.get('prerelease') is not prerelease:
            raise ValueError('Gitee 现有 Release 身份不符，拒绝覆盖')
        self.tag(tag, commit)
        return existing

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

    def update_notes(self, release, notes):
        if release.get('body') != notes:
            self.request(f"/releases/{release['id']}", dict(tag_name=release['tag_name'],
                         name=release['tag_name'], body=notes, prerelease='false'), method='PATCH')
        current = self.request('/releases/tags/' + urllib.parse.quote(release['tag_name'], safe=''))
        if not current or current.get('id') != release['id'] or current.get('prerelease') is not False or current.get('body') != notes:
            raise ValueError('Gitee 正式版说明更新结果未确认，请重试核对')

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


def tag_notes(tag, repo=None):
    """返回可读说明、已确认轻量标签或无法确认三种状态。"""
    try:
        options = {'capture_output': True, 'text': True, 'timeout': 10, 'check': False}
        if repo is not None:
            options['cwd'] = repo
        kind = subprocess.run(['git', 'cat-file', '-t', f'refs/tags/{tag}'], **options)
        if kind.returncode != 0:
            return 'unknown', ''
        object_kind = kind.stdout.strip()
        if object_kind == 'commit':
            return 'lightweight', ''
        if object_kind != 'tag':
            return 'unknown', ''
        result = subprocess.run(['git', 'for-each-ref', f'refs/tags/{tag}', '--format=%(contents)'], **options)
        return ('readable', result.stdout.strip()) if result.returncode == 0 else ('unknown', '')
    except (OSError, subprocess.SubprocessError):
        return 'unknown', ''


def release_notes(tag, commit, existing_body=''):
    base = f'https://gitee.com/{REPO}/releases/download/{urllib.parse.quote(tag, safe="")}/'
    links = '\n'.join(f'- [{arch} 安装包]({base}elysian-linux-{arch}.tar.gz) · [SHA256]({base}elysian-linux-{arch}.tar.gz.sha256)' for arch in ['amd64', 'arm64'])
    footer = f'Linux amd64 / arm64 预编译安装包。提交：{commit}'
    state, notes = tag_notes(tag)
    if state == 'unknown':
        notes = existing_body.partition('<!-- elysian-source/v1 ')[0].strip()
    parts = [notes] if notes else []
    if footer not in notes:
        parts.append(footer)
    if links not in notes:
        parts.append(links)
    return '\n\n'.join(parts)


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


def source_release(commit, tag, publisher):
    if not re.fullmatch(r'(?:[a-f0-9]{40}|[a-f0-9]{64})', commit) or not tag.startswith('v'):
        raise ValueError('发布必须绑定完整 SHA 和 v* 标签')
    publisher.tag(tag, commit)
    existing = publisher.request('/releases/tags/' + urllib.parse.quote(tag, safe=''))
    if existing and existing.get('prerelease') is not False:
        raise ValueError('Gitee 现有 Release 身份不符，拒绝覆盖')
    marker = f'<!-- elysian-source/v1 {commit} -->'
    if existing:
        if existing.get('tag_name') != tag:
            raise ValueError('Gitee 发行版标签不一致')
        body = existing.get('body') or ''
        if '<!-- elysian-source/v1 ' in body and marker not in body:
            raise ValueError('已有源码记录与目标提交冲突')
        if marker in body or 'release-index.json' in publisher.attachments(existing):
            return existing
    state, notes = tag_notes(tag)
    if state == 'unknown' and existing:
        notes = existing.get('body') or ''
    body = '\n\n'.join(filter(None, [notes.strip(), marker, f'源码发行版。提交：{commit}']))
    release = publisher.release(tag, commit, False, body)
    publisher.update_notes(release, body)
    return release


def publish(output, commit, tag, publisher):
    release = source_release(commit, tag, publisher)
    if output is None:
        print(f'Gitee 正式发行版已核验：{tag} / {commit}')
        return
    base = f'https://gitee.com/{REPO}/releases/download/{urllib.parse.quote(tag, safe="")}/'
    existing_assets = publisher.attachments(release)
    if 'release-index.json' not in existing_assets:
        for arch in ['amd64', 'arm64']:
            file = output / f'elysian-linux-{arch}.tar.gz'
            if not 0 < file.stat().st_size <= MAX_FILE:
                raise ValueError('安装包超出 Gitee 单文件 100 MB 限额')
            validate_archive(file, arch, commit)
        # 创建任何公开发行版前保守预留配额。
        needed = 65536  # 有界就绪索引；已有的不可变字节无需再次预留
        for arch in ['amd64', 'arm64']:
            name = f'elysian-linux-{arch}.tar.gz'
            if name not in existing_assets:
                needed += (output / name).stat().st_size
            if name + '.sha256' not in existing_assets:
                needed += 1024
        publisher.quota(needed)
        assets = publisher.attachments(release)
        index = dict(schema=download.INDEX_SCHEMA, repository=download.REPO, commit=commit, os='linux', artifacts={})
        with tempfile.TemporaryDirectory(prefix='elysian-gitee-publish-') as temporary:
            for arch in ['amd64', 'arm64']:
                name = f'elysian-linux-{arch}.tar.gz'
                file = output / name
                if name in assets:
                    file = Path(temporary) / name
                    digest = fetch_attachment(assets[name], base + name, file)
                    if digest != hashlib.sha256((output / name).read_bytes()).hexdigest():
                        raise ValueError('已有附件与原包摘要冲突，拒绝覆盖')
                    validate_archive(file, arch, commit)
                else:
                    digest = hashlib.sha256(file.read_bytes()).hexdigest()
                    upload_with_retry(publisher, release, file)
                checksum = Path(temporary) / (name + '.sha256')
                checksum.write_text(f'{digest}  {name}\n')
                if checksum.name in assets:
                    remote = Path(temporary) / (checksum.name + '.remote')
                    fetch_attachment(assets[checksum.name], base + checksum.name, remote)
                    if remote.read_bytes() != checksum.read_bytes():
                        raise ValueError('已有校验文件与固定提交包不同，拒绝覆盖')
                else:
                    publisher.upload(release, checksum)
                index['artifacts'][arch] = dict(name=name, size=file.stat().st_size, sha256=digest)
            # 索引一经发布就可被客户端消费，先核实每个公开附件。
            uploaded = publisher.attachments(release)
            for arch, item in index['artifacts'].items():
                name = item['name']
                remote = Path(temporary) / (name + '.verify')
                if fetch_attachment(uploaded[name], base + name, remote) != item['sha256']:
                    raise ValueError('安装包上传后校验失败')
                checksum = name + '.sha256'
                target = Path(temporary) / (checksum + '.verify')
                fetch_attachment(uploaded[checksum], base + checksum, target)
                if target.read_bytes() != (Path(temporary) / checksum).read_bytes():
                    raise ValueError('校验文件上传后内容不一致')
            publisher.tag(tag, commit)
            marker = Path(temporary) / 'release-index.json'
            marker.write_text(json.dumps(index, ensure_ascii=False, sort_keys=True) + '\n')
            publisher.upload(release, marker)
    with tempfile.TemporaryDirectory(prefix='elysian-gitee-readback-') as temporary:
        verify_release(release, commit, publisher, Path(temporary))
        for arch in ['amd64', 'arm64']:
            name = f'elysian-linux-{arch}.tar.gz'
            if (output / name).exists() and (output / name).read_bytes() != (Path(temporary) / name).read_bytes():
                raise ValueError('已有发行版与原包内容冲突，拒绝覆盖')
    publisher.update_notes(release, release_notes(tag, commit, release.get('body', '')))
    print(f'Gitee 发布已核验：{tag} / {commit}')


def github_originals(output, commit, tag):
    """只取正式版原包，不用本地重建的内容替代。"""
    encoded = urllib.parse.quote(tag, safe='')
    row = download.metadata(f'https://api.github.com/repos/{download.REPO}/releases/tags/{encoded}')
    if not download.github_formal_release(row) or row['tag_name'] != tag or download.github_tag_commit(tag) != commit:
        raise ValueError('GitHub 正式版与本地标签不一致')
    assets = download.release_assets(row['assets'])
    base = f'https://github.com/{download.REPO}/releases/download/{encoded}/'
    for arch in ['amd64', 'arm64']:
        asset = download.indexed_asset(arch, commit, base, assets, 'github')
        digest = fetch_attachment(asset, base + asset['name'], output / asset['name'])
        if 'sha256:' + digest != asset['digest']:
            raise ValueError('GitHub 原包摘要校验失败')
    if download.github_tag_commit(tag) != commit:
        raise ValueError('GitHub 标签已变化')


def main():
    import argparse
    parser = argparse.ArgumentParser(description='将本地正式标签和对应的 GitHub 原包补发至 Gitee')
    parser.add_argument('tag')
    parser.add_argument('--commit', help='要求本地标签指向指定完整提交')
    parser.add_argument('--source-only', action='store_true', help='仅同步标签与源码发行版')
    args = parser.parse_args()
    if not re.fullmatch(r'v[0-9A-Za-z][0-9A-Za-z_.+-]{0,126}', args.tag):
        raise ValueError('发版标签格式无效')
    ref = 'refs/tags/' + args.tag
    commit = subprocess.check_output(['git', 'rev-parse', '--verify', ref + '^{commit}'], text=True).strip()
    if args.commit and args.commit != commit:
        raise ValueError('本地标签提交与指定值不同')
    token = os.environ.get('GITEE_TOKEN') or os.environ.get('ELYSIAN_GITEE_TOKEN', '')
    publisher = Publisher(token)
    if not any(row['name'] == args.tag for row in publisher.pages('/tags')):
        # 只推送已核实的标签及其对象，不改远端分支、不强推、令牌不出现在 URL。
        with tempfile.TemporaryDirectory() as tmp:
            ask = Path(tmp) / 'askpass'
            ask.write_text('#!/bin/sh\ncase "$1" in *Username*) echo "${ELYSIAN_GITEE_USER:-Chentyit}";; *) echo "$ELYSIAN_GITEE_TOKEN";; esac\n')
            ask.chmod(0o700)
            env = dict(os.environ, ELYSIAN_GITEE_TOKEN=publisher.token, GIT_ASKPASS=str(ask), GIT_TERMINAL_PROMPT='0', LC_ALL='C')
            subprocess.run(['git', '-c', 'credential.helper=', '-c', 'http.followRedirects=false',
                            'push', '--no-follow-tags', 'https://gitee.com/' + REPO + '.git', ref + ':' + ref],
                           env=env, check=True, timeout=300)
    publish(None, commit, args.tag, publisher)
    if not args.source_only:
        with tempfile.TemporaryDirectory() as tmp:
            github_originals(Path(tmp), commit, args.tag)
            publish(Path(tmp), commit, args.tag, publisher)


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
