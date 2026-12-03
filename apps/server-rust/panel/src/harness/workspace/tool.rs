use super::{
    ApprovalPreview, Change, Error, PreparedApprovalPreview, Store, Version, validate_path,
};
use crate::harness::{
    schema,
    state::{
        batch_execution::Failure,
        tool_execution::{Claim, FileChange, FileContent, Operation, ToolOutcome},
    },
};
use serde::Deserialize;
use serde_json::{
    Value, json,
    value::{RawValue, to_raw_value},
};
use std::io;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tool {
    List,
    Read,
    Write,
    Copy,
    Move,
    Delete,
}

impl ApprovalPreview {
    pub(crate) fn prepare(
        self,
        files: &Store,
        cancel: &CancellationToken,
    ) -> io::Result<PreparedApprovalPreview> {
        if self
            .base
            .as_ref()
            .is_some_and(|base| base.task_id != self.task_id)
        {
            return Err(Error::conflict().into());
        }
        let args: Arguments = serde_json::from_str(&self.arguments)?;
        let before = files.preview(self.base.as_ref(), &args.path, cancel)?;
        let changes = match self.tool {
            Tool::Write => vec![FileChange::new(
                args.path,
                before,
                Some(FileContent::from_bytes(args.content.as_bytes())),
            )],
            Tool::Delete => vec![FileChange::new(args.path, before, None)],
            Tool::Copy => vec![FileChange::new(args.target, None, before)],
            Tool::Move => vec![
                FileChange::new(args.path, before.clone(), None),
                FileChange::new(args.target, None, before),
            ],
            Tool::List | Tool::Read => unreachable!("approval previews describe workspace writes"),
        };
        Ok(PreparedApprovalPreview {
            preview: self,
            changes,
        })
    }
}

impl Tool {
    pub(crate) const ALL: [Self; 6] = [
        Self::List,
        Self::Read,
        Self::Write,
        Self::Copy,
        Self::Move,
        Self::Delete,
    ];

    pub(crate) fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.name() == name)
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::List => "task_workspace_list",
            Self::Read => "task_workspace_read",
            Self::Write => "task_workspace_write",
            Self::Copy => "task_workspace_copy",
            Self::Move => "task_workspace_move",
            Self::Delete => "task_workspace_delete",
        }
    }

    pub(crate) fn read_only(self) -> bool {
        matches!(self, Self::List | Self::Read)
    }

    fn parameters(self) -> Value {
        let path = json!({"type":"string","minLength":1,"maxLength":1024});
        let (required, properties) = match self {
            Self::List => (vec![], json!({})),
            Self::Read | Self::Delete => (vec!["path"], json!({"path":path})),
            Self::Copy | Self::Move => (vec!["path", "target"], json!({"path":path,"target":path})),
            Self::Write => (
                vec!["path", "content"],
                json!({
                    "path":path,"content":{"type":"string","maxLength":4194304}
                }),
            ),
        };
        let mut schema =
            json!({"type":"object","properties":properties,"additionalProperties":false});
        if !required.is_empty() {
            schema["required"] = json!(required);
        }
        schema
    }

    fn descriptor(self) -> Value {
        let description = match self {
            Self::List => "列出当前 Agent 任务工作区中的文件。",
            Self::Read => "读取当前 Agent 任务工作区中的文本文件。",
            Self::Write => "审批后写入当前 Agent 任务工作区，并生成新的工作区版本。",
            Self::Copy => "复制当前任务工作区的文件到尚不存在的目标，并生成新版本。",
            Self::Move => "移动当前任务工作区的文件到尚不存在的目标，并生成新版本。",
            Self::Delete => "删除当前任务工作区内的一个文件，并生成新版本。",
        };
        json!({
            "name":self.name(),"description":description,"parameters":self.parameters(),
            "source":"workspace","ref":{"id":"","revision":0},"readOnly":self.read_only(),
        })
    }

    pub(crate) fn document(self) -> Box<RawValue> {
        to_raw_value(&self.descriptor()).expect("serializable workspace tool")
    }

    pub(crate) fn matches(self, raw: &RawValue) -> bool {
        serde_json::from_str::<Value>(raw.get()).is_ok_and(|value| value == self.descriptor())
    }

    pub(crate) fn decision(self, mode: &str) -> Option<&'static str> {
        match mode {
            "" | "ask" | "assist" | "full" if self.read_only() => Some("trusted-read-only"),
            "" | "ask" => Some("human-approval"),
            "assist" => Some("assist-workspace"),
            "full" => Some("full-authorized"),
            _ => None,
        }
    }

    pub(crate) fn arguments(self, raw: &RawValue) -> io::Result<Arguments> {
        let parameters = to_raw_value(&self.parameters())?;
        schema::check(&parameters, raw)
            .map_err(|_| Error::new(400, "invalid-arguments", "模型参数不符合固定工具描述符"))?;
        let arguments: Arguments = serde_json::from_str(raw.get())?;
        if self != Self::List {
            validate_path(&arguments.path)?;
        }
        if matches!(self, Self::Copy | Self::Move) {
            validate_path(&arguments.target)?;
        }
        Ok(arguments)
    }

    pub(crate) fn claims(self, task: &str, arguments: &Arguments) -> Vec<Claim> {
        let mut claims = vec![Claim {
            kind: "workspace".into(),
            authority: "local".into(),
            key: if self == Self::List {
                format!("/{task}")
            } else {
                format!("/{task}/{}", arguments.path)
            },
            access: if self.read_only() { "read" } else { "write" }.into(),
            subtree: self == Self::List,
        }];
        if matches!(self, Self::Copy | Self::Move) {
            claims.push(Claim {
                key: format!("/{task}/{}", arguments.target),
                ..claims[0].clone()
            });
        }
        claims
    }

    pub(crate) fn call(
        self,
        files: &Store,
        operation: &Operation,
        current: Option<&Version>,
        arguments: &Arguments,
        cancel: &CancellationToken,
    ) -> ToolOutcome {
        match self.execute(files, &operation.task_id, current, arguments, cancel) {
            Ok(outcome) => outcome,
            Err(error) => {
                let error = Error::storage(error);
                ToolOutcome::Failed(Failure::new(error.code, error.message).not_dispatched())
            }
        }
    }

    fn execute(
        self,
        files: &Store,
        task: &str,
        current: Option<&Version>,
        arguments: &Arguments,
        cancel: &CancellationToken,
    ) -> io::Result<ToolOutcome> {
        let path = &arguments.path;
        if self.read_only() {
            let (version, entries, bytes) = files.read(task, current, path, cancel)?;
            let value = if self == Self::List {
                json!({"version":version,"files":entries})
            } else {
                let mut value = json!({
                    "path":path,"revision":version.revision,"bytes":bytes.len(),
                    "digest":crate::tools::digest(&bytes),
                });
                match std::str::from_utf8(&bytes) {
                    Ok(text) if !text.contains('\0') => value["text"] = json!(text),
                    _ => {
                        value["status"] = json!("unread");
                        value["reason"] = json!("非文本文件");
                    }
                }
                value
            };
            return Ok(ToolOutcome::Result(to_raw_value(&value)?));
        }
        let mut body = arguments.content.as_bytes();
        let change = match self {
            Self::Write => Change::Write(path, &mut body),
            Self::Delete => Change::Delete(path),
            Self::Copy | Self::Move => Change::Copy {
                source: path,
                target: &arguments.target,
                remove_source: self == Self::Move,
            },
            Self::List | Self::Read => unreachable!("read-only tools settled above"),
        };
        let version = files.prepare(task, current, change, cancel)?;
        let mut value =
            json!({"path":path,"revision":version.revision,"baseRevision":version.base_revision});
        if self == Self::Write {
            value["bytes"] = json!(arguments.content.len());
            value["digest"] = json!(version.digest);
        } else {
            value["target"] = json!(arguments.target);
        }
        Ok(ToolOutcome::Workspace {
            value: to_raw_value(&value)?,
            version,
        })
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct Arguments {
    path: String,
    target: String,
    content: String,
}
