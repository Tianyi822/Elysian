use super::{BUILD_TIME, COMMIT, INSTALLED_HOME, cli_help, cli_home, enabled};
use std::{
    ffi::{OsStr, OsString},
    io::{self, IsTerminal},
    os::unix::process::CommandExt,
    path::Path,
    process::Command,
};

const UNINSTALL_SCRIPT: &str = "/opt/elysian/current/scripts/uninstall.sh";

pub(super) fn run(args: &[OsString]) -> i32 {
    let Some(first) = args.first() else {
        if io::stdin().is_terminal() {
            eprintln!("此 Rust 构建尚未提供完整 ely 菜单；用 ely help 查看直接命令。");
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
        "resetpwd" if tail.is_empty() => reset(),
        "resetpwd" if help_flag(tail) => help("resetpwd"),
        "resetpwd" => usage("resetpwd", "命令不接受额外位置参数"),
        "uninstall" if help_flag(tail) => help("uninstall"),
        "uninstall" => uninstall(tail),
        "upgrade" if help_flag(tail) => help("upgrade"),
        "upgrade" => {
            eprintln!("此 Rust 构建尚未提供 ely upgrade。");
            1
        }
        _ => usage("", &format!("未知命令 {:?}，用 ely help 查看用法", first)),
    }
}

fn help_flag(args: &[OsString]) -> bool {
    matches!(args, [flag] if flag == OsStr::new("-h") || flag == OsStr::new("--help"))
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
