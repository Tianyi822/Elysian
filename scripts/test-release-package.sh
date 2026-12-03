#!/usr/bin/env bash
# CI 的真实安装包冒烟。仅在隔离 Linux 环境中启用已安装服务探测。
set -euo pipefail
bundle="$(cd "$1" && pwd -P)"
arch="${2:-$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["arch"])' "$bundle/release.json")}"
runtime="${3:-}"
tag="${4:-}"
commit="$(python3 -B "$bundle/scripts/release-download.py" verify "$bundle" "$arch")"
"$bundle/elysian" release-info | python3 -c '
import json, sys
info = json.load(sys.stdin)
commit, arch, runtime, tag = sys.argv[1:]
if (info.get("commit"), info.get("os"), info.get("arch")) != (commit, "linux", arch):
    sys.exit("面板内嵌提交、平台或架构与发布清单不符")
if runtime and info.get("runtime", "go") != runtime:
    sys.exit("面板运行时与发布目标不符")
if runtime == "rust" and tag and info.get("releaseTag") != tag:
    sys.exit("面板内嵌发布标签与目标不符")
' "$commit" "$arch" "$runtime" "$tag"
"$bundle/platform-helper" socket /run/caddy/admin.sock >/dev/null

# 固定用预编译分支；Go/Bun 准备入口被替换为失败哨兵，防止服务器隐式回退源码构建。
(
  test_install="$(mktemp -d "${TMPDIR:-/tmp}/elysian-install-package.XXXXXXXX")"
  BUILD_DIR=
  panel_pid=
  cleanup() {
    if [ -n "$panel_pid" ]; then
      kill -TERM "$panel_pid" 2>/dev/null || true
      wait "$panel_pid" 2>/dev/null || true
    fi
    rm -rf -- "$test_install"
    if [ -n "$BUILD_DIR" ]; then rm -rf -- "$BUILD_DIR"; fi
  }
  trap cleanup EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  source "$bundle/scripts/install.sh"
  install_go() { exit 91; }
  install_bun() { exit 92; }
  bun() { exit 93; }
  detect_arch
  [ "$GO_ARCH" = "$arch" ]
  prepare_release
  platform_helper socket /run/caddy/admin.sock
  INSTALL_ROOT="$test_install/opt"
  STATE_DIR="$test_install/state"
  INSTALL_STAMP=smoke
  PANEL_BIN="$test_install/elysian"
  CLI_BIN="$test_install/ely"
  install_binary
  commit_cli_registration
  [ "$(readlink "$CLI_BIN")" = "$INSTALL_ROOT/current/elysian" ]
  version="$("$CLI_BIN" --version)"
  [[ "$version" == *"$commit"* ]]
  [ -r "$INSTALL_ROOT/current/scripts/uninstall.sh" ]
  python3 -B "$INSTALL_ROOT/current/scripts/release-download.py" verify "$INSTALL_ROOT/current" "$GO_ARCH" "$commit"
  (
    installed_root="$INSTALL_ROOT"
    source "$INSTALL_ROOT/current/scripts/uninstall.sh"
    INSTALL_ROOT="$installed_root"
    SCRIPT_DIR="$test_install/no-source-scripts"
    uninstall_platform_helper socket /run/caddy/admin.sock
  )
  if [ "${ELYSIAN_PACKAGE_SMOKE_SERVE:-0}" = 1 ]; then
    HOME="$STATE_DIR" ELYSIAN_DOCKER=0 ELYSIAN_BARE_METAL=1 ELYSIAN_AUTH_DEV=0 ELYSIAN_COOKIE_SECURE=0 \
      ELYSIAN_DOCKER_SOCKET="$test_install/missing-docker.sock" \
      ELYSIAN_CADDY_SOCKET="$test_install/missing-caddy.sock" \
      "$PANEL_BIN" >"$test_install/panel.log" 2>&1 &
    panel_pid=$!
    if ! python3 - "$commit" "$FRONTEND_PORT" "$PANEL_PORT" "$runtime" "$test_install/panel.log" <<'PY'
from html.parser import HTMLParser
from http.cookiejar import CookieJar
import json
from pathlib import Path
import sys
import time
from urllib.error import HTTPError
from urllib.request import HTTPCookieProcessor, ProxyHandler, Request, build_opener

commit, public_port, private_port, runtime, log = sys.argv[1:]
public = f'http://127.0.0.1:{public_port}'
private = f'http://127.0.0.1:{private_port}'
client = build_opener(ProxyHandler({}), HTTPCookieProcessor(CookieJar()))

def fetch(url):
    with client.open(url, timeout=2) as response:
        return response.headers.get_content_type(), response.read()

deadline = time.monotonic() + 12
while True:
    try:
        public_health = json.loads(fetch(public + '/api/health')[1])
        private_health = json.loads(fetch(private + '/api/health')[1])
        break
    except OSError:
        if time.monotonic() >= deadline:
            raise
        time.sleep(0.2)

assert public_health == private_health and public_health['ok'] is True, public_health
assert public_health['commit'] == commit, public_health
assert public_health['ports'] == {'frontendPort': int(public_port), 'backendPort': int(private_port)}, public_health

class Modules(HTMLParser):
    def __init__(self):
        super().__init__()
        self.entries = []

    def handle_starttag(self, tag, attributes):
        fields = dict(attributes)
        if tag == 'script' and fields.get('type') == 'module':
            self.entries.append(fields.get('src', ''))

mime, html = fetch(public + '/settings')
assert mime == 'text/html' and html == fetch(public + '/')[1]
modules = Modules()
modules.feed(html.decode())
assert modules.entries and all(path.startswith('/assets/') for path in modules.entries), modules.entries
for path in modules.entries:
    mime, body = fetch(public + path)
    assert mime in ('text/javascript', 'application/javascript') and body, (path, mime)
try:
    fetch(public + '/api/platform/memory')
except HTTPError as error:
    assert error.code == 401, error.code
else:
    raise AssertionError('未登录请求获得了受保护资源')

password = next((line.removeprefix('初始密码：') for line in Path(log).read_text().splitlines()
                 if line.startswith('初始密码：')), '')
assert password, '未找到测试安装的初始密码'
login = Request(public + '/api/auth/login',
                data=json.dumps({'username': 'admin', 'password': password}).encode(),
                headers={'Content-Type': 'application/json', 'Origin': public})
assert json.loads(fetch(login)[1])['ok'] is True
session = json.loads(fetch(public + '/api/auth/session')[1])
assert session['authenticated'] is True and session['username'] == 'admin', session
memory = json.loads(fetch(public + '/api/platform/memory')[1])
assert all(key in memory for key in ('rssMb', 'rssSource', 'systemTotalMb', 'sampledAt')), memory
if runtime == 'rust':
    assert memory['runtime'] == 'rust', memory
    assert json.loads(fetch(public + '/api/agent/execution-runtimes')[1]) == []
print('已安装面板的双入口、Web 资源、登录与运行时接口通过')
PY
    then
      sed '/^初始密码：/d' "$test_install/panel.log" >&2
      exit 1
    fi
    kill -TERM "$panel_pid"
    wait "$panel_pid"
    panel_pid=
  fi
)
