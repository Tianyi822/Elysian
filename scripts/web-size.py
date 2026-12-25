"""以相同 gzip 口径比较 Vite 输出。入口只统计 HTML 静态引用的 JS。"""
import gzip
import json
from html.parser import HTMLParser
from pathlib import Path
import sys


class Entry(HTMLParser):
    def __init__(self):
        super().__init__()
        self.files = set()

    def handle_starttag(self, tag, attrs):
        props = dict(attrs)
        if tag == 'script' or (tag == 'link' and props.get('rel') == 'modulepreload'):
            path = props.get('src') or props.get('href') or ''
            if path.endswith('.js'):
                self.files.add(path.lstrip('/'))


for directory in sys.argv[1:] or ['apps/web/dist']:
    root = Path(directory)
    html = Entry()
    html.feed((root / 'index.html').read_text())
    sizes = {p.relative_to(root).as_posix(): len(gzip.compress(p.read_bytes(), compresslevel=9, mtime=0))
             for p in root.rglob('*') if p.is_file() and p != root / '.vite/manifest.json'}
    if not html.files:
        raise ValueError('未发现入口脚本')
    print(json.dumps(dict(directory=directory, entryCount=len(html.files),
                          entryJS=sum(sizes[k] for k in html.files),
                          jsCount=sum(k.endswith('.js') for k in sizes),
                          allJS=sum(v for k, v in sizes.items() if k.endswith('.js')),
                          allFiles=sum(sizes.values())), ensure_ascii=False))

    # 仅在独立分析构建中启用 --manifest，发布目录不携带模块路径。
    manifest = root / '.vite/manifest.json'
    if not manifest.exists():
        continue
    chunks = json.loads(manifest.read_text())

    def dependencies(*entries):
        seen = set()
        pending = list(entries)
        while pending:
            key = pending.pop()
            if key in seen or key not in chunks:
                continue
            seen.add(key)
            pending.extend(chunks[key].get('imports', []))
        return {chunks[key]['file'] for key in seen if chunks[key]['file'].endswith('.js')}

    shell = dependencies('index.html', 'src/app/layout/AppShell.tsx', 'src/app/businessGateway.ts')
    for key in sorted(chunks):
        if not (key.startswith('src/features/') and key.endswith('Page.tsx')):
            continue
        initial = ['src/features/settings/PanelMaintenanceSettings.tsx'] if key.endswith('/SettingsPage.tsx') else []
        added = dependencies(key, *initial) - shell
        print(json.dumps(dict(route=Path(key).stem, addedJS=sum(sizes[f] for f in added),
                              addedCount=len(added), coldCount=len(shell | added), coldJS=sum(sizes[f] for f in shell | added))))
