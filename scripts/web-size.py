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
             for p in root.rglob('*') if p.is_file()}
    if not html.files:
        raise ValueError('未发现入口脚本')
    print(json.dumps(dict(directory=directory, entryCount=len(html.files),
                          entryJS=sum(sizes[k] for k in html.files),
                          allJS=sum(v for k, v in sizes.items() if k.endswith('.js')),
                          allFiles=sum(sizes.values())), ensure_ascii=False))
