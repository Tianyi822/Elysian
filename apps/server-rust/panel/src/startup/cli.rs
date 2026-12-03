mod panel;
mod terminal;
mod upgrade;

use super::{BUILD_TIME, COMMIT, INSTALLED_HOME, cli_help, cli_home, enabled};
use std::{
    ffi::{OsStr, OsString},
    io::{self, IsTerminal},
    os::unix::process::CommandExt,
    path::Path,
    process::Command,
};
use terminal::{Key, Terminal, list, safe};
use tokio::signal::unix::{SignalKind, signal};

const UNINSTALL_SCRIPT: &str = "/opt/elysian/current/scripts/uninstall.sh";

pub(super) fn run(args: &[OsString]) -> i32 {
    let Some(first) = args.first() else {
        if io::stdin().is_terminal() {
            return run_terminal(menu(), 0);
        } else {
            eprintln!(
                "ely 需要交互式终端；可用 ely help 查看直接命令，旧脚本仍可使用 elysian 子命令。"
            );
        }
        return 1;
    };
    let tail = &args[1..];
    match first.to_str().unwrap_or_default() {
        "help" => match tail {
            [] => help(""),
            [topic] => match topic.to_str() {
                Some(topic @ ("resetpwd" | "upgrade" | "uninstall" | "help")) => help(topic),
                _ => usage("", "未知帮助主题，用 ely help 查看可用命令"),
            },
            _ => usage("", "未知帮助主题，用 ely help 查看可用命令"),
        },
        "-h" | "--help" if tail.is_empty() => help(""),
        "-h" | "--help" => usage("", "帮助命令不接受额外参数"),
        "--version" if tail.is_empty() => {
            println!("Elysian CLI（ely）\n版本：{COMMIT}\n构建时间：{BUILD_TIME}");
            0
        }
        "--version" => usage("--version", "版本命令不接受额外参数"),
        "resetpwd" => match resetpwd_help(tail) {
            Ok(true) => help("resetpwd"),
            Ok(false) => reset(),
            Err(error) => usage("resetpwd", &safe(&error)),
        },
        "uninstall" if help_flag(tail) => help("uninstall"),
        "uninstall" => uninstall(tail),
        "upgrade" => match upgrade::Options::parse(tail) {
            Ok(None) => help("upgrade"),
            Ok(Some(options)) => {
                let interactive = io::stdin().is_terminal();
                if !interactive && !options.yes {
                    eprintln!("非交互更新必须提供 --yes；用 ely help upgrade 查看示例。");
                    return 2;
                }
                run_terminal(upgrade::run(options, interactive), 130)
            }
            Err(error) => usage("upgrade", &safe(&error.to_string())),
        },
        _ => usage("", &format!("未知命令 {:?}，用 ely help 查看用法", first)),
    }
}

fn run_terminal(action: impl Future<Output = super::Result<i32>>, interrupted: i32) -> i32 {
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { error.into() })
        .and_then(|runtime| {
            runtime.block_on(async {
                let mut interrupt = signal(SignalKind::interrupt())?;
                let mut terminate = signal(SignalKind::terminate())?;
                tokio::select! {
                    result = action => result,
                    _ = interrupt.recv() => Ok(interrupted),
                    _ = terminate.recv() => Ok(interrupted),
                }
            })
        });
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{}", safe(&error.to_string()));
            1
        }
    }
}

async fn menu() -> super::Result<i32> {
    let items = [
        "重置密码    ely resetpwd",
        "面板更新    ely upgrade",
        "使用帮助    ely help",
        "退出",
    ];
    loop {
        let terminal = Terminal::open()?;
        let probe = async {
            match cli_home() {
                Ok(home) => match panel::discover(&home).await {
                    Ok(Some((base, health))) => {
                        if health.commit.is_empty() {
                            format!("面板可达（未上报版本）：{base}")
                        } else if health.commit == COMMIT {
                            format!("面板版本：{}（{base}）", safe(&health.commit))
                        } else {
                            format!(
                                "面板版本：{}（{base}）\n面板与 CLI 版本不一致",
                                safe(&health.commit)
                            )
                        }
                    }
                    Ok(None) => {
                        "面板未启动：sudo systemctl status elysian / sudo systemctl start elysian"
                            .into()
                    }
                    Err(error) => format!(
                        "{}（检查 panel-network.json 端口与占用）",
                        safe(&error.to_string())
                    ),
                },
                Err(error) => safe(&error.to_string()),
            }
        };
        tokio::pin!(probe);
        let mut probed = false;
        let mut status = "面板版本：检测中…".to_owned();
        let mut selected = 0;
        loop {
            terminal.screen(&format!("Elysian CLI\nCLI 版本：{COMMIT} · 构建于 {BUILD_TIME}\n{status}\n\n{}\n↑/↓ 或 j/k 选择 · Enter 确认 · Esc / Ctrl+C 退出\n", list(&items, selected, items.len())))?;
            let key = tokio::select! {
                key = terminal.key() => key?,
                result = &mut probe, if !probed => { status = result; probed = true; continue; }
            };
            match key {
                Key::Up | Key::Byte(b'k') => selected = (selected + items.len() - 1) % items.len(),
                Key::Down | Key::Byte(b'j') => selected = (selected + 1) % items.len(),
                Key::Back | Key::Interrupt => return Ok(0),
                Key::Accept if selected == 2 => {
                    if !terminal.text("使用帮助", cli_help::text("")).await? {
                        return Ok(0);
                    }
                }
                Key::Accept => break,
                _ => (),
            }
        }
        drop(terminal);
        match selected {
            0 => {
                reset();
            }
            1 => match upgrade::run(upgrade::Options::default(), true).await {
                Ok(130) => return Ok(0),
                Ok(_) => (),
                Err(error) => eprintln!("{}", safe(&error.to_string())),
            },
            _ => return Ok(0),
        }
    }
}

fn help_flag(args: &[OsString]) -> bool {
    matches!(args, [flag] if flag == OsStr::new("-h") || flag == OsStr::new("--help"))
}

fn resetpwd_help(args: &[OsString]) -> Result<bool, String> {
    const POSITIONAL: &str = "命令不接受额外位置参数";
    let mut help = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let arg = arg.to_str().ok_or_else(|| "参数无效".to_owned())?;
        if arg == "--" && args.len() == 0 {
            break;
        }
        let flag = arg
            .strip_prefix("--")
            .or_else(|| arg.strip_prefix('-'))
            .filter(|flag| !flag.is_empty())
            .ok_or_else(|| POSITIONAL.to_owned())?;
        if flag.starts_with(['-', '=']) {
            return Err(format!("参数无效：bad flag syntax: {arg}"));
        }
        let (name, value) = flag
            .split_once('=')
            .map_or((flag, "true"), |(name, value)| (name, value));
        if !matches!(name, "h" | "help") {
            return Err(format!("参数无效：flag provided but not defined: -{name}"));
        }
        help = boolean_flag(value).ok_or_else(|| {
            format!("参数无效：invalid boolean value {value:?} for -{name}: parse error")
        })?;
    }
    Ok(help)
}

fn boolean_flag(value: &str) -> Option<bool> {
    match value {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

fn help(topic: &str) -> i32 {
    print!("{}", cli_help::text(topic));
    0
}

fn usage(topic: &str, error: &str) -> i32 {
    eprint!("{error}\n{}", cli_help::text(topic));
    2
}

fn reset() -> i32 {
    let root = match cli_home() {
        Ok(root) => root,
        Err(error) => {
            println!("✗ 无法定位面板数据目录：{error}");
            return 1;
        }
    };
    let credentials = root.join("config/panel-credentials.json");
    if root == Path::new(INSTALLED_HOME) && !nix::unistd::geteuid().is_root() {
        println!("✗ 需要管理员权限：sudo ely resetpwd");
        println!("  面板凭据文件：{}", credentials.display());
        return 1;
    }
    println!("面板凭据文件：{}\n", credentials.display());
    crate::auth::reset::run(&root, enabled("ELYSIAN_AUTH_DEV"))
}

fn uninstall(args: &[OsString]) -> i32 {
    if !nix::unistd::geteuid().is_root() {
        eprintln!(
            "ely uninstall 需要 root；请使用 sudo ely uninstall。选项说明：ely help uninstall"
        );
        return 1;
    }
    if !Path::new(UNINSTALL_SCRIPT).exists() {
        eprintln!(
            "未找到已安装的卸载脚本 {UNINSTALL_SCRIPT}。\n预编译安装会随面板放置该脚本；缺失时请重新安装，或从 GitHub 仓库获取 scripts/uninstall.sh 后执行。选项说明：ely help uninstall"
        );
        return 1;
    }
    let error = Command::new("/bin/bash")
        .arg(UNINSTALL_SCRIPT)
        .args(args)
        .exec();
    eprintln!("启动卸载脚本失败：{error}");
    1
}
