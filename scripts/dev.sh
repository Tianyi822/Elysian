#!/usr/bin/env bash
# Web 创建两张共享网络，后端随后连接。关闭时按相反顺序。
set -eo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

die() { echo "dev.sh: $1" >&2; exit 1; }

case "${1:-}" in
  up|down|restart-backend|restart-go) ;;
  *) die "用法：bash scripts/dev.sh up | down | restart-backend" ;;
esac
docker info >/dev/null 2>&1 || die "Docker daemon 未就绪，请先启动 Docker Desktop（或宿主 dockerd）再重试。"

ENVARGS=()
if [ -f "$ROOT/.env" ]; then
  ENVARGS=(--env-file "$ROOT/.env")
fi

web_compose() { docker compose "${ENVARGS[@]}" -f "$ROOT/docker-compose.yml" "$@"; }
backend_compose() { docker compose "${ENVARGS[@]}" -p elysian-go-dev -f "$ROOT/apps/server-rust/docker-compose.dev.yml" "$@"; }

wait_ready() {
  local deadline=$((SECONDS + 180))
  echo "等待前端与 Rust API 就绪…"
  until web_compose exec -T web curl -fsS --max-time 2 http://127.0.0.1:48100/api/health 2>/dev/null | grep -q '"ok":true'; do
    if [ "$SECONDS" -ge "$deadline" ]; then
      web_compose logs --tail 20 web >&2 || true
      backend_compose logs --tail 20 go >&2 || true
      die "前端或 Rust API 在 180 秒内未就绪，请检查上述容器日志后重试。"
    fi
    sleep 1
  done
  backend_compose exec -T go elysian release-info | grep -q '"runtime":"rust"' || die "运行中的开发后端未通过 Rust 构建身份核对。"
}

case "${1:-}" in
  up)
    backend_compose build go
    web_compose up -d --build
    backend_compose up -d --no-build go
    wait_ready
    echo
    echo "开发环境已就绪："
    echo "  面板    http://127.0.0.1:48100"
    echo "  Rust API  http://127.0.0.1:48102（容器内 48101）"
    ;;
  down)
    backend_compose down
    web_compose down
    ;;
  restart-backend|restart-go)
    backend_compose up -d --build --force-recreate go
    wait_ready
    echo "Rust API 已重启，面板入口 http://127.0.0.1:48100"
    ;;
esac
