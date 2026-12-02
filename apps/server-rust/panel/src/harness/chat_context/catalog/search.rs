use super::{Definition, Snapshot};
use crate::harness::state::{chat::encode, chat_context::ContextCall};
use elysian_go_compat::json;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue};
use std::{cmp::Reverse, collections::HashSet, io, sync::LazyLock};

pub(crate) const NAME: &str = "tool_search";
const DESCRIPTION: &str = "按任务关键词、领域或精确工具名搜索并加载已授权工具。支持中文和英文，如容器列表、数据库、文件、日志、网站、技能、MCP、Bash。每次最多 5 项，匹配工具从下一次模型请求起可调用；搜索不执行实际操作。同一子目标最多连续搜索两次；无匹配或结果不适用时按目录摘要的 notes 能力边界判断，不要反复换词，用 nextOffset 继续分页。";

pub(crate) fn frozen_descriptor() -> &'static str {
    static EXPECTED: LazyLock<String> = LazyLock::new(|| {
        let value = json!({
            "name": NAME, "description": DESCRIPTION,
            "parameters": {"type":"object","properties":{
                "query":{"type":"string","minLength":1,"maxLength":256},
                "limit":{"type":"integer","minimum":1,"maximum":5},
                "offset":{"type":"integer","minimum":0,"maximum":512}
            },"required":["query"],"additionalProperties":false},
            "source":"tool-discovery","ref":{"id":"","revision":0},"readOnly":true,
            "metadata":{"domain":"tools","action":"search","effect":"read",
                "exposure":"agent","backend":"store","version":"1","readOnly":true}
        });
        json::parse(value.to_string().as_bytes()).unwrap().encode()
    });
    &EXPECTED
}

pub(crate) fn matches_descriptor(raw: &RawValue) -> bool {
    json::parse(raw.get().as_bytes()).is_ok_and(|value| value.encode() == frozen_descriptor())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchArgs {
    query: String,
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default)]
    offset: usize,
}

fn default_limit() -> usize {
    3
}

impl SearchArgs {
    pub(crate) fn parse(raw: &RawValue) -> Result<Self, String> {
        let args = json::parse(raw.get().as_bytes())
            .ok()
            .and_then(|value| serde_json::from_str::<Self>(&value.encode()).ok())
            .filter(|args| {
                !go_trim(&args.query).is_empty()
                    && args.query.chars().count() <= 256
                    && (1..=5).contains(&args.limit)
                    && args.offset <= 512
            });
        args.ok_or_else(|| "工具搜索需要非空关键词，limit 为 1 到 5，offset 为 0 到 512".into())
    }
}

#[derive(Serialize)]
struct Match<'a> {
    name: &'a str,
    description: String,
    domain: &'a str,
    #[serde(rename = "readOnly")]
    read_only: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Skipped<'a> {
    name: &'a str,
    reason: &'static str,
    estimated_tokens: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchResult<'a> {
    loaded: Option<Vec<&'a str>>,
    retained: Option<Vec<&'a str>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    skipped: Vec<Skipped<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    evicted: Vec<&'a str>,
    #[serde(skip_serializing_if = "is_zero")]
    budget_tokens: i64,
    #[serde(skip_serializing_if = "is_zero")]
    estimated_tokens: i64,
    version: &'a str,
    snapshot_digest: &'a str,
    matches: Vec<Match<'a>>,
    total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_offset: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

impl Snapshot {
    pub(crate) fn search_ready(&self) -> bool {
        match self.tool_loading.as_str() {
            "on-demand/v1" => true,
            "on-demand/v2" => self.loading_budget.as_ref().is_some_and(|budget| {
                (self.fixed_tokens()..=8192).contains(&budget.tool_definition_tokens)
            }),
            _ => false,
        }
    }

    pub(crate) fn search(
        &self,
        args: SearchArgs,
        receipts: &[ContextCall],
    ) -> io::Result<Box<RawValue>> {
        let query = go_lower(go_trim(&args.query));
        let terms = terms(&query);
        let tools: Vec<_> = self
            .definitions()
            .iter()
            .filter(|tool| !tool.resident())
            .collect();
        let exact = |tool: &Definition| {
            go_lower(&tool.name) == query || go_lower(&tool.original_name) == query
        };
        let exact_only = tools.iter().any(|tool| exact(tool));
        let mut ranked = Vec::new();
        for tool in tools.into_iter().filter(|tool| !exact_only || exact(tool)) {
            let domain = tool.domain();
            let name = go_lower(&format!(
                "{} {} {}",
                tool.name,
                tool.original_name,
                tool.search_names.join(" ")
            ));
            let description = go_lower(&tool.description);
            let keywords = go_lower(&format!(
                "{domain} {} {} {}",
                tool.source,
                aliases(domain),
                aliases(&tool.source)
            ));
            let list = tool.read_only
                && (tool.name.ends_with("_list")
                    || tool
                        .metadata
                        .as_ref()
                        .is_some_and(|meta| meta.action == "list"));
            let mut score =
                10000 * i32::from(exact_only) + 16 * i32::from(query == go_lower(domain) && list);
            for term in &terms {
                score += 20 * i32::from(name.contains(term))
                    + 8 * i32::from(keywords.contains(term))
                    + 4 * i32::from(description.contains(term));
            }
            if score > 0 {
                ranked.push((Reverse(score), Reverse(list), tool));
            }
        }
        ranked.sort_unstable_by_key(|(score, list, tool)| (*score, *list, tool.name.as_str()));
        let total = ranked.len();
        let end = args.offset.saturating_add(args.limit).min(total);
        let page: Vec<_> = ranked
            .iter()
            .skip(args.offset)
            .take(args.limit)
            .map(|(_, _, tool)| *tool)
            .collect();
        let mut result = SearchResult {
            loaded: None, retained: None, skipped: Vec::new(), evicted: Vec::new(),
            budget_tokens: 0, estimated_tokens: 0,
            version: &self.tool_loading,
            snapshot_digest: &self.digest,
            matches: page.iter().map(|tool| Match {
                name: &tool.name, description: tool.description.chars().take(240).collect(),
                domain: tool.domain(), read_only: tool.read_only,
            }).collect(),
            total,
            next_offset: (end < total).then_some(end),
            note: (end == total).then(|| {
                if total == 0 {
                    "该关键词没有任何匹配；按目录摘要的 notes 能力边界判断该能力是否提供，不要换关键词反复搜索同一目标，必要时用现有工具作答并明确说明该能力或数据不可得。".into()
                } else {
                    format!("已返回该关键词的全部 {total} 项匹配；若都不能回答当前问题，请按目录摘要的 notes 判断该能力是否提供，不要换关键词反复搜索同一目标，必要时用现有工具作答并明确说明该能力或数据不可得。")
                }
            }),
        };
        if self.tool_loading == "on-demand/v2" {
            self.allocate(&page, receipts, &mut result);
        }
        RawValue::from_string(encode(&result)?).map_err(io::Error::other)
    }

    fn allocate<'a>(
        &'a self,
        page: &[&'a Definition],
        receipts: &[ContextCall],
        result: &mut SearchResult<'a>,
    ) {
        let budget = self
            .loading_budget
            .as_ref()
            .expect("verified search budget");
        let mut remaining = budget.tool_definition_tokens - self.fixed_tokens();
        let mut retained = Vec::new();
        let mut loaded = Vec::new();
        for tool in page {
            let name = tool.name.as_str();
            if self.fixed(tool) {
                loaded.push(name);
                continue;
            }
            let cost = tool.tokens();
            if cost > remaining {
                result.skipped.push(Skipped {
                    name,
                    reason: "完整定义超过剩余工具预算",
                    estimated_tokens: cost,
                });
                continue;
            }
            remaining -= cost;
            loaded.push(name);
            retained.push(name);
        }
        for previous in self.loaded(receipts).retained {
            let Some(tool) = self.definitions().iter().find(|tool| tool.name == previous) else {
                continue;
            };
            let name = tool.name.as_str();
            if retained.contains(&name) {
                continue;
            }
            let cost = tool.tokens();
            if retained.len() < 16 && cost <= remaining {
                remaining -= cost;
                retained.push(name);
            } else {
                result.evicted.push(name);
            }
        }
        result.loaded = Some(loaded);
        result.retained = Some(retained);
        result.budget_tokens = budget.tool_definition_tokens;
        result.estimated_tokens = budget.tool_definition_tokens - remaining;
    }
}

impl Definition {
    fn domain(&self) -> &str {
        self.metadata.as_ref().map_or("", |meta| &meta.domain)
    }
}

fn go_trim(value: &str) -> &str {
    value.trim_matches(|ch: char| ch.is_whitespace())
}

fn go_lower(value: &str) -> String {
    value
        .chars()
        .filter_map(|ch| ch.to_lowercase().next())
        .collect()
}

fn terms(query: &str) -> HashSet<&str> {
    static SEPARATOR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\p{L}\p{Nd}]+").unwrap());
    static HAN_PAIR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{sc=Han}{2}$").unwrap());
    let mut result = HashSet::from([query]);
    for token in SEPARATOR.split(query).filter(|term| !term.is_empty()) {
        result.insert(token);
        let mut chars = token.char_indices().peekable();
        while let Some((start, _)) = chars.next() {
            if let Some(&(second, ch)) = chars.peek() {
                let pair = &token[start..second + ch.len_utf8()];
                if HAN_PAIR.is_match(pair) {
                    result.insert(pair);
                }
            }
        }
    }
    result
}

fn aliases(key: &str) -> &'static str {
    match key {
        "docker" => "容器 镜像",
        "files" => "文件 目录",
        "database" => "数据库 实例 建库 账号 部署 MySQL MariaDB Redis",
        "security" => "安全 用户 登录 SSH",
        "firewall" => "防火墙 连接 端口",
        "logs" => "日志",
        "platform" => "平台 系统 面板 占用 性能 资源 内存 RSS CPU 负载 磁盘 依赖",
        "panel" => "面板 更新",
        "website" => "网站 站点 部署 证书",
        "container-app" => "容器 应用 工作区 构建",
        "workspace" => "任务 工作区 文件",
        "web" => "网页 网址 URL HTTP HTTPS fetch 访问 读取 浏览",
        "skill-load" => "技能 SKILL 资料",
        "script" => "技能 脚本",
        "bash" => "命令 脚本 执行",
        "mcp-tool" => "MCP 扩展",
        "mcp-resource" => "MCP 资料 资源",
        _ => "",
    }
}
