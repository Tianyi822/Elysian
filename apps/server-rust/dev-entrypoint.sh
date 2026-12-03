#!/bin/sh
set -eu

state=/var/lib/elysian
keys="$state/ssh/host-keys"
mkdir -p "$state/config" "$state/data" "$state/logs" "$state/state" "$state/tmp" "$state/backups" "$keys" /run/sshd
ln -sfn "$state" /root/.Elysian

for key in /etc/ssh/ssh_host_*; do
    name=${key##*/}
    if [ ! -e "$keys/$name" ]; then
        cp -p "$key" "$keys/$name"
    fi
    ln -sfn "$keys/$name" "$key"
done
/usr/sbin/sshd -E "$state/logs/sshd.log" || printf '%s\n' '开发 SSH 启动失败，详见 sshd.log' >&2
exec /usr/local/bin/elysian "$@"
