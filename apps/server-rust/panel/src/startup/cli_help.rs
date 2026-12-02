pub(super) fn text(topic: &str) -> &'static str {
    match topic {
        "resetpwd" => {
            r#"用法：ely resetpwd [-h|--help]

重置面板管理员密码，输入两次新密码，至少 8 位。交互输入不回显。
生产目录需要管理员权限：sudo ely resetpwd
非交互时从标准输入按顺序读取两行密码；密码不能放在命令参数中。
保存后全部登录会话失效。兼容入口：elysian resetpwd。
"#
        }
        "upgrade" => {
            r#"用法：ely upgrade [参数]

参数：
  --source github|gitee    下载来源，缺省为 GitHub
  --channel release        兼容参数，更新正式发版
  --yes, -y                跳过最终确认，仍询问缺失选项
  --help, -h               显示本帮助

示例：
  ely upgrade
  ely upgrade --channel release
  ely upgrade --source github --yes

非交互必须提供 --yes，并已有有效 CLI 登录。
复用面板更新任务，失败按原有机制回滚；来源失败不自动切换。
再次运行优先恢复已有任务。Ctrl+C 仅退出监控，已接受的更新继续执行。

预编译更新要求 128 MiB 可用内存和 1 GiB 可用磁盘；准备期间不提前停止业务，资源不足时释放资源后重试。
旧更新器兼容参数（预编译更新不接受停机清单）：
  --stop-container <完整ID>   明确允许旧更新器临时停止此容器，可重复
  --stop-service <unit.service> 明确允许旧更新器临时停止此服务，可重复
  --stop-panel               允许旧更新器构建前停止面板及 Agent

--yes 不授权停止额外对象。旧版首次迁移请运行 GitHub 的 scripts/install-release.sh。
"#
        }
        "uninstall" => {
            r#"用法：sudo ely uninstall [选项]

进入面板卸载程序：先展示彻底清理清单，确认后执行。实际逻辑由随面板安装的
/opt/elysian/current/scripts/uninstall.sh 完成，
本命令与 sudo bash /opt/elysian/current/scripts/uninstall.sh 等价。

选项（由卸载脚本定义并校验，原样透传）：
  --yes, -y      按展示的清单直接执行，包含默认删除全部面板数据
  --keep-data    保留全部面板数据和凭据
  --keep-dependencies  保留 Docker/Caddy（仍核验服务完整性）
  --keep-caddy-config  保留 Caddy 管理通道配置
  --keep-tools   保留旧安装遗留的 Go 与 bun 工具链
  --remove-legacy-components caddy,docker,go,bun
                 显式清理无收据的旧组件，可只列部分名称
  --purge-data   删除全部面板数据（兼容参数，也是默认行为）
  --dry-run      只展示计划与大小，不做任何修改
  --help, -h     显示本帮助

示例：
  sudo ely uninstall
  sudo ely uninstall --dry-run
  sudo ely uninstall --keep-data --keep-dependencies

已有容器、镜像、卷或归属不明的组件不会盲删；无法清理时列出原因并非零退出。
"#
        }
        "help" => {
            r#"用法：ely help [resetpwd|upgrade|uninstall|help]

查看命令、参数、默认值和示例，无需面板运行或登录。
也可使用 ely --help、ely upgrade --help。
"#
        }
        _ => {
            r#"Elysian CLI（ely）— 服务器本地终端

用法：
  ely                    交互主菜单
  ely resetpwd           重置密码（生产目录：sudo ely resetpwd）
  ely upgrade            更新面板，可选 GitHub／Gitee
  ely uninstall          卸载面板（需 root：sudo ely uninstall）
  ely help [命令]        查看全部命令或指定命令的参数
  ely --help, -h         显示本帮助
  ely --version          显示 CLI 版本

示例：
  ely help upgrade
  ely upgrade --source github --channel release --yes
  sudo ely uninstall --dry-run

面板更新使用 CLI 登录。兼容脚本入口：elysian resetpwd、elysian panel-ports。
"#
        }
    }
}
