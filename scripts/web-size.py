"""以相同 gzip 口径比较 Vite 输出。入口只统计 HTML 静态引用的 JS。"""
import argparse
import gzip
import json
from html.parser import HTMLParser
from pathlib import Path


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


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--check', action='store_true', help='要求分析清单并检查匿名入口、聊天和默认设置的 gzip 字节上限')
parser.add_argument('directories', nargs='*', default=['apps/web/dist'])
args = parser.parse_args()
budgets = {'AgentChatPage': 75_000, 'SettingsPage': 80_000}


for directory in args.directories:
    root = Path(directory)
    html = Entry()
    html.feed((root / 'index.html').read_text())
    sizes = {p.relative_to(root).as_posix(): len(gzip.compress(p.read_bytes(), compresslevel=9, mtime=0))
             for p in root.rglob('*') if p.is_file() and p != root / '.vite/manifest.json'}
    if not html.files:
        raise ValueError('未发现入口脚本')
    entry_size = sum(sizes[k] for k in html.files)
    print(json.dumps(dict(directory=directory, entryCount=len(html.files),
                          entryJS=entry_size,
                          jsCount=sum(k.endswith('.js') for k in sizes),
                          allJS=sum(v for k, v in sizes.items() if k.endswith('.js')),
                          allFiles=sum(sizes.values())), ensure_ascii=False))

    # 仅在独立分析构建中启用 --manifest，发布目录不携带模块路径。
    manifest = root / '.vite/manifest.json'
    if not manifest.exists():
        if args.check:
            raise SystemExit('检查体积需要使用 --manifest 生成独立分析构建')
        continue
    chunks = json.loads(manifest.read_text())

    def dependencies(*entries):
        seen = set()
        pending = list(entries)
        while pending:
            key = pending.pop()
            if key in seen:
                continue
            if key not in chunks:
                if args.check:
                    raise SystemExit(f'清单缺少静态依赖或入口 {key}')
                continue
            seen.add(key)
            pending.extend(chunks[key].get('imports', []))
        return {chunks[key]['file'] for key in seen if chunks[key]['file'].endswith('.js')}

    shell = dependencies('index.html', 'src/app/layout/AppShell.tsx', 'src/app/businessGateway.ts')
    route_sizes = {}
    for key in sorted(chunks):
        if not (key.startswith('src/features/') and key.endswith('Page.tsx')):
            continue
        initial = ['src/features/settings/PanelMaintenanceSettings.tsx'] if key.endswith('/SettingsPage.tsx') else []
        added = dependencies(key, *initial) - shell
        route = Path(key).stem
        route_sizes[route] = sum(sizes[f] for f in added)
        print(json.dumps(dict(route=route, addedJS=route_sizes[route],
                              addedCount=len(added), coldCount=len(shell | added), coldJS=sum(sizes[f] for f in shell | added))))

    if args.check:
        if entry_size > 215_000:
            raise SystemExit(f'匿名入口 gzip {entry_size} 字节，超过 215000 字节')
        for route, limit in budgets.items():
            if route not in route_sizes:
                raise SystemExit(f'清单缺少路由 {route}')
            if route_sizes[route] > limit:
                raise SystemExit(f'{route} 新增 gzip {route_sizes[route]} 字节，超过 {limit} 字节')
