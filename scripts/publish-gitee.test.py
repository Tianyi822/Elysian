#!/usr/bin/env python3
"""离线的 Gitee 发布、重试与配额测试；不访问网络也不使用凭据。"""
import importlib.util
import io
import json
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
        self.github = dict(tag_name='v1.0.0', name='正式版标题', body='GitHub 发行说明', draft=False, prerelease=False)
        self.publisher = FakePublisher()
        self.patch = patch.object(publish.download, 'get', self.publisher.get)
        self.patch.start()
        self.addCleanup(self.patch.stop)

    def sync(self):
        return publish.sync_release(self.publisher, 'v1.0.0', COMMIT, self.github)

    def run_publish(self):
        if not self.publisher.releases:
            self.sync()
        publish.publish_packages(self.output, COMMIT, 'v1.0.0', self.publisher)

    def run_cli(self, *options):
        with patch.object(publish.sys, 'argv', ['publish-gitee.py', 'v1.0.0', *options]), \
                patch.object(publish.subprocess, 'check_output', return_value=COMMIT), \
                patch.object(publish, 'Publisher', return_value=self.publisher), \
                patch.object(publish.download, 'github_tag_commit', return_value=COMMIT), \
                patch.object(publish.download, 'metadata', wraps=publish.download.metadata) as metadata:
            if '--source-only' in options:
                metadata.return_value = self.github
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
        self.assertEqual(self.publisher.releases['v1.0.0']['body'], f'GitHub 发行说明\n\n<!-- elysian-source/v1 {COMMIT} -->')
        self.assertTrue(all('/v1.0.0/' in url for url in snapshot))
        self.assertEqual(set(self.publisher.releases), {'v1.0.0'})
        self.assertEqual(set(self.publisher.tags), {'v1.0.0'})
        self.assertIs(self.publisher.releases['v1.0.0']['prerelease'], False)
        self.assertTrue(list(snapshot)[-1].endswith('release-index.json'))

    def test_sync_uses_actual_github_title_and_notes_without_generated_package_links(self):
        base = f'https://github.com/{publish.download.REPO}/releases/download/v1.0.0/'
        self.github['body'] = '\n'.join([
            '## GitHub 更新说明', '', '- 中文、`$HOME` 和 [文档](https://example.org/release)',
            '', f'Linux amd64 / arm64 预编译安装包。提交：{COMMIT}', '',
            *[f'- [{arch} 安装包]({base}elysian-linux-{arch}.tar.gz) · [SHA256]({base}elysian-linux-{arch}.tar.gz.sha256)'
              for arch in ('amd64', 'arm64')],
        ])
        with patch.object(self.publisher, 'attachments', side_effect=AssertionError):
            release = self.sync()
        self.assertEqual(release['name'], self.github['name'])
        self.assertIn('## GitHub 更新说明', release['body'])
        self.assertIn('- 中文、`$HOME` 和 [文档](https://example.org/release)', release['body'])
        self.assertIn(f'提交：{COMMIT}', release['body'])
        self.assertNotIn('releases/download/', release['body'])
        self.assertEqual(release['body'].count('<!-- elysian-source/'), 1)
        self.assertEqual(self.publisher.uploads, 0)

    def test_sync_rejects_draft_prerelease_wrong_tag_and_conflicting_source_marker(self):
        for invalid in [dict(draft=True), dict(prerelease=True), dict(tag_name='v2.0.0'),
                        dict(body='<!-- elysian-source/v1 other -->')]:
            with self.assertRaises(ValueError):
                publish.sync_release(self.publisher, 'v1.0.0', COMMIT, dict(self.github, **invalid))
        self.assertFalse(self.publisher.releases)
        release = self.sync()
        release['body'] = '<!-- elysian-source/v1 other -->'
        with self.assertRaisesRegex(ValueError, '冲突'):
            self.sync()
        self.assertEqual(release['body'], '<!-- elysian-source/v1 other -->')

    def test_sync_waits_for_tag_but_aborts_on_conflict(self):
        self.publisher.tags.clear()
        with patch.object(publish.time, 'sleep', side_effect=lambda _: self.publisher.tags.update({'v1.0.0': COMMIT})) as sleep:
            publish.wait_for_sync(self.sync, 120)
            sleep.assert_called_once()
        self.publisher.tags['v1.0.0'] = 'b' * 40
        with patch.object(publish.time, 'sleep', side_effect=AssertionError), self.assertRaisesRegex(ValueError, '其他提交'):
            publish.wait_for_sync(self.sync, 120)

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

    def test_sync_retry_and_edit_preserve_existing_release_and_attachments(self):
        with patch.object(self.publisher, 'quota', side_effect=AssertionError):
            original_id = self.sync()['id']
        self.assertEqual(self.publisher.uploads, 0)
        self.run_publish()
        snapshot = dict(self.publisher.files)
        with patch.object(self.publisher, 'request', wraps=self.publisher.request) as request:
            self.sync()
            self.assertTrue(all(len(call.args) == 1 and not call.kwargs for call in request.call_args_list))
        self.github.update(name='修订版标题', body='来自 GitHub 的编辑')
        release = self.sync()
        self.assertEqual(release['id'], original_id)
        self.assertEqual(release['name'], self.github['name'])
        self.assertIn('来自 GitHub 的编辑', release['body'])
        self.assertEqual(self.publisher.files, snapshot)
        self.assertEqual(self.publisher.uploads, 5)
        self.assertEqual(len(self.publisher.releases), 1)

    def test_only_github_sync_writes_notes_and_ci_only_attaches_packages(self):
        response = self.output / 'github-release.json'
        response.write_text(json.dumps(self.github))
        self.run_cli('--github-release', str(response), '--commit', COMMIT)
        release = self.publisher.releases['v1.0.0']
        self.assertIs(release['prerelease'], False)
        self.assertTrue(release['body'].startswith('GitHub 发行说明\n'))
        self.assertFalse(self.publisher.files)
        release['name'] = '人工标题'
        release['body'] += '\n\n构建期间补充的说明'
        snapshot = dict(release)
        with patch.object(publish.sys, 'stdout', io.StringIO()) as out:
            self.run_cli('--wait-for-release')
        release_id = out.getvalue().strip()
        self.assertEqual(release_id, str(release['id']))
        with patch.object(self.publisher, 'request', wraps=self.publisher.request) as request:
            self.run_cli('--packages-dir', str(self.output), '--release-id', release_id)
            writes = [call for call in request.call_args_list if len(call.args) > 1 or call.kwargs]
            self.assertEqual(len(writes), 5)
            self.assertTrue(all(call.args[0].endswith('/attach_files') for call in writes))
        self.assertEqual(release, snapshot)

    def test_build_and_manual_backfill_never_create_a_release(self):
        for args in [('--wait-for-release',), ('--packages-dir', str(self.output))]:
            with self.assertRaisesRegex(publish.ReleasePending, '从 GitHub 同步'):
                self.run_cli(*args)
        self.assertEqual(self.publisher.releases, {})
        self.assertEqual(self.publisher.files, {})
        with patch.object(publish.time, 'sleep', side_effect=lambda _: self.sync()) as sleep:
            with patch.object(publish.sys, 'stdout', io.StringIO()) as out:
                self.run_cli('--wait-for-release', '--wait-seconds', '120')
            self.assertEqual(out.getvalue().strip(), '1')
            sleep.assert_called_once()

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
        release = self.sync()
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
        release = self.sync()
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
        release = self.sync()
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
