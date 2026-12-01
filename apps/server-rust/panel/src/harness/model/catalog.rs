use super::{
    ANTHROPIC_MESSAGES, DEEPSEEK, MAX_TOKENS, Problem, Store, base_url, clean_text,
    transport::{self, BASE_RESPONSE_LIMIT, Transport, unavailable},
};
use elysian_go_compat::json::{self, Json};
use reqwest::{Method, header};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, time::Duration};

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DiscoveryInput {
    pub service_id: String,
    pub expected_revision: i64,
    pub provider: String,
    pub api_format: String,
    pub base_url: String,
    pub credential: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredModel {
    model: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_tokens: Option<i64>,
}

#[derive(Clone, Default)]
pub struct CatalogClient {
    transport: Transport,
}

impl CatalogClient {
    pub async fn discover(
        &self,
        store: Store,
        input: DiscoveryInput,
    ) -> Result<Vec<DiscoveredModel>, Problem> {
        let stored = tokio::task::spawn_blocking(move || store.discovery_profile(input))
            .await
            .map_err(|_| unavailable())??;
        let profile = &stored.profile;
        let mut base = base_url(&profile.base_url);
        let anthropic = profile.api_format == ANTHROPIC_MESSAGES && profile.provider != DEEPSEEK;
        let prefix = if profile.provider == DEEPSEEK {
            base = base.strip_suffix("/anthropic/v1").unwrap_or(base);
            base = base.strip_suffix("/anthropic").unwrap_or(base);
            ""
        } else if anthropic && !base.ends_with("/v1") {
            "/v1"
        } else {
            ""
        };
        let request = self
            .transport
            .request(
                Method::GET,
                &format!("{base}{prefix}/models"),
                &stored.credential,
                anthropic,
                Duration::from_secs(20),
            )
            .await?
            .header(header::ACCEPT, "application/json");
        let response = transport::send(request).await?;
        parse_catalog(&transport::read(response, BASE_RESPONSE_LIMIT).await?)
    }
}

#[derive(Deserialize)]
struct WireCatalog {
    data: Vec<Option<WireModel>>,
    #[serde(default)]
    has_more: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct WireModel {
    id: Option<String>,
    name: Option<String>,
    display_name: Option<String>,
    context_window: Option<i64>,
    max_output_tokens: Option<i64>,
}

fn parse_catalog(body: &[u8]) -> Result<Vec<DiscoveredModel>, Problem> {
    let Ok(Json::Object(fields)) = json::parse(body) else {
        return Err(invalid_catalog());
    };
    // Go matches JSON tags case-insensitively. Ignore vendor extension keys.
    fn canonical(fields: &mut [(String, Json)], keys: &[&str]) {
        for (key, _) in fields {
            if let Some(name) = keys.iter().find(|name| name.eq_ignore_ascii_case(key)) {
                *key = (*name).into();
            }
        }
    }
    let mut fields = fields;
    canonical(&mut fields, &["data", "has_more"]);
    if let Some((_, Json::Array(models))) = fields.iter_mut().find(|(key, _)| key == "data") {
        if models.len() > 512 {
            return Err(invalid_catalog());
        }
        for model in models {
            if let Json::Object(fields) = model {
                canonical(
                    fields,
                    &[
                        "id",
                        "name",
                        "display_name",
                        "context_window",
                        "max_output_tokens",
                    ],
                );
            }
        }
    }
    let wire: WireCatalog =
        serde_json::from_str(&Json::Object(fields).encode()).map_err(|_| invalid_catalog())?;
    if wire.has_more.unwrap_or(false) {
        return Err(invalid_catalog());
    }
    let mut seen = HashSet::new();
    let mut models = Vec::with_capacity(wire.data.len());
    for row in wire.data {
        let row = row.ok_or_else(invalid_catalog)?;
        let id = row.id.unwrap_or_default();
        let name = row
            .name
            .filter(|name| !name.is_empty())
            .or_else(|| row.display_name.filter(|name| !name.is_empty()))
            .unwrap_or_else(|| id.clone());
        if !clean_text(&id, 200)
            || !clean_text(&name, 200)
            || !seen.insert(id.clone())
            || [row.context_window, row.max_output_tokens]
                .into_iter()
                .flatten()
                .any(|tokens| !(1..=MAX_TOKENS).contains(&tokens))
        {
            return Err(invalid_catalog());
        }
        models.push(DiscoveredModel {
            model: id,
            name,
            context_tokens: row.context_window,
            output_tokens: row.max_output_tokens,
        });
    }
    Ok(models)
}

fn invalid_catalog() -> Problem {
    Problem::new(
        502,
        "invalid-model-catalog",
        "模型目录格式无效、超出容量或未完整返回，请手动添加模型",
    )
}
