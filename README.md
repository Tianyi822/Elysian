# Elysian

**Agent 辅助的单机运维工作台。**

把容器、数据库、网站、文件与安全配置收进一个面板，内置 Ely 智能体辅助排障与执行。后端为 Go 单二进制（内嵌 Web 前端与 CLI），生产部署为 Ubuntu/Debian 上的 systemd 服务；静态网站由宿主 Caddy 托管，动态服务、源码构建、Git 获取、容器及数据库管理使用 Docker Engine。

> 状态：活跃开发中（0.x）。接口、数据格式和部署脚本可能调整，升级前请备份面板数据目录。

## 安装

需要 Ubuntu/Debian、systemd、Linux amd64 或 arm64、root 权限，以及访问 apt 和所选发行平台的网络。首次安装只使用预编译包，无需安装 Go 或 Bun。以下两组命令任选一组。

**从 GitHub 安装**

```bash
curl --proto '=https' --proto-redir '=https' -fSL \
  https://raw.githubusercontent.com/Tianyi822/Elysian/main/scripts/install-release.sh -o install-release.sh
sudo bash install-release.sh
```

**从 Gitee 安装**

```bash
curl --proto '=https' --proto-redir '=https' -fSL \
  https://gitee.com/Chentyit/Elysian/raw/main/scripts/install-release.sh -o install-release.sh
sudo env ELYSIAN_RELEASE_SOURCE=gitee bash install-release.sh
```

- GitHub 先发布正式版，再将标题和更新说明同步到 Gitee。两站各自构建、上传安装包。即使 Gitee 构建额度耗尽，说明同步成功后仍可在 Gitee 查看新版本和下载源码。
- 安装器只从所选平台下载最新已备齐安装包的正式版，跳过只有源码的发行版。限定版本时在 `sudo env` 后加入 `ELYSIAN_COMMIT=<完整提交 SHA>`，该提交缺包时安装会停止。
- Gitee 构建失败时，可在同一提交的同名正式发行版中补传 GitHub 原包、校验文件和索引。见[补发步骤与完整文件名](scripts/README-deploy.md#gitee-构建与人工补包)。
- 安装收尾摘要会直接显示本次生成的 `admin` 初始密码；事后回查用 `journalctl -u elysian -b --no-pager | grep '初始密码'`。
- 面板入口 `http://<服务器 IP 或域名>:48100`（后端固定回环 `127.0.0.1:48101`）；Docker、Caddy、OpenSSH 与 UFW 由安装器按需检测准备，已有配置不覆盖。

在系统设置中检查更新，选择 GitHub 或 Gitee 后只访问所选平台。运行 `ely upgrade` 默认使用 GitHub，也可以使用 `ely upgrade --source gitee`。只有选中 Gitee 且正式版带有受支持的源码标记、安装包尚未就绪时，才会提示服务器编译。小内存主机可以等补包后重新检查更新。`sudo ely resetpwd` 重置管理员密码（全部会话失效），`ely help` 查看全部命令。

升级到 Agent 存储 v12 前，先停止面板写入并备份同一时点的 `data/harness.sqlite`（含仍存在的 SQLite WAL）与 `data/agent-records/`。首次启动会清理在线 Wiki 专属数据和独立流水。回退代码时使用支持 v12 的构建。

## 卸载

```bash
sudo ely uninstall --dry-run    # 只预览计划与大小
sudo ely uninstall              # 展示彻底清理清单，确认后执行
sudo ely uninstall --keep-data  # 保留面板数据与凭据
```

卸载默认删除全部面板数据、凭据、程序与可确认归属且未使用的依赖；保留选项见 `ely help uninstall`。已有容器、镜像、卷及归属不明的组件不会盲删。

## 本地开发

Ely 智能体的新任务支持按执行证据纠错、只读暂时故障重试和两分钟自动核实。相同参数与错误在没有新进展时重复三次会停止并保存报告；未知操作保留保护，聊天中的「核实实际状态」用于读取回执或封存确定未受理的请求，通过后可「继续任务」。人工核实需要服务器上的真实证据；不要直接修改运行库或删除任务文件。

```bash
bun install && bun run dev              # 前端与 mock 数据
bash scripts/dev.sh up                  # Docker 开发栈（前端 + Go 后端）
bash scripts/dev.sh restart-backend     # 重建 Go 后端并保留开发数据
bun run test                            # Vitest 全量测试
bash apps/server-go/dev-check.sh ./...  # 隔离 Linux 容器内执行 Go 门禁
```

Docker 开发保留原面板数据卷和 SSH 主机密钥。面板使用 `127.0.0.1:48100`，直连 API 使用 `127.0.0.1:48102`。需要开发账号时，用 `ELYSIAN_AUTH_DEV=1 bash scripts/dev.sh up` 或同样设置后执行 `restart-backend`。

完整安装、更新、恢复与验证说明见 [scripts/README-deploy.md](scripts/README-deploy.md)。

## License

仓库尚未附带 LICENSE 文件；若计划开源分发请先补充许可证，在此之前默认保留所有权利。
