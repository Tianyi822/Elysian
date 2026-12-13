# 空闲基准

使用项目 Linux 开发镜像和已预热的 Go 模块缓存。基准在一次性源码副本中执行，只用 Go overlay 加入计数及 runtime/metrics 采集。测试版禁止用于安装或发布。各版本共享同一份 Web dist，使用独立数据目录和相同的三条 UFW 规则。容器不映射端口、不挂载宿主 Docker socket。NET_ADMIN 仅用于容器本身的网络命名空间。

从仓库根目录执行下列命令。分别把 `rev` 设为 `v0.0.76`、第一阶段和第二阶段提交。`apps/web/dist` 需事先构建，`image` 与缓存卷取自 `dev-check.sh` 使用的 Compose 项目。

```bash
rev=v0.0.76
image=elysian-go-compat-go:latest
lab=$(mktemp -d)
mkdir -p "$lab/src/apps/web"
git archive "$rev" apps/server-go scripts package.json bun.lock | tar xf - -C "$lab/src"
cp -R apps/web/dist "$lab/src/apps/web/"
docker run --rm --network none -e GOPROXY=off \
  -v elysian-go-compat_elysian_go_mod:/go/pkg/mod \
  -v elysian-go-compat_elysian_go_build:/root/.cache/go-build \
  -v "$lab:/lab" -v "$PWD/scripts/idle-bench:/bench:ro" "$image" \
  python3 -B /bench/bench.py build /lab/out --source /lab/src --commit "$(git rev-parse "$rev^{commit}")"
legacy=()
if [ ! -f "$lab/out/docker-firewall" ]; then legacy=(--legacy); fi
for round in 1 2 3; do
  docker run --rm --network none --cap-add NET_ADMIN -v "$lab/out:/bin-test:ro" \
    -v "$PWD/scripts/idle-bench:/bench:ro" "$image" \
    python3 -B /bench/bench.py run /bin-test "${legacy[@]}" > "$lab/$round.jsonl" &
done
wait
tail -n 1 "$lab"/*.jsonl
```

每个文件应有 121 个时间点及一条汇总。预热 300 秒，每 5 秒请求本机内存 API 并采样 `/proc/PID/smaps_rollup`，持续 600 秒。`file` 为 RSS 减匿名内存，CPU 以单核为 100%，只统计两个常驻进程自身。`probe` 依次记录面板累计分配字节、最近一次 GC 存活字节、GC 次数及等待恢复、异步监控、待核实查询累计次数。`queries` 为采样窗口差值。每轮先取两进程同一时刻 PSS 之和的中位数，再比较三轮中位数。真实 systemd 交接、Docker 和重启需在隔离虚拟机另测。
