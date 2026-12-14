"""只在一次性 Linux 容器中运行。build 使用临时源码副本，run 需要 --network none 和 NET_ADMIN。"""
import argparse
import http.cookiejar
import json
import math
import os
import re
import shutil
import statistics
import subprocess
import tempfile
import time
import urllib.request
from pathlib import Path

ROOT = Path('/opt/elysian/docker-firewall')
URL = 'http://127.0.0.1:48100'
PROBE = Path(__file__).with_name('probe.go').resolve()


def build(args):
    source = args.source.resolve()
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    store = source / 'apps/server-go/internal/agent/harness/sessionstore/sqlite'
    adapter = store / 'adapter.go'
    hook = 'func (v *view) read(ctx context.Context, op string, fn func(context.Context) error) error {'
    text = adapter.read_text()
    assert text.count(hook) == 1
    with tempfile.TemporaryDirectory() as tmp:
        patched = Path(tmp) / 'adapter.go'
        patched.write_text(text.replace(hook, hook + '\n\tcountIdleQuery(op)'))
        overlay = Path(tmp) / 'overlay.json'
        files = {str(adapter): str(patched), str(store / 'idle_bench_probe.go'): str(PROBE)}
        # 容器没有 systemd，启动会跳过正式交接。仍须让主进程读完嵌入的程序，
        # 并使用实际解压的副本启动 watcher，以计入解压和映射开销。
        entry = source / 'apps/server-go/cmd/elysian/main.go'
        if (entry.parent / 'helper_embed.go').exists():
            main = Path(tmp) / 'main.go'
            main.write_text(entry.read_text().replace('func main() {', '''func main() {
            if os.Getenv("ELYSIAN_IDLE_BENCH") == "1" {
                out, err := os.OpenFile("/tmp/bench-watcher", os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0700)
                if err != nil {panic(err)}
                if err = embeddedDockerHelper().extract(out); err != nil {panic(err)}
                if err = out.Close(); err != nil {panic(err)}
            }''', 1))
            files[str(entry)] = str(main)
        overlay.write_text(json.dumps({'Replace': files}))
        subprocess.run(['bash', source / 'scripts/build-release.sh', '--go-only', source, output, args.commit],
                       check=True, env=dict(os.environ, GOFLAGS=f'-trimpath -p=3 -overlay={overlay}'))
    candidates = list((source / 'apps/server-go/internal/firewall').rglob('dockerlifecycle.go'))
    lifecycle, = candidates
    unit = re.search(r'const dockerFirewallUnit = `([^`]+)`', lifecycle.read_text())[1]
    (output / 'unit').write_text(unit)


def process(p):
    if p.poll() is not None:
        raise RuntimeError(f'基准进程提前退出 {p.returncode}')
    root = Path('/proc') / str(p.pid)
    d = {line.split(':')[0]: int(line.split()[1]) for line in
         (root / 'smaps_rollup').read_text().splitlines()[1:] if ':' in line}
    stat = (root / 'stat').read_text().split()
    return {'rss': d['Rss']/1024, 'pss': d['Pss']/1024, 'anon': d['Anonymous']/1024,
            'file': (d['Rss'] - d['Anonymous'])/1024,
            'cpuSec': (int(stat[13])+int(stat[14]))/os.sysconf('SC_CLK_TCK')}


def measure(args, root, procs):
    out = args.output.resolve()
    panel = root / 'elysian'
    shutil.copy(out / 'elysian', panel)
    env = dict(os.environ, HOME=str(root), ELYSIAN_BARE_METAL='1', ELYSIAN_AUTH_DEV='0',
               ELYSIAN_IDLE_BENCH='1', ELYSIAN_COOKIE_SECURE='0', ELYSIAN_DOCKER_SOCKET=str(root/'none'))
    log = root / 'panel.log'
    with log.open('wb') as f:
        main = subprocess.Popen([panel], env=env, stdout=f, stderr=f)
    procs.append(main)
    client = urllib.request.build_opener(urllib.request.ProxyHandler({}),
                                        urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))

    def get(path, data=None):
        req = urllib.request.Request(URL + path, data=json.dumps(data).encode() if data else None,
                                     headers={'Content-Type': 'application/json', 'Origin': URL})
        with client.open(req, timeout=5) as response:
            return response.read()

    for _ in range(100):
        try:
            get('/api/health')
            break
        except OSError:
            if main.poll() is not None:
                raise RuntimeError('启动失败 ' + log.read_text().splitlines()[-1])
            time.sleep(.1)
    password = next(l[5:] for l in log.read_text().splitlines() if l.startswith('初始密码：'))
    assert json.loads(get('/api/auth/login', {'username': 'admin', 'password': password}))['ok']
    for asset in re.findall(r'"(/assets/[^"]+\.(?:js|css))"', get('/').decode()):
        get(asset)
    ROOT.mkdir(mode=0o700, parents=True)
    shutil.copy(out / 'unit', ROOT / 'elysian-docker-firewall.service')
    helper = ROOT / 'elysian'
    shutil.copy(panel if args.legacy else Path('/tmp/bench-watcher'), helper)
    helper.chmod(0o700)
    for port in ['22/tcp', '443/tcp', '48100/tcp']:
        subprocess.run(['ufw', 'allow', port], check=True, stdout=subprocess.DEVNULL)
    conf = Path('/etc/ufw/ufw.conf')
    conf.write_text(conf.read_text().replace('ENABLED=no', 'ENABLED=yes'))
    subprocess.run([helper, 'docker-firewall-sync'], check=True)
    watchlog = root / 'watch.log'
    with watchlog.open('wb') as f:
        watcher = subprocess.Popen([helper, 'docker-firewall-watch'], stderr=f)
    procs.append(watcher)
    rows = []
    start = time.monotonic() + args.warmup
    for sec in range(0, args.duration+1, 5):
        time.sleep(max(0, start + sec - time.monotonic()))
        begin = time.monotonic()
        get('/api/platform/memory')
        ms = (time.monotonic()-begin)*1000
        if watchlog.stat().st_size:
            raise RuntimeError(watchlog.read_text()[-300:])
        last = [l for l in log.read_text().splitlines() if l.startswith('IDLE ')][-1]
        row = dict(t=sec, apiMs=ms, main=process(main), watcher=process(watcher),
                   probe=list(map(int, last.split()[1:])))
        rows.append(row)
        print(json.dumps(row), flush=True)
    delta = [b-a for a, b in zip(rows[0]['probe'], rows[-1]['probe'])]
    result = {'samples': len(rows), 'duration': args.duration, 'allocatedBytes': delta[0], 'gc': delta[2],
              'heapLiveMiB': statistics.median(r['probe'][1] for r in rows)/2**20,
              'queries': delta[3:], 'pssMiB': statistics.median(r['main']['pss']+r['watcher']['pss'] for r in rows),
              'apiP95Ms': sorted(r['apiMs'] for r in rows)[math.ceil(.95*len(rows))-1]}
    for p in ['main', 'watcher']:
        result[p] = {k: statistics.median(r[p][k] for r in rows) for k in ['rss', 'pss', 'anon', 'file']}
        result[p]['cpuPct'] = (rows[-1][p]['cpuSec']-rows[0][p]['cpuSec'])*100/args.duration
    print(json.dumps(result), flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=['build', 'run'])
    parser.add_argument('output', type=Path)
    parser.add_argument('--source', type=Path)
    parser.add_argument('--commit')
    parser.add_argument('--legacy', action='store_true')
    parser.add_argument('--warmup', type=int, default=300)
    parser.add_argument('--duration', type=int, default=600)
    args = parser.parse_args()
    if args.action == 'build':
        build(args)
    else:
        if (not Path('/.dockerenv').exists() or ROOT.exists() or Path('/var/run/docker.sock').exists()
                or any(int(f.read_text(), 16) & 1 for f in Path('/sys/class/net').glob('*/flags') if f.parent.name != 'lo')
                or Path('/run/systemd/system').exists()
                or args.warmup < 6 or args.duration < 5 or args.duration % 5):
            parser.error('需要一次性断网容器，预热至少 6 秒，采样时长为 5 秒的正整数倍')
        with tempfile.TemporaryDirectory() as temp:
            processes = []
            try:
                measure(args, Path(temp), processes)
            finally:
                for proc in reversed(processes):
                    proc.terminate()
                    proc.wait(timeout=15)
