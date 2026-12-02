#!/bin/sh
# Requires OpenSSH, iproute2 and UFW in a disposable Debian container without networking.
set -eu
test -e /.dockerenv
test "$(id -u)" = 0
test -x /usr/sbin/sshd
export TZ=UTC LC_ALL=C

root=$(mktemp -d)
panel_pid=
ssh_pid=
occupy_pid=
phase=setup
cleanup() {
  code=$?
  trap - EXIT
  if [ -n "$ssh_pid" ]; then kill "$ssh_pid" 2>/dev/null || true; fi
  if [ -n "$occupy_pid" ]; then kill "$occupy_pid" 2>/dev/null || true; fi
  if [ -n "$panel_pid" ]; then
    kill "$panel_pid" 2>/dev/null || true
    wait "$panel_pid" 2>/dev/null || true
  fi
  if [ "$code" != 0 ]; then
    printf 'SSH validation failed after %s\n' "$phase" >&2
    cat "$root/panel.log" >&2
    if [ -r "$root/logs/sshd.log" ]; then tail -20 "$root/logs/sshd.log" >&2; fi
  fi
  rm -rf -- "$root"
  exit "$code"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

umask 077
mkdir "$root/config" "$root/state" "$root/logs"
epoch=2026-10-02T06:00:00.000Z
now=$(date +%s)000
printf '{"version":1,"username":"fixture","passwordHash":"unused","passwordChangedAt":"%s"}\n' "$epoch" >"$root/config/panel-credentials.json"
printf '{"version":1,"sessions":[{"id":"ssh-fixture","createdAt":%s,"lastUsedAt":%s,"pwdEpoch":"%s"}]}\n' \
  "$now" "$now" "$epoch" >"$root/state/panel-sessions.json"
printf '%s\n' "$epoch" > "$root/state/ssh-changed-at"
printf '%s\n' "$epoch" > "$root/state/ssh-root-password-reset-at"

panel=http://127.0.0.1:58120
ELYSIAN_DOCKER=1 ELYSIAN_DOCKER_SOCKET="$root/absent-docker.sock" ELYSIAN_CADDY_SOCKET="$root/absent-caddy.sock" \
  /elysian-candidate "$root" 58120 58121 >"$root/panel.log" 2>&1 &
panel_pid=$!
curl -fs --retry 4 --retry-connrefused --max-time 2 "$panel/api/health" >/dev/null

count=0
request() {
  expected=$1
  method=$2
  route=$3
  shift 3
  phase="HTTP $((count + 1)) $method $route"
  actual=$(curl -sS -o "$root/reply.json" -w '%{http_code}' --max-time 30 -X "$method" \
    --cookie elysian_session=ssh-fixture "$@" "$panel/api/security/ssh/$route")
  if [ "$actual" != "$expected" ]; then
    printf 'Check %s: %s %s returned %s, expected %s\n' "$((count + 1))" "$method" "$route" "$actual" "$expected" >&2
    head -c 2000 "$root/reply.json" >&2
    exit 1
  fi
  count=$((count + 1))
}
contains() {
  grep -Fq -- "$1" "$root/reply.json" || {
    printf 'Expected %s in response\n' "$1" >&2
    head -c 2000 "$root/reply.json" >&2
    exit 1
  }
}

request 401 GET overview -H 'Cookie:'
request 200 GET overview
contains '"status":"stopped"'
contains '"runtimeMode":"docker"'
contains '"status":"unavailable"'
contains "\"changedAt\":\"$epoch\""
request 200 GET login-records
contains '"records":[]'
request 403 PUT auth-methods -H 'Origin: http://untrusted.invalid' --data '{'
request 404 GET other

ssh_port=58230
cat > /etc/ssh/sshd_config <<EOF
Port $ssh_port
ListenAddress 127.0.0.1
PidFile /run/sshd.pid
PasswordAuthentication no
KbdInteractiveAuthentication yes
PubkeyAuthentication yes
UsePAM yes
PermitRootLogin no
LogLevel VERBOSE
Match User root
    PermitRootLogin forced-commands-only
EOF
mkdir -p /run/sshd
ssh-keygen -A
ssh-keygen -q -t ed25519 -C 'elysian-deployment' -N '' -f "$root/login-key"
key=$(cat "$root/login-key.pub")
fingerprint=$(ssh-keygen -lf "$root/login-key.pub" | cut -d' ' -f2)
for name in ely-ssh-fixture ely-ssh-second; do
  useradd -m -p '*' -s /bin/bash "$name"
  home=$(getent passwd "$name" | cut -d: -f6)
  install -d -m 0700 -o "$name" -g "$name" "$home/.ssh"
  printf '# ignored comment\n%s\n' "$key" > "$home/.ssh/authorized_keys"
  if [ "$name" = ely-ssh-fixture ]; then printf 'invalid-key-line\n' >> "$home/.ssh/authorized_keys"; fi
  chown "$name:$name" "$home/.ssh/authorized_keys"
done
useradd -m -p '*' -s /sbin/nologin ely-ssh-blocked
install -d -m 0700 /root/.ssh
printf 'invalid-key-line\n%s\n' "$key" >/root/.ssh/authorized_keys

request 200 GET settings
contains '"port":58230'
contains '"passwordAuthEnabled":true'
contains '"keyAuthEnabled":true'
request 200 GET root-auth
contains '"policy":"forced-commands-only"'
contains "\"passwordResetAt\":\"$epoch\""
contains "\"fingerprint\":\"$fingerprint\""
if grep -qE 'privateKey|PRIVATE KEY' "$root/reply.json"; then exit 1; fi
request 200 GET key-accounts
contains '"id":"ely-ssh-fixture"'
contains '"id":"ely-ssh-second"'
if grep -Eq '"id":"(root|ely-ssh-blocked)"' "$root/reply.json"; then exit 1; fi
request 200 GET keys
contains '"ignoredInvalidLines":1'
contains '"name":"deployment"'
contains "\"fingerprint\":\"$fingerprint\""
contains '"algorithm":"ssh-ed25519 256"'
test "$(grep -o '"id":"sshkey-[a-f0-9]*"' "$root/reply.json" | sort -u | wc -l)" -eq 2
if grep -qE 'privateKey|PRIVATE KEY' "$root/reply.json"; then exit 1; fi
cp "$root/reply.json" "$root/key-list.json"
request 200 GET keys
cmp "$root/key-list.json" "$root/reply.json"

printf '%s fixture sshd[90]: Failed publickey for invalid user other-user from 192.0.2.90 port 51001 ssh2\n' \
  "$(date '+%b %e %T')" >>"$root/logs/sshd.log"
printf '%s fixture sshd-session[91]: Accepted keyboard-interactive/pam for another-user from 2001:db8::42 port 51002 ssh2\n' \
  "$(date -u '+%Y-%m-%dT%H:%M:%SZ')" >>"$root/logs/sshd.log"
awk -v stamp="$(date -u -d '1 minute ago' '+%Y-%m-%dT%H:%M:%SZ')" \
  'BEGIN { for(i=1; i<=2100; i++) printf "%s fixture sshd[92]: Failed password for fixture-%04d from 192.0.2.91 port 51003 ssh2\n", stamp, i }' \
  >>"$root/logs/sshd.log"
/usr/sbin/sshd -f /etc/ssh/sshd_config -E "$root/logs/sshd.log"
ssh_pid=$(cat /run/sshd.pid)
ssh -q -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o IdentitiesOnly=yes \
  -p "$ssh_port" -i "$root/login-key" ely-ssh-fixture@127.0.0.1 'printf healthy' >"$root/ssh.out"
test "$(cat "$root/ssh.out")" = healthy
sleep 5
request 200 GET overview
contains '"enabled":true'
contains '"status":"running"'
contains '"status":"ready"'
contains '"last7Days":{"failed":2101,"succeeded":2}'
request 200 GET login-records
test "$(grep -o '"result":' "$root/reply.json" | wc -l)" -eq 2000
contains '"user":"ely-ssh-fixture"'
contains '"result":"succeeded"'
cp "$root/reply.json" "$root/login-list.json"

origin='Origin: http://127.0.0.1:58120'
json='Content-Type: application/json'
request 400 POST root-password -H "$origin" -H "$json" --data '{"password":"weak"}'
contains '密码强度不足'
request 400 POST root-password -H "$origin" -H "$json" --data '{"password":"Line\nbreak99!"}'
contains '密码不能包含换行或控制字符'
request 200 POST root-password -H "$origin" -H "$json" --data '{"password":"FixtureStr0ng!99"}'
contains '"strength":"strong"'
if grep -qF 'FixtureStr0ng!99' "$root/reply.json"; then exit 1; fi
test "$(cut -d: -f2 /etc/shadow | head -1 | cut -c1)" = '$'
test "$(cat "$root/state/ssh-root-password-reset-at")" != "$epoch"

request 200 POST root-key -H "$origin" -H "$json" --data '{}'
contains '"privateKey":"-----BEGIN OPENSSH PRIVATE KEY-----'
test "$(head -1 /root/.ssh/authorized_keys | cut -d' ' -f3)" = 'elysian-root'
test "$(head -1 /root/.ssh/authorized_keys.bak)" = 'invalid-key-line'
request 200 POST root-key -H "$origin" -H "$json" --data '{}'
if cmp -s /root/.ssh/authorized_keys.bak /root/.ssh/authorized_keys; then exit 1; fi
grep -Fxq -- "$key" /root/.ssh/authorized_keys
request 200 GET root-auth
if grep -qE 'privateKey|PRIVATE KEY' "$root/reply.json"; then exit 1; fi

request 400 POST keys -H "$origin" -H "$json" --data '{"name":"blocked","userId":"ely-ssh-blocked"}'
contains '归属账号不存在'
request 400 POST keys -H "$origin" -H "$json" --data '{"name":"deployment","userId":"ely-ssh-second"}'
contains '密钥名称已存在'
useradd -m -p '*' -s /bin/bash ely-ssh-new
home=$(getent passwd ely-ssh-new | cut -d: -f6)
request 200 POST keys -H "$origin" -H "$json" --data '{"name":"迁移联调","userId":"ely-ssh-new"}'
contains '"privateKey":"-----BEGIN OPENSSH PRIVATE KEY-----'
contains '"userId":"ely-ssh-new"'
id=$(grep -o '"id":"sshkey-[a-f0-9]*"' "$root/reply.json" | cut -d'"' -f4)
test -n "$id"
test "$(stat -c '%a %U %G' "$home/.ssh")" = '700 ely-ssh-new ely-ssh-new'
test "$(stat -c '%a %U %G' "$home/.ssh/authorized_keys")" = '600 ely-ssh-new ely-ssh-new'
request 200 GET keys
contains '"name":"迁移联调"'
if grep -qE 'privateKey|PRIVATE KEY' "$root/reply.json"; then exit 1; fi
request 200 DELETE "keys/$id" -H "$origin"
contains '"ok":true'
test ! -s "$home/.ssh/authorized_keys"
grep -q 'elysian-迁移联调' "$home/.ssh/authorized_keys.bak"
request 400 DELETE "keys/$id" -H "$origin"
contains '未找到登录密钥'
test -z "$(find "$root/tmp" -maxdepth 1 -name 'ssh-keygen-*' -print)"

mkdir -p /etc/ssh/fixture-config
printf '\nInclude /etc/ssh/fixture-config/*.conf\n' >> /etc/ssh/sshd_config
printf '    AuthorizedKeysFile .ssh/elsewhere\n' > /etc/ssh/fixture-config/overrides.conf
request 400 POST keys -H "$origin" -H "$json" --data '{"name":"rejected","userId":"ely-ssh-new"}'
contains 'Match 条件覆盖了 AuthorizedKeysFile'
test ! -s "$home/.ssh/authorized_keys"
rm /etc/ssh/fixture-config/overrides.conf

cp /etc/ssh/sshd_config "$root/match-config"
request 400 PUT root-login-policy -H "$origin" -H "$json" --data '{"policy":"prohibit-password"}'
contains 'Match 条件覆盖了 PermitRootLogin'
cmp "$root/match-config" /etc/ssh/sshd_config
sed -i '/^Match /,$d' /etc/ssh/sshd_config
chmod 0640 /etc/ssh/sshd_config
request 200 PUT root-login-policy -H "$origin" -H "$json" --data '{"policy":"prohibit-password"}'
contains '"policy":"prohibit-password"'
test "$(stat -c '%a %U %G' /etc/ssh/sshd_config)" = '640 root root'
grep -q '^PermitRootLogin no$' /etc/ssh/sshd_config.bak
request 200 PUT auth-methods -H "$origin" -H "$json" --data '{"passwordAuthEnabled":false,"keyAuthEnabled":true}'
contains '"passwordAuthEnabled":false'
contains '"keyAuthEnabled":true'
grep -q '^KbdInteractiveAuthentication no$' /etc/ssh/sshd_config
request 200 PUT auth-methods -H "$origin" -H "$json" --data '{"passwordAuthEnabled":true,"keyAuthEnabled":true}'
contains '"passwordAuthEnabled":true'
grep -q '^KbdInteractiveAuthentication no$' /etc/ssh/sshd_config

request 400 PUT port -H "$origin" -H "$json" --data '{"port":null}'
contains 'SSH 端口需为 1-65535 的整数'
request 400 PUT port -H "$origin" -H "$json" --data '{"port":[true]}'
contains '端口请求体无效'
request 400 PUT port -H "$origin" -H "$json" --data '{"port":"58121"}'
contains '面板后端端口不能对外开放'
request 200 PUT port -H "$origin" -H "$json" --data '{"port":"58231"}'
contains '"port":58231'
contains '"state":"skipped"'
contains '防火墙未启用'

cp /etc/ssh/sshd_config "$root/steady-config"
python3 - "$root/occupied" <<'PY' &
import socket
import sys
import time
with socket.socket() as listener:
    listener.bind(("127.0.0.1", 58232))
    listener.listen()
    with open(sys.argv[1], "w") as file:
        file.write("ready")
    time.sleep(60)
PY
occupy_pid=$!
attempts=0
until [ -s "$root/occupied" ]; do
  kill -0 "$occupy_pid"
  attempts=$((attempts + 1))
  test "$attempts" -le 40
  sleep 0.05
done
request 500 PUT port -H "$origin" -H "$json" --data '{"port":58232}'
contains '已恢复 SSH 原配置和服务状态'
cmp "$root/steady-config" /etc/ssh/sshd_config
test -z "$(find /etc/ssh -maxdepth 1 -name '.elysian-*.conf' -print)"
kill "$occupy_pid"
occupy_pid=
ssh_pid=$(cat /run/sshd.pid)
phase='public-key login after occupied-port rollback'
ssh -o LogLevel=ERROR -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o IdentitiesOnly=yes -p 58231 -i "$root/login-key" ely-ssh-fixture@127.0.0.1 'printf restored' >"$root/ssh.out"
test "$(cat "$root/ssh.out")" = restored
request 200 GET login-records
cp "$root/reply.json" "$root/login-list.json"
request 200 PUT service-enabled -H "$origin" -H "$json" --data '{"enabled":false}'
contains '"status":"stopped"'
test "$(cat "$root/state/ssh-changed-at")" != "$epoch"
ssh_pid=
attempts=0
while [ -s /run/sshd.pid ]; do
  attempts=$((attempts + 1))
  test "$attempts" -le 40
  sleep 0.05
done
request 200 GET overview
contains '"status":"stopped"'
request 200 GET login-records
cmp "$root/login-list.json" "$root/reply.json"
request 200 PUT service-enabled -H "$origin" -H "$json" --data '{"enabled":true}'
contains '"status":"running"'
ssh_pid=$(cat /run/sshd.pid)
request 200 PUT service-enabled -H "$origin" -H "$json" --data '{"enabled":false}'
contains '"status":"stopped"'
ssh_pid=

phase='enable isolated UFW'
ufw --force enable >/dev/null
ufw limit 58231/tcp >/dev/null
ufw deny 58233/tcp >/dev/null
request 200 PUT port -H "$origin" -H "$json" --data '{"port":58231}'
contains '防火墙已有该端口的入站放行规则'
request 400 PUT port -H "$origin" -H "$json" --data '{"port":58233}'
contains '存在入站拒绝规则'
cmp "$root/steady-config" /etc/ssh/sshd_config
request 200 PUT port -H "$origin" -H "$json" --data '{"port":58234}'
contains '"state":"opened"'
contains '"detail":null'
ufw show added | grep -q '58234/tcp'
ufw show added | grep -q '58231/tcp'
ufw disable >/dev/null

curl -fsS --cookie elysian_session=ssh-fixture "$panel/api/logs/operation?limit=100" >"$root/reply.json"
contains '重置 Root 密码'
contains '创建登录密钥'
contains '修改 SSH 监听端口'
if grep -qE 'FixtureStr0ng!99|privateKey|PRIVATE KEY|ssh-ed25519 AAAA' "$root/reply.json"; then exit 1; fi
if [ -x /elysian-ssh-worker-test ]; then
  usermod -c 'ssh-fixture-note' ely-ssh-fixture
  ELYSIAN_TEST_SSH_FIXTURE=1 ELYSIAN_TEST_CANDIDATE=/elysian-candidate \
    /elysian-ssh-worker-test --ignored --exact chat_worker::candidate_worker_replays_frozen_security_tools
fi

printf '%s SSH HTTP checks passed with OpenSSH on Linux %s\n' "$count" "$(uname -m)"
