use super::{Binding, Ticket, digest};
use crate::files::{AgentAction as Action, AgentArguments, Files, RootGrant};
use kardia::Result;
use serde::Serialize;
use serde_json::{
    Value, json,
    value::{RawValue, to_raw_value},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

type ResolveRoot = dyn Fn(&Binding, &str, bool) -> Result<RootGrant> + Send + Sync;

#[derive(Clone)]
pub struct FileTools {
    domain: Files,
    resolve_root: Option<Arc<ResolveRoot>>,
}

impl FileTools {
    pub fn new(
        domain: Files,
        resolve_root: impl Fn(&Binding, &str, bool) -> Result<RootGrant> + Send + Sync + 'static,
    ) -> Self {
        Self {
            domain,
            resolve_root: Some(Arc::new(resolve_root)),
        }
    }

    pub fn from_dispatch(domain: Files) -> Self {
        Self {
            domain,
            resolve_root: None,
        }
    }

    pub(super) async fn invoke(
        &self,
        tool: FileTool,
        ticket: Ticket,
        args: AgentArguments,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let resolve_root = self.resolve_root.clone();
        self.domain
            .agent_call(tool.action, args, cancel, move |root, cancel| {
                ticket.consume_backend(cancel)?;
                if let Some(grant) = ticket.file_root() {
                    return Ok(grant);
                }
                resolve_root.ok_or("文件操作缺少已确认派发授权")?(
                    ticket.binding(),
                    root,
                    tool.action.writes(),
                )
            })
            .await
    }
}

#[derive(Clone, Copy)]
pub(super) struct FileTool {
    pub(super) name: &'static str,
    action: Action,
    verb: &'static str,
    description: &'static str,
    required: &'static [&'static str],
}

pub(super) const ALL: [FileTool; 6] = [
    FileTool {
        name: "file_copy",
        action: Action::Copy,
        verb: "copy",
        description: "审批后同根复制一个受限文本文件；要求源内容版本，目标必须不存在，新副本权限固定 0600",
        required: &["root", "path", "expected", "target"],
    },
    FileTool {
        name: "file_delete",
        action: Action::Delete,
        verb: "delete",
        description: "审批后删除一个受限文本文件；要求精确内容版本，禁止递归和目录删除",
        required: &["root", "path", "expected"],
    },
    FileTool {
        name: "file_list",
        action: Action::List,
        verb: "list",
        description: "列出明确授权业务目录内最多 500 个安全条目",
        required: &["root", "path"],
    },
    FileTool {
        name: "file_move",
        action: Action::Move,
        verb: "move",
        description: "审批后同根原子移动一个受限文本文件；要求源内容版本，目标必须不存在",
        required: &["root", "path", "expected", "target"],
    },
    FileTool {
        name: "file_read",
        action: Action::Read,
        verb: "read",
        description: "读取授权业务目录内 256 KiB 以下文本及内容版本；禁止链接和敏感文件路径",
        required: &["root", "path"],
    },
    FileTool {
        name: "file_write",
        action: Action::Write,
        verb: "write",
        description: "审批后在授权业务目录原子写文本；expected 为读取到的内容版本，新建用 missing",
        required: &["root", "path", "expected", "content"],
    },
];

impl FileTool {
    pub(super) fn args(self, args: &Value) -> Result<AgentArguments> {
        let rejected = "tool-arguments-rejected: 文件工具只接受描述符所列的必填字符串";
        let fields = args.as_object().ok_or(rejected)?;
        if fields.len() != self.required.len()
            || self
                .required
                .iter()
                .any(|name| !fields.get(*name).is_some_and(Value::is_string))
        {
            return Err(rejected.into());
        }
        let text = |name| {
            fields
                .get(name)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        Ok(AgentArguments {
            root: text("root"),
            path: text("path"),
            expected: text("expected"),
            content: text("content"),
            target: text("target"),
        })
    }

    fn descriptor(self) -> Descriptor {
        let write = self.action.writes();
        let properties: BTreeMap<_, _> = self
            .required
            .iter()
            .map(|&field| (field, json!({"type":"string"})))
            .collect();
        Descriptor {
            name: self.name,
            description: self.description,
            parameters: json!({
                "additionalProperties": false,
                "properties": properties,
                "required": self.required,
                "type": "object",
            }),
            metadata: Metadata {
                domain: "files",
                action: self.verb,
                effect: if write { "write" } else { "read" },
                exposure: "agent",
                resource_type: "filesystem",
                resource_key_argument: "root",
                backend: "domain",
                version: "1",
                read_only: !write,
            },
        }
    }
}

// Field order is part of the frozen Go descriptor digest.
#[derive(Serialize)]
struct Descriptor {
    name: &'static str,
    description: &'static str,
    parameters: Value,
    metadata: Metadata,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    domain: &'static str,
    action: &'static str,
    effect: &'static str,
    exposure: &'static str,
    resource_type: &'static str,
    resource_key_argument: &'static str,
    backend: &'static str,
    version: &'static str,
    read_only: bool,
}

pub fn file_descriptors() -> Vec<Box<RawValue>> {
    ALL.into_iter()
        .map(|tool| to_raw_value(&tool.descriptor()).expect("serializable file descriptor"))
        .collect()
}

pub(super) fn descriptor(name: &str) -> Option<Box<RawValue>> {
    let tool = ALL.into_iter().find(|tool| tool.name == name)?;
    to_raw_value(&tool.descriptor()).ok()
}

pub(crate) fn legacy_file_descriptor(
    name: &str,
    parameters: &RawValue,
    expected: &str,
) -> Option<(String, Box<RawValue>)> {
    let mut descriptor = ALL.into_iter().find(|tool| tool.name == name)?.descriptor();
    let canonical = elysian_go_compat::json::parse(parameters.get().as_bytes())
        .ok()?
        .encode();
    let mut frozen: Value = serde_json::from_str(&canonical).ok()?;
    let roots = frozen
        .pointer_mut("/properties/root")?
        .as_object_mut()?
        .remove("enum")?;
    let values = roots.as_array()?;
    if values.is_empty()
        || !values.iter().all(|value| {
            value.as_str().is_some_and(|path| {
                path == "/"
                    || path.starts_with('/')
                        && !path.contains('\0')
                        && path[1..]
                            .split('/')
                            .all(|part| !matches!(part, "" | "." | ".."))
            })
        })
        || frozen != descriptor.parameters
    {
        return None;
    }
    descriptor.parameters["properties"]["root"]["enum"] = roots;
    let raw = serde_json::to_string(&descriptor).ok()?;
    let raw = elysian_go_compat::compact_json_for_go(&raw);
    if digest(raw.as_bytes()) != expected {
        return None;
    }
    Some((
        file_catalog_digest().into(),
        RawValue::from_string(raw).ok()?,
    ))
}

pub(crate) fn is_file_tool(name: &str) -> bool {
    ALL.iter().any(|tool| tool.name == name)
}

/// Identity of the standalone file catalog used for compatibility checks.
pub fn file_catalog_digest() -> &'static str {
    static DIGEST: OnceLock<String> = OnceLock::new();
    DIGEST.get_or_init(|| {
        let schemas = serde_json::to_vec(&file_descriptors()).expect("serializable file catalog");
        digest(&schemas)
    })
}
