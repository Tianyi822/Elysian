use super::{Ingress, error, json_reply, read_json, same_origin};
use crate::{
    json_number::{coerce_ssh, display},
    logs::{AuditSummary, AuditTarget},
    maintenance::Permit,
    security::{
        ssh::{ConfigChange, CredentialChange, Ssh},
        users::Error,
    },
};
use axum::{
    extract::Request,
    http::{Method, StatusCode},
    response::Response,
};
use serde::Serialize;
use serde_json::Value;
use std::io;

pub(super) async fn route(
    ssh: Option<&Ssh>,
    request: Request,
    path: &str,
    ingress: Ingress,
    permit: Option<Permit>,
) -> Response {
    let Some(ssh) = ssh else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "真实 SSH 管理仅在 Docker 容器内或正式安装中可用",
        );
    };
    let method = request.method().clone();
    if !matches!(method, Method::GET | Method::HEAD) && !same_origin(request.headers(), ingress) {
        return error(StatusCode::FORBIDDEN, "请求来源不允许");
    }
    match (&method, path) {
        (&Method::GET, "/overview") => reply(ssh.overview().await),
        (&Method::GET, "/settings") => reply(ssh.settings().await),
        (&Method::GET, "/root-auth") => reply(ssh.root_auth().await),
        (&Method::GET, "/key-accounts") => reply(ssh.key_accounts().await),
        (&Method::GET, "/keys") => reply(ssh.keys().await),
        (&Method::GET, "/login-records") => json_reply(StatusCode::OK, ssh.login_records().await),
        (&Method::PUT, "/service-enabled" | "/auth-methods" | "/port" | "/root-login-policy") => {
            let body = match read_json(request).await {
                Ok(body) => body,
                Err(response) => return *response,
            };
            configure(ssh, path, body, permit).await
        }
        (&Method::POST, "/root-password" | "/root-key" | "/keys") => {
            let body = match read_json(request).await {
                Ok(body) => body,
                Err(response) => return *response,
            };
            match path {
                "/root-password" => {
                    if body.is_null() {
                        return null_property("password");
                    }
                    let Some(password) =
                        body["password"].as_str().filter(|value| !value.is_empty())
                    else {
                        return error(StatusCode::BAD_REQUEST, "密码请求体无效");
                    };
                    credential(
                        ssh,
                        CredentialChange::ResetRootPassword(password.into()),
                        permit,
                    )
                    .await
                }
                "/root-key" => credential(ssh, CredentialChange::CreateRootKey, permit).await,
                _ => {
                    if body.is_null() {
                        return null_property("name");
                    }
                    let (Some(name), Some(user)) = (body["name"].as_str(), body["userId"].as_str())
                    else {
                        return error(StatusCode::BAD_REQUEST, "密钥请求体无效");
                    };
                    let mut response = credential(
                        ssh,
                        CredentialChange::CreateKey {
                            name: name.into(),
                            user: user.into(),
                        },
                        permit,
                    )
                    .await;
                    if !user.trim().is_empty() {
                        response
                            .extensions_mut()
                            .insert(AuditTarget(format!("账号 {}", user.trim())));
                    }
                    if !name.trim().is_empty() {
                        response
                            .extensions_mut()
                            .insert(AuditSummary(format!("名称 {}", name.trim())));
                    }
                    response
                }
            }
        }
        (&Method::DELETE, _) if key_id(path).is_some() => {
            let id = key_id(path).unwrap();
            credential(ssh, CredentialChange::RemoveKey(id), permit).await
        }
        _ => {
            let path = if path.is_empty() { "/" } else { path };
            let path = percent_encoding::percent_decode_str(path).decode_utf8_lossy();
            error(
                StatusCode::NOT_FOUND,
                &format!("未知 SSH 端点：{method} {path}"),
            )
        }
    }
}

async fn configure(ssh: &Ssh, path: &str, body: Value, permit: Option<Permit>) -> Response {
    let invalid = |message: &str| error(StatusCode::BAD_REQUEST, message);
    let state = |enabled| if enabled { "开" } else { "关" };
    let (change, summary) = match path {
        "/service-enabled" => {
            if body.is_null() {
                return null_property("enabled");
            }
            let Some(enabled) = body["enabled"].as_bool() else {
                return invalid("开关值无效");
            };
            (
                ConfigChange::Enabled(enabled),
                if enabled {
                    "已启动".into()
                } else {
                    "已停止".into()
                },
            )
        }
        "/auth-methods" => {
            if body.is_null() {
                return null_property("passwordAuthEnabled");
            }
            let (Some(password), Some(key)) = (
                body["passwordAuthEnabled"].as_bool(),
                body["keyAuthEnabled"].as_bool(),
            ) else {
                return invalid("登录方式开关需为布尔值");
            };
            (
                ConfigChange::Auth { password, key },
                format!("密码登录 {}，密钥登录 {}", state(password), state(key)),
            )
        }
        "/port" => {
            if body.is_null() {
                return null_property("port");
            }
            let port = body.get("port").map_or(f64::NAN, coerce_ssh);
            if !port.is_finite() {
                return invalid("端口请求体无效");
            }
            if !elysian_go_compat::is_integer(port) || !(1.0..=65535.0).contains(&port) {
                return invalid("SSH 端口需为 1-65535 的整数");
            }
            (
                ConfigChange::Port(port as u16),
                format!("端口 {}", display(body.get("port"))),
            )
        }
        _ => {
            if body.is_null() {
                return null_property("policy");
            }
            let (policy, label) = match body["policy"].as_str() {
                Some("no") => ("no", "禁止 Root 登录"),
                Some("prohibit-password") => ("prohibit-password", "只能密钥登录"),
                Some("forced-commands-only") => ("forced-commands-only", "仅允许指定命令"),
                Some("yes") => ("yes", "允许密码登录"),
                _ => {
                    return invalid(&format!(
                        "无效的 Root 登录策略：{}",
                        display(body.get("policy"))
                    ));
                }
            };
            (ConfigChange::RootPolicy(policy), label.into())
        }
    };
    let mut response = mutation_reply(ssh.change_config(change, permit).await);
    response.extensions_mut().insert(AuditSummary(summary));
    response
}

fn key_id(path: &str) -> Option<String> {
    path.strip_prefix("/keys/")
        .filter(|tail| !tail.is_empty() && !tail.contains('/'))
        .map(|tail| {
            percent_encoding::percent_decode_str(tail)
                .decode_utf8_lossy()
                .into_owned()
        })
}

fn null_property(name: &str) -> Response {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        &format!("Cannot read properties of null (reading '{name}')"),
    )
}

async fn credential(ssh: &Ssh, change: CredentialChange, permit: Option<Permit>) -> Response {
    mutation_reply(ssh.change_credentials(change, permit).await)
}

fn mutation_reply(result: Result<Value, Error>) -> Response {
    match result {
        Ok(value) => json_reply(StatusCode::OK, value),
        Err(Error::Invalid(message)) => error(StatusCode::BAD_REQUEST, &message),
        Err(Error::Failed(message)) => error(StatusCode::INTERNAL_SERVER_ERROR, &message),
    }
}

fn reply<T: Serialize>(result: io::Result<T>) -> Response {
    match result {
        Ok(value) => json_reply(StatusCode::OK, value),
        Err(failure) => error(StatusCode::INTERNAL_SERVER_ERROR, &failure.to_string()),
    }
}
