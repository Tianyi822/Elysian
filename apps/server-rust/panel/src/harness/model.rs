mod catalog;
mod completion;
mod store;
mod transport;

pub use catalog::{CatalogClient, DiscoveredModel, DiscoveryInput};
pub use completion::{
    CompletionClient, Image, Message, Progress, Request, Response, Tool, ToolCall, Usage,
};
pub(crate) use completion::{correction_fingerprint, recovery_method};
pub use store::Store;

use serde::{Deserialize, Serialize};
use std::{borrow::Cow, collections::HashSet, fmt};

const CHAT_COMPLETIONS: &str = "chat-completions";
const ANTHROPIC_MESSAGES: &str = "anthropic-messages";
const RESPONSES: &str = "responses";
const DEEPSEEK: &str = "deepseek";
const ZHIPU: &str = "zhipu";
const MAX_TOKENS: i64 = 2_000_000;

#[derive(Clone, Debug)]
pub struct Problem {
    pub status: u16,
    pub code: &'static str,
    pub message: Cow<'static, str>,
    pub retryable: bool,
    pub retry_after_seconds: u64,
    pub correction_key: String,
}

impl Problem {
    pub(crate) fn new(
        status: u16,
        code: &'static str,
        message: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            retryable: false,
            retry_after_seconds: 0,
            correction_key: String::new(),
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Problem {}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Capabilities {
    pub text: bool,
    pub tools: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub image: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub video: bool,
    #[serde(rename = "pdf", skip_serializing_if = "is_false")]
    pub pdf: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub structured_output: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub web_search: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub system_messages: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reasoning_levels: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub default_reasoning_level: String,
    pub source: String,
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Profile {
    pub provider: String,
    pub api_format: String,
    pub id: String,
    pub revision: i64,
    pub base_url: String,
    pub model: String,
    pub context_tokens: i64,
    pub output_tokens: i64,
    pub capabilities: Capabilities,
    pub active: bool,
    pub has_credential: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<ServiceRef>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ServiceRef {
    pub id: String,
    pub revision: i64,
    pub name: String,
    pub active: bool,
    pub enabled: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Service {
    pub id: String,
    pub revision: i64,
    pub name: String,
    pub provider: String,
    pub api_format: String,
    pub base_url: String,
    pub active: bool,
    pub has_credential: bool,
    pub models: Vec<ServiceModel>,
}

#[derive(Serialize)]
pub struct ServiceModel {
    #[serde(flatten)]
    pub profile: Profile,
    pub enabled: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ProfileInput {
    pub provider: String,
    pub api_format: String,
    pub base_url: String,
    pub model: String,
    pub context_tokens: i64,
    pub output_tokens: i64,
    pub capabilities: Capabilities,
    pub active: bool,
    pub credential: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ServiceInput {
    pub name: String,
    pub provider: String,
    pub api_format: String,
    pub base_url: String,
    pub active: bool,
    pub credential: Option<String>,
    pub models: Vec<ServiceModelInput>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ServiceModelInput {
    pub id: String,
    pub model: String,
    pub context_tokens: i64,
    pub output_tokens: i64,
    pub capabilities: Capabilities,
    pub enabled: bool,
}

// Serialize only the public profile. The store uses its own disk representation.
pub struct ResolvedProfile {
    pub profile: Profile,
    pub credential: String,
}

impl ResolvedProfile {
    fn from_input(input: ProfileInput, saved_credential: &str) -> Result<Self, Problem> {
        let mut capabilities = input.capabilities;
        capabilities.source = capabilities.source.trim().into();
        let credential = input.credential.unwrap_or_else(|| saved_credential.into());
        let profile = Profile {
            provider: input.provider,
            api_format: input.api_format,
            base_url: base_url(&input.base_url).into(),
            model: input.model.trim().into(),
            context_tokens: input.context_tokens,
            output_tokens: input.output_tokens,
            capabilities,
            active: input.active,
            has_credential: !credential.is_empty(),
            ..Profile::default()
        };
        validate(&profile, &credential)?;
        Ok(Self {
            profile,
            credential,
        })
    }
}

fn base_url(value: &str) -> &str {
    value.trim().trim_end_matches('/')
}

fn valid_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|token| {
        token.len() == 32
            && token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn clean_text(value: &str, limit: usize) -> bool {
    !value.is_empty() && value.len() <= limit && !value.chars().any(char::is_control)
}

fn invalid(message: &'static str) -> Problem {
    Problem::new(400, "invalid-profile", message)
}

fn validate(profile: &Profile, credential: &str) -> Result<(), Problem> {
    if let Some(service) = &profile.service
        && (!(valid_id(&service.id, "service-") || valid_id(&service.id, "model-"))
            || service.revision < 1
            || !clean_text(&service.name, 120)
            || profile.active != (service.active && service.enabled))
    {
        return Err(invalid("模型服务修订或开关无效"));
    }
    if !matches!(
        profile.api_format.as_str(),
        CHAT_COMPLETIONS | ANTHROPIC_MESSAGES | RESPONSES
    ) {
        return Err(invalid(
            "模型 API 格式必须是 Chat Completions、Anthropic Messages 或 Responses",
        ));
    }
    if !matches!(
        profile.provider.as_str(),
        "openai-compatible" | DEEPSEEK | ZHIPU
    ) {
        return Err(invalid("模型供应商必须是 OpenAI 兼容接口、DeepSeek 或智谱"));
    }
    let capabilities = &profile.capabilities;
    if profile.provider == ZHIPU {
        if profile.api_format != CHAT_COMPLETIONS {
            return Err(invalid("智谱服务当前仅支持 Chat Completions 格式"));
        }
        if capabilities
            .reasoning_levels
            .iter()
            .any(|level| level == "disabled")
        {
            return Err(invalid(
                "智谱模型的思考无法关闭，不能声明 disabled 推理档位",
            ));
        }
    }
    if credential.trim().is_empty() {
        return Err(invalid("请配置 API Key"));
    }
    if !clean_text(&profile.model, 200)
        || !clean_text(&profile.base_url, 2048)
        || !clean_text(&capabilities.source, 80)
    {
        return Err(invalid("模型服务地址、模型标识与能力来源必须是有效文本"));
    }
    let invalid_url = || invalid("模型服务地址必须是无凭据、查询参数或片段的 HTTP 或 HTTPS 地址");
    let (_, tail) = profile.base_url.split_once("://").ok_or_else(invalid_url)?;
    let authority = tail.split(['/', '?', '#']).next().unwrap_or_default();
    let url = reqwest::Url::parse(&profile.base_url).map_err(|_| invalid_url())?;
    if !matches!(url.scheme(), "https" | "http")
        || authority.is_empty()
        || authority.contains(['@', '\\'])
        || url.query().is_some()
        || url.fragment().is_some_and(|fragment| !fragment.is_empty())
    {
        return Err(invalid_url());
    }
    if !(1..=MAX_TOKENS).contains(&profile.context_tokens)
        || !(1..=profile.context_tokens).contains(&profile.output_tokens)
    {
        return Err(invalid(
            "模型上下文与输出上限必须为有效的正整数，输出不能超过上下文",
        ));
    }
    if capabilities.reasoning_levels.len() > 16 {
        return Err(invalid("模型推理等级不能超过 16 项"));
    }
    let mut levels = HashSet::new();
    for level in &capabilities.reasoning_levels {
        if level.len() > 32
            || !level.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            || !level
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
        {
            return Err(invalid("模型推理等级无效"));
        }
        if !levels.insert(level) {
            return Err(invalid("模型推理等级不能重复"));
        }
    }
    if !capabilities.default_reasoning_level.is_empty()
        && !levels.contains(&capabilities.default_reasoning_level)
    {
        return Err(invalid("模型默认推理档位必须是已声明的档位"));
    }
    if credential.len() > 8192 || credential.chars().any(char::is_control) {
        return Err(invalid("模型凭据格式无效"));
    }
    // Check the original authority as well as the parsed URL. WHATWG parsing
    // canonicalizes additional IPv4 spellings that Go does not accept here.
    let raw_host = authority
        .rsplit_once(':')
        .filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit()))
        .map_or(authority, |(host, _)| host);
    if url.scheme() == "http"
        && !matches!(
            raw_host.to_ascii_lowercase().as_str(),
            "localhost" | "127.0.0.1" | "[::1]"
        )
    {
        return Err(invalid(
            "HTTP 模型服务地址携带凭据时仅允许本机回环地址，请改用 HTTPS 或清除凭据",
        ));
    }
    Ok(())
}
