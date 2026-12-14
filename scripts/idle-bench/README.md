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

## SQLite 分库诊断

[构建脚本](sqlite/build.py) 把 [统计探针](sqlite/status.go) 通过 Go overlay 加到临时驱动副本。单独的 modfile 指向该副本。诊断程序只通过标准输入接收测试阶段名，沿用四个存储实例的连接。固定驱动默认关闭全局内存计数，诊断构建在打开首个连接前设置 `SQLITE_CONFIG_MEMSTATUS`。正式程序不包含该代码，也不读取诊断变量。

在项目根目录用已经构建的 Web 产物和本机 Go 开发镜像执行以下命令。诊断程序只用于断网容器，不能安装或发布。

```bash
lab=$(mktemp -d)
rev=$(git rev-parse HEAD)
mkdir -p "$lab/src/apps/web"
git archive "$rev" apps/server-go scripts package.json bun.lock | tar xf - -C "$lab/src"
cp -R apps/web/dist "$lab/src/apps/web/"
docker run --rm --network none -e GOPROXY=off \
  -v elysian-go-compat_elysian_go_mod:/go/pkg/mod \
  -v elysian-go-compat_elysian_go_build:/root/.cache/go-build \
  -v "$lab:/lab" elysian-go-compat-go \
  python3 -B /lab/src/scripts/idle-bench/sqlite/build.py /lab/src /lab/diag "$rev"
docker run --rm --network none --cpus 2 --memory 2g \
  -v "$lab:/lab:ro" elysian-go-compat-go \
  python3 -B /lab/src/scripts/idle-bench/sqlite/measure.py /lab/diag/elysian > "$lab/sqlite.jsonl"
```

[测量脚本](sqlite/measure.py) 在临时 HOME 初始化空白面板，退出后离线填充 4096 条任务、10080 条分钟样本、16384 条运行日志和 2048 条规则时间记录，再启动新进程。每组采集初始化、空闲 30 秒、典型查询、50 次连续查询、历史扫描、各查询结束和恢复空闲 30 秒及 120 秒的读数。历史阶段依次遍历任务文档、七天采样、日志筛选结果和规则记录。这是数据库读负载，不会派发合成任务。

所有内存字段以字节为单位。`Cache`、`Schema` 和 `Statement` 取自连接状态。语句取阶段内观测最大值，`PeakCache` 在语句打开、每 256 行和查询结束取样，可能遗漏短时峰值。同一阶段各库的峰值不一定同时出现。比较保留量使用 `after-*` 和 `retained-*` 记录。`Used` 与 `Highwater` 分别为 SQLite 全局当前值与进程启动以来的最高值，包含连接分项，不能重复相加。

Linux 数据取自 smaps_rollup 和 smaps。MappingCount、MappingSize 和 MappingRss 统计 inode 为零的映射。Anonymous 包含运行时和其他分配器的页，不能用它减去 Go 存活堆来推断 SQLite 内存。Go 指标包含探针自身的开销。正式版本的 RSS 与 PSS 验收须使用无探针构建，以上数据仅作归因参考。
