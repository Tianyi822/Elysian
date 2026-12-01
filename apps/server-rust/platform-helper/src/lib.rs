//! Installer operations shared with the frozen Go platform-helper contract.
mod caddy;
mod environment;
mod socket;

use serde_json::{Value, json};
use std::{fs::OpenOptions, io::Write, os::unix::fs::OpenOptionsExt};

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;

fn file_error(operation: &str, path: &str, error: std::io::Error) -> Error {
    let reason = error
        .raw_os_error()
        .map(|code| nix::errno::Errno::from_raw(code).desc().to_lowercase())
        .unwrap_or_else(|| error.to_string());
    format!("{operation} {path}: {reason}").into()
}

pub async fn run(arguments: &[String]) -> Result<String> {
    let Some((operation, args)) = arguments.split_first() else {
        return Err("未知安装辅助操作".into());
    };
    let count = match operation.as_str() {
        "socket" | "remove-stale-socket" | "validate" | "endpoint" => 1..=1,
        "env-read" => 1..=2,
        "env-write" => 3..=4,
        "connect" => 3..=3,
        "wait" => 6..=6,
        "equal" | "service" => 2..=2,
        "equal-caddyfile" => 4..=4,
        "legacy-caddy-default" => 5..=5,
        _ => return Err("未知安装辅助操作".into()),
    };
    if !count.contains(&args.len()) {
        return Err("安装辅助操作参数无效".into());
    }
    match operation.as_str() {
        "socket" => return Ok(socket::validate(&args[0])?.into()),
        "remove-stale-socket" => socket::remove_stale(&args[0]).await?,
        "wait" => caddy::wait(args).await?,
        "env-read" | "env-write" => return environment::run(operation, args),
        "service" => service(&args[0], &args[1])?,
        _ => return configuration(operation, args),
    }
    Ok(String::new())
}

fn configuration(operation: &str, args: &[String]) -> Result<String> {
    let mut config = caddy::read_config(&args[0])?;
    match operation {
        "validate" => {}
        "endpoint" => {
            let admin = &config["admin"];
            if truthy(&admin["disabled"]) {
                return Err("已有 Caddy 禁用了管理 API，不能安全自动接入".into());
            }
            let address = match &admin["listen"] {
                Value::Null => "localhost:2019",
                Value::String(value) => value,
                _ => return Err("无法识别 Caddy 管理端点".into()),
            };
            if let Some(path) = address.strip_prefix("unix/") {
                return Ok(format!("unix:{}", socket::validate(path)?));
            }
            if caddy::loopback(address) {
                return Ok(format!("tcp:{address}"));
            }
            return Err("已有 Caddy 管理端点不是可验证的本机 Unix socket 或回环 TCP 地址".into());
        }
        "connect" => {
            let path = socket::validate(&args[1])?;
            if config.is_null() {
                config = json!({});
            }
            if !config["admin"].is_object() {
                config["admin"] = json!({});
            }
            config["admin"]["listen"] = format!("unix/{path}").into();
            let body = caddy::encode(&config);
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&args[2])
                .map_err(|error| file_error("open", &args[2], error))?;
            writeln!(file, "{body}").map_err(|error| file_error("write", &args[2], error))?;
        }
        "equal" | "equal-caddyfile" | "legacy-caddy-default" => {
            let mut other = caddy::read_config(&args[1])?;
            if operation != "equal" && (!args[2].starts_with('/') || !args[3].starts_with('/')) {
                return Err("Caddyfile 比对需要原文件与临时文件的绝对路径".into());
            }
            if operation == "equal-caddyfile" {
                caddy::normalize_servers(&mut other, &args[3], &args[2]);
            }
            if operation == "legacy-caddy-default" {
                if let Some(admin) = config["admin"].as_object() {
                    let socket = format!("unix/{}", socket::validate(&args[4])?);
                    if admin.iter().any(|(key, value)| {
                        key != "listen"
                            || !["localhost:2019", "127.0.0.1:2019", "[::1]:2019", &socket]
                                .iter()
                                .any(|allowed| value == allowed)
                    }) {
                        return Err("旧 Caddy 存在自定义管理设置，不能按默认站点清理".into());
                    }
                    config.as_object_mut().unwrap().remove("admin");
                }
                caddy::normalize_servers(&mut config, &args[2], &args[3]);
            }
            if !caddy::equal(&config, &other) {
                return Err(match operation {
                    "equal-caddyfile" => "Caddy 候选配置改变了管理监听以外的配置，拒绝应用",
                    "legacy-caddy-default" => "旧 Caddy 不等于默认欢迎站点，不能视为未使用",
                    _ => "Caddy 实际运行配置与待应用配置不同，不能确认路由及证书保持完整",
                }
                .into());
            }
        }
        _ => unreachable!("operation validated before configuration is read"),
    }
    Ok(String::new())
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        _ => true,
    }
}

fn service(description: &str, config: &str) -> Result<()> {
    let command = description
        .match_indices("argv[]=")
        .find_map(|(index, prefix)| {
            let tail = &description[index + prefix.len()..];
            tail.split_once(" ;")
                .map(|(command, _)| command)
                .filter(|command| !command.contains('\n'))
        });
    if let Some(command) = command {
        let words: Vec<_> = command.split_whitespace().collect();
        if let Some((binary, args)) = words.split_first()
            && binary.starts_with('/')
            && binary.ends_with("caddy")
            && binary.bytes().all(socket::path_character)
        {
            let args = args
                .strip_prefix(&["run", "--environ"])
                .or_else(|| args.strip_prefix(&["run"]));
            if args.is_some_and(|args| {
                args == ["--config", config]
                    || args == ["--config", config, "--adapter", "caddyfile"]
            }) {
                return Ok(());
            }
        }
    }
    Err("无法确认 caddy.service 使用标准 Caddyfile 启动方式，拒绝自动接管".into())
}
