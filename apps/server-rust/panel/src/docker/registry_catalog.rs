use super::{Error, Result, Service, query, registry, registry_presets};
use reqwest::{Client, StatusCode, Url};
use serde::Serialize;
use serde_json::Value;
use std::{cmp::Ordering, collections::HashSet, sync::LazyLock, time::Duration};
use tokio::time::timeout;

const TIMEOUT: Duration = Duration::from_secs(4);
const CATALOG_MAX: usize = 128 * 1024;
const TAG_MAX: usize = 512 * 1024;
const TOKEN_MAX: usize = 16 * 1024;
const NAME_LIMIT: usize = 10;
const TAG_LIMIT: usize = 40;
const HUB: &str = "registry-1.docker.io";

#[derive(Serialize)]
pub(crate) struct Names {
    names: Vec<String>,
    searchable: bool,
}

#[derive(Serialize)]
pub(crate) struct Tags {
    tags: Vec<String>,
    searchable: bool,
}

impl Service {
    pub(crate) async fn search_images(&self, input: &str, source: &str) -> Result<Names> {
        let term = input.trim().to_lowercase();
        if !(2..=64).contains(&term.len()) || !valid_search_name(&term) {
            return Err(Error::invalid_request("镜像搜索词格式无效"));
        }
        if registry::official(source) {
            let query = query(&[("limit", "10"), ("term", &term)]);
            let (status, data) = timeout(
                TIMEOUT,
                self.engine
                    .bytes(&format!("/images/search?{query}"), CATALOG_MAX),
            )
            .await
            .map_err(|_| Error::message("Docker 请求超时"))??;
            let parsed = registry::json(&data);
            if let Some(rows) = parsed
                .as_ref()
                .and_then(Value::as_array)
                .filter(|_| status.is_success())
            {
                let names = names_from(
                    rows.iter()
                        .filter_map(|row| row["name"].as_str())
                        .filter(|name| valid_search_name(name)),
                );
                return Ok(Names {
                    names,
                    searchable: true,
                });
            }
            return Err(Error::message(format!(
                "搜索官方镜像失败（HTTP {}）",
                status.as_u16()
            )));
        }
        let target = registry::validate(source).await?;
        let (prefix, last) = term.split_at(term.len() - 1);
        let predecessor = format!("{prefix}{}", char::from(last.as_bytes()[0] - 1));
        let query = query(&[("n", "100"), ("last", &predecessor)]);
        let path = format!("/v2/_catalog?{query}");
        let data = async {
            RegistryClient(registry::client(Some(&target), TIMEOUT).await?)
                .json(&target.authority, &path, None, CATALOG_MAX, "目录")
                .await
        }
        .await;
        let rows = data
            .as_ref()
            .ok()
            .and_then(|value| value["repositories"].as_array());
        let names = rows
            .map(|rows| {
                names_from(
                    rows.iter()
                        .filter_map(Value::as_str)
                        .filter(|name| name.starts_with(&term) && name.bytes().all(search_byte)),
                )
            })
            .unwrap_or_default();
        Ok(Names {
            names,
            searchable: rows.is_some(),
        })
    }

    pub(crate) async fn image_tags(&self, input: &str, source: &str) -> Result<Tags> {
        let name = input.trim().to_lowercase();
        if name.len() > 128 || !name.split('/').all(valid_search_name) {
            return Err(Error::invalid_request("镜像仓库名格式无效"));
        }
        let target = if registry::official(source) {
            None
        } else {
            Some(registry::validate(source).await?)
        };
        let mirror = target
            .as_ref()
            .is_none_or(|target| mirror(&target.authority));
        let repository = if mirror && !name.contains('/') {
            format!("library/{name}")
        } else {
            name
        };
        let client = match registry::client(target.as_ref(), TIMEOUT).await {
            Ok(client) => RegistryClient(client),
            Err(error) if target.is_none() => return Err(error),
            Err(_) => return Ok(project_tags(None)),
        };
        let token = if target.is_none() {
            Some(hub_token(&client, &repository).await?)
        } else {
            None
        };
        let authority = target
            .as_ref()
            .map_or(HUB, |target| target.authority.as_str());
        let path = format!("/v2/{repository}/tags/list");
        let data = client
            .json(authority, &path, token.as_deref(), TAG_MAX, "标签")
            .await
            .ok();
        Ok(project_tags(data.as_ref()))
    }
}

struct RegistryClient(Client);

impl RegistryClient {
    async fn json(
        &self,
        authority: &str,
        path: &str,
        token: Option<&str>,
        limit: usize,
        subject: &str,
    ) -> Result<Value> {
        let address = Url::parse(&format!("https://{authority}{path}"))
            .map_err(|_| Error::message(format!("镜像源{subject}地址格式无效")))?;
        let failure = |error: reqwest::Error| {
            Error::message(if error.is_timeout() {
                format!("镜像源{subject}查询超时")
            } else {
                format!("镜像源{subject}查询失败")
            })
        };
        let mut request = self
            .0
            .get(address)
            .header(reqwest::header::ACCEPT, "application/json");
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let mut response = request.send().await.map_err(failure)?;
        if response.status() != StatusCode::OK {
            return Ok(Value::Null);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(failure)? {
            if body.len() + chunk.len() > limit {
                return Err(Error::message(format!("镜像源{subject}响应超过大小上限")));
            }
            body.extend_from_slice(&chunk);
        }
        registry::json(&body).ok_or_else(|| Error::message(format!("镜像源{subject}响应格式无效")))
    }
}

async fn hub_token(client: &RegistryClient, repository: &str) -> Result<String> {
    let scope = format!("repository:{repository}:pull");
    let query = query(&[("service", "registry.docker.io"), ("scope", &scope)]);
    let response = client
        .json(
            "auth.docker.io",
            &format!("/token?{query}"),
            None,
            TOKEN_MAX,
            "令牌",
        )
        .await?;
    registry::anonymous_token(&response)
        .map(str::to_owned)
        .ok_or_else(|| Error::message("无法取得 Docker Hub 公开镜像访问令牌"))
}

fn mirror(authority: &str) -> bool {
    static PRESETS: LazyLock<Vec<String>> = LazyLock::new(|| {
        #[derive(serde::Deserialize)]
        struct Preset {
            url: String,
        }
        serde_json::from_str::<Vec<Preset>>(registry_presets().get())
            .expect("registry presets contain URLs")
            .into_iter()
            .skip(1)
            .filter_map(|preset| preset.url.strip_prefix("https://").map(str::to_owned))
            .collect()
    });
    PRESETS.contains(&registry::canonical(authority))
}

fn search_byte(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._/-".contains(&byte)
}

fn valid_search_name(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && name.bytes().all(search_byte)
}

fn names_from<'a>(names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut seen = HashSet::new();
    names
        .filter(|name| seen.insert(*name))
        .take(NAME_LIMIT)
        .map(str::to_owned)
        .collect()
}

fn project_tags(response: Option<&Value>) -> Tags {
    let rows = response.and_then(|value| value["tags"].as_array());
    let mut seen = HashSet::new();
    let mut tags = rows
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|tag| {
            tag.len() <= 128
                && tag
                    .as_bytes()
                    .first()
                    .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
                && tag
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
                && seen.insert(*tag)
        })
        .collect::<Vec<_>>();
    tags.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| numeric_compare(b.as_bytes(), a.as_bytes()))
    });
    Tags {
        tags: tags
            .into_iter()
            .take(TAG_LIMIT)
            .map(str::to_owned)
            .collect(),
        searchable: rows.is_some(),
    }
}

fn rank(tag: &str) -> u8 {
    static NUMERIC: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^[0-9]+(?:\.[0-9]+)*(?:[-_][a-zA-Z0-9_.-]+)?$").unwrap()
    });
    match tag {
        "latest" => 0,
        tag if tag.len() == 8
            && (tag.starts_with("19") || tag.starts_with("20"))
            && tag.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            3
        }
        tag if NUMERIC.is_match(tag) => 1,
        _ => 2,
    }
}

fn numeric_compare(mut left: &[u8], mut right: &[u8]) -> Ordering {
    while let (Some(&a), Some(&b)) = (left.first(), right.first()) {
        let order = if a.is_ascii_digit() && b.is_ascii_digit() {
            let a_end = left.iter().take_while(|byte| byte.is_ascii_digit()).count();
            let b_end = right
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            let a = &left[left.iter().take_while(|byte| **byte == b'0').count()..a_end];
            let b = &right[right.iter().take_while(|byte| **byte == b'0').count()..b_end];
            left = &left[a_end..];
            right = &right[b_end..];
            a.len().cmp(&b.len()).then_with(|| a.cmp(b))
        } else {
            left = &left[1..];
            right = &right[1..];
            a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase())
        };
        if !order.is_eq() {
            return order;
        }
    }
    left.len().cmp(&right.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tags_keep_frozen_filtering_ranking_and_stable_numeric_ties() {
        let raw = json!({"tags":["7.2","20.1","a2","a10","7.02","latest","20250131","20100101","7.2","bad slash",null,"-bad","_ok"]});
        let result = project_tags(Some(&raw));
        assert_eq!(
            result.tags,
            [
                "latest", "20.1", "7.2", "7.02", "a10", "a2", "_ok", "20250131", "20100101"
            ]
        );
        assert!(result.searchable);
        assert!(project_tags(Some(&json!({"tags":[]}))).searchable);
        assert!(!project_tags(Some(&json!({"tags":null}))).searchable);
        assert_eq!(
            numeric_compare(b"v18446744073709551617", b"V18446744073709551616"),
            Ordering::Greater
        );
    }
}
