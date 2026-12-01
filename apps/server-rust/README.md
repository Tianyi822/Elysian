# Elysian Rust 后端迁移

本工作区用于完整替换前的兼容性验证。独立的 `kardia` crate 提供编译期插件装配、目录租约、事件链和清理。`sample-host` 继续验证固定 Go 样本。采样工具 v2 支持 `process`、`host`、`both`，缺省 `process`，两个授权关口由注入的派发验证器核对。Linux 采样沿用 `/proc` 与 `statfs` 口径。

`elysian-candidate` 使用两个回环入口验证 Axum 请求、面板会话文件、账号变更和 Web 静态资源。它提供带 `runtime: "rust"` 的进程内存响应，以及 Linux 指标历史和 SSE。指标和平台日志沿用 `data/metrics.sqlite` 与 `data/logs.sqlite`。支持三类日志分页、运行与操作日志清空、已接线路由的审计及旧 JSONL 分片导入。依赖检测从装配注入的 Docker 和 Caddy Unix socket 读取状态。托管 `__sqlite-worker` 已实现子进程协议及父进程管理，支持 UID/GID 降权、请求序号路由、超时中断、并发关闭和进程回收。数据库域的业务接线属于后续工作。生产 Harness、旧 Run 还原、其余业务域及发布切换仍待迁移。

同一工作区提供正式名称的 `elysian` 启动入口供隔离验证。它按 `HOME/.Elysian` 和既有模式环境变量读取配置。公开 TCP 入口校验 Host，并经实际 IPv4 回环 TCP 将请求转发到私有入口。私有入口校验进程内生成的密钥和回环连接后才采用代理提供的地址。流式请求、SSE 和 HTTP 升级不经整包缓冲，安全接口的 65 秒时限覆盖响应体读取。请求 ID 在后端回显或生成。`panel-ports`、`panel-init`、`release-info`、`ely --version` 和两种 `resetpwd` 入口已接通。改密使用现有跨进程写锁、scrypt、凭据代次和安全审计。Docker 防火墙预检和生产维护流程仍待实现，真实服务器与正式发布继续使用 Go。

候选服务使用 Go 维护账本及共享操作锁保护写入。现有待执行、执行中或恢复失败的任务会阻止写入，恢复标记保留到 Harness 核实。`harness::sessionstore::Inspector` 通过 SQLite 只读快照识别执行屏障、资源租约和活动聊天 Run。独立夹具覆盖 v2／v3／v5／v12、残留 WAL、损坏文件和取消，冻结 Go v12 夹具验证 Rust 可读取已提交的 WAL，保持数据库和 WAL 原字节。

Harness 存储通过 `SessionStore` 注入。SQLite 实现复用 Go 的 `harness.sqlite.lock` 和 v12 表、索引及触发器，空库建表、会话事实和 outbox 都在事务内提交。提交回执携带 SQLite 水位，提交或回滚未确认时保留写入故障标记。Run、Call 与事件可按 Go 的游标读取原始文档，固定工具快照、工具回执和终态报告保留原文。

单个 JSONL worker 复制已提交事实。文件和目录同步成功后才推进副本水位，派发等待通过可取消的存储接口进行。副本缺失或末尾只剩已提交记录的前缀时从 outbox 恢复，内容分歧时保留文件并拒绝派发。已登记的清理和 v12 副本重建在重启后继续。Go 和 Rust 可以相互续写会话副本。旧库 v1–v11 按冻结 Go 的升级顺序迁移到 v12。迁移保留请求编号、已有流水序号、附件和原始工具结果。退役知识数据前核验 JSONL，事务内记录需要替换的副本及原摘要，提交后按登记恢复。受影响的活动 Run 与工作流写入停止记录，已派发且结果未确认的操作保留执行屏障和租约。

Harness 已实现只读 `tool-batch/v1` 的入队事务。相同请求编号与规范化输入返回已接受的 Run，变更输入返回冲突。事务检查队列容量并提交 Task、Run、首条事件和 outbox。批处理执行器领取已有 Run 后连接真实 Worker。工具派发前等待调用意图的 SQLite 提交与 JSONL 水位，随后持久化回执和终态。取消保留已返回的回执，重启中断旧运行，未确认停止时暂停新派发。Docker Web 路由与批处理使用同一个域服务。Rust 通过既有 Engine Unix socket 列出容器和镜像，读取 Docker 状态、挂载根和保留端口，按 Go 口径识别面板自身容器。Web 保留端口顺序、双栈合并、环境变量脱敏及删除保护提示。工具使用自己的摘要投影，批处理 Worker 经维护锁读取这份服务。正式名称启动入口按现有 `config/agent/runtime.json` 装配一至四个批处理槽位，缺省两个。有排队任务才启动 Worker，空闲回收，异常退出后重试握手。Agent HTTP 提供运行状态、批处理提交和取消、Run 列表及事件与调用分页。关停等待槽位回收后释放 SQLite，保留期清理跳过有执行屏障或租约的 Run。审批、MCP、Skill 及 Docker 变更接口仍待迁移。

Agent 的模型配置沿用 `config/agent/models.json` v1。`/api/agent/model-profiles` 和 `/api/agent/model-services` 支持列表、新建和按修订更新。原有单模型配置以独立服务呈现。服务级更新原子保存模型增删、凭据与启用状态，历史修订仍可按 ID 解析。配置文件以 0600 读写，公开响应仅返回 `hasCredential`。目录读取沿用供应商的地址和鉴权规则，允许在当前修订及同一供应商地址下复用已存凭据。目录响应有 512 KiB 上限。

模型客户端实现 Chat Completions、Anthropic Messages 和 Responses 的请求、JSON 回退与 SSE。三种协议沿用固定模型修订、图片、工具历史、档位和用量契约。工具参数保留数字原文，仅在流结束且整批校验通过后产生可供派发的响应。共享 HTTP 传输拒绝跳转和自动重试，错误只保留约定的诊断与退避信息。模型执行器在发起 HTTP 请求前记录意图并等待 JSONL 水位，完成后提交响应与用量。`GET /api/agent/runs/{id}/model-requests` 分页读取持久请求记录。

普通聊天受理事务接受已解析的模型与能力快照，一次提交任务、会话占用、用户消息、排队事件和 outbox。重复请求沿用 Go 的规范化输入，附件在同一事务内绑定。编辑重发保留原轮和旧记忆，显式续跑须核对最新轮次和未决执行。创建任务和续轮 HTTP 入口返回原有运行地址与轮次编号。快照构建可用已有环境修订，受理事务复核该修订。排队与等待中的普通聊天可取消，释放会话并保留已派发操作的屏障和租约。Worker 入口领取时在事务内复核会话占用、排队状态和固定快照摘要，提交启动事件并等待 JSONL。持续策略的成功结算复核最终模型回执、未完成计划和未决操作，事务内保存助手答复与运行终态，并释放会话。真实 Worker 联测覆盖从受理到成功结算，使用测试能力快照和工具回调。双架构矩阵使用冻结 Go 初始化会话和模型，Rust 受理任务后再由 Go 核对幂等键、消息、事件与 JSONL。候选启动在取得 SQLite 独占锁后先恢复执行保护，再启动 Worker 槽位。持续聊天有安全检查点时保留原 Run、快照及答复回执并重新排队。结果未知的操作保留原派发身份、屏障和租约，Run 进入核实，领取事务也会拒绝未结保护。已登记域任务保留原等待状态，已请求取消的 Run 不会重新排队。生产环境的新聊天受理仍待接通完整能力目录和队列调度，运行中取消及域结果自动核实仍待接入。

普通聊天的内置平台采样已接通 Worker 回调的派发和结算。开始事务按模型请求、调用序号、固定工具描述符与规范化参数复核，写入 Operation、资源租约及 Call，等待 JSONL 水位后经 Kardia 执行。结算同事务保存原始回执、模型可见内容、恢复游标和实际用量，并释放租约。相同调用重试读取已确认回执。资源冲突先记录等待，恢复时保留原调用身份。此前操作结果未知时终止等待的 Run 并保留原保护。

普通聊天可按冻结摘要执行 Docker 容器列表、镜像列表、运行上下文、网络和卷清单，以及旧目录中的策略和自身容器查询。它们经 Kardia 复核派发授权，使用 Web 和批处理共享的 Docker 域服务。容器回执仅保存公开摘要，容器和镜像列表按完整条目应用 200 条及单次字节上限。网络和卷清单各自限制清单和关联条数，包含停止容器的公开引用。运行位置未知时将引用标记为不可用。已知位置按冻结 Go 规则过滤面板自身、内部容器和执行容器。候选进程联测经真实 Worker 和隔离 Unix socket 验证七项调用、模型回执、SQLite 结算和 JSONL 副本。Docker 观察失败的领域错误码仍待接入 Agent 回执。

普通聊天的模型请求从同一 SQLite 读取视图构建，沿用受理时固定的历史边界、工具目录和工作记忆覆盖游标，按顺序携带任务事实、图片及模型可见工具回执。重启后先检查已提交的模型响应与调用游标，等待 JSONL 水位后从第一条未结工具调用继续。

候选服务的普通聊天与批处理共用 Worker 并发槽和维护门禁。队列只领取当前已有完整处理器的冻结目录，支持平台采样、按需工具搜索、资源唤醒、模型限流后原请求身份重试，以及从公开 API 取消正在运行的模型。工具搜索按冻结目录匹配和排序，沿用 v1 与 v2 回执及定义预算。调用事实、恢复游标和 outbox 一次提交，Worker 在达到 JSONL 水位后收到确认，重启从已提交回执恢复可见定义。验证覆盖搜索后再调用采样、重启后继续和未加载工具导致整批拒绝。完整能力目录与新聊天受理装配、其余工具派发、存储退避、已加载技能正文与自动工作记忆压缩仍待接通。

普通聊天的常驻 `update_plan` 与 `task_history` 沿用冻结 Go 描述符。计划修订和历史查询在同一事务保存调用回执、恢复游标及各自事件，不生成外部操作或资源租约。历史只读当前任务的可见事实，保留游标、证据引用、字节限制与 UTF-8 分段。模型尝试在计划未完成时结束，运行会持久记录核对结果并要求模型继续，最多补做三次核对。候选进程测试覆盖计划变更、提前结束反馈、同任务取证、跨任务隔离和最终结算。

`request_user_input` 在同一事务保存待答问题、原始调用和恢复游标，等待 JSONL 水位后释放 Worker 槽位。混合调用及无效问题作为失败回执交回模型。管理员通过现有回答端点提交选项或自定义文本；回答事务按请求编号与答案去重，更新原调用并重新排队。候选进程测试覆盖待答期重启、无效选项、重复回答和原 Run 续接。

Agent 会话支持创建、详情、改名、切换固定模型修订和读取历史消息。创建与切换只接受启用且支持文本及工具调用的模型，切换时在 SQLite 事务内核对活动 Run 与工作流。列表继续支持数字游标与活动时间游标，活动时间按毫秒截断，同毫秒按会话 ID 排序。消息按已提交序号分页，以所属 Run 的模型快照和思考等级投影历史，保留隔离标记并跳过已被编辑重发替换的轮次。会话任务列表和任务详情返回最新 Run，工作记忆可按最新或历史修订读取并保留隔离状态。任务详情与单独读取 Run 使用同一套续跑判定，核对当前会话与未决操作。会话删除协调与新聊天派发仍待接入。

聊天时间线与输出流共享 SQLite 只读快照，按模型请求顺序呈现推理、正文、审批、用户补充和调用状态。工具参数保留原文，大回执通过调用详情读取。重连发送当前快照，随后合并变化，终态后结束。开流与重连按被动登录校验执行，登出、登录替换与凭据轮换唤醒输出流进行复核。

图片附件支持上传、原字节回读和删除未绑定附件。上传按 JPEG／PNG 文件头检查格式和尺寸，文件大小与聊天受理共用校验，一批图片在同一 SQLite 事务保存。保留任务清理超过 24 小时的未绑定图片。

网站运行时目录和诊断命令共用 Rust 抓取实现。启用 Docker 引擎的面板通过 GET /api/websites/runtimes 读取四类运行时。目录采用官方发布记录与 Docker 官方精确镜像标签的交集。原有缓存继续从 state/website-runtime-catalog.json 读取，兼容 Java 主版本快捷项和省略零分量的标签。目录六小时刷新，刷新失败后使用旧目录并标记过期，一分钟后允许重试。仓库根目录运行 bun run check:website-runtimes 可独立诊断，脚本退出时清理本次构建目录。

网站列表从现有 config/websites.json 读取登记，并通过 Docker 和 Caddy 管理通道核对容器运行状态、路由和证书是否已应用。容器在面板外删除后仍显示登记，Caddy 管理通道不可用时仍返回站点列表。响应只包含公开证书元数据。站点变更和部署仍由 Go 负责。

Web 文件管理已接入目录列表、大小统计、搜索、重命名、权限和属主修改、复制、移动、压缩、上传及下载。裸机与 Docker 模式通过宿主文件系统和 NSS 读取事实。列表按符号链接目标呈现，断链和环回退到链接自身。大小统计和搜索通过目录描述符遍历，子目录扫描拒绝跟随链接，并保留原有条目、深度及并发上限。重命名和同文件系统移动原子发布。复制和压缩沿用 Linux 文件工具保留元数据，目标文件先在私有目录准备，再原子发布。跨文件系统移动先发布并核验副本，再移除源条目。递归改权限先收集并校验目标，然后通过打开的文件描述符修改权限和属主，跳过子树中的符号链接。写入口接入维护锁及操作日志。上传用十分钟一次性票据绑定登录、目标、原对象版本及文件大小。原始正文按块写入私有暂存目录，覆盖时保留权限和属主，读完并同步后再核对原对象、发布并回读。上传和下载共用两个传输槽。下载票据同样绑定当前登录，普通文件按块传输，目录归档使用解除目录项的临时文件。待领票据、目录打包及归档占用保留现有上限。

六个 Agent 文件工具可由 Kardia 加载，共用 Web 文件服务的写入锁。工具在后端重新核验派发记录和授权根的读写权限、设备号与 inode，再按目录描述符访问相对路径。文本读写、版本校验、无覆盖复制与移动、ACL 保护沿用 Go 的规则。Harness 可为采样与按需授权的文件工具从 SQLite 领取单次派发票据。它核对持久化快照摘要、模型调用、参数、已提交操作及 JSONL 水位，随后在 Kardia 两个入口复核运行和授权状态。文件根身份及授权摘要按冻结 Go 的文档核验。普通聊天的生产调度、旧配置根目录及扩展授权仍待接入。

独立的 `platform-helper` crate 已实现安装辅助程序的 12 个命令，覆盖环境文件读写、Caddy 配置接入与语义比较、标准服务启动参数核验和残留 socket 清理。配置解析保留 Go 的浮点数、无效 Unicode 替换和 10,000 层嵌套上限。辅助进程按需提交独立线程栈页面以支持深层配置，预留 64 MiB 栈地址空间。`wait` 使用总预算约束 curl，并在超时后回收子进程组。生产安装器和双站发布入口的 Rust 切换待整体验收完成后接入。

`execution` crate 提供 `agent-exec-supervisor`，经候选主程序分发，仅允许在 Linux 专属容器内以 PID 1 启动。它支持原有 JSONL／base64 协议、stdio 与 script 模式、子进程组和逃离进程组的子孙进程回收、受限工作区复制与 TAR 回传，以及经父进程批准的 HTTP／CONNECT 通道。工作区沿用 128 MiB／4096 个文件上限，通道最多四条，输入队列最多 16 帧。JSON 无效 Unicode 替换由无 I/O 的 `go-compat` crate 共享。父进程执行器、授权目录和 Harness 的生产接线仍待迁移。

`agent-worker` crate 提供 `__agent-worker` 子命令与对应的父进程客户端，支持 `tool-batch/v1`、`agent/v1` 和 `agent/v2`。JSONL 沿用 512 KiB 帧限制、协议版本及激活代校验，参数保留数字原文、排序对象键并拒绝重复字段。父进程使用清理过的环境与匿名管道启动子进程，同一进程一次只接收一个 Run。每次工具调用都核对运行、请求、序号和参数，模型循环还核对响应、调用身份及恢复游标。审批暂停与业务失败可复用子进程。取消后最多等待五秒收尾，超时回收进程组，仍在父进程执行的调用可独立收取实际回执。完整 Harness 的调度、审批及持久化接线仍待迁移。

从仓库根目录执行 `ELYSIAN_DOCKER=1 bun run build` 后，在本目录运行以下命令。将数据目录参数指向独立夹具，使用现有 Go 格式的测试凭据和会话。日志分片导入成功后会删除原分片。可用 `ELYSIAN_DOCKER_SOCKET` 和 `ELYSIAN_CADDY_SOCKET` 将依赖探测指向测试 socket。端口传 0 可获得空闲端口，启动时会输出两个实际监听地址。

```sh
ELYSIAN_WEB_DIST="$PWD/../web/dist" cargo run --locked -p elysian-panel --bin elysian-candidate -- "$STATE_FIXTURE" 0 0
```

## 验证

在此目录运行以下命令。Go 基线脚本使用 `compat/go-revision` 指定的提交，通过本地 `golang:1.27.4-bookworm` 镜像和已有开发模块缓存离线校验。必要时通过 `ELYSIAN_GO_MOD_VOLUME` 指定已有缓存卷。Linux 矩阵脚本需要 Docker、`jq`、Python 3、两个 musl Rust 目标和相应 C 编译器及 ELF 归档工具。在 ARM 主机上运行 amd64 产物需要 Linux 容器环境支持 x86-64 兼容执行。设置 `ELYSIAN_WEB_DIST` 时，矩阵同时运行内嵌前端的 TCP 冒烟测试。

```sh
bash compat/verify-go.sh
cargo test --locked --workspace --all-targets
rustup target add aarch64-unknown-linux-musl x86_64-unknown-linux-musl
bash compat/verify-linux.sh
```

双架构脚本默认使用临时目录，在退出时清理产物。仅当后续需要手动复用测试程序时，先设置绝对路径 ELYSIAN_LINUX_ARTIFACT_DIR，再运行矩阵并在验证完成后删除该目录。

双架构矩阵在一个无网络 Linux 容器中运行冻结 Go 与 Rust 的文件管理差分夹具。夹具比较 42 条 HTTP 回执，覆盖属主、时间戳、中文和加号路径、断链、链接环、虚拟目录保护、空关键词、同源守卫、演示模式、重命名、递归改权限、重名复制、同盘及跨文件系统移动、压缩及写后回读。新归档的创建时间单独校验字段存在，归档内容经实际解压核对。Rust 另检查硬链接、权限保留、复制失败后清理暂存、操作日志和维护期拒绝写入，并通过单元测试覆盖真实非空搜索、裁剪规则与扫描取消。

下载互操作在同一 Linux 夹具中对比普通文件的原始字节和目录归档的成员名、类型、权限、链接目标与原始内容。Rust 经实际回环 HTTP 验证内容长度、附件名称、缓存标头及一次性领取。单元测试覆盖票据和传输槽、凭票领取消耗、文件变更、归档额度释放及关停。

上传互操作逐步核对 17 条预检和流式请求，包括跨登录、重复票据、覆盖确认、非法路径、符号链接拒绝、长度不符、空文件、目标冲突及落盘内容。Rust 单元测试通过流式正文触发接收期间改变目标与请求取消，并验证传输槽满时票据仍可正常使用。上传操作日志仅记录动作和结果。

Agent 文件夹具在 ARM64 和 AMD64 的 Rust 测试程序中对照冻结 Go 的 28 条回执。夹具同时比较派发参数摘要、覆盖后的属主与权限、复制权限、无覆盖原子发布及暂存清理，覆盖无效文本、链接、敏感路径、版本变化和带 POSIX ACL 的文件。六个工具描述符的摘要分别与冻结的注册表和 Agent 目录一致。

[冻结基线清单](compat/go-inventory.json) 由 `99bf036d` 的 Go 装配生成，含本地演示、Docker 与裸机（各有引擎可用和不可用两种情况）的 334 个 HTTP 注册项、102 条工具登记和 Harness v12 的 146 个 SQLite 结构对象。HTTP 项包含通配回退与通用方法，条目数用于核对路由登记。工具条目区分注册表摘要与面向 Agent 投影的摘要，历史 Run 自身保存的快照仍需单独核验。清单可重生成，普通校验会逐字比对已保存的文件。

```sh
bash compat/verify-go.sh --http-inventory
bash compat/verify-go.sh --http-inventory --write
```

进程入口与协议的验收范围沿用冻结 Go 源码。下表按入口记录，存储与域行为还需分别逐项回放。

| 基线入口 | 兼容范围 |
| --- | --- |
| [elysian](../server-go/cmd/elysian/main.go) | 默认 HTTP 服务、`release-info`、`panel-ports`、`panel-init`、`resetpwd`、`docker-firewall-{check,sync,watch,remove}`、`maintenance-{bootstrap,install-check,bootstrap-save,bootstrap-restore,worker,recover,finalize,resource-version}` |
| [ely](../server-go/internal/cli/run.go) | 无参菜单、`resetpwd`、`upgrade`、`uninstall`、`help`、`-h`、`--help`、`--version` |
| [platform-helper](../server-go/internal/platformhelper/helper.go) | `socket`、`remove-stale-socket`、`wait`、`env-read`、`env-write`、`service`、`validate`、`endpoint`、`connect`、`equal`、`equal-caddyfile`、`legacy-caddy-default` |
| [websiteruntimecheck](../server-go/cmd/websiteruntimecheck/main.go) | 复用网站运行时目录的正式版本拉取逻辑，报告 Java、Node、Go、Python 各自的选项数 |
| [Agent Worker](../server-go/internal/agent/harness/worker/protocol.go) | `__agent-worker` 匿名管道，JSONL 协议 v1，单帧 512 KiB，激活代、运行及请求身份，驱动 `tool-batch/v1` 和 `agent/v1`、`agent/v2` |
| [执行 Supervisor](../server-go/internal/agent/execution/supervisor.go) | `agent-exec-supervisor` Linux PID 1，stdio 与 script 模式，JSONL、base64、退出证据、工作区归档、经父进程授权的 HTTP／CONNECT 通道 |
| [SQLite Worker](../server-go/internal/database/sqliteworker.go) | `__sqlite-worker` 私有文件和建库环境变量，`ready` 握手，按请求序号返回 `init`、`probe`、`validate`、`export` 和连接操作的回执 |
| [终端](../server-go/internal/terminals/frames.go) | WebSocket v3，首帧 `open`／`attach`，二进制输入输出、控制帧、已提交偏移续传、输入权及消费确认 |

共享的 UTF-16 码元计数和整数判断由 `go-compat` 提供。夹具用原始字节和 IEEE 754 位模式比对冻结 Go 与 Rust，覆盖无效及截断 UTF-8、增补平面、组合字符、负零、次正规数、有限数边界、NaN 和无穷。36/36 条回放通过。将有效字符串临时改按 Unicode 标量计数后，回放拒绝了两条含增补平面字符的样本。回放比对函数回执，实际 HTTP 和启动另行验证。

```sh
mkdir -p target/replay
bash compat/verify-go.sh --jscompat-receipts > target/replay/go-jscompat.out
cargo test --locked -p elysian-go-compat -- --nocapture > target/replay/rust-jscompat.out
bash compat/replay-host.sh /absolute/path/rust-anything target/replay/go-jscompat.out target/replay/rust-jscompat.out jscompat
```

回放比较同一组输入在 Go 与 Rust 上产生的宿主回执。使用已验证的 `rust-anything 5.0.2` 二进制绝对路径。脚本按 JSON 键和数值规范化输出，并在临时目录录制及回放。该工具在这里比对测试生成的回执，Rust 生命周期和 Linux 真实采样由各自的测试验证。

```sh
mkdir -p target/replay
bash compat/verify-go.sh --host-receipts > target/replay/go.out
cargo test --locked -p elysian-panel --test host -- --nocapture > target/replay/rust.out
bash compat/replay-host.sh /absolute/path/rust-anything target/replay/go.out target/replay/rust.out
```

同一份日志数据库种子可生成 Go 与 Rust 的查询回执，比较分页、搜索、筛选和参数错误。

```sh
bash compat/verify-go.sh --logs-receipts > target/replay/go-logs.out
cargo test --locked -p elysian-panel --test http emit_log_receipts_for_go_replay -- --nocapture > target/replay/rust-logs.out
bash compat/replay-host.sh /absolute/path/rust-anything target/replay/go-logs.out target/replay/rust-logs.out logs
```

日志存储互操作可用 Linux 矩阵生成的本机架构 HTTP 测试程序验证。在同一个隔离容器内，固定 Go 基线写入三类日志后退出，Rust 读取并追加，再由 Go 回读。

```sh
arch=aarch64 # amd64 主机使用 x86_64
http_tests=$(jq -r 'select(.profile.test and .target.name == "http" and .executable) | .executable' "$ELYSIAN_LINUX_ARTIFACT_DIR/$arch-tests.json")
bash compat/verify-go.sh --log-storage-interop "$http_tests"
bash compat/verify-go.sh --model-config-interop "$http_tests"
```

模型配置夹具以 Go 建立旧版单模型配置，经 Rust 转为同标识的模型服务并轮换凭据，再用 Go 回读和追加新修订。Rust HTTP 测试使用临时回环供应商，覆盖目录鉴权、地址变更、重定向、重复 JSON 字段和响应容量。

模型生成的差分夹具在回环服务器上比对三种协议的请求、鉴权形状、展示增量、终态、失败回执和工具参数原文。Rust 同时验证分片流与正在读取时的取消。

```sh
bash compat/verify-go.sh --model-wire-receipts > target/replay/go-model.out
cargo test --locked -p elysian-panel --test model_wire -- --nocapture > target/replay/rust-model.out
bash compat/replay-host.sh /absolute/path/rust-anything target/replay/go-model.out target/replay/rust-model.out model-wire
```

安装辅助程序的输入及固定 Go 回执保存在 `compat/helper.json`，Rust 常规测试直接核对退出码、stdout、stderr 和输出文件内容。Go 回执由固定基线生成，测试夹具覆盖 CRLF、多行引号、无效 UTF-8、浮点舍入、十六进制时间参数、嵌套上限与拒绝条件。

```sh
bash compat/verify-go.sh --helper-receipts > target/replay/go-helper.out
cargo test --locked -p elysian-platform-helper -- --nocapture > target/replay/rust-helper.out
bash compat/replay-host.sh /absolute/path/rust-anything target/replay/go-helper.out target/replay/rust-helper.out helper
```

2026-11-30 验证结果为 114/114 回放通过。临时 Rust 变异程序将一个合法 socket 路径输出改错，回放得到 113/114 并返回失败。回放规范化外层回执 JSON，stdout、stderr 和文件内容保留字符串原文。监听状态、文件权限、总时限和进程回收由独立测试覆盖。Linux amd64／arm64 均通过工作区测试与双入口 HTTP 冒烟测试，并在隔离容器内分别以普通用户和 root 核验 socket 清理。Go 日志库互操作测试通过单独的 `--log-storage-interop` 入口执行。

Supervisor 的 12 个真实容器场景由 `compat/verify-supervisor.py` 执行，固定 Go 回执保存于 `compat/supervisor.json`。覆盖二进制 stdio、非零退出码、工作区文件与元数据、符号链接／硬链接／FIFO 拒绝、脱离进程组且保持输出管道的子孙进程、父进程断开、协议错误、重复 JSON 字段、HTTP 授权与拒绝、CONNECT 双向数据和启动失败。容器使用非 root 身份、只读根文件系统、无网络和能力清空。两种 Linux 架构在矩阵末尾运行同一套断言。

```sh
bash compat/verify-go.sh --supervisor-binary "$PWD/target/replay/go-supervisor"
python3 compat/verify-supervisor.py "$PWD/target/replay/go-supervisor"
candidate=$(jq -r 'select(.target.name == "elysian-candidate" and .executable) | .executable' "$ELYSIAN_LINUX_ARTIFACT_DIR/aarch64-example.json")
python3 compat/verify-supervisor.py "$candidate"
```

流式验证对比重组后的输出字节、目标授权请求、退出帧和归档文件事实，流分片大小与 TAR 填充字节由各自实现决定。父进程 Docker 任务账本、Harness 恢复、生产发布与整体内存基准属于后续验收。

Agent Worker 的输入与固定 Go 回执保存于 `compat/worker.json`，逐字比较 stdout、stderr 与退出码，覆盖批处理、动态模型循环、恢复游标、审批暂停、取消、重复身份、错误字段类型、无效 Unicode、数字原文、帧长度及 JSON 深度。Linux 矩阵在 amd64／arm64 上验证 Go 父进程与 Rust 子进程，以及 Rust 父进程分别与 Rust、冻结 Go 子进程的真实管道互操作。Rust 父进程测试还覆盖握手失败、替换参数、无依据的结束帧、并发占用、取消后复用、子进程退出后迟到的父侧回执和有界 stderr。

```sh
bash compat/verify-go.sh --worker-receipts > target/replay/go-worker.out
cargo test --locked -p elysian-agent-worker -- --nocapture > target/replay/rust-worker.out
bash compat/replay-host.sh /absolute/path/rust-anything target/replay/go-worker.out target/replay/rust-worker.out worker
bash compat/verify-go.sh --worker-interop /absolute/path/to/linux/elysian-candidate
bash compat/verify-go.sh --worker-parent-interop /absolute/path/to/linux/agent_worker_process
bash compat/verify-go.sh --agent-gate
```

Docker 只读验证让冻结 Go 与 Rust 连接同一组 Unix socket 夹具。回放比较 HTTP 状态和 JSON，覆盖 Engine 版本闸门、端口顺序、环境变量脱敏、日期与镜像标签、过长列表及详情异常。单独的真实 Worker 测试通过四个批处理工具读取同一服务，并检查持久化回执里的字段。

```sh
bash compat/verify-go.sh --docker-view-receipts > target/replay/go-docker-views.out
cargo test --locked -p elysian-panel --test http docker_view_receipts_match_frozen_go -- --nocapture > target/replay/rust-docker-views.out
bash compat/replay-host.sh /absolute/path/rust-anything target/replay/go-docker-views.out target/replay/rust-docker-views.out docker-views
```

Harness 互操作使用 Linux 矩阵生成的 `harness_store` 测试程序。夹具覆盖跨进程写锁、Go→Rust→Go 的会话和 JSONL 接续、Rust 建库后 Go 写入、提交后退出时 Go 从 WAL 补齐副本、冻结 Go 历史读取、原始数值和 Unicode 转义的逐字比对，以及 v12 副本重建在替换前和确认前的恢复。11 种旧库分别由冻结 Go 和 Rust 升级，对比最终结构、序号、附件、outbox 和 JSONL 字节。额外覆盖受影响 Run 的终态报告、工作流 v1／v2 取消、损坏副本和 SQLite 事务失败。另注入 Rust 替换副本后确认失败，验证 Go 可读取新库并确认已发布的副本。批处理夹具验证入队去重、Go 入队后 Rust Worker 执行并由 Go 回读、取消时保留已取得的回执、未停止时暂停后续派发及重启保护。真实启动入口测试使用 Agent 运行配置控制并发，并在重启后重试同一个请求编号，核对原 Run 和工具回执。

```sh
bash compat/verify-go.sh --harness-store-interop /absolute/path/to/linux/harness_store /absolute/path/to/linux/elysian-candidate
```

2026-11-30 的 Worker 回放结果为 118/118。临时 Rust 变异构建将审批暂停识别改错，回放得到 116/118，`agent-approval` 和 `agent-tool-approval` 失败并返回非零退出码。SQLite 独立测试覆盖真实 WAL 数据的 VACUUM 快照、重开读取、分片与乱序应答、EOF 尾帧、异常退出、所有在途请求的超时中断、错误码、并发关闭及取消关闭等待后的回收所有权。Linux root 夹具仅开放 SETUID／SETGID 能力，验证切换到 UID/GID 2001。Rust 全工作区测试与 Clippy、Linux amd64／arm64 矩阵、两种架构的 Go 父进程互操作，以及冻结 Go 的完整 Agent／app／cmd 门禁均通过。全量数据接续、旧 Run 恢复、业务 API、终端、CLI 与生产切换仍待整体验收。

正式名称入口的 Linux 矩阵验证端口配置、进程与 CLI 版本、交互改密取消与终端恢复。设置 `ELYSIAN_WEB_DIST` 时还验证真实双入口、首启账号、重启保留凭据和静态资源。凭据互操作使用临时目录，由冻结 Go 创建管理员，Rust CLI 改密，再由 Go 核对用户名、代次及新旧密码。

```sh
bash compat/verify-go.sh --auth-interop /absolute/path/to/linux/elysian
```
