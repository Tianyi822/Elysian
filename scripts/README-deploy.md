# Elysian systemd 预编译部署

正式安装支持 Ubuntu/Debian、systemd、Linux amd64 或 arm64，需 root 与访问 apt、所选平台 API 和 Release 资源的网络。2 GiB 服务器无需本机编译；在线更新要求至少 128 MiB 可用内存与 1 GiB 可用磁盘，备份数据还需额外磁盘空间。

## 安装与引导

国内服务器使用 Gitee：

```bash
curl --proto '=https' --proto-redir '=https' -fSL \
  https://gitee.com/Chentyit/Elysian/raw/main/scripts/install-release.sh -o install-release.sh
sudo env ELYSIAN_RELEASE_SOURCE=gitee bash install-release.sh
```

国外服务器使用 GitHub：

```bash
curl --proto '=https' --proto-redir '=https' -fSL \
  https://raw.githubusercontent.com/Tianyi822/Elysian/main/scripts/install-release.sh -o install-release.sh
sudo env ELYSIAN_RELEASE_SOURCE=github bash install-release.sh
```

入口脚本、下载器和安装包均从所选平台获取，来源通过 `ELYSIAN_RELEASE_SOURCE` 传入整个安装过程，只接受 `github|gitee`，未指定时默认 `github`。指定完整已发布提交时，在上述对应的 `sudo env` 命令中追加 `ELYSIAN_COMMIT=<40位SHA>`，保留来源参数。

入口下载到文件后再执行，缺少的 Python 3、curl 和 CA 证书由 apt 准备。安装器默认选择所选来源最新就绪的正式 `v*` 版本。双架构索引绑定正式标签对应的完整提交、两个架构包及其 SHA256。GitHub 索引和附件同时核对 API 提供的 SHA256，历史 GitHub 版本可读取同一提交的 `build-<SHA>` 安装包。安装器验证发布清单、两个程序的摘要和 Linux ELF 架构，运行 `release-info` 核对编译时提交后进入安装切换。下载与解包有文件数量、大小和时间限制，拒绝链接、特殊文件与路径越界。目标产物未完成时等待所选平台流水线完成后重试，不回退服务器构建、不自动换源。

服务器不安装 Go/Bun，也不创建构建账号。包内包含面板单二进制（Web、API 与 CLI）、无需额外运行时的 `platform-helper`、发布清单和安装卸载脚本。安装器检测并准备 Docker、Caddy、OpenSSH 和 UFW，平台依赖阶段及归属核验继续有效。已有 Go/Bun、缓存和旧构建账号不会在升级时自动删除，卸载仍兼容这些组件。

**旧版首次迁移必须使用上述入口**：运行中的旧更新程序仍含源码构建门槛，从旧设置页直接点更新无法绕过它。确认没有活动维护或未完成恢复后运行入口；下载校验期间旧服务继续运行，切换前备份，启动或健康检查失败恢复原程序、数据、单元与本次涉及的面板规则。环境文件 `/etc/default/elysian` 保留。源码克隆内执行 `scripts/install.sh` 同样下载安装包，不执行源码构建。

从曾发布的 Rust 版本原地切回 Go 时，使用上述安装入口并以 `ELYSIAN_COMMIT` 固定新 Go 正式版本的完整提交。该安装事务会同时切换面板程序和 systemd 启动前的独立维护恢复程序，保留一致性数据备份。安装后核对活动 Docker 防火墙进程与 `/opt/elysian/docker-firewall/elysian` 的文件身份一致。切换期间原 Web 终端会话随面板退出结束。

## GitHub 发布

[release.yml](../.github/workflows/release.yml) 仅在推送新的 `v*` 版本标签时运行，在原生 Linux amd64／arm64 runner 上使用 Go 1.27.4 构建 `elysian` 与 `platform-helper`，并将前后端绑定到该标签对应的完整 SHA。两个架构的 Go 安装包、SHA256 与双架构就绪索引直接发布到正式标签，正式包只由标签推送触发。重跑会复用并核对已上传字节。

仓库 Actions 需要可用的 Ubuntu amd64／arm64 runner，发布 job 使用 `contents:write` 权限；工作流未完成或构建失败时目标提交不可安装。`scripts/build-release.sh` 仅供 CI 或开发者构建，服务器安装和在线维护不调用。

## Gitee 发布与双端推送

[.workflow/release.yml](../.workflow/release.yml) 使用 Gitee Go 的 `version: 1.0`、`triggers.push.tags.prefix: [v]` 与 `stages/steps`。x64 Ubuntu runner 使用按 SHA256 核验的 Go 1.27.4 工具链并以 `CGO_ENABLED=0` 交叉编译，生成 Linux amd64／arm64 的 `elysian` 与 `platform-helper` 静态程序。amd64 执行安装准备冒烟，arm64 通过 QEMU 执行两个程序。两种架构都用 `release-info` 核对 Go 运行时和内嵌标签。Bun 1.4.2 用于前端构建和打包。

首次设置：在 [Gitee 仓库](https://gitee.com/Chentyit/Elysian) 开通 Gitee Go（账号需已绑定手机号），从仓库现有 `.workflow/release.yml` 导入流水线，启用自动触发并设置串行执行，避免同一提交并发发布。将具有本仓库发布权限的 Gitee `projects` Token 保存为密文通用变量 `ELYSIAN_GITEE_TOKEN`，并保留 YAML 中 `ref_variable` 对该变量名的关联；不得将值填入 YAML、Git URL、命令行或提交记录。若账号配置只支持会入库的普通明文参数，应先配置平台安全凭据注入，不能把 Token 当普通参数保存。手机号验证和凭据录入由账号持有人在 Gitee 完成。导入优先复用已有 YAML；若平台生成初始化提交，先将该提交合并回本地及 GitHub，避免推送冲突。

两站均从标签对应的提交读取发布脚本。新版本使用未占用的 `v*` 标签；正式版本标签必须使用 annotated tag，其附注会作为 Release 更新说明由发布脚本自动写入两站正文，再追加安装包说明与下载链接。可在 OpenCode 中使用全局 `release-tag` skill，由模型读取上一个 `v*` tag 到当前 HEAD 的全部改动后编写中文说明、创建 tag 并推送。Gitee 工作流只依赖已同步的 tag 对象，不要求浅克隆保留完整历史。

构建、程序校验和双架构打包全部成功后，流水线只创建一个正式 `v*` Release，直接上传两个安装包与 SHA256 文件，最后上传 `release-index.json`；不创建 `build-<SHA>` 标签或预览发行版。索引 schema 为 `elysian-release-index/v1`，包含统一项目身份 `Tianyi822/Elysian`、完整提交、`linux` 和两个架构包的名称、大小与 SHA256。没有有效索引或缺少任一架构的版本不可安装。上传期间正式条目可能已可见，安装器和在线更新都只接受附件完整且索引有效的版本。下载仅允许 HTTPS 的 `gitee.com` 与其官方附件域名 `foruda.gitee.com`。

未完成发布的重跑核验并复用已有包，补齐缺失附件；已有文件异常时保留并报错，不删除或覆盖。完成后的正式包不变，重跑会匿名回读全部五个附件并核验。普通 Gitee 仓库单附件上限 100 MB、总附件上限 1 GB；发布前检查已知 Release 附件占用，普通仓库附件也计入平台总额度，最终以平台实际限制为准。额度不足明确失败，历史不自动清理。平台 API／上传结果未知时重跑先回读原标签和附件。

显式合并已有双发行版使用 `python3 -B scripts/migrate-gitee-release.py <v版本> <完整SHA>`，凭据仅经安全环境变量 `ELYSIAN_GITEE_TOKEN` 注入。脚本先核对 Gitee main 已部署同版本下载器，验证原包、同提交标签与双架构摘要，再按原字节复制五个附件，索引最后上传；匿名回读验证通过且正式版说明已更新后，才删除对应预览 Release，保留 Git 标签。失败可重跑，不覆盖冲突文件，不自动清理其他历史。旧版面板不识别单正式版布局，须通过最新安装入口原地迁移到包含新下载逻辑的版本，保留数据和配置。

```bash
bash scripts/configure-push-remotes.sh
# origin 仍从 GitHub 拉取，两条 push URL 分别推向 GitHub、Gitee
# Git 凭据仍由各平台自己的 credential helper／账号设置提供
git push origin main
# 版本标签打在包含工作流的待发布提交上；使用一个尚不存在的 v* 标签
git push origin <v版本标签>
# 某站失败后只补推该站，核对相同分支／标签与完整提交
git push gitee main
git push gitee <v版本标签>
# GitHub 单站补推用完整 URL
git push https://github.com/Tianyi822/Elysian.git main
```

双站推送不具备跨平台原子性；某站失败不会撤销另一站，不能用强推覆盖分歧。普通分支推送只同步源码，不触发发包。旧 `v0.0.1` 不移动，新工作流在后续新标签上生效。只有实际云端触发、双架构附件匿名下载、安装及在线更新验证均通过，才可宣称该来源分发链路已验收。

安装包体积以工作区完整构建实测：amd64 压缩包约 14.6 MB、arm64 约 13.6 MB，独立 Go 辅助程序约 2.9 MB。已发布 `v0.0.1` 的对应包约 50.0／49.1 MB，Bun 辅助程序解压后约 81.3 MB；测试包不作为云端发布或真实 systemd 安装验收。最终发版体积随程序和内嵌 Web 内容变化。

默认前端 `http://<服务器公网 IP 或域名>:48100`，后端 `127.0.0.1:48101`。前端提供页面、静态资源和同源 `/api` 代理，支持 Cookie、上传、SSE 和 WebSocket。正式入口接受 IP 或本机 Host，跨源业务写请求及未允许的域名被拒绝。安装脚本默认启用 OpenSSH（sshd 开机自启），按 `sshd -T` 的实际端口放行 SSH，并在放行面板前端 TCP 规则后启用 UFW；已存在的 UFW 规则保持不动。默认值只在安装时声明，重跑安装脚本会重新声明，之后以安全页的启停与规则为准。面板管理宿主 UFW 的面板 TCP 规则与安全页规则，并核验启用的 IPv6；部署者需自行配置云安全组。此部署方式不配置域名反代、HTTPS 或证书。

既有安装需先运行此脚本完成维护能力引导；此后可在系统设置中改端口、重启与更新。Docker 开发环境保留既有回环端口映射，设置页维护功能不可执行。

## 登录与配置

```bash
# 安装收尾摘要直接展示本次生成的初始密码；事后回查最近一次生成记录：
journalctl -u elysian -b --no-pager | grep '初始密码：' | tail -n 1
# 忘记密码时重置（全部会话失效）
HOME=/var/lib/elysian /usr/local/bin/elysian resetpwd
# 服务管理
systemctl status elysian
systemctl restart elysian
```

安装收尾摘要的「管理员账户」区直接显示本次安装窗口内生成的初始密码（只显示这一次）；沿用既有凭据的重复安装不生成新密码，摘要如实标注并给出回查命令。systemd 日志会保留多次安装的初始密码记录，上述查询仅显示本次系统启动以来最近的一条生成记录；密码已修改或重置后，该记录不再代表当前密码。重新安装保留有效凭据时沿用原密码，不生成新初始密码；已有凭据文件不可用时拒绝自动覆盖，并提示检查权限或执行重置命令。

`sudo ely resetpwd` 直接进入重置密码。国内用 `ely upgrade --source gitee` 更新面板，国外用 `ely upgrade --source github`。`sudo ely uninstall` 卸载面板，`ely help upgrade` 查看来源、版本策略和确认参数。Agent 在 Web 面板中使用。

`resetpwd` 在交互终端中分行显示账号、密码要求与会话失效提醒，两次输入均不回显；过短或不一致时就地重试，Ctrl+C 取消，成功与失败分开显示结果。输入结束或取消后恢复终端属性与行首位置。管道或文件输入按顺序消费两行，校验失败直接以非零状态退出，不自动重试，也不输出密码。

服务以 root 运行以执行宿主安全操作，SQLite 子进程降权到 `elysian-sqlite`（UID/GID 2001）。`HOME=/var/lib/elysian`，因此数据根为 `/var/lib/elysian/.Elysian`。`/etc/default/elysian` 可配置 Docker/Caddy socket 等环境覆盖；端口仅使用 `config/panel-network.json` 的 `frontendPort` 和 `backendPort` 两个整数，配置损坏拒绝启动。请优先在设置页「保存并重启」修改端口，手写文件不会自动迁移 UFW 规则。

程序版本在 `/opt/elysian/releases`，`current` 符号链接原子选择当前版本，`/usr/local/bin/elysian` 指向当前程序。root 拥有的维护程序在 `/opt/elysian/maintenance`；在线任务执行当前程序的独立副本，不受服务停止影响。

## 登录日志归属地

在「平台日志 → 登录日志」点击搜索框右侧的「获取归属地」，可一次更新全部留存记录，包括已有归属地、未加载和被筛选隐藏的记录。每批对同一公网 IP 只查询一次，结束后统一写入并刷新列表。查询失败或受限的记录保留原值。手动获取无需开启自动查询，也不会改变开关。

「在线归属地」开关默认关闭，设置保存在面板日志数据库中。开启并确认后，面板会在后台为成功和失败的新登录查询归属地，并逐步补全历史记录中的「未知」。关闭后停止自动查询，已保存的归属地继续保留。

两种方式都通过 HTTPS 向 [IP 数据云](https://github.com/ipdatacloud/ipdatacloud-ip-query) 提交公网 IP 和固定的接口来源标识，服务器需能访问 `app.ipdatacloud.com`。面板每秒最多发起一次查询，公网 IP 较多时需要等待。查询不阻塞登录。日志支持按地区和运营商搜索，经过代理时可能显示代理出口所在地区。

## 设置页维护与更新

设置页展示当前端口和提交。端口维护提交后显示新旧地址、阶段和日志；新入口完成事务后自动跳转，等待超时保留新旧地址供手动打开。刷新页面从服务端恢复活动／最后任务。端口或版本变化保留登录会话，修改密码使会话失效。

维护任务以阶段图显示检查、下载、准备、切换与健康核验。安装包传输展示实测字节比例、已下载／总大小及平均速率，完整传输后仍需通过摘要、清单与架构核验；其他阶段不估算百分比。下载快照随任务持久化，传输中至多每秒更新一次，阶段转换与传输结束立即保存。进程状态未知或连接异常时保留最后进度并停止活动动画；旧任务没有字节数据时不估算下载比例。维护日志按本地时间与正文分列，长资源记录分行显示，复制日志保留原始文本。

维护提交先保存 `queued/checking` 任务并派发独立 worker，宿主预检在 worker 内进行；下载前与切换前的全部宿主预检共用累计三分钟预算，下载耗时不占该预算。预检失败成为可查询的失败任务。新增已鉴权的 `GET /api/panel/tasks/by-request/{requestId}` 按精确请求编号返回任务，未找到返回 404。页面发出请求前将版本化编号、操作类型和精确输入保存在同标签页的 sessionStorage；网络失败、超时或 5xx 显示「提交结果未确认」，每两秒按编号继续查询，404 不代表提交失败。刷新与重新登录后继续对账，期间阻止新维护操作；不自动重发写请求，人工重试使用原编号和原输入。

任务轮询网络断连累计两分钟后转入每五秒健康探测，每次请求及响应体读取限时三秒，并响应页面取消。活动更新结束后独立核对同源健康端点的实际提交，只有与目标 SHA 一致才提示成功并刷新；版本不一致保留错误和手动重载入口。历史成功任务不会自动刷新页面，迟到响应不能跨任务或登录代次更新展示。

面板更新默认使用 [GitHub：Tianyi822/Elysian](https://github.com/Tianyi822/Elysian)，可在设置页显式选择 [Gitee：Chentyit/Elysian](https://gitee.com/Chentyit/Elysian)。CLI 对应 `ely upgrade --source gitee`，非交互可用 `ely upgrade --source gitee --yes`。检查、更新日志、预检、任务与下载固定同一来源，网络失败不自动回退。两站包内使用统一项目身份，实际下载仓库固定映射，不接受任意仓库地址。两站均选择正式 `v*` Release，指定完整 SHA 时须匹配正式标签。更新器验证两站正式版的双架构索引，也能读取历史 GitHub 固定提交包。切换来源后重新检查，原 requestId 不能改投；旧提交策略任务仍可对账，新的更新请求须重新检查正式版。新任务固定 `precompiled/v1`；历史 Gitee 源码任务只对账与恢复，不重新派发，旧版首次迁移继续使用安装入口。设置页更新日志、CLI 确认页和 Agent 的更新历史统一读取正式发版版本列表（tag、发版说明与可选时间），不再读取提交历史；面板按来源在本地 `state/panel-update-releases-<source>.json` 缓存最多 100 个版本，设置页仍展示最多 30 个，已有版本沿用缓存，仅补充新版本，上游失败时保留已有缓存。

资源预检有效五分钟，展示实测内存、swap、磁盘、负载和 Agent 数量，要求至少 128 MiB 可用内存及 1 GiB 可用磁盘，swap 不计入；不足时保留业务并阻止更新。新任务固定 `precompiled/v1`，不接受旧构建停机清单，不提前停止业务。下载安装包总上限三十分钟，连续两分钟没有收到新数据则中止；下载超时、中断、大小不符与 SHA256 不符分别报告，并保留已接收字节。校验准备上限两分钟；全部通过后进入既有备份和版本切换事务，短暂停面板。切换后健康等待 60 秒，检查两个入口、静态资源和完整提交。失败恢复旧版本与数据，成功保留当前和上一成功版本；旧任务的资源恢复账本及独立收尾保持可恢复。

任务及日志在 `state/panel-maintenance/<任务 ID>.json` 和 `.log`，日志最多 2 MiB、API 分页读取；事务备份在 `backups/panel-maintenance/<任务 ID>`，安装引导备份在 `backups/install-*`。备份含凭据，目录权限为 0700；确认不再需要恢复后由管理员清理备份。切换时复制 config/data/state 并保留权限和属主，不将版本更新误当成密码重置。

## 中断恢复

服务的 `ExecStartPre` 自动检查事务，提交完成则保留，未提交则恢复旧程序、配置、持久化数据及面板规则；活跃独立 worker 持有锁时由其继续处理。恢复失败会阻止服务启动，保留任务与备份。

维护进程状态使用 `alive/dead/unknown`，任务可选返回 `workerStatus` 并保留兼容的 `workerDead`；每次 systemd 核对有独立五秒预算，超时、DBus 错误和异常输出均为 unknown。只有明确 dead、最新记录超过十分钟未推进、已取得 worker 锁且在存储锁内重新核对仍满足条件，才收敛为失败或需要恢复的终态。状态未知时保留任务、worker 文件及维护保护；启动恢复无法确认状态会返回明确错误，修复 systemd 后重试。

排查命令：

```bash
journalctl -u elysian -n 100 --no-pager
journalctl -u 'elysian-maintenance-*' -n 100 --no-pager
# 确认独立维护任务已结束，再停服执行恢复
systemctl stop elysian
HOME=/var/lib/elysian /opt/elysian/maintenance/elysian maintenance-recover
systemctl start elysian
```

不要在独立维护任务运行中手动修改 current、端口配置或事务备份。共享 UFW 规则冲突需先在安全页或宿主处理；面板不会拆分用户的端口段、应用配置或共享规则。安装引导若进程被强制终止，可使用保留的 install-* 目录人工恢复 unit、maintenance、data 分类目录和旧版本，再执行该备份对应的 `maintenance-bootstrap-restore <备份>/firewall.json`。

## Docker 与网站

面板进程、HTML 和静态成品上传与发布、静态启停和回滚可以脱离 Docker 运行。静态站点和域名 HTTPS 由宿主 Caddy 提供。容器、数据库、动态网站、源码构建与 Git 获取使用 Docker Engine。安装脚本在预编译包校验完成后、面板版本切换前检测并安装依赖，先按 worker→operations 顺序取得现有维护锁，并核对持久化维护任务，防止与维护任务和业务写冲突。Docker 已装且响应时只读复用，守护进程未响应时只尝试拉起服务，失败不会覆盖既有安装；缺失时通过 [Docker 官方 apt 安装流程](https://docs.docker.com/engine/install/ubuntu/)，使用 [阿里云](https://developer.aliyun.com/mirror/docker-ce)／[清华 TUNA](https://mirrors.tuna.tsinghua.edu.cn/help/docker-ce/) 提供的 Docker CE 仓库，不下载或执行远端安装脚本。真实验证在同一本机 Unix socket 运行 `docker info` 并请求 `/v1.41/version`。Engine 需要接受面板使用的 v1.41，即使其最高 API 版本更高；CLI 显式指定该目标并清空 `DOCKER_HOST`、`DOCKER_CONTEXT` 和相关 TLS/API 覆盖，不以当前终端的远端引擎代替面板运行通道。仅新装 Docker 设置开机自启，既有安装只报告实测自启状态。Caddy 缺失时经官方 cloudsmith apt 源安装，卸载范围按明确清单与归属、使用状态核验。

`ELYSIAN_DOCKER_MIRROR=auto` 为默认值，按阿里云 → 清华 TUNA → 官方源探测；`aliyun`、`tuna`、`official` 固定单一来源，失败不自动换源。每个来源以短超时读取发布公钥与签名 `InRelease`，主公钥指纹固定为 `9DC858229FC7DD38854AE2D88D81803C0EBFCD88`，真实 GPG/GPGV 核验签名、发行版代号、架构和 stable 频道后才写入 `docker.sources` 与 `docker.asc`。仅支持 Ubuntu/Debian 的 amd64／arm64，发行版或架构不可识别时拒绝写入。既有源若不等于当前候选、存在旧 `docker.list` 或路径权限异常，保留原文件并明确报告；不删除已有 containerd、runc 或其他冲突运行时。apt 使用 `--no-remove` 防止自动移除其他软件，进入 apt 安装后失败不自动换源或重投，保留私有日志、已写配置和首次文件归属供重试核对。

```bash
sudo bash scripts/install.sh                                # 国内源自动回退
sudo env ELYSIAN_DOCKER_MIRROR=tuna bash scripts/install.sh   # 固定清华源
```

宿主 Caddy 必须能遍历挂载根（默认 `/srv`），读取 `wwwroot/<项目名>/.releases/<版本 ID>/app` 下的静态文件。安装器为本机 caddy 组创建 `/var/log/elysian-websites`（root:caddy，0710），面板创建同组的站点子目录（0770）。使用外部服务账号时需核实对应组权限。开发容器应同路径挂载站点目录和日志目录，`ELYSIAN_CADDY_PROBE_HOST` 指向能访问宿主监听的地址，裸机默认回环。域名证书由管理员提供，静态域名站无需独立端口。Caddy 重启后，面板仅在能确认配置归属时自动恢复已启用站点的缺失路由。遇到无法确认归属的配置，面板会保留现状并提示管理员核对。

Docker 与 Caddy 通道分别按安装环境变量 `ELYSIAN_DOCKER_SOCKET`／`ELYSIAN_CADDY_SOCKET`、`/etc/default/elysian` 同名配置、默认 `/var/run/docker.sock`／`/run/caddy/admin.sock` 的顺序解析；显式安装环境覆盖会在同一事务中原子持久化到环境文件，只规范化对应键，保留另一通道、其余项及原权限、属主，保证安装与面板服务使用同一路径。Docker 验证失败时不改写环境文件或 Caddy。路径须为无空白、冒号、引号和控制字符的绝对路径；无法安全解析的配置、符号链接目标及文件冲突会明确拒绝自动改写。

依赖准备前通过 `maintenance-install-check --before-platform-dependencies` 核对维护记录、SSH／宿主端口、网站登记和防火墙，暂缓 Docker 端口查询，允许 daemon 缺失、停止或遗留失效 socket 的机器进入依赖准备。Docker 启动并通过真实协议验证后立即执行不带阶段参数的完整安装预检，冲突或未知结果阻止 Caddy 接入与版本切换；切换前的完整核验仍保留。该阶段参数只对安装预检有效，普通维护、重启与改端口不放宽 Docker 端口核验。

目标 Unix socket 的 `GET /config/` 已返回 HTTP 200 和有效 JSON 时直接复用，Caddyfile 不改写、服务不重启；手工管理的 Caddy 也可按此方式复用。目标未就绪时，安装器只自动接入能核对标准 systemd 启动命令、`caddy` 运行身份及真实 Caddyfile，且自启状态为 `enabled`、`disabled` 或 `enabled-runtime` 的服务；其他链接、别名或静态单元由管理员先准备管理通道。从磁盘配置识别旧的本机 Unix 或回环 TCP 管理端点，读取真实运行 JSON，保留动态路由、证书及其余设置，仅调整管理监听。磁盘候选配置须通过 `caddy validate` 和适配后 JSON 比对；活跃服务通过 `POST /load` 原子应用，不重启，原本停止的服务才启动。最终验证目标 API，并将实际运行 JSON 与候选逐项比对；单次请求限 5 秒、响应限 4 MiB、就绪验证总预算 30 秒，包含请求、重试等待、JSON 解析与配置比较。本机管理 API 请求强制绕过终端 HTTP/ALL_PROXY 代理，确保回环 TCP 和 Unix socket 始终直连。无法读取旧运行配置、识别服务或安全解析超过 256 KiB 等配置时在写入前中止，保留原服务，由管理员用既有管理方式准备通道后重跑。API 原文及证书不会输出到终端。

候选 Caddyfile 的适配比对仅将 HTTP `file_server.hide` 中精确等于本次临时配置文件的路径替换为最终 Caddyfile 路径，以处理 Caddy 自动隐藏输入配置文件的行为；显式隐藏项、路由、证书与其他字段仍须逐项一致。真实运行配置比对不做此替换，保持完整 JSON 核对。

接入事务暂存在 `/var/lib/elysian/.Elysian/backups/platform-install-active` 的 0700 私有目录，记录 Caddyfile、Elysian 专属 systemd drop-in、tmpfiles 和环境文件的原内容、权限、属主及存在性，同时保存原运行 JSON 和服务启停、自启状态。任意应用或验证失败恢复原文件和运行 JSON；管理端点均不可达时尝试恢复文件后重启旧服务并回灌原运行 JSON。恢复失败保留未提交记录并阻止后续安装，修复后重跑；安装启动会在取得同一组维护锁后先恢复未提交事务。恢复成功归档私有恢复记录，候选校验详情保存在归档内的 `validate.log`，该日志与 `journalctl -u caddy` 分别用于检查安装器校验和服务运行；依赖成功提交后清理活动事务。后续面板切换失败不拆散已验证的 Caddy 与环境配置。仅本次新装 Caddy 时声明 `80,443/tcp`；复用 Caddy 不动既有 UFW 规则，未提交依赖事务只撤销可确认由本事务新增的精确规则。摘要分别核对 80、443 及 UFW 已启用的 IPv6，受限来源不会误报为公开放行。IP＋端口网站无需 Caddy，面板不申请、签发或续期证书。

安装阶段头只显示编号与名称；双 TTY 且终端支持刷新时，在终端底部维护一条总体进度条，显示当前动作、转圈与实测耗时，输出行会覆盖并重绘这条状态行，不在滚动历史里留下多条进度条。curl 下载不输出独立进度条，详细输出保存在私有任务日志，失败回显末 40 行并保留完整日志。`NO_COLOR` 只关闭颜色，`TERM=dumb` 与输出重定向降级为纯文本；收尾摘要使用自适应终端宽度的分区横线与对齐键值，全部取实测值。

## Docker 发布端口与 UFW

裸机版本启用 UFW 时，Docker bridge 通过宿主机发布的端口默认拒绝新的转发连接。面板「安全 → 端口规则」和原生 UFW 入站规则按宿主机发布端口生效。以 `12080:80` 为例，规则使用 `12080/tcp`。入站规则的地址族、来源、目标地址、协议及顺序会应用到 Docker 转发。Docker 用户态代理和 host 网络监听继续由宿主机 INPUT 规则处理。

两站共用 [发布构建脚本](build-release.sh)。构建主机从原始前端产物生成单份资源和清单，逐文件解码核对后以 `packed_web` 编入面板。支持 gzip 的客户端直接读取压缩资源，其余请求流式还原原文。资源路径、缓存校验和 SPA 回落保持一致。安装时无需生成文件或配置独立静态资源目录。

正式构建按目标架构编译独立的 Docker 防火墙程序，压缩后内嵌在面板中。两站继续使用原发布清单，旧更新器也可直接交接。面板在生命周期锁内以可信文件描述符核对已安装程序的长度和 SHA256。相同时跳过解压，仍核对 Docker 启动钩子、systemd MainPID、可执行文件身份与内核规则。首次安装或内容变化时流式解压，核对 ELF 架构、长度、gzip 完整性与 SHA256 后原子安装。交接失败会恢复备份并重新核对。候选程序的 `release-info` 和 `docker-firewall-check` 仍执行完整校验。开发构建继续复用面板自身的防火墙子命令。

首次在线更新会在候选面板通过健康检查前启用接管。新安装和后续更新会在切换前预检。Docker 每次启动前同步并核验规则，持续同步由独立的 `elysian-docker-firewall-watch.service` 执行。原生 UFW 修改每两秒检查，面板写入在响应前核验。每次策略变更对新连接生效。UFW 总开关同时控制 Docker 接管。安全页将 Docker 发布端口并入端口规则表，显示宿主端口和协议，容器名附在备注。缺少单端口规则时，可以从对应行添加。容器信息读取和转发接管各有独立的故障提示。支持 Docker iptables bridge，原生 nftables、Swarm、直接路由以及冲突的第三方 DNAT 或已有 ufw-docker 集成需要在升级前处理。故障可查看 `journalctl -u docker -u elysian-docker-firewall-watch`。

升级当前已有 `derper` 和 `frp` 的服务器前，先核对实际发布地址和缺少的授权：

```sh
sudo docker inspect --format '{{.Name}} {{json .NetworkSettings.Ports}}' derper frp
sudo ufw status numbered
```

| 容器 | 容器内端口 | UFW 使用的宿主机发布端口 |
| --- | --- | --- |
| derper | 80/tcp | 12080/tcp |
| derper | 443/tcp | 12443/tcp |
| derper | 3478/udp | 以 inspect 中的 HostPort 为准 |
| frp | 7500/tcp | 以 inspect 中的 HostPort 为准，保留已配置的来源范围 |
| frp | 26755/tcp | 以 inspect 中的 HostPort 为准 |
| frp | 40223/tcp | 以 inspect 中的 HostPort 为准 |

按实际绑定的地址族、地址及批准的来源补齐普通入站 allow 规则。已在 UFW 中匹配的授权直接复用。通过 FRP 管理服务器时，在切换前确认对应的隧道端口已加入规则，并保留一条可用的 SSH 或控制台连接。升级后用 `systemctl status elysian-docker-firewall-watch` 核对服务，再从另一台机器检查允许和拒绝的端口。宿主机回环探测经过自己的网络路径。

## 卸载与验证

`sudo ely uninstall` 是唯一卸载入口（等价于 `sudo bash /opt/elysian/current/scripts/uninstall.sh`，预编译安装随面板放置该脚本），默认彻底清理：先展示程序、四类数据、凭据、日志、缓存、账号及依赖清单，确认后执行；`--yes` 按该清单免交互执行，包含删除全部面板数据。需要保留时显式使用 `--keep-data`、`--keep-dependencies`、`--keep-tools`、`--keep-caddy-config`；`--purge-data` 是默认数据清理行为的兼容参数，`--dry-run` 只预览，全部选项见 `ely help uninstall`。命令需 root，先核对脚本随安装存在再转交执行；脚本接管终端与信号，中途删除 `/opt/elysian` 不影响执行。安装和卸载通过固定生命周期锁串行，卸载同时取得 worker→operations 维护锁；无法确认面板服务停止时，在删除程序与数据前中止。保留数据时保留对应的 `elysian`／`elysian-sqlite` 账号，全部删除才清理三个账号与组。

安装器把新增 Docker/Caddy 包名、安装前不存在的 apt 源与公钥摘要，保存到 root 私有的 `/var/lib/elysian-installer`；复用组件、旧安装和安装前已有的包不自动认领；旧 Go/Bun 收据仍用于卸载核验。卸载只清理可核对的归属：Docker 须无容器（含停止状态）、镜像、卷和自定义网络，并核对可用的 containerd 命名空间；Caddy 须仍与首次软件包默认配置基线及真实运行 JSON 一致。停止或不可达的服务不能当成空服务；任何归属、配置、权限或业务使用异常都保留现场、列为未完成项并非零退出。包清理先用 apt 模拟检查，再用 dpkg 精确 purge 清单，拒绝自动移除其他依赖；apt 源与公钥只删除新增且内容未变的文件。业务数据目录 `/var/lib/docker`、`/var/lib/containerd`、`/var/lib/caddy` 不盲删，恢复备份单独列出由管理员核对后清理。

保留 Caddy 时，默认只精确移除管理接入：配置先备份并 `caddy validate`，候选保留原文件权限和属主；运行配置须与磁盘一致，存在动态路由时拒绝 reload 并保留完整管理通道。热加载显式访问旧 Unix 管理端点，并核验新端点实际配置；失败恢复原配置，结果无法确认时保留辅助文件并明确报告。程序保留但启动文件缺失或服务 failed 也算未完成。已修改的管理文件、源码、SSH、用户 UFW 规则和非本安装器新增的软件不盲删；结尾区分已删除、主动保留、未完成及私有恢复备份，不以统一成功横幅掩盖异常。

安装在平台依赖准备前检查标准 Caddy 服务的启动文件与服务用户读取权限。程序存在但启动文件缺失时直接给出原因；管理员停止 Caddy 后，可使用 `sudo bash install-release.sh --restore-caddyfile /可信备份的绝对路径/Caddyfile` 校验并原子恢复缺失目标，然后继续安装。该选项不覆盖已有文件，不自动选择历史备份，不把配置缺失视为没有网站。

旧安装没有可信收据时，使用 `sudo ely uninstall --remove-legacy-components caddy,docker,go,bun` 明确选择旧组件清理；也可只列部分名称。该选择不写入或伪造安装收据，审计仅记录为显式旧组件清理。程序展示固定软件包、apt 源／公钥、Go/Bun 标准安装路径后统一确认，`--keep-*` 优先。Docker 业务资源检查及 apt 模拟／dpkg 精确清单继续生效；旧 Caddy 仅在标准启动方式、默认欢迎站点、真实运行 JSON 与磁盘一致时清理，动态路由或其他业务配置继续阻止移除。该参数不隐式删除容器、镜像、卷或业务数据，管理员须单独决定其处置。

Docker 包与服务移除后核对 `/run/docker.sock`：拒绝符号链接、非 socket、非 root 所有、多硬链接和仍有监听的端点，仅在连接明确返回 `ECONNREFUSED` 且设备号／inode 未变时删除失效 socket，防止下次安装被遗留路径误判阻塞；无法确认时保留并非零退出。

本地开发通过 `bash scripts/dev.sh up` 启动 Web 和 Go API。后端重建用 `bash scripts/dev.sh restart-backend`，关闭用 `bash scripts/dev.sh down`。现有开发数据卷和 SSH 主机密钥沿用原 Compose 服务身份。Go API 使用开发镜像内的固定 Go 工具链，并复用独立模块与编译缓存卷。Web 的 API、指标历史和 SSE 都经过同源代理。

前端验证为 `bun run typecheck`、`bun run test`、`bun run build`。Go 门禁 `bash apps/server-go/dev-check.sh ./...` 使用独立容器和数据卷。安装脚本测试通过专用 Docker 镜像运行，源码只读挂载，不挂 Docker socket、不发布宿主端口、运行期断网；工具安装、临时文件、Unix/TCP fixture 和真实 Caddy 进程全部在容器内，容器退出后自动删除。纯逻辑自测覆盖 TUI 与依赖辅助函数，事务故障测试覆盖动态路由保留、零重启复用、服务缺失、校验和 API 失败、显式隐藏规则变化、环境持久化失败、跨进程恢复与恢复失败保留记录；真实 Caddy 测试覆盖静态站点自动隐藏配置文件、嵌套路由、热迁移到 Unix 管理端点及原运行配置恢复。

```bash
docker build -f scripts/Dockerfile.install-test -t elysian-install-test:local scripts
docker run --rm --network none \
  --mount "type=bind,src=$PWD,dst=/workspace,readonly" \
  elysian-install-test:local -c 'set -e
    bash -n scripts/tui.sh scripts/install.sh scripts/docker-apt.sh scripts/docker-apt.test.sh scripts/uninstall.sh scripts/platform-lifecycle.sh scripts/platform-lifecycle.test.sh scripts/build-release.sh scripts/install-platform.test.sh scripts/install-caddy-config.test.sh scripts/install-download.test.sh scripts/install-helpers.test.sh scripts/uninstall-helpers.test.sh
    bash scripts/docker-apt.test.sh
    bash scripts/install-download.test.sh
    bash scripts/install-caddy-config.test.sh
    bash scripts/install-helpers.test.sh
    bash scripts/uninstall-helpers.test.sh
    bash scripts/platform-lifecycle.test.sh
    bash scripts/install-platform.test.sh'
```

`ELYSIAN_SMOKE=1 bash scripts/install.sh` 仅供一次性容器冒烟，跳过 systemd、系统账号与平台依赖阶段，验证两入口、嵌入页面与首启密码；正式验收需要一次性 Ubuntu/Debian VM，核对远端前端、后端回环、规则迁移、配置持久化、会话、SSE 与 WebSocket，以及 Docker/Caddy 自动安装、已有运行路由及证书保留、依赖失败停止与重跑幂等；命令桩和容器内 Caddy 测试不能替代真实 apt、systemd 的完整安装验收。
