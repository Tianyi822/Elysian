#!/bin/sh
# Runs inside a disposable, disconnected Debian container with the candidate mounted read-only.
set -eu
test -e /.dockerenv
test "$(id -u)" = 0

root=$(mktemp -d)
port=58120
host="http://127.0.0.1:$port"
cookie=elysian_session=accounts-fixture
users=/api/security/users
epoch=2026-10-02T06:00:00.000Z
name=elysian-fixture
key_name=elysian-key-fixture
password=Fixture:Only-920
next_password=Fixture:Changed-931
pid=

cleanup() {
  code=$?
  trap - EXIT
  if [ -n "$pid" ]; then
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
  if [ "$code" != 0 ]; then
    cat "$root/panel.log" >&2
  fi
  rm -rf -- "$root"
  exit "$code"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

umask 077
mkdir "$root/config" "$root/state"
now=$(date +%s)000
printf '{"version":1,"username":"fixture","passwordHash":"unused","passwordChangedAt":"%s"}\n' "$epoch" >"$root/config/panel-credentials.json"
printf '{"version":1,"sessions":[{"id":"accounts-fixture","createdAt":%s,"lastUsedAt":%s,"pwdEpoch":"%s"}]}\n' \
  "$now" "$now" "$epoch" >"$root/state/panel-sessions.json"
ELYSIAN_DOCKER=1 ELYSIAN_DOCKER_SOCKET="$root/absent-docker.sock" ELYSIAN_CADDY_SOCKET="$root/absent-caddy.sock" \
  /elysian-candidate "$root" "$port" 58121 >"$root/panel.log" 2>&1 &
pid=$!
curl -fs --retry 4 --retry-connrefused --max-time 2 "$host/api/health" >/dev/null

calls=0
request() {
  expected=$1
  method=$2
  endpoint=$3
  shift 3
  actual=$(curl -sS -o "$root/reply.json" -w '%{http_code}' --max-time 30 -X "$method" \
    --cookie "$cookie" "$@" "$host$endpoint")
  if [ "$actual" != "$expected" ]; then
    printf 'Check %s: %s %s returned %s, expected %s\n' "$((calls + 1))" "$method" "$endpoint" "$actual" "$expected" >&2
    cat "$root/reply.json" >&2
    exit 1
  fi
  calls=$((calls + 1))
}
write() {
  request "$1" "$2" "$3" -H "Origin: $host" -H 'Content-Type: application/json' --data "${4-}"
}
contains() {
  if ! grep -Fq -- "$1" "$root/reply.json"; then
    printf 'Expected %s in response\n' "$1" >&2
    cat "$root/reply.json" >&2
    exit 1
  fi
}

test -z "$(getent group sudo | cut -d: -f4)"
request 401 GET "$users" -H 'Cookie:'
request 200 GET "$users/"
contains '"users":'
request 403 POST "$users" -H 'Origin: http://example.invalid' --data '{'
write 404 POST "$users/unknown"
write 400 POST "$users" '{"name":"#invalid","loginMethod":"none","status":"active","isAdmin":false,"note":null}'
write 400 POST "$users" '{"name":"elysian-fixture","loginMethod":"password","status":"active","isAdmin":false,"note":null}'
write 400 DELETE "$users/root"
contains '仅管理 uid 1000-60000'

body=$(printf '{"name":"%s","loginMethod":"password","status":"active","isAdmin":true,"note":"试点账号","password":"%s"}' "$name" "$password")
write 200 POST "$users/" "$body"
contains '"loginMethod":"password"'
contains '"isAdmin":true'
contains '"note":"试点账号"'
contains '"createdAt":null'
write 400 POST "$users" "$body"
contains '用户名已存在'
old_hash=$(getent shadow "$name" | cut -d: -f2)
test -n "$old_hash"
write 400 PUT "$users/$name" '{"loginMethod":"password","status":"active","isAdmin":false,"note":"不应写入"}'
contains '最后一个成员'
test "$(getent passwd "$name" | cut -d: -f5)" = '试点账号'
write 400 DELETE "$users/$name"
contains '最后一个成员'

write 200 PUT "$users/$name" "$(printf '{"loginMethod":"password","status":"disabled","isAdmin":true,"note":null,"password":"%s"}' "$next_password")"
contains '"status":"disabled"'
test "$(getent shadow "$name" | cut -d: -f8)" = 1
disabled_hash=$(getent shadow "$name" | cut -d: -f2)
case "$disabled_hash" in '!'*) ;; *) exit 1 ;; esac
test "${disabled_hash#!}" != "$old_hash"
write 400 PUT "$users/$name" '{"loginMethod":"password","status":"active","isAdmin":true,"note":null}'
contains '当前未设置可用密码'
write 200 PUT "$users/$name" "$(printf '{"loginMethod":"password","status":"active","isAdmin":true,"note":null,"password":"%s"}' "$password")"
contains '"status":"active"'
contains '"loginMethod":"password"'
test -z "$(getent shadow "$name" | cut -d: -f8)"

write 200 POST "$users" '{"name":"elysian-key-fixture","loginMethod":"key","status":"active","isAdmin":true,"note":null}'
contains '"loginMethod":"none"'
test "$(getent shadow "$key_name" | cut -d: -f2)" = '*'
home=$(getent passwd "$key_name" | cut -d: -f6)
mkdir "$root/protected-ssh"
printf 'outside account home\n' > "$root/protected-ssh/authorized_keys"
ln -s "$root/protected-ssh" "$home/.ssh"
write 500 PUT "$users/$key_name" "$(printf '{"loginMethod":"password","status":"active","isAdmin":true,"note":"不应写入","password":"%s"}' "$password")"
test "$(cat "$root/protected-ssh/authorized_keys")" = 'outside account home'
test "$(getent passwd "$key_name" | cut -d: -f5)" = ''
rm -- "$home/.ssh"
mkdir "$home/.ssh"
printf '# Existing authorized key\nssh-ed25519 fixture fixture-only\n' > "$home/.ssh/authorized_keys"
cp "$home/.ssh/authorized_keys" "$home/.ssh/authorized_keys.bak"
printf 'preserve\n' > "$home/retained.txt"
request 200 GET "$users"
contains '"loginMethod":"key"'
write 200 POST "$users/sync"
contains '"total":2'

mkdir -p "$root/state/panel-maintenance"
task=0123456789abcdef0123456789abcdef
printf '{"id":"%s","kind":"update","state":"recovery-failed","oldPorts":{"frontendPort":58120,"backendPort":58121},"newPorts":{"frontendPort":58120,"backendPort":58121}}\n' \
  "$task" > "$root/state/panel-maintenance/$task.json"
write 409 DELETE "$users/$key_name"
getent passwd "$key_name" >/dev/null
rm -- "$root/state/panel-maintenance/$task.json"

write 200 PUT "$users/$name" '{"loginMethod":"none","status":"active","isAdmin":false,"note":null}'
contains '"isAdmin":false'
contains '"loginMethod":"none"'
test "$(getent shadow "$name" | cut -d: -f2)" = '*'
write 200 DELETE "$users/$name"
write 200 POST "$users" "$body"

write 200 DELETE "$users/$key_name"
contains '"ok":true'
test -f "$home/retained.txt"
test ! -e "$home/.ssh/authorized_keys"
test ! -e "$home/.ssh/authorized_keys.bak"
if getent passwd "$key_name" >/dev/null; then exit 1; fi
write 200 POST "$users" '{"name":"elysian-key-fixture","loginMethod":"key","status":"active","isAdmin":false,"note":null}'
contains '"loginMethod":"none"'
write 200 DELETE "$users/$key_name"

request 200 GET '/api/logs/operation?limit=100'
contains '创建系统账号'
contains '修改系统账号'
contains '删除系统账号'
contains '从系统同步账号清单'
contains '账号 elysian-key-fixture'
if grep -Fq -e "$password" -e "$next_password" "$root/reply.json" "$root/panel.log"; then
  echo 'Account password appeared in logs' >&2
  exit 1
fi
printf '%s system account HTTP checks passed on %s\n' "$calls" "$(uname -m)"
