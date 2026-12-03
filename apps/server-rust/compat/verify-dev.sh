#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../../.."

scratch=$(mktemp -d /tmp/ely-dev.XXXXXXXX)
project="ely-dev-$(basename "$scratch" | cut -d. -f2 | tr '[:upper:]' '[:lower:]')"
image="$project:dev"
vite_pid=

compose() {
  docker compose -p "$project" -f "$PWD/apps/server-rust/docker-compose.dev.yml" -f - "$@" <<YAML
services:
  go:
    image: $image
    ports: !override
      - target: 48101
        host_ip: 127.0.0.1
    environment:
      ELYSIAN_AUTH_DEV: '1'
      ELYSIAN_DOCKER_MOUNT_ROOT: /srv
      ELYSIAN_DOCKER_SOCKET: /tmp/fixture-docker.sock
    volumes: !override
      - elysian_go_state:/var/lib/elysian
      - elysian_go_ssh_host_keys:/var/lib/elysian/ssh/host-keys
volumes:
  elysian_go_state:
    name: $project-state
networks:
  elysian-db-local:
    name: $project-local
  elysian-db-shared:
    name: $project-shared
YAML
}

cleanup() {
  local status=$?
  trap - EXIT
  set +e
  if [ -n "$vite_pid" ]; then kill "$vite_pid" 2>/dev/null; wait "$vite_pid" 2>/dev/null; fi
  compose down --volumes >/dev/null 2>&1
  docker network rm "$project-local" "$project-shared" >/dev/null 2>&1
  docker image rm "$image" >/dev/null 2>&1
  docker buildx rm "$project" >/dev/null 2>&1
  rm -rf -- "$scratch"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

docker buildx create --name "$project" --driver docker-container >/dev/null
docker buildx build --builder "$project" --load --tag "$image" \
  --file apps/server-rust/Dockerfile.dev .
docker network create "$project-local" >/dev/null
docker network create "$project-shared" >/dev/null

# Seed a previous backend container with the same Compose service and state volume.
docker compose -p "$project" -f - up -d <<YAML
services:
  go:
    image: $image
    entrypoint: ['/bin/sh', '-c']
    command: ['printf legacy > /var/lib/elysian/dev-marker; exec sleep infinity']
    volumes:
      - elysian_go_state:/var/lib/elysian
volumes:
  elysian_go_state:
    name: $project-state
YAML
old=$(compose ps -q go)
compose exec -T go test -f /var/lib/elysian/dev-marker
compose up -d --no-build go
test "$(compose ps -q go)" != "$old"
test "$(compose exec -T go cat /root/.Elysian/dev-marker)" = legacy
compose exec -T go elysian release-info | jq -e '.runtime == "rust" and .os == "linux"' >/dev/null
keys=$(compose exec -T go ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub)

api="http://$(compose port go 48101)"
vite_port=$(bun -e 'const server = Bun.serve({hostname:"127.0.0.1", port:0, fetch:()=>new Response()}); console.log(server.port); server.stop(true)')
panel="http://127.0.0.1:$vite_port"
(
  cd apps/web
  ELYSIAN_API_ORIGIN="$api" ELYSIAN_SMOKE_VITE_PORT="$vite_port" ELYSIAN_SMOKE_VITE_CACHE="$scratch/vite-cache" exec bun --bun -e '
    import { createServer } from "vite"
    const port = Number(process.env.ELYSIAN_SMOKE_VITE_PORT)
    const cacheDir = process.env.ELYSIAN_SMOKE_VITE_CACHE
    const server = await createServer({ cacheDir, server: {host: "127.0.0.1", port: Number(port), strictPort: true} })
    await server.listen()
  '
) > "$scratch/vite.log" 2>&1 &
vite_pid=$!

ready() {
  local url=$1 deadline=$((SECONDS + 40))
  until curl -fsS --max-time 2 "$url/api/health" 2>/dev/null | jq -e '.ok == true' >/dev/null; do
    if [ "$SECONDS" -ge "$deadline" ]; then
      compose logs --tail 30 go >&2
      tail -30 "$scratch/vite.log" >&2
      return 1
    fi
    sleep 1
  done
}

ready "$panel"
docker run --rm --network "$project-local" --entrypoint curl "$image" -fsS http://backend:48101/api/health \
  | jq -e '.ok == true' >/dev/null
curl -fsS "$panel" | grep -q '<title>Elysian</title>'
curl -fsS -c "$scratch/cookies" --header "Origin: $panel" --header 'Content-Type: application/json' \
  --data '{"username":"dev","password":"dev-elysian"}' "$panel/api/auth/login" | jq -e '.ok == true' >/dev/null
curl -fsS -b "$scratch/cookies" "$panel/api/platform/memory" | jq -e '.runtime == "rust" and .rssMb > 0' >/dev/null
curl -fsS -b "$scratch/cookies" "$panel/api/resources/history?range=5m" | jq -e 'type == "array"' >/dev/null
if curl -fsSN --max-time 4 -b "$scratch/cookies" "$panel/api/events" > "$scratch/events" 2>/dev/null; then
  :
else
  test "$?" = 28
fi
grep -q '^event: resource/sample$' "$scratch/events"

# Compose publishes a new ephemeral port on recreation. Read the new address before testing it.
compose up -d --no-build --force-recreate go
api="http://$(compose port go 48101)"
ready "$api"
curl -fsS -b "$scratch/cookies" "$api/api/auth/session?passive=1" | jq -e '.authenticated == true' >/dev/null
test "$(compose exec -T go ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub)" = "$keys"
test "$(compose exec -T go cat /root/.Elysian/dev-marker)" = legacy
compose exec -T go sh -c 'test ! -d /src && test -z "$(find /tmp -name target -print -quit)"'
printf '%s\n' 'Rust development image, Compose replacement, Vite API/SSE and retained state verified.'
