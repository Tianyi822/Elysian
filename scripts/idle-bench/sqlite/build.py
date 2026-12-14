"""只在一次性源码快照上构建，原始模块、模块缓存及正式构建均不注入探针。"""
import argparse
import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path


def build(source, output, commit):
    module = source / 'apps/server-go'
    driver = Path(subprocess.check_output(['go', 'list', '-mod=readonly', '-f', '{{.Dir}}', 'modernc.org/sqlite'],
                                          cwd=module, text=True).strip())
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        # Go 不允许 overlay 改写模块缓存。只在临时 modfile 中指向驱动副本。
        local = root / 'driver'
        shutil.copytree(driver, local)
        modfile = root / 'probe.mod'
        shutil.copy(module / 'go.mod', modfile)
        shutil.copy(module / 'go.sum', root / 'probe.sum')
        subprocess.run(['go', 'mod', 'edit', f'-modfile={modfile}', f'-replace=modernc.org/sqlite={local}'],
                       cwd=module, check=True)
        files = {str(local / 'panel_probe.go'): str(Path(__file__).with_name('status.go').resolve())}
        for name, path, handle in [
            ('harness', 'agent/harness/sessionstore/sqlite/store.go', 's.db'),
            ('metrics', 'metrics/store.go', 'db'),
            ('logs', 'logs/store.go', 'db'),
            ('firewall', 'firewall/ruletimes.go', 'db'),
        ]:
            original = module / 'internal' / path
            patched = root / f'{name}.go'
            hook = f'{handle}.SetMaxOpenConns(1)'
            code = original.read_text()
            assert code.count(hook) == code.count('_ "modernc.org/sqlite"') == 1
            code = code.replace('_ "modernc.org/sqlite"', 'probe "modernc.org/sqlite"')
            patched.write_text(code.replace(hook, hook + f'\n\tprobe.TrackPanelDB("{name}", {handle})'))
            files[str(original)] = str(patched)
        overlay = root / 'diagnose.json'
        overlay.write_text(json.dumps({'Replace': files}))
        subprocess.run(['bash', source / 'scripts/build-release.sh', '--go-only', source, output, commit],
                       env=dict(os.environ, GOFLAGS=f'-trimpath -p=2 -overlay={overlay} -modfile={modfile}'),
                       check=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('source', type=Path)
    parser.add_argument('output', type=Path)
    parser.add_argument('commit')
    args = parser.parse_args()
    build(args.source.resolve(), args.output.resolve(), args.commit)
