use super::{projects::Error, registry};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashSet, path::Path};

const HTTPS: &str = "elysian";
const HTTP: &str = "elysian_http";

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Material {
    pub certificate_pem: String,
    pub private_key_pem: String,
}

pub(super) fn domain(row: &registry::Record) -> Option<&str> {
    row.domain
        .as_deref()
        .filter(|_| row.access_mode == "domain")
}

pub(super) fn is_foreign(config: &Value, expected: &HashSet<&str>, admin_listen: &str) -> bool {
    let apps = &config["apps"];
    let tls = &apps["tls"];
    let servers = &apps["http"]["servers"];
    let object_contains_other_keys = |input: Option<&Value>, allowed: &[&str]| {
        input.is_some_and(|input| {
            input
                .as_object()
                .is_none_or(|object| object.keys().any(|key| !allowed.contains(&key.as_str())))
        })
    };
    object_contains_other_keys(config.get("apps"), &["http", "tls"])
        || object_contains_other_keys(apps.get("tls"), &["certificates"])
        || object_contains_other_keys(tls.get("certificates"), &["load_pem"])
        || apps.get("http").is_some_and(|http| !http.is_object())
        || object_contains_other_keys(apps["http"].get("servers"), &[HTTPS, HTTP])
        || config["admin"]
            .get("listen")
            .is_some_and(|listen| listen != admin_listen)
        || servers[HTTPS]["routes"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|route| route["match"].as_array().into_iter().flatten())
            .flat_map(|matcher| matcher["host"].as_array().into_iter().flatten())
            .filter_map(Value::as_str)
            .any(|host| !host.is_empty() && !expected.contains(host))
}

pub(super) fn build(
    records: &[registry::Record],
    directory: &Path,
    admin_listen: &str,
) -> Result<Value, Error> {
    let mut sites = records
        .iter()
        .filter_map(|row| domain(row).map(|domain| (domain, row)))
        .collect::<Vec<_>>();
    sites.sort_by_key(|(domain, _)| *domain);
    let mut routes = Vec::with_capacity(sites.len());
    let mut redirects = Vec::with_capacity(sites.len());
    let mut certificates = Vec::with_capacity(sites.len());
    for (host, row) in sites {
        let reference = &row
            .certificate
            .as_ref()
            .ok_or_else(|| Error::Failed(format!("域名 {host} 缺少证书登记")))?
            .r#ref;
        let material = read_material(directory, reference)?;
        routes.push(json!({
            "match":[{"host":[host]}],
            "handle":[{"handler":"reverse_proxy","upstreams":[{"dial":format!("127.0.0.1:{}",row.port)}]}],
        }));
        redirects.push(json!({
            "match":[{"host":[host]}],
            "handle":[{"handler":"static_response","status_code":"308",
                "headers":{"Location":[format!("https://{host}{{http.request.uri}}")]}}],
        }));
        certificates
            .push(json!({"certificate":material.certificate_pem,"key":material.private_key_pem}));
    }
    Ok(json!({
        "admin":{"listen":admin_listen},
        "logging":{"logs":{"default":{"level":"WARN"}}},
        "apps":{
            "http":{"servers":{
                (HTTPS):{"listen":[":443"],"tls_connection_policies":[{}],
                    "automatic_https":{"disable":true},"routes":routes},
                (HTTP):{"listen":[":80"],"automatic_https":{"disable":true},"routes":redirects},
            }},
            "tls":{"certificates":{"load_pem":certificates}},
        },
    }))
}

pub(super) fn material_path(
    directory: &Path,
    reference: &str,
) -> Result<std::path::PathBuf, Error> {
    if reference.len() != 36
        || !reference
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte) || byte == b'-')
    {
        return Err(Error::InvalidCertificateReference);
    }
    Ok(directory.join(format!("{reference}.json")))
}

pub(super) fn read_material(directory: &Path, reference: &str) -> Result<Material, Error> {
    let bytes = registry::read_private(
        &material_path(directory, reference)?,
        128 * 1024,
        "证书文件权限或内容无效",
    )
    .map_err(|cause| Error::Failed(cause.to_string()))?;
    serde_json::from_slice(&elysian_go_compat::repair_json(&bytes))
        .map_err(|_| Error::Failed("证书文件无效".into()))
}
