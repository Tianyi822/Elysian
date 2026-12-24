#!/usr/bin/env python3
"""离线的 Gitee 发布、重试与配额测试；不访问网络也不使用凭据。"""
import importlib.util
import io
import json
import subprocess
import tempfile
import unittest
import urllib.parse
import urllib.error
from pathlib import Path
from unittest.mock import patch


def module(name, file):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(file))
    value = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(value)
    return value


publish = module('publish_gitee', 'publish-gitee.py')
fixtures = module('download_fixtures', 'release-download.test.py')
COMMIT = fixtures.COMMIT


class FakePublisher(publish.Publisher):
    def __init__(self):
        super().__init__('fixture-never-sent')
        self.tags = {'v1.0.0': COMMIT}
        self.releases = {}
        self.files = {}
        self.uploads = 0
        self.fail_after = None

    def request(self, path, fields=None, file=None, method=None):
        path = urllib.parse.urlsplit(path).path
        if path == '/tags':
            if fields:
                self.tags[fields['tag_name']] = fields['refs']
                return {}
            return [dict(name=k, commit=dict(sha=v)) for k, v in self.tags.items()]
        if path.startswith('/releases/tags/'):
            return self.releases.get(urllib.parse.unquote(path.split('/tags/')[1]))
        if method in {'PATCH', 'DELETE'}:
            release = next(r for r in self.releases.values() if r['id'] == int(path.split('/')[2]))
            if method == 'PATCH':
                release.update(fields)
                release['prerelease'] = fields['prerelease'] == 'true'
                return release
            base = f"https://gitee.com/{publish.REPO}/releases/download/{release['tag_name']}/"
            self.files = {url: body for url, body in self.files.items() if not url.startswith(base)}
            del self.releases[release['tag_name']]
            return None
        if path == '/releases':
            if fields:
                release = dict(fields, id=len(self.releases)+1, prerelease=fields['prerelease'] == 'true')
                self.releases[fields['tag_name']] = release
                return release
            return list(reversed(list(self.releases.values())))
        if path.endswith('/attach_files'):
            release = next(r for r in self.releases.values() if r['id'] == int(path.split('/')[2]))
            base = f"https://gitee.com/{publish.REPO}/releases/download/{release['tag_name']}/"
            if file:
                if self.fail_after is not None and self.uploads >= self.fail_after:
                    raise ValueError('fixture upload failure')
                if base + file.name in self.files:
                    raise AssertionError('attempted to overwrite an attachment')
                self.files[base + file.name] = file.read_bytes()
                self.uploads += 1
            return [dict(id=i+1, name=url[len(base):], size=len(body), browser_download_url=url)
                    for i, (url, body) in enumerate(self.files.items()) if url.startswith(base)]
        raise AssertionError(path)

    def get(self, url):
        if url in self.files:
            return io.BytesIO(self.files[url])
        prefix = 'https://gitee.com/api/v5/repos/' + publish.REPO
        if url.startswith(prefix):
            return io.BytesIO(json.dumps(self.request(url[len(prefix):])).encode())
        raise AssertionError(url)


class PublishTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.output = Path(self.temp.name)
        for arch in ['amd64', 'arm64']:
            body = fixtures.archive(arch=arch)
            (self.output / f'elysian-linux-{arch}.tar.gz').write_bytes(body)
        self.publisher = FakePublisher()
        self.patch = patch.object(publish.download, 'get', self.publisher.get)
        self.patch.start()
        self.addCleanup(self.patch.stop)

    def run_publish(self):
        publish.publish(self.output, COMMIT, 'v1.0.0', self.publisher)

    def run_cli(self, *options):
        with patch.object(publish.sys, 'argv', ['publish-gitee.py', 'v1.0.0', *options]), \
                patch.object(publish.subprocess, 'check_output', return_value=COMMIT), \
                patch.object(publish, 'Publisher', return_value=self.publisher), \
                patch.object(publish, 'tag_notes', return_value=('readable', '说明')):
            publish.main()

    def test_local_cli_requires_one_mode_and_existing_tag(self):
        for options in [(), ('--source-only', '--packages-dir', str(self.output))]:
            with patch.object(publish.sys, 'stderr', io.StringIO()), self.assertRaises(SystemExit):
                self.run_cli(*options)
        self.publisher.tags.clear()
        with self.assertRaisesRegex(ValueError, '推送到 Gitee'):
            self.run_cli('--source-only')
        self.assertEqual(self.publisher.tags, {})
        self.assertEqual(self.publisher.releases, {})

    def test_local_cli_rejects_bad_input_before_publishing(self):
        options = ('--packages-dir', str(self.output))
        marker = self.output / 'release-index.json'
        marker.write_text('{}')
        with self.assertRaisesRegex(ValueError, '索引'):
            self.run_cli(*options)
        marker.unlink()
        checksum = self.output / 'elysian-linux-amd64.tar.gz.sha256'
        checksum.write_text('invalid')
        with self.assertRaisesRegex(ValueError, '校验文件'):
            self.run_cli(*options)
        checksum.unlink()
        (self.output / 'elysian-linux-arm64.tar.gz').unlink()
        with self.assertRaisesRegex(ValueError, '缺失'):
            self.run_cli(*options)
        self.assertEqual(self.publisher.releases, {})
        self.assertEqual(self.publisher.uploads, 0)

    def test_local_cli_preserves_original_index_and_retries_without_overwrite(self):
        marker = self.output / 'release-index.json'
        marker.write_text(json.dumps(publish.local_index(self.output, COMMIT), indent=2) + '\n')
        self.run_cli('--source-only')
        self.assertIn('elysian-source/v1', self.publisher.releases['v1.0.0']['body'])
        for _ in range(2):
            self.run_cli('--packages-dir', str(self.output), '--commit', COMMIT)
        self.assertEqual(self.publisher.uploads, 5)
        remote = next(body for url, body in self.publisher.files.items() if url.endswith(marker.name))
        self.assertEqual(remote, marker.read_bytes())

    def test_existing_foreign_arm_package_stops_before_adding_amd_package(self):
        self.run_cli('--source-only')
        url = f'https://gitee.com/{publish.REPO}/releases/download/v1.0.0/elysian-linux-arm64.tar.gz'
        self.publisher.files[url] = b'other build'
        with self.assertRaisesRegex(ValueError, '拒绝覆盖'):
            self.run_cli('--packages-dir', str(self.output))
        self.assertEqual(self.publisher.files, {url: b'other build'})

    def test_success_and_completed_rerun_never_overwrite(self):
        self.run_publish()
        self.assertEqual(self.publisher.uploads, 5)
        snapshot = dict(self.publisher.files)
        self.run_publish()
        self.assertEqual(self.publisher.files, snapshot)
        self.assertEqual(self.publisher.uploads, 5)
        self.assertIn('elysian-linux-arm64.tar.gz', self.publisher.releases['v1.0.0']['body'])
        self.assertTrue(all('/v1.0.0/' in url for url in snapshot))
        self.assertEqual(set(self.publisher.releases), {'v1.0.0'})
        self.assertEqual(set(self.publisher.tags), {'v1.0.0'})
        self.assertIs(self.publisher.releases['v1.0.0']['prerelease'], False)
        self.assertTrue(list(snapshot)[-1].endswith('release-index.json'))

    def test_release_notes_include_tag_annotation_and_installation_links(self):
        with patch.object(publish, 'tag_notes', return_value=('readable', 'v1.0.0 版本说明\n\n- 修复发布说明读取')):
            notes = publish.release_notes('v1.0.0', COMMIT)
        self.assertTrue(notes.startswith('v1.0.0 版本说明\n\n- 修复发布说明读取\n\nLinux amd64 / arm64 预编译安装包。'))
        self.assertIn('elysian-linux-amd64.tar.gz', notes)
        self.assertIn('elysian-linux-arm64.tar.gz.sha256', notes)
        with patch.object(publish, 'tag_notes', return_value=('lightweight', '')):
            fallback = publish.release_notes('v1.0.0', COMMIT)
        self.assertTrue(fallback.startswith('Linux amd64 / arm64 预编译安装包。'))
        with patch.object(publish, 'tag_notes', return_value=('unknown', '')):
            retained = publish.release_notes('v1.0.0', COMMIT, '人工保留的说明')
        self.assertTrue(retained.startswith('人工保留的说明\n\nLinux amd64 / arm64 预编译安装包。'))

    def test_tag_notes_distinguishes_annotated_lightweight_missing_and_special_text(self):
        with tempfile.TemporaryDirectory() as temporary:
            repo = Path(temporary)
            subprocess.run(['git', 'init', '-q', str(repo)], check=True)
            subprocess.run(['git', '-C', str(repo), 'config', 'user.name', 'Fixture'], check=True)
            subprocess.run(['git', '-C', str(repo), 'config', 'user.email', 'fixture@example.invalid'], check=True)
            (repo / 'file.txt').write_text('fixture', encoding='utf-8')
            subprocess.run(['git', '-C', str(repo), 'add', 'file.txt'], check=True)
            subprocess.run(['git', '-C', str(repo), 'commit', '-qm', 'fixture'], check=True)
            message = '# 版本 v1.0.0\n\n- 中文说明含 `$HOME`、反引号 `code` 和 [链接](https://example.invalid)\n'
            (repo / 'notes.md').write_text(message, encoding='utf-8')
            subprocess.run(['git', '-C', str(repo), 'tag', '-a', 'v1.0.0', '--cleanup=verbatim', '-F', 'notes.md'], check=True)
            subprocess.run(['git', '-C', str(repo), 'tag', 'v1.0.1'], check=True)
            self.assertEqual(publish.tag_notes('v1.0.0', repo), ('readable', message.strip()))
            self.assertEqual(publish.tag_notes('v1.0.1', repo), ('lightweight', ''))
            self.assertEqual(publish.tag_notes('v9.9.9', repo), ('unknown', ''))

    def test_transport_keeps_credentials_in_body_and_uploads_multipart(self):
        requests = []
        class Opener:
            def open(self, request, timeout):
                requests.append(request)
                return io.BytesIO(b'{}')
        publisher = publish.Publisher('fixture-secret')
        with patch.object(publish.urllib.request, 'build_opener', lambda *args: Opener()):
            publisher.request('/releases/1', dict(tag_name='v1.0.0'), method='PATCH')
            publisher.request('/releases/1/attach_files', file=self.output/'elysian-linux-amd64.tar.gz')
        self.assertEqual(urllib.parse.parse_qs(requests[0].data.decode())['access_token'], ['fixture-secret'])
        self.assertEqual(requests[0].get_method(), 'PATCH')
        self.assertTrue(requests[1].get_header('Content-type').startswith('multipart/form-data; boundary='))
        self.assertIn(b'name="file"; filename="elysian-linux-amd64.tar.gz"', requests[1].data)
        self.assertTrue(all('fixture-secret' not in request.full_url for request in requests))

    def test_delete_transport_accepts_empty_response_and_keeps_token_in_body(self):
        requests = []
        class Opener:
            def open(self, request, timeout):
                requests.append(request)
                return io.BytesIO(b'')
        with patch.object(publish.urllib.request, 'build_opener', lambda *args: Opener()):
            self.assertIsNone(publish.Publisher('fixture-secret').request('/releases/1', {}, method='DELETE'))
        self.assertEqual(requests[0].get_method(), 'DELETE')
        self.assertNotIn('fixture-secret', requests[0].full_url)
        self.assertEqual(urllib.parse.parse_qs(requests[0].data.decode())['access_token'], ['fixture-secret'])

    def test_interrupted_upload_reuses_verified_existing_bytes(self):
        self.publisher.fail_after = 2
        with self.assertRaises(ValueError):
            self.run_publish()
        snapshot = dict(self.publisher.files)
        self.assertFalse(any(url.endswith('release-index.json') for url in snapshot))
        self.publisher.fail_after = None
        self.run_publish()
        for url, body in snapshot.items():
            self.assertEqual(self.publisher.files[url], body)
        self.assertEqual(self.publisher.uploads, 5)

    def test_foreign_tag_refused_but_quota_preserves_source(self):
        self.publisher.tags['v1.0.0'] = 'b' * 40
        with self.assertRaises(ValueError):
            self.run_publish()
        self.assertEqual(self.publisher.releases, {})
        self.publisher.tags['v1.0.0'] = COMMIT
        with patch.object(publish, 'MAX_TOTAL', 1), self.assertRaises(ValueError):
            self.run_publish()
        self.assertIn('elysian-source/v1 ' + COMMIT, self.publisher.releases['v1.0.0']['body'])
        self.assertNotIn('安装包]', self.publisher.releases['v1.0.0']['body'])

    def test_source_only_then_backfill_then_delayed_source_retry(self):
        with patch.object(self.publisher, 'quota', side_effect=AssertionError):
            publish.publish(None, COMMIT, 'v1.0.0', self.publisher)
        self.assertEqual(self.publisher.uploads, 0)
        self.run_publish()
        notes = self.publisher.releases['v1.0.0']['body']
        self.assertNotIn('elysian-source/v1', notes)
        publish.publish(None, COMMIT, 'v1.0.0', self.publisher)
        self.assertEqual(self.publisher.releases['v1.0.0']['body'], notes)
        self.assertEqual(self.publisher.uploads, 5)
        self.assertEqual(len(self.publisher.releases), 1)

    def test_ci_publishes_before_build_and_preserves_manual_edits_on_backfill(self):
        with patch.object(publish.sys, 'stdout', io.StringIO()) as out:
            self.run_cli('--source-only')
        release = self.publisher.releases['v1.0.0']
        release_id = out.getvalue().strip()
        self.assertEqual(release_id, str(release['id']))
        self.assertIs(release['prerelease'], False)
        self.assertTrue(release['body'].startswith('说明\n'))
        self.assertNotIn('releases/download/', release['body'])
        self.assertFalse(self.publisher.files)
        release['name'] = '人工标题'
        release['body'] += '\n\n构建期间补充的说明'
        self.run_cli('--packages-dir', str(self.output), '--release-id', release_id)
        self.assertEqual(release['name'], '人工标题')
        self.assertIn('构建期间补充的说明', release['body'])
        self.assertIn('elysian-linux-arm64.tar.gz', release['body'])
        self.assertNotIn('源码发行版', release['body'])
        self.assertNotIn('elysian-source/', release['body'])

    def test_ci_refuses_missing_or_replaced_release(self):
        args = ('--packages-dir', str(self.output), '--release-id', '99')
        with self.assertRaisesRegex(ValueError, 'ID 变化'):
            self.run_cli(*args)
        self.assertFalse(self.publisher.releases)
        self.run_cli('--source-only')
        with self.assertRaisesRegex(ValueError, 'ID 变化'):
            self.run_cli(*args)
        self.assertFalse(self.publisher.files)

    def test_resume_quota_reserves_only_missing_files(self):
        self.publisher.fail_after = 2
        with self.assertRaises(ValueError):
            self.run_publish()
        used = sum(map(len, self.publisher.files.values()))
        remaining = (self.output/'elysian-linux-arm64.tar.gz').stat().st_size + 1024 + 65536
        self.publisher.fail_after = None
        with patch.object(publish, 'MAX_TOTAL', used + remaining):
            self.run_publish()
        self.assertEqual(self.publisher.uploads, 5)

    def test_corrupt_partial_release_is_retained_without_marker(self):
        self.publisher.fail_after = 2
        with self.assertRaises(ValueError):
            self.run_publish()
        url = next(url for url in self.publisher.files if url.endswith('.sha256'))
        self.publisher.files[url] = b'corrupt'
        self.publisher.fail_after = None
        with self.assertRaises(ValueError):
            self.run_publish()
        self.assertEqual(self.publisher.files[url], b'corrupt')
        self.assertFalse(any(url.endswith('release-index.json') for url in self.publisher.files))

    def test_completed_release_corruption_is_not_accepted_on_rerun(self):
        self.run_publish()
        url = next(url for url in self.publisher.files if url.endswith('.tar.gz'))
        self.publisher.files[url] = b'x' * len(self.publisher.files[url])
        with self.assertRaises(ValueError):
            self.run_publish()
        self.assertEqual(self.publisher.uploads, 5)

    def test_upload_timeout_after_server_acceptance_is_confirmed_without_duplicate(self):
        release = publish.source_release(COMMIT, 'v1.0.0', self.publisher)
        file = self.output / 'elysian-linux-amd64.tar.gz'
        original_upload = self.publisher.upload
        calls = 0

        def accept_then_timeout(current_release, current_file):
            nonlocal calls
            calls += 1
            original_upload(current_release, current_file)
            raise urllib.error.URLError('timed out after server accepted file')

        with patch.object(self.publisher, 'upload', accept_then_timeout), patch.object(publish.time, 'sleep'):
            publish.upload_with_retry(self.publisher, release, file)
        self.assertEqual(calls, 1)
        self.assertEqual(self.publisher.uploads, 1)

    def test_upload_retries_transient_server_failure(self):
        release = publish.source_release(COMMIT, 'v1.0.0', self.publisher)
        file = self.output / 'elysian-linux-amd64.tar.gz'
        original_upload = self.publisher.upload
        calls = 0

        def fail_once(current_release, current_file):
            nonlocal calls
            calls += 1
            if calls == 1:
                raise publish.GiteeHTTPError(503)
            original_upload(current_release, current_file)

        with patch.dict('os.environ', {'GITEE_UPLOAD_RETRY_TIMES': '2'}), patch.object(self.publisher, 'upload', fail_once), patch.object(publish.time, 'sleep'):
            publish.upload_with_retry(self.publisher, release, file)
        self.assertEqual(calls, 2)
        self.assertEqual(self.publisher.uploads, 1)

    def test_upload_does_not_retry_permanent_http_error(self):
        release = publish.source_release(COMMIT, 'v1.0.0', self.publisher)
        file = self.output / 'elysian-linux-amd64.tar.gz'
        calls = 0

        def reject(current_release, current_file):
            nonlocal calls
            calls += 1
            raise publish.GiteeHTTPError(403)

        with patch.dict('os.environ', {'GITEE_UPLOAD_RETRY_TIMES': '4'}), patch.object(self.publisher, 'upload', reject), patch.object(publish.time, 'sleep'):
            with self.assertRaisesRegex(ValueError, 'HTTP 403'):
                publish.upload_with_retry(self.publisher, release, file)
        self.assertEqual(calls, 1)


if __name__ == '__main__':
    unittest.main()
