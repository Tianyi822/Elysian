use crate::websites::Error;
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use std::{cmp::Ordering, sync::LazyLock};

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(in crate::websites) struct Input {
    #[serde(deserialize_with = "null_default")]
    pub source_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    #[serde(deserialize_with = "null_default")]
    pub project_id: String,
    #[serde(deserialize_with = "null_default")]
    pub request_id: String,
    #[serde(deserialize_with = "null_default")]
    pub name: String,
    #[serde(deserialize_with = "null_default")]
    pub port: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(deserialize_with = "null_default")]
    pub access: Access,
    #[serde(deserialize_with = "null_default")]
    pub config: Config,
}

// Go's internal accessInput uses the field names as written, including null PEMs.
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(in crate::websites) struct Access {
    #[serde(rename = "Mode", alias = "mode")]
    #[serde(deserialize_with = "null_default")]
    pub mode: String,
    #[serde(rename = "Domain", alias = "domain")]
    #[serde(deserialize_with = "null_default")]
    pub domain: String,
    #[serde(
        rename = "CertificatePEM",
        alias = "certificatePem",
        alias = "certificatePEM"
    )]
    pub certificate_pem: Option<String>,
    #[serde(
        rename = "PrivateKeyPEM",
        alias = "privateKeyPem",
        alias = "privateKeyPEM"
    )]
    pub private_key_pem: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(in crate::websites) struct Config {
    #[serde(deserialize_with = "null_default")]
    pub candidate_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    #[serde(deserialize_with = "null_default")]
    pub build_version: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    #[serde(deserialize_with = "null_default")]
    pub runtime_version: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    #[serde(deserialize_with = "null_default")]
    pub tool_version: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    #[serde(deserialize_with = "null_default")]
    pub entry: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    #[serde(deserialize_with = "null_default")]
    pub artifact: String,
    #[serde(deserialize_with = "null_default")]
    pub target: String,
    #[serde(deserialize_with = "null_default")]
    pub command: String,
    #[serde(deserialize_with = "null_default")]
    pub skip_tests: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_steps: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_steps: Option<Vec<String>>,
}

fn null_default<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(
    input: D,
) -> Result<T, D::Error> {
    Ok(Option::deserialize(input)?.unwrap_or_default())
}

pub(in crate::websites) fn digest(input: &impl Serialize) -> Result<String, Error> {
    let encoded =
        serde_json::to_string(input).map_err(|_| Error::Invalid("部署请求格式无效".into()))?;
    let mut hash = Sha256::new();
    for ch in encoded.chars() {
        match ch {
            '<' => hash.update(br"\u003c"),
            '>' => hash.update(br"\u003e"),
            '&' => hash.update(br"\u0026"),
            '\u{2028}' => hash.update(br"\u2028"),
            '\u{2029}' => hash.update(br"\u2029"),
            _ => hash.update(ch.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    Ok(format!("{:x}", hash.finalize()))
}

pub(in crate::websites) fn major(version: &str) -> u64 {
    let digits = version.as_bytes();
    let count = digits.iter().take_while(|b| b.is_ascii_digit()).count();
    version[..count].parse().unwrap_or(0)
}

pub(in crate::websites) fn version_parts(version: &str) -> [u64; 3] {
    let mut parts = version.split('.').map(|part| part.parse().unwrap_or(0));
    std::array::from_fn(|_| parts.next().unwrap_or(0))
}

pub(in crate::websites) fn satisfies(version: &str, range: &str) -> bool {
    static BOUNDS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(>=|<=|>|<|!=|==|=|\^|~=|~)?\s*([0-9]+(?:\.[0-9]+){0,2})(?:\.[xX*])?").unwrap()
    });
    range.trim() == "*"
        || range.split("||").any(|branch| {
            let mut clauses = BOUNDS.captures_iter(branch).peekable();
            clauses.peek().is_some()
                && clauses.all(|clause| {
                    let bound = &clause[2];
                    let order = version_parts(version).cmp(&version_parts(bound));
                    let prefix = |count: usize| {
                        version
                            .split('.')
                            .take(count)
                            .eq(bound.split('.').take(count))
                    };
                    let count = bound.split('.').count();
                    match clause.get(1).map(|op| op.as_str()).unwrap_or_default() {
                        ">=" => order != Ordering::Less,
                        ">" => order == Ordering::Greater,
                        "<=" => order != Ordering::Greater,
                        "<" => order == Ordering::Less,
                        "!=" => !prefix(count),
                        "^" => {
                            let [major, minor, _] = version_parts(bound);
                            let width = if major != 0 || count == 1 {
                                1
                            } else if minor != 0 || count == 2 {
                                2
                            } else {
                                3
                            };
                            order != Ordering::Less && prefix(width)
                        }
                        "~" => order != Ordering::Less && prefix(count.min(2)),
                        "~=" => order != Ordering::Less && prefix(count.saturating_sub(1).max(1)),
                        _ => prefix(count),
                    }
                })
        })
}

#[cfg(test)]
mod tests {
    use super::{Input, digest};
    use serde_json::Value;

    #[test]
    fn retries_use_the_frozen_go_request_digest() {
        let input: Input = serde_json::from_str(r#"{
            "sourceId":"35526a3b-a7ca-4c49-af52-a1faaa184151",
            "projectId":null,
            "requestId":"4f42d402-bd3f-4937-8a61-522817d664b5",
            "name":"中文 & <site>\u2028",
            "port":34010,
            "note":"",
            "access":{"mode":"domain","domain":"site.test","certificatePem":"example<&","privateKeyPem":"secret\u2029"},
            "config":{"candidateId":"app","target":"static","command":"","skipTests":false,"buildSteps":[]}
        }"#).unwrap();
        let actual = digest(&input).unwrap_or_else(|cause| panic!("{cause}"));
        assert_eq!(
            actual,
            "56474d95a8deaf8169dd41f55bec2ea2b7bd5d5e1e93faddc5bd9a96556d567b"
        );
        let stored = serde_json::to_value(input).unwrap();
        assert_eq!(stored["access"]["Mode"], "domain");
        assert_eq!(stored["config"]["buildSteps"], Value::Array(vec![]));
    }
}
