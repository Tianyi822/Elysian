#!/usr/bin/env python3
"""不访问网络的发布包校验契约测试。"""
import hashlib
import importlib.util
import io
import json
import tarfile
import tempfile
import unittest
import urllib.request
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('release_download', Path(__file__).with_name('release-download.py'))
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)
COMMIT = 'a' * 40


def archive(change=None, arch="amd64"):
    binary = b'\x7fELF\x02\x01' + bytes(12) + ({'amd64': 62, 'arm64': 183}[arch]).to_bytes(2, 'little')
    digest = hashlib.sha256(binary).hexdigest()
    manifest = dict(schema='elysian-release/v1', repository=release.REPO,
                    commit=COMMIT, os='linux', arch=arch,
                    files={'elysian': digest, 'platform-helper': digest})
    files = {'elysian': binary, 'platform-helper': binary, 'release.json': json.dumps(manifest).encode()}
    for script in release.SCRIPTS:
        files['scripts/' + script] = b'fixture'
        manifest['files']['scripts/' + script] = hashlib.sha256(b'fixture').hexdigest()
    files['release.json'] = json.dumps(manifest).encode()
    if change:
        change(files)
    output = io.BytesIO()
    with tarfile.open(fileobj=output, mode='w:gz') as bundle:
        for name, content in files.items():
            entry = tarfile.TarInfo(f'elysian-linux-{arch}/' + name)
            entry.size = len(content)
            bundle.addfile(entry, io.BytesIO(content))
    return output.getvalue()


class DownloadTest(unittest.TestCase):
    def download(self, content, change=None, requested=COMMIT):
        url = f'https://github.com/{release.REPO}/releases/download/build-{COMMIT}/elysian-linux-amd64.tar.gz'
        asset = dict(name='elysian-linux-amd64.tar.gz', browser_download_url=url,
                     state='uploaded', size=len(content), digest='sha256:' + hashlib.sha256(content).hexdigest())
        if change:
            change(asset)
        requests = []

        def get(target):
            requests.append(target)
            if target == url:
                return io.BytesIO(content)
            if '/releases/tags/' in target:
                return io.BytesIO(json.dumps(dict(tag_name='build-' + COMMIT, draft=False, assets=[asset])).encode())
            if '/releases/latest' in target:
                return io.BytesIO(json.dumps(dict(tag_name='v0.0.1', draft=False, prerelease=False)).encode())
            if '/releases?per_page=' in target:
                return io.BytesIO(json.dumps([
                    dict(tag_name='build-' + 'b' * 40, draft=False, prerelease=True),
                    dict(tag_name='v0.0.1', draft=False, prerelease=False),
                ]).encode())
            if '/git/ref/tags/' in target:
                return io.BytesIO(json.dumps(dict(object=dict(type='commit', sha=COMMIT))).encode())
            raise AssertionError('意外的请求：' + target)

        with tempfile.TemporaryDirectory() as temporary, patch.object(release, 'get', get):
            output = Path(temporary) / 'bundle'
            output.mkdir()
            unrelated = Path(temporary) / 'unrelated'
            unrelated.write_bytes(b'keep')
            (Path(temporary) / 'elysian-linux-amd64.tar.gz.download').symlink_to(unrelated)
            self.assertEqual(release.download(output, 'amd64', requested), COMMIT)
            self.assertEqual(release.verify(output, 'amd64', COMMIT), COMMIT)
            self.assertEqual(unrelated.read_bytes(), b'keep')
        return requests

    def test_download_defaults_to_latest_formal_release(self):
        requests = self.download(archive(), requested='')
        self.assertEqual(len(requests), 4)
        self.assertIn('/releases/latest', requests[0])
        self.assertIn('/git/ref/tags/v0.0.1', requests[1])
        self.assertIn('/releases/tags/build-' + COMMIT, requests[2])

    def test_explicit_commit_requires_formal_release(self):
        rows = [dict(tag_name='build-'+COMMIT, draft=False, prerelease=True)]
        with patch.object(release, 'metadata', return_value=rows):
            with self.assertRaisesRegex(ValueError, '没有对应'):
                release.github_asset('amd64', COMMIT)

    def test_annotated_tag_resolves_to_commit(self):
        objects = [dict(object=dict(type='tag', sha='b'*40)), dict(object=dict(type='commit', sha=COMMIT))]
        with patch.object(release, 'metadata', side_effect=objects) as mock:
            self.assertEqual(release.github_tag_commit('v1.0.0'), COMMIT)
            self.assertTrue(mock.call_args_list[1].args[0].endswith('/git/tags/' + 'b'*40))

    def test_rejects_preview_as_latest(self):
        with patch.object(release, 'metadata', return_value=dict(tag_name='v1', draft=False, prerelease=True)):
            with self.assertRaises(ValueError):
                release.github_asset('amd64', '')

    def test_rejects_metadata_and_content_corruption(self):
        for key, value in [('digest', 'sha256:' + '0' * 64), ('size', 1),
                           ('browser_download_url', 'https://example.com/evil'), ('state', 'new')]:
            with self.subTest(key=key), self.assertRaises(ValueError):
                self.download(archive(), lambda asset: asset.update({key: value}))
        for name, body in [('elysian', b'corrupt'), ('release.json', b'{}'),
                           ('../escape', b'escape'), ('release.json', b' ' * 65537)]:
            with self.subTest(name=name), self.assertRaises((ValueError, tarfile.ReadError)):
                self.download(archive(lambda files: files.update({name: body})))
        with self.assertRaises(tarfile.ReadError):
            self.download(b'<html>not an archive</html>')

    def test_rejects_wrong_arch_commit_and_symlink_manifest(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            manifest = directory / 'release.json'
            manifest.write_text(json.dumps(dict(schema='elysian-release/v1', repository=release.REPO,
                                               commit=COMMIT, os='linux', arch='amd64', files={})))
            for arch, commit in [('arm64', COMMIT), ('amd64', 'b' * 40)]:
                with self.assertRaises(ValueError):
                    release.verify(directory, arch, commit)
            manifest.rename(directory / 'real.json')
            manifest.symlink_to(directory / 'real.json')
            with self.assertRaises(ValueError):
                release.verify(directory, 'amd64', COMMIT)

    def test_metadata_is_bounded(self):
        with patch.object(release, 'get', lambda _: io.BytesIO(b' ' * ((2 << 20) + 1))):
            with self.assertRaises(ValueError):
                release.metadata('https://api.github.com/')


class GitHubIndexedDownloadTest(unittest.TestCase):
    def fixture(self, new_incomplete=False, damage=None):
        responses = {}
        api = f'https://api.github.com/repos/{release.REPO}'
        release_path = f'https://github.com/{release.REPO}/releases/download'

        def formal(tag, missing_arm64=False):
            base = f'{release_path}/{tag}/'
            index = dict(schema=release.INDEX_SCHEMA, repository=release.REPO, commit=COMMIT,
                         os='linux', artifacts={})
            assets = []

            def attachment(name, data):
                url = base + name
                responses[url] = data
                assets.append(dict(name=name, browser_download_url=url, size=len(data),
                                   state='uploaded', digest='sha256:' + hashlib.sha256(data).hexdigest()))

            for arch in ['amd64', 'arm64']:
                name = f'elysian-linux-{arch}.tar.gz'
                body = archive(arch=arch)
                digest = hashlib.sha256(body).hexdigest()
                index['artifacts'][arch] = dict(name=name, size=len(body), sha256=digest)
                attachment(name, body)
                if arch != 'arm64' or not missing_arm64:
                    attachment(name + '.sha256', f'{digest}  {name}\n'.encode())
            attachment('release-index.json', json.dumps(index).encode())
            if damage is not None and not missing_arm64:
                damage(assets)
            ref = dict(object=dict(type='commit', sha=COMMIT))
            responses[api + '/git/ref/tags/' + tag] = json.dumps(ref).encode()
            return dict(tag_name=tag, draft=False, prerelease=False, assets=assets)

        ready = formal('v1.0.0')
        latest = formal('v1.1.0', True) if new_incomplete else ready
        responses[api + '/releases/latest'] = json.dumps(latest).encode()
        responses[api + '/releases?per_page=100&page=1'] = json.dumps([latest, ready]).encode()
        seen = []

        def get(url):
            seen.append(url)
            return io.BytesIO(responses[url])

        return get, seen

    def test_latest_and_pinned_commit_use_formal_assets(self):
        for requested in ['', COMMIT]:
            get, seen = self.fixture(new_incomplete=True)
            with tempfile.TemporaryDirectory() as temp, patch.object(release, 'get', get):
                self.assertEqual(release.download(Path(temp) / 'bundle', 'arm64', requested), COMMIT)
            self.assertTrue(seen[-1].endswith('/v1.0.0/elysian-linux-arm64.tar.gz'))
            self.assertFalse(any('/build-' in url for url in seen))

    def test_rejects_wrong_digests_and_duplicate_assets(self):
        for damage in [
            lambda assets: assets[-1].update(digest='sha256:' + '0' * 64),
            lambda assets: assets[3].update(digest='sha256:' + '0' * 64),
            lambda assets: assets.append(assets[0]),
        ]:
            get, seen = self.fixture(damage=damage)
            with patch.object(release, 'get', get), self.assertRaises(ValueError):
                release.github_asset('amd64', '')
            self.assertFalse(any('/build-' in url for url in seen))


class GiteeDownloadTest(unittest.TestCase):
    def fixture(self, change=None, incomplete_newer=False, tag_commit=COMMIT, without_index=False):
        packages = {f'elysian-linux-{arch}.tar.gz': archive(arch=arch) for arch in ('amd64', 'arm64')}
        base = f'https://gitee.com/{release.GITEE_REPO}/releases/download/v1.0.0/'
        index = dict(schema=release.INDEX_SCHEMA, repository=release.REPO, commit=COMMIT, os='linux', artifacts={})
        assets = []
        for arch in ['amd64', 'arm64']:
            name = f'elysian-linux-{arch}.tar.gz'
            body = packages[name]
            index['artifacts'][arch] = dict(name=name, size=len(body), sha256=hashlib.sha256(body).hexdigest())
            assets.extend([dict(name=name, size=len(body), browser_download_url=base+name),
                           dict(name=name+'.sha256', size=93, browser_download_url=base+name+'.sha256')])
        if change:
            change(index, assets)
        marker = json.dumps(index).encode()
        if not without_index:
            assets.append(dict(name='release-index.json', size=len(marker), browser_download_url=base+'release-index.json'))
        requests = []
        def get(url):
            requests.append(url)
            self.assertNotIn('github', url)
            if url == base+'release-index.json':
                return io.BytesIO(marker)
            if url.endswith('.sha256'):
                name = url.rsplit('/', 1)[-1][:-7]
                item = index['artifacts'][name.split('-')[-1].split('.')[0]]
                return io.BytesIO((item['sha256'] + '  ' + item['name'] + '\n').encode())
            if url.startswith(base) and url.endswith('.tar.gz'):
                return io.BytesIO(packages[url.rsplit('/', 1)[-1]])
            if '/releases/tags/' in url:
                result = dict(id=2 if url.endswith('v1.1.0') else 1, tag_name=url.rsplit('/', 1)[-1], prerelease=False)
            elif '/attach_files?' in url:
                result = [] if '/releases/2/' in url else assets
            elif '/releases?' in url:
                result = [dict(tag_name='build-'+COMMIT, prerelease=True), dict(tag_name='v9.0.0', prerelease=True), dict(tag_name='v1.0.0', prerelease=False)]
                if incomplete_newer:
                    result.insert(0, dict(tag_name='v1.1.0', prerelease=False))
            elif '/tags?' in url:
                result = [dict(name='v1.0.0', commit=dict(sha=tag_commit)), dict(name='v1.1.0', commit=dict(sha='b'*40))]
            else:
                raise AssertionError(url)
            return io.BytesIO(json.dumps(result).encode())
        return get, requests

    def test_gitee_default_and_explicit_commit_never_contact_github(self):
        for requested in ['', COMMIT]:
            get, requests = self.fixture()
            with tempfile.TemporaryDirectory() as temp, patch.object(release, 'get', get):
                output = Path(temp)/'bundle'
                self.assertEqual(release.download(output, 'amd64', requested, 'gitee'), COMMIT)
            self.assertTrue(requests[-1].endswith('.tar.gz'))
            self.assertFalse(any('/build-' in url for url in requests))

    def test_gitee_rejects_index_identity_digest_and_incomplete_architectures(self):
        for change in [lambda i, a: i.update(commit='b'*40),
                       lambda i, a: i['artifacts']['amd64'].update(sha256='0'*64),
                       lambda i, a: a.pop(2),
                       lambda i, a: a[0].update(browser_download_url='https://example.com/package')]:
            get, _ = self.fixture(change)
            with tempfile.TemporaryDirectory() as temp, patch.object(release, 'get', get), self.assertRaises(ValueError):
                release.download(Path(temp)/'bundle', 'amd64', COMMIT, 'gitee')

    def test_gitee_skips_incomplete_newer_formal_release(self):
        get, _ = self.fixture(incomplete_newer=True)
        with patch.object(release, 'get', get):
            self.assertEqual(release.gitee_asset('amd64', '')[0], COMMIT)

    def test_gitee_accepts_manual_packages_without_index(self):
        for arch in ('amd64', 'arm64'):
            get, requests = self.fixture(without_index=True)
            with tempfile.TemporaryDirectory() as temp, patch.object(release, 'get', get):
                output = Path(temp) / 'bundle'
                self.assertEqual(release.download(output, arch, '', 'gitee'), COMMIT)
            self.assertTrue(requests[-1].endswith(f'elysian-linux-{arch}.tar.gz'))
            self.assertFalse(any(url.endswith('release-index.json') for url in requests))

    def test_manual_packages_reject_incomplete_or_corrupt_files(self):
        for change in [lambda i, a: a.pop(2),
                       lambda i, a: a.pop(3),
                       lambda i, a: a[1].update(size=94),
                       lambda i, a: i['artifacts']['amd64'].update(sha256='0'*64),
                       lambda i, a: i['artifacts']['arm64'].update(name='elysian-linux-amd64.tar.gz'),
                       lambda i, a: a[0].update(browser_download_url='https://example.com/package')]:
            get, _ = self.fixture(change, without_index=True)
            with tempfile.TemporaryDirectory() as temp, patch.object(release, 'get', get), self.assertRaises(ValueError):
                release.download(Path(temp)/'bundle', 'amd64', COMMIT, 'gitee')

    def test_manual_package_must_match_commit_inside_archive(self):
        get, _ = self.fixture(tag_commit='b'*40, without_index=True)
        with tempfile.TemporaryDirectory() as temp, patch.object(release, 'get', get), self.assertRaisesRegex(ValueError, '安装包提交'):
            release.download(Path(temp)/'bundle', 'amd64', 'b'*40, 'gitee')

    def test_gitee_pinned_source_only_commit_cannot_install_older_release(self):
        get, _ = self.fixture(incomplete_newer=True)
        with patch.object(release, 'get', get), self.assertRaises(release.ReleaseNotReady):
            release.gitee_asset('amd64', 'b'*40)

    def test_gitee_exact_sha_does_not_accept_retargeted_tag(self):
        get, _ = self.fixture(tag_commit='b'*40)
        with patch.object(release, 'get', get), self.assertRaises(ValueError):
            release.gitee_asset('amd64', COMMIT)

    def test_gitee_rejects_foreign_and_insecure_redirects(self):
        handler = release.GiteeRedirect()
        request = urllib.request.Request('https://gitee.com/attachment')
        for url in ['http://gitee.com/a', 'https://example.com/a', 'https://gitee.com.evil/a', 'https://gitee.com:444/a']:
            with self.assertRaises(ValueError):
                handler.redirect_request(request, None, 302, '', {}, url)


if __name__ == '__main__':
    unittest.main()
