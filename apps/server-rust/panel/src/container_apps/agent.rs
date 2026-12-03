use super::{BuildInput, Error, Result, Service, build_archive, build_records, validate_slug};
use crate::task_records::{Reference, hex_id};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    io,
    time::{Duration, SystemTime},
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub(crate) const TOOL_DOMAIN: &str = "container-app-build";

pub(crate) fn valid_build_id(id: &str) -> bool {
    build_records::valid_id(id)
}

pub(crate) enum BuildIntent {
    Submit(BuildInput),
    Cancel(String),
}

impl BuildIntent {
    pub(crate) fn parse(name: &str, mut arguments: Value) -> Result<(String, Self)> {
        let fields = arguments.as_object_mut().ok_or_else(bad_build_arguments)?;
        let slug = fields
            .remove("slug")
            .and_then(|value| value.as_str().map(str::to_owned))
            .ok_or_else(bad_build_arguments)?;
        validate_slug(&slug)?;
        let intent = match name {
            "app_build_submit" => {
                let input = BuildInput::decode(arguments, true)?;
                if !hex_id(&input.expected_digest) || !valid_build_id(&input.request_id) {
                    return Err(Error::Invalid(
                        "Agent 构建需要工作区快照和有效请求标识".into(),
                    ));
                }
                Self::Submit(input)
            }
            "build_cancel" => {
                let id = string(&arguments, "task").to_owned();
                if !valid_build_id(&id) {
                    return Err(bad_build_arguments());
                }
                Self::Cancel(id)
            }
            _ => return Err(bad_build_arguments()),
        };
        Ok((slug, intent))
    }

    pub(crate) fn reference(&self, slug: String) -> Reference {
        let (id, request_id, digest) = match self {
            Self::Submit(input) => (
                String::new(),
                input.request_id.clone(),
                input.expected_digest.clone(),
            ),
            Self::Cancel(id) => (id.clone(), String::new(), String::new()),
        };
        Reference {
            domain: TOOL_DOMAIN.into(),
            id,
            request_id,
            target: slug,
            digest,
        }
    }
}

fn bad_build_arguments() -> Error {
    Error::Invalid("构建任务参数无效".into())
}

pub(super) fn string<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap_or_default()
}

fn encode(value: impl Serialize) -> Result<Value> {
    serde_json::to_value(value).map_err(|error| io::Error::other(error).into())
}

pub(crate) fn build_summary(task: &Value) -> Value {
    let results: Vec<_> = task["results"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|result| {
            json!({"target": string(result, "target"), "repository": string(result, "repository"),
               "tag": string(result, "tag"), "imageId": string(result, "imageId"),
               "state": string(result, "state")})
        })
        .collect();
    json!({
        "id": string(task, "id"), "requestId": string(task, "requestId"),
        "slug": string(task, "slug"), "mode": string(task, "mode"),
        "state": string(task, "state"), "stage": string(task, "stage"),
        "mayStillRun": task["mayStillRun"] == true,
        "createdAt": string(task, "createdAt"), "updatedAt": string(task, "updatedAt"),
        "results": results,
    })
}

pub(crate) fn build_reference(task: &Value) -> Reference {
    Reference {
        domain: TOOL_DOMAIN.into(),
        id: string(task, "id").into(),
        request_id: string(task, "requestId").into(),
        target: string(task, "slug").into(),
        digest: string(&task["input"], "expectedDigest").into(),
    }
}

pub(crate) fn build_matches(expected: &Reference, observed: &Reference) -> bool {
    expected.domain == TOOL_DOMAIN
        && observed.domain == TOOL_DOMAIN
        && valid_build_id(&observed.id)
        && valid_build_id(&observed.request_id)
        && (expected.id.is_empty() || expected.id == observed.id)
        && (expected.request_id.is_empty() || expected.request_id == observed.request_id)
        && (expected.target.is_empty() || expected.target == observed.target)
        && (expected.digest.is_empty() || expected.digest == observed.digest)
}

impl Service {
    pub(crate) fn agent_read(
        &self,
        name: &str,
        args: Value,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let slug = string(&args, "slug");
        let task = string(&args, "task");
        match name {
            "app_list" => encode(self.agent_records()?),
            "app_lookup" => encode(self.lookup(slug)?),
            "app_directory" => Ok(json!({"slug": slug, "directory": self.directory(slug)?})),
            "workspace_list_files" => encode(self.list_files(slug)?),
            "workspace_read_file" => {
                let path = string(&args, "path");
                if !readable_path(path) {
                    return Err(Error::Invalid(
                        "秘密配置与凭据文件不进入 Agent 上下文".into(),
                    ));
                }
                let file = self.content(slug, path)?;
                if !readable_content(&file.content) {
                    return Err(Error::Invalid(
                        "配置含敏感字段，不能进入 Agent 上下文".into(),
                    ));
                }
                Ok(
                    json!({"slug":slug, "path":path, "size":file.file.size, "modifiedAt":file.file.modified_at, "content":file.content}),
                )
            }
            "compose_check" => encode(self.check_compose(slug, string(&args, "compose"))?),
            "build_list" => {
                validate_slug(slug)?;
                let tasks = self.builds.list(slug)?;
                encode(tasks.iter().map(build_summary).collect::<Vec<_>>())
            }
            "build_get" => Ok(build_summary(&self.builds.get(slug, task)?)),
            "app_build_logs" => {
                let task = self.builds.get(slug, string(&args, "taskId"))?;
                build_logs(&task, string(&args, "cursor"), args.get("limit"))
            }
            "app_workspace_snapshot" => {
                Ok(json!({"slug":slug, "digest":self.agent_digest(slug, cancel)?}))
            }
            _ => Err(Error::Invalid("未知容器应用读取工具".into())),
        }
    }

    // Call with the workspace lock, including any authorization recheck.
    pub(crate) fn agent_write(
        &self,
        name: &str,
        args: Value,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let slug = string(&args, "slug");
        let digest = string(&args, "expectedDigest");
        if name == "app_workspace_create" {
            let view = self.create(slug, string(&args, "name"), SystemTime::now())?;
            return encode(view.record);
        }
        let remove_workspace = name == "app_workspace_remove";
        let path = string(&args, "path");
        if !hex_id(digest) || (!remove_workspace && !readable_path(path)) {
            return Err(Error::Invalid(
                if remove_workspace {
                    "删除工作区需要有效内容快照"
                } else {
                    "Agent 文件变更需要非秘密路径与有效内容快照"
                }
                .into(),
            ));
        }
        if self.agent_digest(slug, cancel)? != digest {
            return Err(Error::Conflict(
                if remove_workspace {
                    "工作区内容已变化，请重新确认删除范围"
                } else {
                    "工作区内容已变化，请重新读取并审批"
                }
                .into(),
            ));
        }
        if cancel.is_cancelled() {
            return Err(Error::Conflict("调用已取消".into()));
        }
        if remove_workspace {
            self.remove(slug)?;
        } else if name == "app_workspace_remove_file" || args["remove"] == true {
            self.delete_file(slug, path)?;
        } else {
            return encode(self.write_content(slug, path, string(&args, "content").as_bytes())?);
        }
        Ok(json!({"removed":true}))
    }

    fn agent_digest(&self, slug: &str, cancel: &CancellationToken) -> Result<String> {
        build_archive::digest(
            &self.directory(slug)?,
            &build_archive::BuildClock {
                cancel: cancel.clone(),
                deadline: Instant::now() + Duration::from_secs(60),
            },
        )
    }

    pub(crate) fn find_agent_build(&self, reference: &Reference) -> Result<Option<Value>> {
        let mut found = None;
        self.builds.visit(|row| {
            if (!reference.id.is_empty() && row["id"] != reference.id)
                || (!reference.request_id.is_empty() && row["requestId"] != reference.request_id)
            {
                return Ok(());
            }
            if found.is_some() {
                return Err(Error::Conflict("镜像请求匹配多个任务".into()));
            }
            if (!reference.target.is_empty() && row["slug"] != reference.target)
                || (!reference.digest.is_empty()
                    && row["input"]["expectedDigest"] != reference.digest)
            {
                return Err(Error::Conflict("镜像构建任务身份不匹配".into()));
            }
            found = Some(row);
            Ok(())
        })?;
        Ok(found)
    }
}

pub(crate) fn agent_preview(mut preview: Value) -> Value {
    fn redact(value: &mut Value) {
        let warning_count = value["warnings"].as_array().map_or(0, Vec::len);
        let fields = value.as_object_mut().expect("build preview object");
        fields.remove("warnings");
        fields.insert("warningCount".into(), json!(warning_count));
    }
    if let Some(services) = preview["services"].as_array_mut() {
        for service in services {
            redact(service);
            for key in ["target", "dockerfile", "context", "imageRepository"] {
                if service.get(key).is_none() {
                    service[key] = json!("");
                }
            }
        }
    }
    redact(&mut preview);
    preview
}

fn build_logs(task: &Value, cursor: &str, limit: Option<&Value>) -> Result<Value> {
    let entries = [
        json!({"timestamp": string(task, "createdAt"), "stream":"status", "state":"queued"}),
        json!({"timestamp": string(task, "updatedAt"), "stream":"status", "state":string(task, "state"), "stage":string(task, "stage")}),
    ];
    let mut page = crate::task_records::log_page(&entries, cursor, limit)
        .map_err(|message| Error::Invalid(message.into()))?;
    page["id"] = json!(string(task, "id"));
    page["rawWithheld"] = json!(true);
    page["reason"] = json!("构建自由输出可能包含配置秘密；仅返回持久化结构化日志");
    Ok(page)
}

fn readable_path(path: &str) -> bool {
    !path.to_lowercase().split('/').any(|part| {
        matches!(part, ".env" | ".ssh" | ".docker")
            || part.starts_with(".env.")
            || part.ends_with(".pem")
            || part.ends_with(".key")
            || part.contains("credential")
            || part.contains("secret")
    })
}

fn readable_content(content: &str) -> bool {
    let lower = content.to_lowercase();
    ![
        "password",
        "passwd",
        "secret",
        "token",
        "credential",
        "private key",
        "private_key",
        "api_key",
        "api-key",
        "authorization",
        "access_key",
        "accesskey",
    ]
    .into_iter()
    .any(|marker| lower.contains(marker))
}
