use crate::docker::{Error, Result};
use serde_json::Value;
use std::collections::HashSet;

pub(super) struct Input<'a> {
    pub(super) image_id: &'a str,
    pub(super) name: &'a str,
    pub(super) ports: Vec<Binding>,
    pub(super) env: Vec<String>,
    pub(super) volumes: Vec<Volume<'a>>,
    pub(super) command: &'a str,
    pub(super) restart: &'a str,
}

pub(super) struct Binding {
    pub(super) target: u16,
    pub(super) port: u16,
    pub(super) protocol: &'static str,
    pub(super) ip: &'static str,
    pub(super) allow: bool,
}

pub(in crate::docker) struct Volume<'a> {
    pub(in crate::docker) host: &'a str,
    pub(in crate::docker) target: String,
}

impl<'a> Input<'a> {
    pub(super) fn parse(body: &'a Value) -> Result<Self> {
        let body = body
            .as_object()
            .ok_or_else(|| Error::invalid_request("请求体无效"))?;
        let image_id = body
            .get("imageId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| Error::invalid_request("请选择镜像"))?;
        let name = match body.get("name") {
            None => "",
            Some(value) => value
                .as_str()
                .ok_or_else(|| Error::invalid_request("名称无效"))?
                .trim(),
        };
        let ports = array(body.get("ports"), "ports", 32, "端口映射不能超过 32 条")?
            .iter()
            .enumerate()
            .map(|(index, row)| Binding::parse(index, row))
            .collect::<Result<_>>()?;
        let env = parse_env(array(body.get("env"), "env", 64, "环境变量不能超过 64 个")?)?;
        let volumes = parse_volumes(array(
            body.get("volumes"),
            "volumes",
            16,
            "挂载不能超过 16 个",
        )?)?;
        let restart = match body.get("restartPolicy").filter(|value| !value.is_null()) {
            None => "no",
            Some(value) => match value.as_str() {
                Some(value @ ("no" | "always" | "on-failure" | "unless-stopped")) => value,
                _ => return Err(Error::invalid_request("重启策略无效")),
            },
        };
        let command = body
            .get("command")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_default();
        Ok(Self {
            image_id,
            name,
            ports,
            env,
            volumes,
            command,
            restart,
        })
    }
}

impl Binding {
    fn parse(index: usize, value: &Value) -> Result<Self> {
        let row = value
            .as_object()
            .ok_or_else(|| Error::invalid_request(format!("ports[{index}] 无效")))?;
        let ip = match row.get("hostIp") {
            None => "127.0.0.1",
            Some(value) => match value.as_str() {
                Some("127.0.0.1") => "127.0.0.1",
                Some("0.0.0.0") => "0.0.0.0",
                Some(_) => {
                    return Err(Error::invalid_request("hostIp 只允许 127.0.0.1 或 0.0.0.0"));
                }
                None => {
                    return Err(Error::invalid_request(format!(
                        "ports[{index}].hostIp 无效"
                    )));
                }
            },
        };
        let target = port(row.get("containerPort"), "容器端口")?;
        let port = port(row.get("hostPort"), "宿主端口")?;
        let protocol = match row
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "" | "tcp" => "tcp",
            "udp" => "udp",
            _ => return Err(Error::invalid_request("端口协议无效")),
        };
        let allow = match row.get("allowFirewall") {
            None | Some(Value::Bool(false)) => false,
            Some(Value::Bool(true)) if ip == "0.0.0.0" => true,
            _ => {
                return Err(Error::invalid_request(
                    "创建后放行仅适用于对外绑定的 TCP 或 UDP 端口",
                ));
            }
        };
        Ok(Self {
            target,
            port,
            protocol,
            ip,
            allow,
        })
    }
}

pub(in crate::docker) fn port(value: Option<&Value>, label: &str) -> Result<u16> {
    let number = value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && value.trunc() == *value)
        .ok_or_else(|| Error::invalid_request(format!("{label}须为整数")))?;
    if !(1.0..=65535.0).contains(&number) {
        return Err(Error::invalid_request(format!(
            "{label}须为 1-65535 的整数"
        )));
    }
    Ok(number as u16)
}

fn array<'a>(
    value: Option<&'a Value>,
    field: &str,
    limit: usize,
    too_many: &str,
) -> Result<&'a [Value]> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(&[]);
    };
    let values = value
        .as_array()
        .ok_or_else(|| Error::invalid_request(format!("{field} 须为数组")))?;
    if values.len() > limit {
        return Err(Error::invalid_request(too_many));
    }
    Ok(values)
}

fn parse_env(values: &[Value]) -> Result<Vec<String>> {
    let mut seen = HashSet::new();
    values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let row = value
                .as_object()
                .ok_or_else(|| Error::invalid_request(format!("env[{index}] 无效")))?;
            let key = row
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::invalid_request(format!("env[{index}].key 无效")))?;
            if key.len() > 128 || !valid_env_key(key) {
                return Err(Error::invalid_request("环境变量名无效"));
            }
            if !seen.insert(key) {
                return Err(Error::invalid_request("环境变量名重复"));
            }
            let text = match row.get("value") {
                Some(Value::Null) => "",
                Some(Value::String(value)) => value,
                _ => return Err(Error::invalid_request(format!("env[{index}].value 无效"))),
            };
            validate_env_value(text)?;
            Ok(format!("{key}={text}"))
        })
        .collect()
}

pub(in crate::docker) fn valid_env_key(key: &str) -> bool {
    key.as_bytes()
        .first()
        .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
        && key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

pub(in crate::docker) fn validate_env_value(value: &str) -> Result<()> {
    if value.len() > 4096 {
        return Err(Error::invalid_request("环境变量值过长"));
    }
    if value.chars().any(char::is_control) {
        return Err(Error::invalid_request("环境变量值不能包含换行或控制字符"));
    }
    Ok(())
}

fn parse_volumes(values: &[Value]) -> Result<Vec<Volume<'_>>> {
    let mut seen = HashSet::new();
    values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let (Some(host), Some(target)) =
                (value["hostPath"].as_str(), value["containerPath"].as_str())
            else {
                return Err(Error::invalid_request(format!("volumes[{index}] 无效")));
            };
            let target = absolute_path(target, "容器内挂载路径")?;
            if target == "/" {
                return Err(Error::invalid_request("容器内挂载路径不能为根目录"));
            }
            if !seen.insert(target.clone()) {
                return Err(Error::invalid_request("容器内挂载路径重复"));
            }
            Ok(Volume { host, target })
        })
        .collect()
}

pub(super) fn absolute_path(value: &str, label: &str) -> Result<String> {
    if !value.starts_with('/')
        || value.chars().any(char::is_control)
        || value
            .split('/')
            .any(|segment| matches!(segment, "." | ".."))
    {
        return Err(Error::invalid_request(format!("无效的{label}：{value}")));
    }
    Ok(format!(
        "/{}",
        value
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect::<Vec<_>>()
            .join("/")
    ))
}

pub(super) fn argv(command: &str) -> Result<Vec<String>> {
    if command.contains(['\n', '\r']) {
        return Err(Error::invalid_request("启动命令不能包含换行"));
    }
    let mut chars = command.chars();
    let mut args = Vec::new();
    while let Some(first) = chars.next() {
        if matches!(first, ' ' | '\t') {
            continue;
        }
        let mut word = String::new();
        let mut c = first;
        loop {
            match c {
                '\\' => word.push(chars.next().unwrap_or('\\')),
                '\'' | '"' => loop {
                    match chars.next() {
                        Some(next) if next == c => break,
                        Some('\\') if c == '"' => word.push(chars.next().unwrap_or('\\')),
                        Some(next) => word.push(next),
                        None => return Err(Error::invalid_request("启动命令含有未闭合的引号")),
                    }
                },
                c => word.push(c),
            }
            match chars.next() {
                Some(next) if !matches!(next, ' ' | '\t') => c = next,
                _ => break,
            }
        }
        args.push(word);
        if args.len() > 256 {
            return Err(Error::invalid_request("启动命令参数不能超过 256 个"));
        }
    }
    Ok(args)
}
