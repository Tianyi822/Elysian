# Elysian Rust 后端迁移

本工作区用于完整替换前的兼容性验证。独立的 `kardia` crate 提供编译期插件装配、目录租约、事件链和清理。`sample-host` 继续验证固定 Go 样本。采样工具 v2 支持 `process`、`host`、`both`，缺省 `process`，两个授权关口由注入的派发验证器核对。Linux 采样沿用 `/proc` 与 `statfs` 口径。

`elysian-candidate` 使用两个回环入口验证 Axum 请求、面板会话文件、账号变更和 Web 静态资源。它提供带 `runtime: "rust"` 的进程内存响应，以及 Linux 指标历史和 SSE。指标和平台日志沿用 `data/metrics.sqlite` 与 `data/logs.sqlite`。支持三类日志分页、运行与操作日志清空、已接线路由的审计及旧 JSONL 分片导入。依赖检测从装配注入的 Docker 和 Caddy Unix socket 读取状态。托管 `__sqlite-worker` 已实现子进程协议及父进程管理，支持 UID/GID 降权、请求序号路由、超时中断、并发关闭和进程回收。数据库域的接线与验收范围见下文。正式启动入口已接通 Harness。旧库、旧 Run、各业务域及生产发布的整体验收见下文。

同一工作区提供正式名称的 `elysian` 启动入口供隔离验证。它按 `HOME/.Elysian` 和既有模式环境变量读取配置。公开 TCP 入口校验 Host，并经实际 IPv4 回环 TCP 将请求转发到私有入口。私有入口校验进程内生成的密钥和回环连接后才采用代理提供的地址。流式请求、SSE 和 HTTP 升级不经整包缓冲，安全接口的 65 秒时限覆盖响应体读取。请求 ID 在后端回显或生成。`panel-ports`、`panel-init`、`release-info`、`ely --version` 和两种 `resetpwd` 入口已接通。改密使用现有跨进程写锁、scrypt、凭据代次和安全审计。Docker 防火墙预检和独立 watcher 已接入隔离验证入口。正式发布仍使用 Go，生产维护和回滚验收继续进行。

候选服务使用 Go 维护账本及共享操作锁保护写入。现有待执行、执行中或恢复失败的任务会阻止写入，恢复标记保留到 Harness 核实。`harness::sessionstore::Inspector` 通过 SQLite 只读快照识别执行屏障、资源租约和活动聊天 Run。独立夹具覆盖 v2／v3／v5／v12、残留 WAL、损坏文件和取消，冻结 Go v12 夹具验证 Rust 可读取已提交的 WAL，保持数据库和 WAL 原字节。

安装器可调用 Rust 的 `maintenance-install-check`、`maintenance-bootstrap`、`maintenance-bootstrap-save` 和 `maintenance-bootstrap-restore`。依赖安装前仅推迟 Docker 核对，完整预检检查停止容器的保留端口。两个阶段都核对维护记录、网站任务与端口、SSH、宿主监听和 UFW 规则。引导备份沿用 Go 的 `ports` 和 `rules` 字段，恢复只修改已识别的面板规则并回读。`ely help` 和 `ely uninstall` 已接入，卸载转交随版本安装的脚本。

`maintenance-recover`、`maintenance-finalize` 和 `maintenance-worker` 使用原任务账本和执行锁。Web 可以读取维护状态、按请求编号找回任务、按字节分页读日志，并在 systemd 安装版提交更新、重启和端口任务。提交先落盘再派发，派发结果不明时保留保护。Worker 在停服后核对遗留 Agent 执行资源，备份配置和数据，启动后检查双入口与 Web 资源。重启和端口任务回滚时恢复网络配置和 UFW 规则。收尾命令由 `ExecStopPost` 调用，旧业务资源按身份及停止代次核对后逐项写回。实际安装、升级、回滚和冻结标记消费的验收范围见下文。

Rust `ely` 提供交互菜单和 `upgrade`。CLI 经私有回环端口登录，沿用 `~/.elysian/cli/session.json` 和 `upgrade.json`。升级确认后先保存精确目标与请求编号，再向维护 API 提交。重启断线时等待重新连接，提交结果未知时按原编号核实，退出监控后仍可恢复。更新终态排空日志、处理 CLI 注册，再独立核对实际运行提交。

Harness 存储通过 `SessionStore` 注入。SQLite 实现复用 Go 的 `harness.sqlite.lock` 和 v12 表、索引及触发器，空库建表、会话事实和 outbox 都在事务内提交。提交回执携带 SQLite 水位，提交或回滚未确认时保留写入故障标记。Run、Call 与事件可按 Go 的游标读取原始文档，固定工具快照、工具回执和终态报告保留原文。

单个 JSONL worker 复制已提交事实。文件和目录同步成功后才推进副本水位，派发等待通过可取消的存储接口进行。副本缺失或末尾只剩已提交记录的前缀时从 outbox 恢复，内容分歧时保留文件并拒绝派发。已登记的清理和 v12 副本重建在重启后继续。Go 和 Rust 可以相互续写会话副本。旧库 v1–v11 按冻结 Go 的升级顺序迁移到 v12。迁移保留请求编号、已有流水序号、附件和原始工具结果。退役知识数据前核验 JSONL，事务内记录需要替换的副本及原摘要，提交后按登记恢复。受影响的活动 Run 与工作流写入停止记录，已派发且结果未确认的操作保留执行屏障和租约。

Harness 已实现只读 `tool-batch/v1` 的入队事务。相同请求编号与规范化输入返回已接受的 Run，变更输入返回冲突。事务检查队列容量并提交 Task、Run、首条事件和 outbox。批处理执行器领取已有 Run 后连接真实 Worker。工具派发前等待调用意图的 SQLite 提交与 JSONL 水位，随后持久化回执和终态。取消保留已返回的回执，重启中断旧运行，未确认停止时暂停新派发。Docker Web 路由与批处理使用同一个域服务。Rust 通过既有 Engine Unix socket 列出容器和镜像，读取 Docker 状态、挂载根和保留端口，按 Go 口径识别面板自身容器。Web 保留端口顺序、双栈合并、环境变量脱敏及删除保护提示。工具使用自己的摘要投影，批处理 Worker 经维护锁读取这份服务。正式名称启动入口按现有 `config/agent/runtime.json` 装配一至四个批处理槽位，缺省两个。有排队任务才启动 Worker，空闲回收，异常退出后重试握手。Agent HTTP 提供运行状态、批处理提交和取消、Run 列表及事件与调用分页。关停等待槽位回收后释放 SQLite，保留期清理跳过有执行屏障或租约的 Run。批处理继续使用只读工具，普通聊天的变更工具由各自的冻结目录和审批规则控制。

Agent 的模型配置沿用 `config/agent/models.json` v1。`/api/agent/model-profiles` 和 `/api/agent/model-services` 支持列表、新建和按修订更新。原有单模型配置以独立服务呈现。服务级更新原子保存模型增删、凭据与启用状态，历史修订仍可按 ID 解析。配置文件以 0600 读写，公开响应仅返回 `hasCredential`。目录读取沿用供应商的地址和鉴权规则，允许在当前修订及同一供应商地址下复用已存凭据。目录响应有 512 KiB 上限。

模型客户端实现 Chat Completions、Anthropic Messages 和 Responses 的请求、JSON 回退与 SSE。三种协议沿用固定模型修订、图片、工具历史、档位和用量契约。工具参数保留数字原文，仅在流结束且整批校验通过后产生可供派发的响应。共享 HTTP 传输拒绝跳转和自动重试，错误只保留约定的诊断与退避信息。模型执行器在发起 HTTP 请求前记录意图并等待 JSONL 水位，完成后提交响应与用量。`GET /api/agent/runs/{id}/model-requests` 分页读取持久请求记录。

普通聊天受理事务接受已解析的模型与能力快照，一次提交任务、会话占用、用户消息、排队事件和 outbox。重复请求沿用 Go 的规范化输入，附件在同一事务内绑定。编辑重发保留原轮和旧记忆，显式续跑须核对最新轮次和未决执行。创建任务和续轮 HTTP 入口返回原有运行地址与轮次编号。快照构建可用已有环境修订，受理事务复核该修订。排队与等待中的普通聊天可取消，释放会话并保留已派发操作的屏障和租约。Worker 入口领取时在事务内复核会话占用、排队状态和固定快照摘要，提交启动事件并等待 JSONL。持续策略的成功结算复核最终模型回执、未完成计划和未决操作，事务内保存助手答复与运行终态，并释放会话。真实 Worker 联测覆盖从受理到成功结算，使用测试能力快照和工具回调。双架构矩阵使用冻结 Go 初始化会话和模型，Rust 受理任务后再由 Go 核对幂等键、消息、事件与 JSONL。候选启动在取得 SQLite 独占锁后先恢复执行保护，再启动 Worker 槽位。持续聊天有安全检查点时保留原 Run、快照及答复回执并重新排队。结果未知的操作保留原派发身份、屏障和租约，Run 进入核实，领取事务也会拒绝未结保护。已登记域任务保留原等待状态，已请求取消的 Run 不会重新排队。正式启动入口已接通新聊天能力目录、队列调度和运行中取消。已接通的域任务恢复与验收范围见下文。

普通聊天的内置平台采样已接通 Worker 回调的派发和结算。开始事务按模型请求、调用序号、固定工具描述符与规范化参数复核，写入 Operation、资源租约及 Call，等待 JSONL 水位后经 Kardia 执行。结算同事务保存原始回执、模型可见内容、恢复游标和实际用量，并释放租约。相同调用重试读取已确认回执。资源冲突先记录等待，恢复时保留原调用身份。此前操作结果未知时终止等待的 Run 并保留原保护。

普通聊天可按冻结摘要执行 Docker 容器与镜像的列表和详情、容器日志、镜像源预设与测速、镜像搜索与标签、运行上下文、网络和卷清单、宿主容量和容器统计，以及旧目录中的策略、自身容器查询和 `registry_host_check`。它们经 Kardia 复核派发授权，使用 Web 和批处理共享的 Docker 域服务。容器和镜像列表按完整条目应用 200 条及单次字节上限。网络和卷清单各自限制清单和关联条数，包含停止容器的公开引用。运行位置未知时将引用标记为不可用，并拒绝按 ID 采样容器。宿主容量以精确字节核对三档资源并扣除系统保留量。容器统计在停止态保留空指标。镜像源预设的同一份契约资源供 Rust HTTP、Agent 和 Web 演示使用。

按对象读取的工具从冻结描述符和参数推导独立资源租约。同一目标的冲突释放后，按原操作和调用身份继续。容器统计、新版详情和日志共享完整 ID 及归属核验。详情 v1–v4 按冻结参数返回摘要，v5 可按需返回脱敏的网络、挂载、环境变量名及风险标记。日志 v1 保留面板纳管范围，v2 支持读取外部容器，按原始字节裁剪到最新 64 KiB。Docker 领域错误将公开代码、文案及预检证据写入 SQLite、JSONL 和模型回执。候选进程用真实 Worker 和隔离 Unix socket 核对冻结描述符、镜像搜索结果、镜像源错误回执和旧工具派发。

普通聊天的模型请求从同一 SQLite 读取视图构建，沿用受理时固定的历史边界、工具目录和工作记忆覆盖游标，按顺序携带任务事实、图片及模型可见工具回执。重启后先检查已提交的模型响应与调用游标，等待 JSONL 水位后从第一条未结工具调用继续。

候选服务的普通聊天与批处理共用 Worker 并发槽和维护门禁。队列只领取当前已有完整处理器的冻结目录，支持平台采样、按需工具搜索、资源唤醒、模型限流后原请求身份重试，以及从公开 API 取消正在运行的模型。工具搜索按冻结目录匹配和排序，沿用 v1 与 v2 回执及定义预算。调用事实、恢复游标和 outbox 一次提交，Worker 在达到 JSONL 水位后收到确认，重启从已提交回执恢复可见定义。验证覆盖搜索后再调用采样、重启后继续和未加载工具导致整批拒绝。Rust 启动入口已装配新聊天的固定目录，包含已迁移的平台、Docker 读取、安全读取、数据库及常驻工具。现有回归覆盖存储退避、已加载 Skill 正文和自动工作记忆压缩。存量配置与旧目录按对应的冻结描述符验收。

普通聊天的常驻 `update_plan` 与 `task_history` 沿用冻结 Go 描述符。计划修订和历史查询在同一事务保存调用回执、恢复游标及各自事件，不生成外部操作或资源租约。历史只读当前任务的可见事实，保留游标、证据引用、字节限制与 UTF-8 分段。模型尝试在计划未完成时结束，运行会持久记录核对结果并要求模型继续，最多补做三次核对。候选进程测试覆盖计划变更、提前结束反馈、同任务取证、跨任务隔离和最终结算。

`request_user_input` 在同一事务保存待答问题、原始调用和恢复游标，等待 JSONL 水位后释放 Worker 槽位。混合调用及无效问题作为失败回执交回模型。管理员通过现有回答端点提交选项或自定义文本；回答事务按请求编号与答案去重，更新原调用并重新排队。候选进程测试覆盖待答期重启、无效选项、重复回答和原 Run 续接。

Agent 会话支持创建、详情、改名、切换固定模型修订和读取历史消息。创建与切换只接受启用且支持文本及工具调用的模型，切换时在 SQLite 事务内核对活动 Run 与工作流。列表继续支持数字游标与活动时间游标，活动时间按毫秒截断，同毫秒按会话 ID 排序。消息按已提交序号分页，以所属 Run 的模型快照和思考等级投影历史，保留隔离标记并跳过已被编辑重发替换的轮次。会话任务列表和任务详情返回最新 Run，工作记忆可按最新或历史修订读取并保留隔离状态。任务详情与单独读取 Run 使用同一套续跑判定，核对当前会话与未决操作。

`DELETE /api/agent/sessions/{id}` 在 SQLite 事务内清除会话及关联事实，并登记 JSONL、工作区和已受理域任务的清理。提交后向活跃 Worker 发出取消。迟到的域任务受理回执经身份核对后进入同一个取消账本，后台按持久重试时间继续处理。保留期清理跳过有活动运行、工作流、未知租约或执行屏障的会话。候选面板联测覆盖运行中删除、停止模型请求及清理当前会话文件，存储测试覆盖事务回滚、取消重试时间和迟到回执。

聊天时间线与输出流共享 SQLite 只读快照，按模型请求顺序呈现推理、正文、审批、用户补充和调用状态。工具参数保留原文，大回执通过调用详情读取。重连发送当前快照，随后合并变化，终态后结束。开流与重连按被动登录校验执行，登出、登录替换与凭据轮换唤醒输出流进行复核。

图片附件支持上传、原字节回读和删除未绑定附件。上传按 JPEG／PNG 文件头检查格式和尺寸，文件大小与聊天受理共用校验，一批图片在同一 SQLite 事务保存。保留任务清理超过 24 小时的未绑定图片。

网站运行时目录和诊断命令共用 Rust 抓取实现。启用 Docker 引擎的面板通过 GET /api/websites/runtimes 读取四类运行时。目录采用官方发布记录与 Docker 官方精确镜像标签的交集。原有缓存继续从 state/website-runtime-catalog.json 读取，兼容 Java 主版本快捷项和省略零分量的标签。目录六小时刷新，刷新失败后使用旧目录并标记过期，一分钟后允许重试。仓库根目录运行 bun run check:website-runtimes 可独立诊断，脚本退出时清理本次构建目录。

Rust 使用现有 config/websites.json 登记网站项目，支持列表、日志、创建、编辑、启停、访问方式切换、代理对账和删除。项目互斥内核对容器完整 ID、名称、标签、镜像和发布目录。替换容器时保留原运行状态，失败时核对原容器再恢复登记，恢复未确认时返回错误。删除后回读 Docker。直连端口经防火墙服务开放。域名访问验证上传证书与私钥是否匹配、SAN、有效期和系统可信链，沿用私有证书文件格式。Caddy 下发前核对外部配置，Web 响应只包含公开证书元数据。

Agent 通过 Kardia 使用同一网站服务读取登记、运行时目录、Caddy 摘要、来源分析、部署任务及结构化日志。按需授权模式接入部署提交、取消、回滚、访问设置和删除。冻结的启停处理器可按原描述符加载。审批核对固定参数和资源目标，取消按任务 ID 锁定并核对项目归属。部署和回滚由持久账本确认受理与终态，结果未知时保留写入屏障。部署详情按提交时的项目 ID 或新项目名核对归属。模型只能看到白名单字段，来源地址、证书材料和应用或构建原始日志留在 Web 侧。旧来源分析和部署日志工具沿用原描述符摘要，新聊天通过承接工具与原搜索词查找。

Web 文件管理已接入目录列表、大小统计、搜索、重命名、权限和属主修改、复制、移动、压缩、上传及下载。裸机与 Docker 模式通过宿主文件系统和 NSS 读取事实。列表按符号链接目标呈现，断链和环回退到链接自身。大小统计和搜索通过目录描述符遍历，子目录扫描拒绝跟随链接，并保留原有条目、深度及并发上限。重命名和同文件系统移动原子发布。复制和压缩沿用 Linux 文件工具保留元数据，目标文件先在私有目录准备，再原子发布。跨文件系统移动先发布并核验副本，再移除源条目。递归改权限先收集并校验目标，然后通过打开的文件描述符修改权限和属主，跳过子树中的符号链接。写入口接入维护锁及操作日志。上传用十分钟一次性票据绑定登录、目标、原对象版本及文件大小。原始正文按块写入私有暂存目录，覆盖时保留权限和属主，读完并同步后再核对原对象、发布并回读。上传和下载共用两个传输槽。下载票据同样绑定当前登录，普通文件按块传输，目录归档使用解除目录项的临时文件。待领票据、目录打包及归档占用保留现有上限。

普通聊天的按需授权目录包含六个 Agent 主机文件工具。它们由 Kardia 加载，共用 Web 文件服务的写入锁。目录须位于配置的业务挂载根内。只读操作记录单次授权后直接派发，修改操作按会话权限模式决定是否需要审批。审批预览使用同一 Run 的已确认读取回执和精确内容摘要。Harness 等待 SQLite 提交与 JSONL 水位后领取单次票据，派发时复核模型调用、参数及授权，文件域在访问相对路径前重新核对设备号和 inode。文本读写、版本校验、无覆盖复制与移动、ACL 保护沿用 Go 的规则。

使用旧配置根目录的 Run 沿用冻结的工具摘要、`root` 枚举和审批模式。Rust 启动时记录启用目录的设备号、inode 及权限，派发时复查冻结授权修订、最新启用状态、撤销记录和文件目标范围。新按需 Run 从旧会话接续时，仅在新快照中清空旧执行配置和目录授权引用。旧 Run 的审批写入与冻结 Go 文件派发在 macOS、Linux arm64 和 Linux amd64 通过，Linux amd64 使用 ARM 宿主的兼容执行。

网站部署来源接口已接入 Rust。上传原始 ZIP 或 tar.gz 请求体时按既有上传、展开和条目限额写入私有目录。Git 来源使用一次性低权限容器，令牌只通过容器的 tmpfs 传入。来源登记沿用 `tmp/website-sources/<id>/source.json`，保留 24 小时，并保护正在使用的部署来源。识别报告覆盖 Maven、Gradle、javac、Node、Go、Python、静态站点与已构建 JAR。重启时对中断的 Git 来源核对并回收获取容器。

网站部署的 HTTP 入口接通提交、任务列表与详情、日志、取消、继续和回滚。保留 Go 部署账本目录、请求摘要和按字节分页的日志，源代码在限资源的一次性 Docker 容器内构建，支持原有 Java、Node、Go、Python 工具选择及自定义步骤。静态或已构建产物按配置选择，等待确认时保留暂存目录供继续。发布先写持久检查点，再切换容器、验证内部端口并更新登记与代理，未确认的清理继续阻止同项目写入。可设置 `ELYSIAN_TEST_WEBSITES_LIVE=1` 并指定 `ELYSIAN_TEST_DOCKER_EXEC_SOCKET`，在隔离 Engine 上验证静态发布、选择产物、回滚、Go 源码部署及取消。

独立的 `platform-helper` crate 已实现安装辅助程序的 12 个命令，覆盖环境文件读写、Caddy 配置接入与语义比较、标准服务启动参数核验和残留 socket 清理。配置解析保留 Go 的浮点数、无效 Unicode 替换和 10,000 层嵌套上限。辅助进程按需提交独立线程栈页面以支持深层配置，预留 64 MiB 栈地址空间。`wait` 使用总预算约束 curl，并在超时后回收子进程组。生产安装器和双站发布入口的 Rust 切换待整体验收完成后接入。

`execution` crate 提供 `agent-exec-supervisor`，经候选主程序分发，仅允许在 Linux 专属容器内以 PID 1 启动。它支持原有 JSONL／base64 协议、stdio 与 script 模式、子进程组和逃离进程组的子孙进程回收、受限工作区复制与 TAR 回传，以及经父进程批准的 HTTP／CONNECT 通道。工作区沿用 128 MiB／4096 个文件上限，通道最多四条，输入队列最多 16 帧。JSON 无效 Unicode 替换由无 I/O 的 `go-compat` crate 共享。父进程执行器、授权目录及 Harness 接线见下文。

`agent-worker` crate 提供 `__agent-worker` 子命令与对应的父进程客户端，支持 `tool-batch/v1`、`agent/v1` 和 `agent/v2`。JSONL 沿用 512 KiB 帧限制、协议版本及激活代校验，参数保留数字原文、排序对象键并拒绝重复字段。父进程使用清理过的环境与匿名管道启动子进程，同一进程一次只接收一个 Run。每次工具调用都核对运行、请求、序号和参数，模型循环还核对响应、调用身份及恢复游标。审批暂停与业务失败可复用子进程。取消后最多等待五秒收尾，超时回收进程组，仍在父进程执行的调用可独立收取实际回执。Harness 已接通调度、审批和持久化。下文记录固定目录、历史运行与工作流的验证范围。

从仓库根目录执行 `ELYSIAN_DOCKER=1 bun run build` 后，在本目录运行以下命令。将数据目录参数指向独立夹具，使用现有 Go 格式的测试凭据和会话。日志分片导入成功后会删除原分片。可用 `ELYSIAN_DOCKER_SOCKET` 和 `ELYSIAN_CADDY_SOCKET` 将依赖探测指向测试 socket。端口传 0 可获得空闲端口，启动时会输出两个实际监听地址。

```sh
(
  set -e
  run_dir=$(mktemp -d)
  trap 'rm -rf -- "$run_dir"' EXIT
  CARGO_TARGET_DIR="$run_dir" CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 \
    ELYSIAN_WEB_DIST="$PWD/../web/dist" cargo run --locked -p elysian-panel --bin elysian-candidate -- "$STATE_FIXTURE" 0 0
)
```

普通聊天的容器启停和删除按冻结目录执行，通用容器要求完整 ID，网站和数据库经各域登记核对。镜像任务支持审批拉取、状态、取消、删除以及旧目录的结构化日志。拉取沿用 `state/agent-docker-tasks` 和原任务编号，先持久化再派发。只有原 Engine 响应结束并读回目标才记录成功，断流、取消和启动时的在途任务继续保护。

Agent 容器重建沿用冻结的预览和提交 v1。预览绑定原 Run，敏感环境变量仍由 Web 修改。审批展示端口、镜像和挂载等改动摘要。提交与 Web 共用容器操作账本，按原请求编号和摘要对账，执行前复核目标与权限。取消后由域服务核实候选容器清理和原容器状态，结果未确认时继续保护目标。用 `ELYSIAN_TEST_DOCKER_RECREATE_GO=1 bash compat/verify-rust.sh` 验证冻结 Go 与 Rust 双向读取重建账本。

Agent 容器执行沿用 v1–v4 的冻结描述符和请求摘要。v1–v3 保留模板范围，v4 按完整容器 ID 核验当前归属。执行前保存容器与 exec 身份，回执对 stdout 和 stderr 限长并遮蔽已登记凭据。断流后仅在持久观察到同一 exec 曾运行时确认退出码。原始回执保留，退出证据单独记录，非零退出继续保护目标。用 `ELYSIAN_TEST_DOCKER_EXEC_GO=1 bash compat/verify-rust.sh` 验证旧 v2 账本在 Rust 续读，以及冻结 Go 回滚读取 Rust 写入的成功、观察和核实记录。

Agent 受限容器创建沿用冻结 v1。提交前核对宿主内存与本机镜像摘要，使用固定的非 root、无网络、只读根和无持久挂载配置。重复请求只有在已有容器的请求摘要与模板身份吻合时才复用，回执沿用容器摘要。

## 验证

### 2026-12-03 切换验收

最终候选提交为 `d2a4997d2ef3cc77c987b4b8a9d53d96fbd05721`，GitHub 与 Gitee 的 `rust-cutover-2026-12-03` 分支均指向该提交。本地证据在仓库根目录的 `out/rust-cutover/`。

- GitHub Actions 运行 47075371341 的原生 Linux amd64／arm64 验证和打包均通过。两架构的 panel 单元测试各 210 项通过、10 项忽略，包含登录替换后的 PTY 重连与输入权接管。下载的两个候选包均通过 SHA256、包内清单、ELF 架构、完整提交及 `release-info` 核验。见 `candidate-github-ci.json` 和 `candidate-github-packages.json`。
- 最终候选在没有宿主挂载的 ARM64 Ubuntu 24.04.5 VM 上完成全新安装。安装器自动安装 Docker CE 29.10.1，直接通过 v1.41 接口检查。面板、Docker、Caddy 与 SSH socket 均活跃，面板登录及 SSH 公钥握手通过。随后用 GitHub 的 ARM64 候选包升级冻结 Go。已提交的 Docker 回执保留原 Run、请求编号和目录摘要，未决任务阻止新写入并保有原执行屏障与租约。应急 Go 回读确认同一任务与回执，探针均只写一次。见 `delivery-clean-install.log` 和 `final-ci-package-roundtrip.log`。第二台 VM 使用已完成对账的数据验证同一 GitHub 归档写入新回执，应急 Go 完整回读，新探针只写一次。见 `final-ci-package-write.log`。
- 双站正式切换待核对 Gitee Go 的标签触发、Rust 运行时变量和发布密文。就绪后使用同一正式标签发布，并分别回读两架构包、SHA256、就绪索引和 `release-info`。

早期安装、互操作和基准以 `a66e17eb6ddc2c8eb606fbf52f707eeb63826f80` 为基线。后续复跑的提交以各日志中的 `release-info` 或完整 SHA 为准。

- 移除了旧的会话授权列表和撤回路由。仓库内 Web、CLI 和脚本均无调用。匿名请求由 Agent 鉴权返回 401，登录后按未知端点返回 404。旧 Run 依赖的授权记录、冻结描述符和派发校验继续用于恢复。
- ARM64 Ubuntu 24.04.5 使用真实安装器从冻结 Go `99bf036db3126e695eafc4525d583c459cff1554` 升级到候选 Rust，再切换至应急 Go `258f9d3a46b73e2fa4239c0452ad7f21ddd956d4`。两次批处理的原 Run 编号、幂等行为和完整回执均可回读。Rust 通过 SSE 指标采样与终端协议 v3 续传。注入 systemd 启动失败后，安装器恢复应急 Go，服务就绪后两条回执仍可回读。相关日志为 `vm-go-roundtrip.log`、`vm-rust-upgrade.log`、`vm-rust-streams.log`、`vm-rollback.log` 和 `vm-start-failure-rollback.log`。
- 第二台 ARM64 Ubuntu VM 全新安装 Rust 后，首次登录和 SSH socket 激活通过。放入 Go 格式的冻结标记后，已安装的 systemd 服务在启动时消费了标记。相关日志为 `vm-rust-fresh-install.log`、`vm-fresh-ssh-activation.log` 和 `vm-workflow-fence.log`。
- 本机 `verify-rust.sh`、Clippy 和冻结 Go 的 `verify-go.sh` 通过。HTTPS Git 专项在本候选的前序提交上运行，使用隔离 TLS 服务核对了固定提交、文件预览和幂等，见 `skill-https-interop.log`。Web 类型检查与构建通过。并行运行中出现单个用例失败，串行复跑通过 3017 项 Vitest 测试，另通过 5 项 Bun 测试。见 `continuation-web-serial.log` 和 `continuation-web-bun.log`。
- 本机构建的 arm64、amd64 归档通过 SHA256、包内清单、`release-info` 和安装冒烟。完整摘要见 `final-package-smoke.log`。
- 同一台隔离 Ubuntu VM 交替测试两个二进制，各运行两轮。Go 空闲面板内存中位数为 63.84–64.21 MiB，Rust 为 25.73–25.91 MiB。四个终端运行时进程树峰值分别为 111.68–119.27 MiB 和 50.39–50.40 MiB。`GET /api/terminals/sessions` 的 p95 分别为 0.391–0.445 ms 和 0.407–0.507 ms。原始测量见 `vm-backend-benchmark.json`。
- Linux arm64 矩阵通过。amd64 的测试与 Go 互操作通过。Rosetta 下的 `/proc/<pid>/exe` 指向解释器，watcher 身份检查失败。同一候选测试程序在 QEMU 全系统模拟的 Ubuntu x86_64 客体内核上通过，覆盖 watcher 升级、回滚和删除。最终候选也在 GitHub 原生 Linux 双架构 runner 上通过 watcher 核验。见 `final-verify-linux.log`、`amd64-emulation-identity.log` 和 `ubuntu-amd64-guest-watcher.log`。
- 在隔离 Ubuntu arm64 容器中，冻结 Go 通过真实 SQLite 和 JSONL 保存 v1／v2 工作流及待审批记录。Rust 候选进程通过 HTTP 批准原审批并完成原 Run。应急 Go 回读两版工作流的终态、原写操作回执及超出 JavaScript 安全整数的原值，每版的测试文件只写入一次。见 `ubuntu-workflow-write-roundtrip.log`。
- 同一候选在 Ubuntu arm64 容器中通过存量 Harness 互操作、CLI 更新命令和 PTY 回归。Docker 域账本专项由冻结 Go 写入，Rust 使用隔离 Engine 响应夹具接续，应急 Go 回读更新、重建、容器执行和服务创建任务及未知状态。应急 Go 的冻结目录与执行保护专项均通过。见 `ubuntu-arm64-interop.log`。

- 在独立 ARM64 Ubuntu VM 中，从冻结 Go 真实升级到 Rust 后，已提交的 Docker 执行回执保留原 Run、请求编号和目录摘要。未决任务保持原任务编号、执行屏障与租约，切回应急 Go 后仍可回读。原 exec 结束后，Rust 根据 Docker 证据确认结果并释放租约。随后 Rust 写入的新回执经应急 Go 回读，探针标记均只有一次写入。该 VM 使用临时的 Docker API v1.41 兼容设置。见 `delivery-docker-real-roundtrip.log`、`delivery-docker-real-rollback.log`、`delivery-rust-write-and-go-readback.log`。
- Rust 通过真实 GitHub 发行源执行 `ely upgrade --source github --yes`。修复 Gitee 发行版摘要缺少附件大小的解析问题后，Rust 通过面板的 Web 更新接口完成 Gitee 正式包下载、版本切换与 CLI 注册。两次均回读 `v0.0.46` 的完整提交 `99bf036db3126e695eafc4525d583c459cff1554`。见 `delivery-online-updates.log` 和 `delivery-gitee-online-fixed.log`。
- 本机 20 轮并行终端回归均通过。候选增加了限时 WebSocket 关闭握手、统一的 Agent 存储健康视图和 SQLite 写事务的预先加锁。安装器会在切换前请求 Docker 的 `/v1.41/version`。Docker Engine 若拒绝该接口，会给出对应 socket 和版本提示。见 `terminal-close-macos-stress.log`、`agent-storage-health-macos.log`、`workflow-waiter-fixed.log` 和 `delivery-install-helpers.log`。

### 验证入口

在此目录运行以下命令。Go 基线脚本使用 `compat/go-revision` 指定的提交，通过本地 `golang:1.27.4-bookworm` 镜像和已有开发模块缓存离线校验。必要时通过 `ELYSIAN_GO_MOD_VOLUME` 指定已有缓存卷。本机 Rust 验证需要为工作区锁定的工具链安装 Clippy。未指定 `ELYSIAN_WEB_DIST` 时，Rust 验证脚本在临时目录内生成供进程联调使用的最小 Web 入口。Linux 矩阵脚本需要 Docker、`jq`、Python 3、两个 musl Rust 目标和相应 C 编译器及 ELF 归档工具。矩阵按 Rust 目标选择并核实 `golang:1.27.4-bookworm` 的 arm64／amd64 镜像，同一轮的 Rust 测试、Go 互操作和 Supervisor 共用该架构。在 ARM 主机上运行 amd64 产物需要 Linux 容器环境支持 x86-64 兼容执行。设置 `ELYSIAN_WEB_DIST` 时，矩阵同时运行内嵌前端的 TCP 冒烟测试。

防火墙 watcher 验收通过 `/proc/<pid>/exe` 的设备号和 inode 核验当前构建。Apple Silicon 上的 Docker Desktop 使用 Rosetta 运行 amd64 时，该路径指向 Rosetta 解释器。可在原生 Linux 分别运行 `bash compat/verify-linux.sh arm64` 和 `bash compat/verify-linux.sh amd64`。矩阵在每种架构的其他联测完成后检查 watcher，身份核验失败会导致矩阵返回失败。

```sh
bash compat/verify-go.sh
bash compat/verify-go.sh --website-catalog
rustup component add clippy
bash compat/verify-rust.sh
rustup target add aarch64-unknown-linux-musl x86_64-unknown-linux-musl
bash compat/verify-linux.sh
```

本机测试和 Clippy 共用一个临时构建目录，关闭增量编译和调试信息，退出时一并清理。双架构脚本默认使用临时目录，每个架构验证完即清理该架构的产物，退出时清理共享的构建目录。需要复用测试程序时，可临时设置绝对路径 `ELYSIAN_LINUX_ARTIFACT_DIR`，随后在验证完成后清理该目录。

双架构验证可设置 `ELYSIAN_RUST_USE_ZIG=1`，使用 Zig 0.15.2 交叉编译，Zig 缓存随临时目录清除。同一镜像标签在本机只指向一个架构时，可通过 `ELYSIAN_GO_TEST_IMAGE_ARM64` 和 `ELYSIAN_GO_TEST_IMAGE_AMD64` 分别指定本地镜像 ID。

设置 `ELYSIAN_TEST_DOCKER_PULL_GO=1` 可用本机 Go 1.27.4 和已有模块缓存运行镜像账本验证。由冻结 Go 写入夹具，Rust 读取并恢复在途记录，再由 Go 回读 Rust 的成功、失败和未知状态，并验证未知任务仍阻止重投。

在 macOS 上设 `ELYSIAN_TEST_FILE_DISPATCH_GO=1` 可用本机 Go 1.27.4 和 `jq` 增加冻结 Go 文件派发回放。Linux 使用 `bash compat/verify-go.sh --model-runtime-interop <Rust 模型运行时测试程序>`。夹具验证现代单次授权、旧会话授权和撤回后的再次派发拒绝。

候选安装包可在仓库根目录用 `ELYSIAN_RELEASE_ARCH=amd64 bash scripts/build-release.sh --rust-only "$PWD" "$output" "$commit"` 构建。架构也可选 `arm64`，需要对应的 Rust Linux musl target 及能生成该架构对象文件的 C 编译器。设置 `ELYSIAN_RUST_USE_ZIG=1` 时使用 Zig 0.15.2 交叉编译。该命令使用 `apps/web/dist` 或 `ELYSIAN_WEB_DIST` 提供的前端产物，输出 `elysian` 和 `platform-helper`，可接入现有打包脚本生成清单与 SHA256。Cargo 编译目录和 Zig 缓存在退出时清理。

手动运行 GitHub 的发布工作流会为当前提交构建两种架构的 Rust 候选包并保存为工作流产物。GitHub 和 Gitee 的标签流水线接收 `ELYSIAN_RELEASE_RUNTIME`，缺省为 `go`。切换验收通过后，两站使用 `rust` 构建同一正式标签。Rust 发布把两种架构的包、SHA256 和就绪索引放在该标签下。

应急 Go 回滚构建从 `compat/go-revision` 提取冻结源码，使用独立的应急提交标识。先构建该提交对应的 Web 产物，再从仓库根目录执行 `ELYSIAN_RELEASE_ARCH=amd64 ELYSIAN_WEB_DIST="$web_dist" bash scripts/build-release.sh --go-rollback "$PWD" "$output" "$rollback_commit"`，另以 `arm64` 重跑。构建启用 `continuousPolicies=freeze`，按确切摘要识别 Rust 的 `platform_sample` v2。可从 Rust 工作区运行 `bash compat/verify-go.sh --rollback-catalog` 核验固定目录与处于未知结果的执行保护。Go 源码与编译缓存位于临时目录，脚本退出时清理。

双架构矩阵在一个无网络 Linux 容器中运行冻结 Go 与 Rust 的文件管理差分夹具。夹具比较 42 条 HTTP 回执，覆盖属主、时间戳、中文和加号路径、断链、链接环、虚拟目录保护、空关键词、同源守卫、演示模式、重命名、递归改权限、重名复制、同盘及跨文件系统移动、压缩及写后回读。新归档的创建时间单独校验字段存在，归档内容经实际解压核对。Rust 另检查硬链接、权限保留、复制失败后清理暂存、操作日志和维护期拒绝写入，并通过单元测试覆盖真实非空搜索、裁剪规则与扫描取消。

下载互操作在同一 Linux 夹具中对比普通文件的原始字节和目录归档的成员名、类型、权限、链接目标与原始内容。Rust 经实际回环 HTTP 验证内容长度、附件名称、缓存标头及一次性领取。单元测试覆盖票据和传输槽、凭票领取消耗、文件变更、归档额度释放及关停。

上传互操作逐步核对 17 条预检和流式请求，包括跨登录、重复票据、覆盖确认、非法路径、符号链接拒绝、长度不符、空文件、目标冲突及落盘内容。Rust 单元测试通过流式正文触发接收期间改变目标与请求取消，并验证传输槽满时票据仍可正常使用。上传操作日志仅记录动作和结果。

Agent 文件夹具在 ARM64 和 AMD64 的 Rust 测试程序中对照冻结 Go 的 28 条回执。夹具同时比较派发参数摘要、覆盖后的属主与权限、复制权限、无覆盖原子发布及暂存清理，覆盖无效文本、链接、敏感路径、版本变化和带 POSIX ACL 的文件。六个工具描述符的摘要分别与冻结的注册表和 Agent 目录一致。

[冻结基线清单](compat/go-inventory.json) 由 `99bf036d` 的 Go 装配生成，含本地演示、Docker 与裸机（各有引擎可用和不可用两种情况）的 334 个 HTTP 注册项、102 条工具登记和 Harness v12 的 146 个 SQLite 结构对象。HTTP 项包含通配回退与通用方法，条目数用于核对路由登记。工具条目区分注册表摘要与面向 Agent 投影的摘要，历史 Run 自身保存的快照仍需单独核验。清单可重生成，普通校验会逐字比对已保存的文件。

```sh
bash compat/verify-go.sh --http-inventory
bash compat/verify-go.sh --http-inventory --write
```

`bash compat/verify-go.sh --mcp-store-fixture` 用冻结 Go 生成 MCP 登记与目录夹具。生成时服务 ID 随机，目录摘要固定。Rust 测试读取 [冻结夹具](compat/mcp-store.json)，核对历史修订、凭据保留与清空，以及本地 HTTP 与 SSE 分页生成的目录摘要。HTTP 探测等租约写入 JSONL 后才连接服务。面板关停取消探测并等待远端会话关闭。关闭结果未知时保留租约，管理员可经既有租约核实接口提交停止证据。

普通聊天可搜索并调用已探测的 Streamable HTTP MCP 工具。会话环境接口沿用既有修订号和 SQLite 记录，固定授权资源、提示模板所在服务及本地可信只读声明。显式选中的资料经索引为 `-1` 的持久调用在首轮推理前加载，回执和来源一起保存。模板只能由用户从本轮输入选择。新快照固定服务修订、目录摘要和原能力名称，远端注解不授予只读信任。派发沿用权限模式和持久审批，等待 SQLite 与 JSONL 水位后刷新远端目录，并在调用前复核目录、撤销和原派发凭证。回执在保存前隐藏服务凭据。写入型工具返回业务错误或响应不完整时，原调用回执与执行屏障一并持久化，重启后继续保护。管理员可提交外部证据核实，原父侧回调仍在收尾时保留保护，核实后只追加证据并释放对应租约。数据库部署、网站和容器应用构建的已提交核实决定可由后台继续处理。按需授权的容器 stdio 工具走同一持久审批和派发校验，绑定执行镜像、命令、目录与出网范围。

旧版固定授权 MCP stdio 沿用 Go 执行计划格式，审批保存服务镜像、命令、已选授权修订、执行限制和资源声明。容器启动及发送请求前复核服务和安装配置。重启后可继续原审批，变更过的计划和撤销的授权会阻止执行。结果未确认时保留原调用及其资源屏障。

执行配置和授权的 HTTP 管理入口使用原有 `config/agent/execution.json` v1，保留跨进程锁、追加修订、原子替换和目录持久化。读取历史修订不依赖授权目录仍存在，重新启用时会安全打开目录并复核。两类显式撤销进入现有 SQLite 撤销账本。用 `ELYSIAN_TEST_EXECUTION_CONFIG_GO=1 bash compat/verify-rust.sh` 运行冻结 Go 与 Rust 的双向配置接续测试。

面板启动取得 Harness 独占锁后，复用维护停服与回滚的 Docker 资源核对。删除前回读完整容器或卷身份，删除后要求返回 404。Docker 不可用且有旧执行配置或未决执行事实时，启动保留记录查询，阻止新任务和派发。批处理按原请求编号继续返回已受理的事实。

`GET /api/agent/runtime` 分别报告批处理、普通聊天、审批、资源锁及扩展依赖的可用性。执行容器由共享执行器登记，`GET /api/agent/execution-runtimes` 返回执行身份、完整容器 ID、可选服务修订和生命周期状态。确认清理后移除登记，停止结果未知时保留 `stopping`。

父进程 Docker 执行器支持固定摘要镜像、受限归档上传、一次性隔离容器、非 TTY 双向 attach、stdio 和 script 帧、工作区流、取消与停止确认。容器使用只读根文件系统、Docker `NetworkMode=none` 和固定资源上限。获准的 HTTP／CONNECT 连接由父进程按精确协议、域名与端口代理。父进程校验全部 DNS 结果，拒绝元数据和其他受限地址，私网地址须命中批准网段，并固定拨号 IP。每次执行最多四条活动连接、64 次开启尝试和双向合计 16 MiB。结束后按完整身份回读容器与卷，创建或停止不能确认时保留未知结果。默认测试用 Unix socket 夹具核对生命周期，`ELYSIAN_TEST_EXECUTION_LIVE=1 bash compat/verify-rust.sh` 另需 `ELYSIAN_TEST_EXECUTION_SUPERVISOR` 指向 Linux 面板二进制、`ELYSIAN_TEST_EXECUTION_IMAGE` 指向本地已有的固定摘要镜像，Docker socket 默认使用 `/var/run/docker.sock`，可通过 `ELYSIAN_TEST_EXECUTION_SOCKET` 指定。协议回放也可使用冻结 Go 的 [Supervisor 入口夹具](compat/execution_supervisor_baseline.go)。

普通聊天可以发现并派发已固定的 Skill 脚本。运行要求当前任务完整加载同一修订的 `SKILL.md`。按需授权的审批绑定脚本摘要、工作区版本、运行镜像摘要与架构、申报目录和出网范围。需要出网的脚本在辅助模式下走人工审批。配置式 Bash 和 Skill 沿用旧审批入口，固定会话选中的执行配置及授权修订。派发前重新核对修订内容、启用状态、显式撤销、工作区版本和脚本摘要。两种模式都等待 JSONL 水位并持有工作区租约，确认退出和清理后在同一事务提交工作区版本和回执。非零退出保留确认的文件变化和退出码，执行结果未知时继续保护。历史工作流的接续仍待迁移。

受管执行器可用时，按需授权的聊天目录也包含 `task_bash_command` 和 `task_bash_script`。两者沿用脚本审批、工作区租约和结果提交路径。工作区脚本在提议、镜像准备和派发阶段核对固定版本及文件摘要。默认端到端测试使用 Docker 接口夹具，覆盖搜索、审批摘要、工作区脚本固定和启动前失败回执。

真实 Worker 测试经 Docker Unix socket 夹具覆盖工具发现、旧审批摘要拒绝和批准后的启动前结算。独立真实 Docker 测试覆盖 Linux arm64 Rust Supervisor 执行技能包脚本、返回退出码 7 后保留文件变更，以及标准输出和错误输出回读。冻结 Go 夹具覆盖持久版本双向互读。完整链路从 Worker 的真实批准启动技能脚本，核对退出回执与工作区版本，并在面板重启后经 HTTP 回读文件。此项需在 Linux 上设置 `ELYSIAN_TEST_SKILL_SCRIPT_LIVE=1` 后运行 `bash compat/verify-rust.sh`，同时指定 `ELYSIAN_TEST_EXECUTION_SOCKET` 为独立测试 Engine 的 Unix socket，并将本地已加载的 Bash 5.2.37 仓库摘要填入 `ELYSIAN_TEST_EXECUTION_IMAGE`。候选面板启动时会回收该 Engine 上遗留的受管执行资源。

运行时准备复用 Go 固定 Bash、Python、Node 版本和 MCP 仓库摘要约定。预检读取主机架构、镜像或分发元数据，准备按已固定的摘要及平台请求下载，限制进度流并以本机回读确认就绪。下载流中断、进度写入失败或回读不足时保留未知结果。MCP 探测申请的读取与待确认取消沿用 Go 的 `resource_leases` 文档与原有 outbox，重复取消按原请求编号返回同一结果。重启后的未决申请继续显示未知并保留租约。新申请保存精确出网范围。一次性批准后，镜像准备和容器启动前会复核固定的服务修订与运行范围。

`bash compat/verify-go.sh --skills-store-fixture` 在冻结 Go 上导入目录并生成 [技能存储夹具](compat/skills-store.json)。Rust 沿用 `config/agent/skills.json` 与 `data/skills`，保留技能修订及导入请求编号。测试核对目录与 ZIP 导入的包摘要、历史文件预览、重复请求、取消、关停和旧库重启。

普通聊天的自动目录固定 Skill 修订与包摘要。模型经工具搜索加载目录分页、UTF-8 参考文件分段和完整的 `SKILL.md`。完整正文按原预算保存，回执与上下文凭据同事务写入 SQLite。随消息显式附加的 Skill 先与本轮目录核对，再经索引为 `-1` 的 `input-material` 记录和持久游标在首轮模型推理前读取。候选面板测试覆盖聊天搜索、读取、停用后重启续接、正文去重、显式材料和管理员撤销分页。每轮读取前复核撤销记录，历史正文按所选修订恢复。HTTPS Git 远端联调仍待完成。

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
(
  set -e
  replay_dir=$(mktemp -d)
  trap 'rm -rf -- "$replay_dir"' EXIT
  export CARGO_TARGET_DIR="$replay_dir/target" CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0
  bash compat/verify-go.sh --jscompat-receipts > "$replay_dir/go-jscompat.out"
  cargo test --locked -p elysian-go-compat -- --nocapture > "$replay_dir/rust-jscompat.out"
  bash compat/replay-host.sh /absolute/path/rust-anything "$replay_dir/go-jscompat.out" "$replay_dir/rust-jscompat.out" jscompat
)
```

回放比较同一组输入在 Go 与 Rust 上产生的宿主回执。使用已验证的 `rust-anything 5.0.2` 二进制绝对路径。脚本按 JSON 键和数值规范化输出，并在临时目录录制及回放。该工具在这里比对测试生成的回执，Rust 生命周期和 Linux 真实采样由各自的测试验证。

```sh
(
  set -e
  replay_dir=$(mktemp -d)
  trap 'rm -rf -- "$replay_dir"' EXIT
  export CARGO_TARGET_DIR="$replay_dir/target" CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0
  bash compat/verify-go.sh --host-receipts > "$replay_dir/go.out"
  cargo test --locked -p elysian-panel --test host -- --nocapture > "$replay_dir/rust.out"
  bash compat/replay-host.sh /absolute/path/rust-anything "$replay_dir/go.out" "$replay_dir/rust.out"
)
```

同一份日志数据库种子可生成 Go 与 Rust 的查询回执，比较分页、搜索、筛选和参数错误。

```sh
(
  set -e
  replay_dir=$(mktemp -d)
  trap 'rm -rf -- "$replay_dir"' EXIT
  export CARGO_TARGET_DIR="$replay_dir/target" CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0
  bash compat/verify-go.sh --logs-receipts > "$replay_dir/go-logs.out"
  cargo test --locked -p elysian-panel --test http emit_log_receipts_for_go_replay -- --nocapture > "$replay_dir/rust-logs.out"
  bash compat/replay-host.sh /absolute/path/rust-anything "$replay_dir/go-logs.out" "$replay_dir/rust-logs.out" logs
)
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
(
  set -e
  replay_dir=$(mktemp -d)
  trap 'rm -rf -- "$replay_dir"' EXIT
  export CARGO_TARGET_DIR="$replay_dir/target" CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0
  bash compat/verify-go.sh --model-wire-receipts > "$replay_dir/go-model.out"
  cargo test --locked -p elysian-panel --test model_wire -- --nocapture > "$replay_dir/rust-model.out"
  bash compat/replay-host.sh /absolute/path/rust-anything "$replay_dir/go-model.out" "$replay_dir/rust-model.out" model-wire
)
```

安装辅助程序的输入及固定 Go 回执保存在 `compat/helper.json`，Rust 常规测试直接核对退出码、stdout、stderr 和输出文件内容。Go 回执由固定基线生成，测试夹具覆盖 CRLF、多行引号、无效 UTF-8、浮点舍入、十六进制时间参数、嵌套上限与拒绝条件。

```sh
(
  set -e
  replay_dir=$(mktemp -d)
  trap 'rm -rf -- "$replay_dir"' EXIT
  export CARGO_TARGET_DIR="$replay_dir/target" CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0
  bash compat/verify-go.sh --helper-receipts > "$replay_dir/go-helper.out"
  cargo test --locked -p elysian-platform-helper -- --nocapture > "$replay_dir/rust-helper.out"
  bash compat/replay-host.sh /absolute/path/rust-anything "$replay_dir/go-helper.out" "$replay_dir/rust-helper.out" helper
)
```

2026-11-30 验证结果为 114/114 回放通过。临时 Rust 变异程序将一个合法 socket 路径输出改错，回放得到 113/114 并返回失败。回放规范化外层回执 JSON，stdout、stderr 和文件内容保留字符串原文。监听状态、文件权限、总时限和进程回收由独立测试覆盖。Linux amd64／arm64 均通过工作区测试与双入口 HTTP 冒烟测试，并在隔离容器内分别以普通用户和 root 核验 socket 清理。Go 日志库互操作测试通过单独的 `--log-storage-interop` 入口执行。

Supervisor 的 12 个真实容器场景由 `compat/verify-supervisor.py` 执行，固定 Go 回执保存于 `compat/supervisor.json`。覆盖二进制 stdio、非零退出码、工作区文件与元数据、符号链接／硬链接／FIFO 拒绝、脱离进程组且保持输出管道的子孙进程、父进程断开、协议错误、重复 JSON 字段、HTTP 授权与拒绝、CONNECT 双向数据和启动失败。容器使用非 root 身份、只读根文件系统、无网络和能力清空。两种 Linux 架构在矩阵末尾运行同一套断言。

```sh
(
  set -e
  supervisor_dir=$(mktemp -d)
  trap 'rm -rf -- "$supervisor_dir"' EXIT
  bash compat/verify-go.sh --supervisor-binary "$supervisor_dir/go-supervisor"
  python3 compat/verify-supervisor.py "$supervisor_dir/go-supervisor"
)
candidate=$(jq -r 'select(.target.name == "elysian-candidate" and .executable) | .executable' "$ELYSIAN_LINUX_ARTIFACT_DIR/aarch64-example.json")
python3 compat/verify-supervisor.py "$candidate"
```

流式验证对比重组后的输出字节、目标授权请求、退出帧和归档文件事实，流分片大小与 TAR 填充字节由各自实现决定。父进程 Docker 任务账本、Harness 恢复、生产发布与整体内存基准属于后续验收。

Agent Worker 的输入与固定 Go 回执保存于 `compat/worker.json`，逐字比较 stdout、stderr 与退出码，覆盖批处理、动态模型循环、恢复游标、审批暂停、取消、重复身份、错误字段类型、无效 Unicode、数字原文、帧长度及 JSON 深度。Linux 矩阵在 amd64／arm64 上验证 Go 父进程与 Rust 子进程，以及 Rust 父进程分别与 Rust、冻结 Go 子进程的真实管道互操作。Rust 父进程测试还覆盖握手失败、替换参数、无依据的结束帧、并发占用、取消后复用、子进程退出后迟到的父侧回执和有界 stderr。

```sh
(
  set -e
  replay_dir=$(mktemp -d)
  trap 'rm -rf -- "$replay_dir"' EXIT
  export CARGO_TARGET_DIR="$replay_dir/target" CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0
  bash compat/verify-go.sh --worker-receipts > "$replay_dir/go-worker.out"
  cargo test --locked -p elysian-agent-worker -- --nocapture > "$replay_dir/rust-worker.out"
  bash compat/replay-host.sh /absolute/path/rust-anything "$replay_dir/go-worker.out" "$replay_dir/rust-worker.out" worker
)
bash compat/verify-go.sh --worker-interop /absolute/path/to/linux/elysian-candidate
bash compat/verify-go.sh --worker-parent-interop /absolute/path/to/linux/agent_worker_process
bash compat/verify-go.sh --agent-gate
```

Docker 验证让冻结 Go 与 Rust 连接同一组 Unix socket 夹具。回放比较 78 条 HTTP 状态和 JSON 回执，覆盖 Engine 版本、容器和镜像视图、镜像源预设与输入校验、镜像搜索、标签查询、普通拉取和删除，以及容器创建、启停、重启和删除。创建夹具也核对发给 Engine 的白名单请求体。流式拉取另行验证 NDJSON 分片、同刻只允许一次拉取、断开时取消及最终镜像回读。镜像源测速校验公网 HTTPS 目标及匿名鉴权地址，按 10 秒总预算读取最多 1 MiB 的 Alpine 层样本。真实 Worker 测试经 SQLite、Kardia 和 JSONL 验证冻结的工具目录。执行 `bash compat/verify-go.sh --docker-observation-catalog` 可重新导出这些目录。

Web 容器操作以 Engine inspect 返回的完整身份加锁，并核对旧容器操作和数据库部署账本。中断的旧任务以结果未知恢复，既有工具回执和核实证据随原记录保留。启停和重启在引擎响应后回读容器，删除仅使用非强制 Engine 请求。客户端断开后，已受理操作继续持有容器租约、数据库租约和维护锁直到回读结束。创建在本地镜像和容器清单上校验名称、端口及重启策略，启动命令按 argv 发送。绑定挂载核对解析后目录、逐级创建缺失目录，并在派发前复核。Engine 明确拒绝启动时尝试撤销，随后按原契约报告结果。测试验证别名并发、重启事件顺序、旧任务屏障和操作审计。裸机端口自动放行和删除后同步使用 Docker 防火墙的归属账本。

Agent 的 `docker_container_update` v1 支持原地更新重启策略、CPU、内存与 PID 限制。它沿用冻结 Go 工具摘要和 `state/agent-container-operations`，以完整容器 ID 和原参数绑定请求编号，写入后通过 Engine 回读确认。结果未知会阻止同一容器的后续操作，管理员核实只追加证据。Linux 双架构矩阵验证冻结 Go 在途记录的恢复，以及 Go 对 Rust 成功、未知和未受理回执的读取。本机运行 `compat/verify-rust.sh` 时可设置 `ELYSIAN_TEST_DOCKER_UPDATE_GO=1` 纳入这项互操作验证。

Rust 防火墙 HTTP 接入端口、IP 和转发规则、系统同步、总开关、禁 Ping 与逐端口防扫描。迁移沿用既有的规则 ID、双栈 UFW 配置标记、备份和 `data/firewall.sqlite` 时间账本。写入由系统锁串行化，并持有维护许可直到回读结束。更新 UFW 规则文件时保留同批原文，启用或回读失败时尝试恢复并核对原规则。 在隔离 Linux arm64 与 amd64 中使用真实 UFW、iptables 和 ip6tables 验证了规则读写、双栈防扫描、解封、旧 SQLite 时间账本和注入启用失败后的回滚。转发备注中的反斜杠需要按 iptables-restore 的规则转义，冻结 Go 会显示转义原文，回滚构建需识别该段标记以还原备注。

系统账号包括列表、创建、更新、删除和同步五个 HTTP 入口。读操作通过 NSS 获取账号资料，写操作调用系统账号工具并在维护许可内回读结果。双架构脚本在断网 Debian 容器中覆盖账号状态转换、最后一个 sudo 成员保护、SSH 授权文件的符号链接边界、删除保留主目录和操作日志脱敏。账号域的冻结 Go 测试可用 `bash compat/verify-go.sh --security-gate` 重跑。

SSH 已接入冻结清单中的 14 个 HTTP 入口。配置写入经 OpenSSH 预检，保留配置权限与备份，端口变更先核对 UFW 再核对实际监听。SSH 与系统账号共用写入锁及维护许可。私钥随创建响应下发，公钥读取、账号备注和登录历史按冻结的 Agent 目录约定投影。[`compat/verify-ssh-linux.sh`](compat/verify-ssh-linux.sh) 在断网 Debian 容器中使用 OpenSSH、iproute2 和 UFW 验证端口占用回滚、实际公钥登录和操作审计。挂载模型运行测试程序时，同一夹具还回放三个历史安全工具并核对持久化回执。2026-12-03 的 ARM64 Ubuntu VM 全新安装演练通过 systemd 的 SSH socket 激活。

SQLite 托管接入原有七个 HTTP 入口，覆盖列表、创建、流式导入、快照下载、删除、重新核对和清理登记。服务复用 `config/sqlite-databases.json` 和 `data/sqlite`，写入经维护许可和域内互斥，按 `pending`、`active`、`deleting` 保留对账状态。Linux 的管理 Worker 先进入 SQLite 数据目录，再切到 UID/GID 2001。该步骤使用 `SYS_CHROOT`、`SETUID` 和 `SETGID`，面板数据根目录可维持 `0700`。快照包含已提交 WAL 数据，每条流在结束或断开时释放并发名额。

SQLite HTTP 专项覆盖旧登记恢复、失败上传清理、快照并发限制、鉴权和维护写入拦截。`compat/verify-go.sh --sqlite-interop <HTTP 测试程序> <elysian-candidate>` 用冻结 Go 创建登记和带已提交 WAL 的数据库，Rust 下载快照后重新导入，最后由 Go 核对登记、读取快照中的原记录并继续写入。HTTP 专项、隔离 Worker 权限测试和冻结 Go 双向夹具均在 Linux arm64／amd64 通过，amd64 使用 ARM 宿主的兼容执行。

容器数据库接通列表、创建、凭据读取、重新核对、接管、解除接管、删除容器及专属卷和清理登记。沿用 `config/databases.json`、完整容器 ID、镜像与端口投影，以及凭据缓存控制。托管创建先落待核对登记，再启动并回读。托管删除分别确认容器与卷已消失后再清理登记。接管核验复核 exec 的完整身份和退出状态，解除接管检查旧部署账本。SQLite 路由独立于 Docker Engine 可用性。

本机 Docker Desktop 的 Linux arm64 已用 MySQL 8.0、MariaDB 10.11 和 Redis 7 验证面板创建、凭据读取、客户端登录和删除。Redis 额外验证了保存 ACL 后重启可继续使用该 ACL。设置 `ELYSIAN_TEST_DATABASE_LIVE=1` 可通过 `compat/verify-rust.sh` 重跑。

Kardia 可装载冻结 Go 目录中的 `database_instances` v1 和 `database_provision` v1，并与 Web 共用数据库实例服务。部署按原格式持久化任务、请求摘要和变更证据。同号重试返回原任务，重启将中断的任务置为结果未知并继续保护实例。新实例按选定档位配置内存、CPU 和 PID 上限。MySQL、MariaDB 和 Redis 在容器内管理逻辑库与专属用户，凭据只在登记中保存。六个已退役数据库读取工具按历史摘要返回原 `database-retired` 回执。

普通聊天的数据库部署恢复入口可核对原任务身份、持久化取消请求、封存确认未受理的请求，并追加管理员核实证据。原提交者退出后，Harness 先提交并同步核实意图，再进入域账本。管理员对账先核对原 exec 已退出，再回读逻辑库、用户权限和 Redis 落盘证据，完成后同事务释放 Harness 屏障并追加时间线事件。已保存的核实决定可继续处理，原始回执与终态报告保留。

后台与 `/api/agent/runs/{id}/verify` 共用数据库任务结算。运行中进度进入聊天时间线。暂时读不到状态时保留资源保护，持续 30 秒后持久化为结果未知并退避核实。可信终态在同一 SQLite 事务中保存回执、计量、模型恢复游标、保护状态、时间线事件和 outbox。晚到回执可结清已取消运行的保护，原终态报告保留。

普通聊天的 `database_provision` v1 已接通 Web 审批列表和决定接口。`ask`／`assist` 暂停 Worker 并保存原操作，批准绑定目录摘要、原参数、请求编号和资源声明。同一决定可重试，批准前校验排队容量，待审批上限为 32 个，审批在 24 小时后过期。`full` 按持久化许可直接派发。写入前保存资源租约、执行屏障和原任务身份，等待 JSONL 同步，并复核维护许可与审批状态。受理后记录 `waiting-task` 并接入同一结算器。旧的未知变更会阻止新的外部写入。候选进程测试经公开 HTTP、真实 Worker 和隔离 Docker 通道验证拒绝、维护期冻结、重启后批准、重复决定、直接派发、匹配原请求的结算及未知屏障。旧数据库工具按冻结描述符和退役回执处理。其他写工具的历史目录仍需完成存量数据验收。存量工作流中的数据库部署接续见下文。

Linux arm64 与 Linux amd64 各通过四项数据库 HTTP 夹具和两项 Kardia 工具测试。测试在断网 Debian 容器中运行，amd64 使用 ARM 宿主的兼容执行。

终端 v3 由同一个 Rust 登记簿管理主机 PTY 和 Docker exec。Web 继续通过原路径新建和接管，列表展示创建登录归属，显式结束沿用维护期豁免。终端输出驻内存，每条会话保留 512 KiB 原始字节，以提交偏移续传，通过独立的 256 KiB 确认窗口隔离慢连接。凭据无法核验时结束驻留会话。Docker 以完整容器和 exec ID 复核退出，清理命令同时识别 PID 与进程启动时间。退出未确认时结束接口返回 503，隔离会话并保留配额。

Linux arm64／amd64 各通过六项终端测试，覆盖双入口、真实 PTY、输入权、凭据失效、背压与回放前缀。本机使用真实 Docker Engine 验证容器终端接管、尺寸回读、退出码及清理，并注入 exec 状态读取失败验证隔离和恢复。设置 `ELYSIAN_TEST_TERMINAL_LIVE=1` 可由 `compat/verify-rust.sh` 重跑真实 Docker 测试。冻结 Go 的终端门禁由 `compat/verify-go.sh --terminal-gate` 运行。实际 Chromium 输入源和裸机 systemd 维护窗口仍需在发布演练中核对。

`GET /api/docker/events` 经现有鉴权与回环网关发送事件。首订阅打开 Engine 流并启动采样，末订阅关闭流和采样。最近 256 个非采样事件与最后一拍采样用于游标恢复，慢连接超过队列容量或连续 30 秒无法写出时可重连。测试使用隔离 Unix socket 和真实前后端回环连接，覆盖分片事件、容器与镜像防抖、采样缺值续用及淘汰、订阅额度、游标回放和关停。

```sh
(
  set -e
  replay_dir=$(mktemp -d)
  trap 'rm -rf -- "$replay_dir"' EXIT
  export CARGO_TARGET_DIR="$replay_dir/target" CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0
  bash compat/verify-go.sh --docker-view-receipts > "$replay_dir/go-docker-views.out"
  cargo test --locked -p elysian-panel --test http docker_view_receipts_match_frozen_go -- --nocapture > "$replay_dir/rust-docker-views.out"
  bash compat/replay-host.sh /absolute/path/rust-anything "$replay_dir/go-docker-views.out" "$replay_dir/rust-docker-views.out" docker-views
)
```

Harness 互操作使用 Linux 矩阵生成的 `harness_store` 测试程序。夹具覆盖跨进程写锁、Go→Rust→Go 的会话和 JSONL 接续、Rust 建库后 Go 写入、提交后退出时 Go 从 WAL 补齐副本、冻结 Go 历史读取、原始数值和 Unicode 转义的逐字比对，以及 v12 副本重建在替换前和确认前的恢复。11 种旧库分别由冻结 Go 和 Rust 升级，对比最终结构、序号、附件、outbox 和 JSONL 字节。额外覆盖受影响 Run 的终态报告、工作流 v1／v2 取消、损坏副本和 SQLite 事务失败。另注入 Rust 替换副本后确认失败，验证 Go 可读取新库并确认已发布的副本。批处理夹具验证入队去重、Go 入队后 Rust Worker 执行并由 Go 回读、取消时保留已取得的回执、未停止时暂停后续派发及重启保护。真实启动入口测试使用 Agent 运行配置控制并发，并在重启后重试同一个请求编号，核对原 Run 和工具回执。

历史工作流 v1／v2 的审批与条件步骤接入 Rust Worker 调度。队列领取在事务中复核容量，原子保存 Run、工作流尝试、节点和事件，再等待 JSONL 水位。步骤使用冻结 Go 的审批摘要、模型加载预算、精确 JSON 数值、绑定和作用域输出规则。输入绑定失败保留原尝试的失败记录。完成控制步骤后保存后继步骤的就绪状态或最终输出。测试覆盖重启接续、事务回滚、维护期间审批拦截和候选进程经 HTTP 批准。

历史 v2 工作流的并行、循环和子工作流支持展开、重启接续及汇合。子工作流按实例固定的定义修订验证输入。分支拥有独立任务、作用域、工作区和记忆副本。汇合验证父版本，将分支新增与变更文件归入 `.workflow/<节点 ID>/<分支序号>/`，再与节点结果一并提交。SQLite 明确回滚时清理候选归档，提交结果未知时保留。冻结 Go 基线和 Rust 回归测试覆盖超出 JavaScript 安全整数的值、空循环、循环超限、固定子流程修订、分支隔离、工作区汇合及重启接续。Rust 另验证父版本冲突、提交故障和候选进程重启后继续经 HTTP 批准并行分支。工作流管理 HTTP 入口按 ADR-0043 保持退役，冻结 Go 与 Rust 均验证旧路径返回 404。

历史 v1／v2 工作流的独立操作使用固定模板、输入与快照领取原 Run 或晋升下一节点。派发经同一审批、维护许可、资源租约及 JSONL 水位门禁，核对作用域、参数和工作区版本。活动时间按工作流与单次 Run 的剩余额度预留，回收执行槽时结算。操作结果保留调用身份与预算，并在一个事务中推进步骤。候选进程验证两版平台采样直接执行、数据库操作等待审批后重启、资源阻塞时等待并接续原任务，以及无模型请求的回执账本。

历史 v1／v2 工作流的模型步骤按原模板、模型修订、能力目录及作用域运行。待审批状态跨重启保留，批准后继续原工具调用，资源释放后复用原参数和请求编号。结构化收尾使用固定的 `workflow_finish` 请求，保留精确 JSON 数值。公开答复、工作记忆、输出回执引用和步骤推进在同一事务提交。记忆整理只接受本次请求或既有有效记忆中的证据。候选进程测试验证两版平台采样和数据库部署回执接续、超出 JavaScript 安全整数的输出，以及拒绝不合固定 Schema 的输出和未经确认的记忆证据。

历史非持续普通聊天按原 Worker 协议版本领取，在最终答复后请求一次受限的记忆整理。完成时释放会话。固定为 evidence-recovery/v1 的历史 Run 对暂时模型故障最多重试两次，等待 1 秒和 3 秒，并叠加最多 30 秒的 Retry-After。失败请求和恢复事件先写入账本，每次重试继续受原预算约束，取消结束退避并保留已取得的事实。测试覆盖 v1 和 v2、答复可见性、记忆证据、限流接续、用尽预算及取消。

持续普通聊天先为模型输出预留上下文，再于输入达到剩余容量的 80% 时整理可移除的同任务事实。固定目标、本轮输入、最新计划和已加载技能继续随推理发送。整理请求只包含 `store_working_memory` 和可容纳的完整事实组，并核对记忆修订及证据范围。模型回执、记忆版本、覆盖游标、运行事件和 outbox 共同提交，等待 JSONL 水位后继续推理。主动整理的结果无效时可继续使用原先可容纳的请求。上下文超限而必须整理时，模型限流按同一逻辑请求退避，重启后依据同一任务事实续做。候选进程测试验证未达阈值时直接推理、无效证据回退、成功压缩后重启、超限整理，以及限流续跑时不会重复执行原工具。冻结基线可用 `bash compat/verify-go.sh --context-compaction` 重跑。

持续普通聊天的 JSONL 副本故障持久化为 `waiting-storage`。原 Run 释放 Worker，保留 SQLite 历史和已完成的工具回执。退避期满且副本恢复后，按原 Run、目录摘要及执行保护接续。完整模型响应中有未加载的工具或参数违反固定 Schema 时，整批拒绝并记录失败请求。纠正提示从持久记录恢复。相同提议及工具定义重复失败时转入诊断，三轮仍无新证据则停止。冻结基线可用 `bash compat/verify-go.sh --continuous-recovery` 重跑。

持续 Run 可在 Agent Worker 退出后恢复检查点。同一工具执行进度下最多恢复三次，第四次中断保存为 `no-progress`。新增工具执行事实后重新计数。历史非持续 Run 的 Worker 丢失以 `worker-lost` 收尾。已有未结操作优先保留核实和派发保护。Linux 矩阵会终止真实 Worker 子进程并核对持久状态。

已执行的工具失败按原调用回执和规范化参数判断是否重复。同一方法三次失败后，持续 Run 持久隔离该方法并整批拒绝包含它的提议。同一目标取得新的成功证据后解除隔离。可选失败分析只接收已持久化的公开执行事实，最多请求一次且禁用工具。总结期间面板重启后，原 Run 以已有事实收尾，保留原回执。

Harness 的只读查询在独立 SQLite 连接上读取一致快照。`SQLITE_INTERRUPT` 时先释放结果和事务，再更换连接完整重读一次。仍中断的持续 Run 保存为 `waiting-storage`。写事务不重试，读取恢复不会解除写入故障保护。

历史审批过期由后台事务处理。已派发但结果未知的操作继续保有执行保护。管理员可为历史工作流提交对账证据，重复确认只释放一次结果预留，原终态报告与工具回执保留。已终止 Run 的异步任务可在取得可信回执后结算结果额度及释放执行保护，Run 保持终态。对于已受理的 v1／v2 工作流任务，Rust 在同一事务保存回执、游标、计量与执行保护。独立操作用固定模板校验结果，完成后推进后继步骤或结束作用域。模型步骤保存原 Run 和游标，已取消或维护冻结的步骤只收回执。未知结果关闭当前工作流的推进，后续可信回读可解除原操作的保护。测试覆盖存储重开后的后台结算、JSONL 同步、事务回滚、重复观察及回执失败。旧数据库任务的已登记对账在重启后继续核验。

```sh
bash compat/verify-go.sh --harness-store-interop /absolute/path/to/linux/harness_store /absolute/path/to/linux/elysian-candidate
```

2026-11-30 的 Worker 回放结果为 118/118。临时 Rust 变异构建将审批暂停识别改错，回放得到 116/118，`agent-approval` 和 `agent-tool-approval` 失败并返回非零退出码。SQLite 独立测试覆盖真实 WAL 数据的 VACUUM 快照、重开读取、分片与乱序应答、EOF 尾帧、异常退出、所有在途请求的超时中断、错误码、并发关闭及取消关闭等待后的回收所有权。Linux root 夹具仅开放 SETUID／SETGID 能力，验证切换到 UID/GID 2001。当前候选的验证环境、Go/Rust 互操作记录与发布条件见 2026-12-03 切换验收。

正式名称入口的 Linux 矩阵验证端口配置、进程与 CLI 版本、交互改密取消与终端恢复。设置 `ELYSIAN_WEB_DIST` 时还验证真实双入口、首启账号、重启保留凭据和静态资源。凭据互操作使用临时目录，由冻结 Go 创建管理员，Rust CLI 改密，再由 Go 核对用户名、代次及新旧密码。

GitHub 的原生 Linux 双架构 Rust 构建启用 `ELYSIAN_TEST_NATIVE_FIREWALL_WATCHER=1`，验证 Docker 防火墙同步进程在升级与回滚时的 `/proc` 可执行文件身份。该夹具以 root 运行，系统服务调用使用临时目录中的替身，进程身份由 Linux 内核提供。Apple Silicon 上的 Rosetta 将 amd64 的 `/proc/<pid>/exe` 解析为解释器路径。具备独立 x86_64 内核的全系统仿真也可验证进程身份，正式候选包仍由原生 runner 构建和验收。

```sh
bash compat/verify-go.sh --auth-interop /absolute/path/to/linux/elysian
```
