use super::Error;
use crate::websites::versions;
use serde_json::Value;
use time::{Date, macros::format_description};

pub(super) const HTML_COMMAND: &str = "nginx -g daemon off;";

pub(super) struct Create {
    pub kind: &'static str,
    pub name: String,
    pub port: u16,
    pub runtime_version: Option<String>,
    pub access: Access,
    pub command: String,
    pub git_url: Option<String>,
    pub note: Option<String>,
}

pub(super) struct Access {
    pub mode: &'static str,
    pub domain: Option<String>,
    pub material: Option<crate::websites::proxy::Material>,
}

pub(super) struct Update {
    pub note: Option<Option<String>>,
    pub expiry: Option<Option<String>>,
    pub command: Option<Option<String>>,
}

pub(super) fn create(input: &Value) -> Result<Create, Error> {
    let kind = match input["kind"].as_str() {
        Some("html") => "html",
        Some("java") => "java",
        Some("node") => "node",
        Some("go") => "go",
        Some("python") => "python",
        _ => return Err(invalid("项目类型无效")),
    };
    let name = input["name"].as_str().unwrap_or_default().trim();
    validate_name(name)?;
    let number = input["port"].as_f64().unwrap_or_default();
    if !(1.0..=65535.0).contains(&number) || number != number.trunc() {
        return Err(invalid("端口需为 1-65535 的整数"));
    }
    let runtime_version = if kind == "html" {
        None
    } else {
        let version = input["runtimeVersion"]
            .as_str()
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| invalid("请选择运行时版本"))?;
        let official = if kind == "java" {
            versions::java_normalized(version).as_deref() == Some(version)
        } else {
            versions::triple(version)
        };
        if !official {
            return Err(invalid("请选择正式运行时版本"));
        }
        Some(version.to_owned())
    };
    let access = access(&input["access"])?;
    if access.domain.is_some() && access.material.is_none() {
        return Err(invalid("域名访问需要上传公开 CA 证书链和私钥"));
    }
    let command = if kind == "html" {
        HTML_COMMAND.into()
    } else {
        trimmed(&input["command"], "启动命令", 2048)?
            .ok_or_else(|| invalid("请填写容器启动命令"))?
    };
    Ok(Create {
        kind,
        name: name.into(),
        port: number as u16,
        runtime_version,
        access,
        command,
        git_url: trimmed(&input["gitUrl"], "Git 地址", 2048)?,
        note: trimmed(&input["note"], "备注", 1024)?,
    })
}

pub(super) fn validate_name(name: &str) -> Result<(), Error> {
    if name.is_empty()
        || matches!(name, "." | "..")
        || name.encode_utf16().count() > 64
        || name
            .bytes()
            .any(|b| b.is_ascii_control() || b"/\\:".contains(&b))
    {
        return Err(invalid(
            "项目名称需为 1-64 个字符，且不能包含路径分隔符或控制字符",
        ));
    }
    Ok(())
}

pub(super) fn access(input: &Value) -> Result<Access, Error> {
    match input["mode"].as_str() {
        Some("direct") => {
            return Ok(Access {
                mode: "direct",
                domain: None,
                material: None,
            });
        }
        Some("domain") => {}
        _ => return Err(invalid("请选择访问方式")),
    }
    let host = input["domain"].as_str().unwrap_or_default().trim();
    let labels = host.split('.').collect::<Vec<_>>();
    let ip = labels.len() == 4
        && labels
            .iter()
            .all(|label| label.len() <= 3 && versions::digits(label));
    if host.len() > 253
        || labels.len() < 2
        || ip
        || labels.iter().any(|label| {
            let bytes = label.as_bytes();
            !bytes.first().is_some_and(u8::is_ascii_alphanumeric)
                || !bytes.last().is_some_and(u8::is_ascii_alphanumeric)
                || bytes
                    .iter()
                    .any(|b| !b.is_ascii_alphanumeric() && *b != b'-')
        })
    {
        return Err(invalid("域名无效"));
    }
    let material = match (&input["certificatePem"], &input["privateKeyPem"]) {
        (Value::Null, Value::Null) => None,
        (Value::Null, _) | (_, Value::Null) => return Err(invalid("请同时上传证书链和私钥")),
        (Value::String(cert), Value::String(key)) => {
            (!cert.is_empty() && !key.is_empty()).then(|| crate::websites::proxy::Material {
                certificate_pem: cert.clone(),
                private_key_pem: key.clone(),
            })
        }
        _ => return Err(invalid("证书文件无效")),
    };
    Ok(Access {
        mode: "domain",
        domain: Some(host.to_ascii_lowercase()),
        material,
    })
}

pub(super) fn update(input: &Value) -> Result<Update, Error> {
    let note = input
        .get("note")
        .map(|value| trimmed(value, "备注", 1024))
        .transpose()?;
    let expiry = input
        .get("expiryAt")
        .map(|value| {
            if value.is_null() {
                return Ok(None);
            }
            let text = value.as_str().ok_or_else(|| invalid("到期时间格式无效"))?;
            const FORMAT: &[time::format_description::BorrowedFormatItem<'_>] =
                format_description!("[year]-[month]-[day]");
            if text.len() != 10
                || Date::parse(text, FORMAT)
                    .ok()
                    .and_then(|date| date.format(FORMAT).ok())
                    .as_deref()
                    != Some(text)
            {
                return Err(invalid("到期时间格式无效"));
            }
            Ok(Some(text.to_owned()))
        })
        .transpose()?;
    let command = input
        .get("command")
        .map(|value| trimmed(value, "启动命令", 2048))
        .transpose()?;
    Ok(Update {
        note,
        expiry,
        command,
    })
}

fn trimmed(value: &Value, label: &str, max: usize) -> Result<Option<String>, Error> {
    if value.is_null() {
        return Ok(None);
    }
    let text = value
        .as_str()
        .map(str::trim)
        .filter(|text| text.encode_utf16().count() <= max)
        .ok_or_else(|| invalid(format!("{label}无效")))?;
    Ok((!text.is_empty()).then(|| text.to_owned()))
}

pub(super) fn argv(kind: &str, input: Option<&str>) -> Result<Vec<String>, Error> {
    if kind == "html" {
        return Ok(vec!["nginx".into(), "-g".into(), "daemon off;".into()]);
    }
    let missing = || invalid("请填写容器启动命令");
    let input = input.filter(|s| !s.trim().is_empty()).ok_or_else(missing)?;
    if input.encode_utf16().count() > 2048 || input.bytes().any(|b| b.is_ascii_control()) {
        return Err(invalid("启动命令无效"));
    }
    let mut args = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut started = false;
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if quote != Some('\'') => word.push(
                chars
                    .next()
                    .ok_or_else(|| invalid("启动命令的引号或转义不完整"))?,
            ),
            '\'' | '"' if quote.is_none() || quote == Some(ch) => {
                quote = if quote.is_some() { None } else { Some(ch) };
            }
            ' ' if quote.is_none() => {
                if started {
                    args.push(std::mem::take(&mut word));
                    started = false;
                }
                continue;
            }
            other => word.push(other),
        }
        started = true;
    }
    if quote.is_some() {
        return Err(invalid("启动命令的引号或转义不完整"));
    }
    if started {
        args.push(word);
    }
    if args.first().is_none_or(String::is_empty) {
        return Err(missing());
    }
    Ok(args)
}

fn invalid(detail: impl Into<String>) -> Error {
    Error::Invalid(detail.into())
}
