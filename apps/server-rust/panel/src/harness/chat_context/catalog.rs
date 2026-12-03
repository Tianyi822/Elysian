use crate::harness::{model::Tool, state::chat_context::ContextCall};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::{BTreeMap, HashMap, HashSet};

mod search;
pub(crate) use search::{NAME as SEARCH_NAME, SearchArgs, frozen_descriptor, matches_descriptor};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    pub digest: String,
    tools: Option<Vec<Definition>>,
    pub skill_summaries: Option<Box<RawValue>>,
    pub(super) loading_budget: Option<LoadingBudget>,
    pub eager_tools: Option<Vec<String>>,
    #[serde(default)]
    pub tool_loading: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Definition {
    pub name: String,
    pub description: String,
    pub parameters: Box<RawValue>,
    pub source: String,
    pub metadata: Option<Metadata>,
    #[serde(default)]
    original_name: String,
    #[serde(default)]
    search_names: Vec<String>,
    #[serde(default)]
    read_only: bool,
}

#[derive(Deserialize)]
pub(super) struct Metadata {
    #[serde(default)]
    domain: String,
    #[serde(default)]
    action: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LoadingBudget {
    tool_definition_tokens: i64,
    pub skill_index_tokens: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchReceipt {
    version: String,
    snapshot_digest: String,
    retained: Option<Vec<String>>,
    matches: Vec<SearchMatch>,
}

#[derive(Default)]
struct Loaded {
    active: HashSet<String>,
    retained: Vec<String>,
    order: Vec<String>,
}

#[derive(Deserialize)]
struct SearchMatch {
    name: String,
}

impl Snapshot {
    pub(in crate::harness) fn workflow_eager(&self, limit: i64) -> Result<Option<Vec<&str>>, ()> {
        let mut resident = 0;
        let mut builtin = 0;
        let mut eager = Vec::new();
        for tool in self.definitions() {
            if tool.resident() {
                resident += tool.tokens();
            }
            if matches!(
                tool.source.as_str(),
                "builtin" | "workspace" | "bash" | "task_bash_command" | "task_bash_script"
            ) {
                builtin += tool.tokens();
                eager.push(tool.name.as_str());
            }
        }
        if resident > limit {
            return Err(());
        }
        Ok(
            (!eager.is_empty() && eager.len() <= 16 && resident + builtin <= limit)
                .then_some(eager),
        )
    }

    pub(crate) fn eager_candidates(&self, limit: i64) -> Option<Vec<String>> {
        let names: Vec<_> = self
            .definitions()
            .iter()
            .filter(|tool| tool.source == "builtin")
            .map(|tool| tool.name.clone())
            .collect();
        (names.len() <= 16
            && self
                .definitions()
                .iter()
                .map(Definition::tokens)
                .sum::<i64>()
                <= limit)
            .then_some(names)
    }

    pub(super) fn definitions(&self) -> &[Definition] {
        self.tools.as_deref().unwrap_or_default()
    }

    pub(super) fn on_demand(&self) -> bool {
        matches!(self.tool_loading.as_str(), "on-demand/v1" | "on-demand/v2")
    }

    pub(super) fn visible(&self, loads: &[ContextCall]) -> Vec<Tool> {
        let all = self.definitions();
        if !self.on_demand() {
            return all.iter().map(Definition::model_tool).collect();
        }
        let loaded = self.loaded(loads);
        if self.tool_loading == "on-demand/v1" {
            all.iter()
                .filter(|tool| tool.resident() || loaded.active.contains(&tool.name))
                .map(Definition::model_tool)
                .collect()
        } else {
            let candidates: HashMap<_, _> =
                all.iter().map(|tool| (tool.name.as_str(), tool)).collect();
            all.iter()
                .filter(|tool| self.fixed(tool))
                .chain(
                    loaded
                        .order
                        .iter()
                        .filter_map(|name| candidates.get(name.as_str()).copied()),
                )
                .map(Definition::model_tool)
                .collect()
        }
    }

    fn fixed_tokens(&self) -> i64 {
        self.definitions()
            .iter()
            .filter(|tool| self.fixed(tool))
            .map(Definition::tokens)
            .sum()
    }

    fn loaded(&self, loads: &[ContextCall]) -> Loaded {
        let all = self.definitions();
        let candidates: HashMap<_, _> = all.iter().map(|tool| (tool.name.as_str(), tool)).collect();
        let mut loaded = Loaded::default();
        let fixed_tokens = self.fixed_tokens();
        for index in 0..loads.len() {
            let call = if self.tool_loading == "on-demand/v1" {
                &loads[loads.len() - 1 - index]
            } else {
                &loads[index]
            };
            if call.call.status != "succeeded"
                || call.call.truncated
                || call.call.error.is_some()
                || call.call.tool != "tool_search"
            {
                continue;
            }
            let Some(receipt) = call
                .result
                .as_ref()
                .and_then(|raw| serde_json::from_str::<SearchReceipt>(raw.get()).ok())
            else {
                continue;
            };
            if receipt.snapshot_digest != self.digest
                || receipt.version != self.tool_loading
                || receipt.matches.len() > 5
            {
                continue;
            }
            if self.tool_loading == "on-demand/v1" {
                for item in receipt.matches {
                    if candidates
                        .get(item.name.as_str())
                        .is_some_and(|tool| tool.source != "tool-discovery")
                    {
                        loaded.active.insert(item.name);
                    }
                    if loaded.active.len() == 16 {
                        break;
                    }
                }
                if loaded.active.len() == 16 {
                    break;
                }
                continue;
            }
            let (Some(budget), Some(retained)) = (&self.loading_budget, receipt.retained) else {
                continue;
            };
            let mut seen = HashSet::new();
            let mut tokens = fixed_tokens;
            let valid = retained.len() <= 16
                && retained.iter().all(|name| {
                    candidates.get(name.as_str()).is_some_and(|tool| {
                        tokens = tokens.saturating_add(tool.tokens());
                        !self.fixed(tool) && seen.insert(name.clone())
                    })
                });
            if !valid || tokens > budget.tool_definition_tokens {
                continue;
            }
            loaded.order.retain(|name| seen.remove(name));
            loaded
                .order
                .extend(retained.iter().filter(|name| seen.remove(*name)).cloned());
            loaded.retained = retained;
        }
        loaded
    }

    fn fixed(&self, tool: &Definition) -> bool {
        tool.resident()
            || (self.tool_loading == "on-demand/v2"
                && self
                    .eager_tools
                    .as_ref()
                    .is_some_and(|tools| tools.contains(&tool.name)))
    }

    pub(super) fn inventory(&self) -> String {
        #[derive(Serialize)]
        struct Inventory<'a> {
            total: usize,
            domains: BTreeMap<&'a str, usize>,
            notes: BTreeMap<&'a str, &'static str>,
        }
        let mut domains = BTreeMap::new();
        let mut total = 0;
        for tool in self.definitions().iter().filter(|tool| !tool.resident()) {
            let domain = tool
                .metadata
                .as_ref()
                .map(|meta| meta.domain.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&tool.source);
            *domains.entry(domain).or_default() += 1;
            total += 1;
        }
        let notes = domains
            .keys()
            .filter_map(|&domain| boundary(domain).map(|note| (domain, note)))
            .collect();
        super::encode(&Inventory {
            total,
            domains,
            notes,
        })
        .expect("serializable inventory")
    }
}

impl Definition {
    fn model_tool(&self) -> Tool {
        Tool {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
        }
    }
    fn resident(&self) -> bool {
        matches!(
            self.source.as_str(),
            "tool-discovery" | "user-input" | "task-plan" | "task-history"
        )
    }
    fn tokens(&self) -> i64 {
        text_tokens(&self.name)
            + text_tokens(&self.description)
            + text_tokens(self.parameters.get())
            + 8
    }
}

pub(in crate::harness) fn text_tokens(text: &str) -> i64 {
    let (ascii, other) = text.chars().fold((0i64, 0), |(ascii, other), ch| {
        if ch.is_ascii() {
            (ascii + 1, other)
        } else {
            (ascii, other + 1)
        }
    });
    (ascii + 3) / 4 + other
}

fn boundary(domain: &str) -> Option<&'static str> {
    Some(match domain {
        "workspace" => "任务工作区文件清单与文本读写",
        "docker" => {
            "本机镜像与容器（含用户自装）、详情、日志、逐容器统计、网络和卷清单、服务创建（提交前核对宿主容量，官方数据库镜像须改用数据库域的部署工具）、启停删除、容器内执行及原地更新重启策略和资源上限，以及预览并重建独立容器的端口、环境、镜像和挂载；Compose 配置由所属项目管理"
        }
        "database" => {
            "数据库实例发现与数据库部署：按引擎与版本复用运行中且面板持有凭据的实例，没有时新建带资源档位的受管实例，再在其中建逻辑库与只授权该库的专属用户；凭据只存面板、在数据库页复制；自装容器须先在数据库页接管；容量、镜像或接管条件不具备时返回原因与下一步而不执行；不提供任意 SQL、逻辑库删除与实例删除"
        }
        "files" => "面板文件页的文件与目录读写",
        "security" => "SSH 状态、账号、登录记录与密钥指纹",
        "firewall" => "防火墙规则、连接与统计快照、业务端口放行",
        "logs" => "平台日志读取",
        "platform" => {
            "面板进程内存、本机内存/CPU 使用率/负载/磁盘挂载采样、Docker 与 Caddy 依赖状态"
        }
        "panel" => "面板自身信息与上游更新检查",
        "website" => "网站项目的登记、运行时版本、来源分析、部署与启停",
        "web" => {
            "公网 URL 的 HTML、纯文本、Markdown 与 JSON 读取；正文有界截断，不执行 JavaScript、不登录、不访问内网、不读取 PDF、不提供搜索引擎"
        }
        "container-app" => "容器应用工作区与镜像构建",
        "skill-load" => "已选技能的资料加载",
        "mcp-tool" => "已接入 MCP 工具的搜索与调用",
        "mcp-resource" => "MCP 资源读取",
        "script" => "技能脚本执行（非只读）",
        "bash" => "受控命令执行（非只读）",
        _ => return None,
    })
}
