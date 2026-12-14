"""在断网 Linux 容器里用全新 HOME 依次运行空白和合成数据实验。"""
import datetime
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

SIZES = {'harness': 4096, 'metrics': 10080, 'logs': 16384, 'firewall': 2048}


def populate(home):
    now = datetime.datetime.now(datetime.timezone.utc)
    anchor = int(now.timestamp() // 60) * 60000
    for name, count in SIZES.items():
        db, = home.rglob(name + '.sqlite')
        with sqlite3.connect(db) as c:
            indexes = range(count)
            if name == 'metrics':
                c.executemany('INSERT OR REPLACE INTO samples_1m VALUES (?,12.5,28.5,10,6,4,8,2,6)',
                              ((anchor - i * 60000,) for i in indexes))
            elif name == 'logs':
                c.executemany("INSERT INTO runtime_logs(at,level,source,message,bytes) VALUES (?,'info','fixture',?,256)",
                              (((now - datetime.timedelta(seconds=count-i)).isoformat(), 'bench ' + 'x'*250)
                               for i in indexes))
            elif name == 'firewall':
                c.executemany('INSERT INTO rule_touches VALUES (?,?)',
                              ((f'bench-{i}', now.isoformat()) for i in indexes))
            else:
                c.executemany("INSERT INTO tasks(id,request_id,input,document) VALUES (?,?,?,?)",
                              ((f'bench-{i}', f'req-{i}', '{}', json.dumps({'id': f'bench-{i}', 'text': 'x'*1024}))
                               for i in indexes))
        c.close()


def memory(pid):
    proc = Path('/proc') / str(pid)
    values = {line.split(':')[0]: int(line.split()[1])*1024 for line in
              (proc / 'smaps_rollup').read_text().splitlines()[1:] if ':' in line}
    result = {name: values[name] for name in ['Rss', 'Pss', 'Anonymous', 'AnonHugePages', 'Swap']}
    mappings = re.split(r'(?m)^(?=[0-9a-f]+-[0-9a-f]+ )', (proc / 'smaps').read_text())
    anon = [entry for entry in mappings if entry and entry.splitlines()[0].split()[4] == '0']
    result['MappingCount'] = len(anon)
    for metric in ['Size', 'Rss']:
        result['Mapping'+metric] = sum(int(re.search(r'(?m)^'+metric+r':\s+(\d+)', entry)[1])
                                       for entry in anon) * 1024
    return result


def run(program, home, data):
    env = dict(os.environ, HOME=str(home), ELYSIAN_BARE_METAL='1', ELYSIAN_AUTH_DEV='0',
               ELYSIAN_DOCKER_SOCKET=str(home/'absent'), ELYSIAN_SQLITE_PROBE='1')
    with (home/'stderr').open('w') as log:
        p = subprocess.Popen([program], env=env, text=True, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log)
    try:
        client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        for _ in range(200):
            if p.poll() is not None:
                raise RuntimeError('panel stopped')
            try:
                with client.open('http://127.0.0.1:48100/api/health', timeout=3):
                    break
            except OSError:
                time.sleep(.1)
        else:
            raise TimeoutError()
        for name, pause in [('initial', 0), ('idle', 30), ('typical', 0), ('after-typical', 0),
                            ('repeat', 0), ('after-repeat', 0), ('history', 0), ('after-history', 0),
                            ('retained-30s', 30), ('retained-120s', 90)]:
            time.sleep(pause)
            print(name, file=p.stdin, flush=True)
            line = next(s for s in p.stdout if s.startswith('SQLITE_PROBE '))
            report = json.loads(line.split(' ', 1)[1])
            assert report['Stage'] == name and set(report['DBs']) == set(SIZES)
            assert report['Highwater'] >= report['Used'] > 0
            print(json.dumps(dict(report, dataset=data, linux=memory(p.pid))), flush=True)
    except Exception:
        print((home/'stderr').read_text().splitlines()[-8:][-1:], file=sys.stderr)
        raise
    finally:
        p.terminate()
        p.wait(timeout=15)


if __name__ == '__main__':
    if not Path('/.dockerenv').exists() or any(int(p.read_text(), 16) & 1 for p in Path('/sys/class/net').glob('*/flags') if p.parent.name != 'lo'):
        raise SystemExit('请使用一次性 --network none 容器')
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        panel = work / 'diag'
        shutil.copy(sys.argv[1], panel)
        run(panel, work, 'empty')
        populate(work)
        run(panel, work, 'synthetic')
