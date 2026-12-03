use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, io};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchInput {
    pub request_id: String,
    pub kind: String,
    pub steps: Vec<BatchStep>,
}

#[derive(Serialize, Deserialize)]
pub struct BatchStep {
    pub tool: String,
    #[serde(default)]
    pub args: Option<BTreeMap<String, Value>>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchLimits {
    pub concurrency: usize,
    pub queue_capacity: usize,
    pub max_steps: usize,
    pub input_bytes: usize,
    pub call_timeout_seconds: usize,
    pub run_timeout_seconds: usize,
    pub result_bytes: usize,
    pub run_result_bytes: usize,
    pub log_bytes: usize,
    pub frame_bytes: usize,
    pub retention_days: usize,
    pub cancel_grace_seconds: usize,
}

impl Default for BatchLimits {
    fn default() -> Self {
        Self {
            concurrency: 2,
            queue_capacity: 32,
            max_steps: 16,
            input_bytes: 65_536,
            call_timeout_seconds: 30,
            run_timeout_seconds: 300,
            result_bytes: 262_144,
            run_result_bytes: 2_097_152,
            log_bytes: 1_048_576,
            frame_bytes: 524_288,
            retention_days: 30,
            cancel_grace_seconds: 5,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct BatchRejection {
    pub status: u16,
    pub code: &'static str,
    pub message: &'static str,
}

impl std::fmt::Display for BatchRejection {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(self.message)
    }
}
impl std::error::Error for BatchRejection {}

pub(crate) fn reject(status: u16, code: &'static str, message: &'static str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        BatchRejection {
            status,
            code,
            message,
        },
    )
}

fn encode(value: &impl Serialize) -> io::Result<String> {
    Ok(elysian_go_compat::escape_json_for_go(
        &serde_json::to_string(value)?,
    ))
}

impl BatchInput {
    pub(crate) fn normalize(&mut self, limits: BatchLimits) -> io::Result<String> {
        if !super::valid_request_id(&self.request_id) {
            return Err(reject(
                400,
                "invalid-request-id",
                "请求标识必须为 1 到 128 位字母、数字或 ._:-",
            ));
        }
        if self.kind != "tool-batch" {
            return Err(reject(
                400,
                "invalid-kind",
                "只支持 tool-batch 顺序工具任务",
            ));
        }
        if self.steps.is_empty() || self.steps.len() > limits.max_steps {
            return Err(reject(400, "invalid-steps", "任务步骤数必须在允许范围内"));
        }
        if encode(self)?.len() > limits.input_bytes {
            return Err(reject(413, "input-too-large", "任务请求体过大"));
        }
        for step in &mut self.steps {
            step.args.get_or_insert_with(BTreeMap::new);
        }
        #[derive(Serialize)]
        struct Canonical<'a> {
            kind: &'a str,
            steps: &'a [BatchStep],
        }
        encode(&Canonical {
            kind: &self.kind,
            steps: &self.steps,
        })
    }

    pub(crate) fn validate_tools(&self) -> io::Result<()> {
        for step in &self.steps {
            if !matches!(
                step.tool.as_str(),
                "docker_containers_list"
                    | "docker_images_list"
                    | "docker_policy_view"
                    | "docker_self_container"
            ) {
                return Err(reject(400, "tool-denied", "任务包含未获准的工具"));
            }
            if step.args.as_ref().is_some_and(|args| !args.is_empty()) {
                return Err(reject(400, "invalid-arguments", "首版只读工具不接受参数"));
            }
        }
        Ok(())
    }
}

pub struct QueuedBatch<'a> {
    pub(super) input: &'a BatchInput,
    pub(super) canonical: &'a str,
    pub(super) task_id: &'a str,
    pub(super) run_id: &'a str,
    pub(super) at: &'a str,
    pub(super) limits: BatchLimits,
}

impl<'a> QueuedBatch<'a> {
    pub(crate) fn new(
        input: &'a BatchInput,
        canonical: &'a str,
        task_id: &'a str,
        run_id: &'a str,
        at: &'a str,
        limits: BatchLimits,
    ) -> Self {
        Self {
            input,
            canonical,
            task_id,
            run_id,
            at,
            limits,
        }
    }

    pub fn task_id(&self) -> &str {
        self.task_id
    }
    pub fn run_id(&self) -> &str {
        self.run_id
    }
    pub fn request_id(&self) -> &str {
        &self.input.request_id
    }
    pub fn at(&self) -> &str {
        self.at
    }
    pub fn canonical(&self) -> &str {
        self.canonical
    }

    pub(crate) fn documents(&self) -> io::Result<(String, String, String, String)> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Task<'a> {
            id: &'a str,
            request_id: &'a str,
            kind: &'a str,
            driver_version: &'static str,
            created_at: &'a str,
            steps: &'a [BatchStep],
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Run<'a> {
            run_number: u8,
            request_id: &'a str,
            id: &'a str,
            task_id: &'a str,
            status: &'static str,
            created_at: &'a str,
            limits: BatchLimits,
            usage: Usage,
            last_seq: &'static str,
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Usage {
            calls: u8,
            result_bytes: u8,
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Event<'a> {
            run_id: &'a str,
            seq: &'static str,
            r#type: &'static str,
            at: &'a str,
        }

        let task = encode(&Task {
            id: self.task_id,
            request_id: self.request_id(),
            kind: &self.input.kind,
            driver_version: "v1",
            created_at: self.at,
            steps: &self.input.steps,
        })?;
        let mut run = Run {
            run_number: 1,
            request_id: self.request_id(),
            id: self.run_id,
            task_id: self.task_id,
            status: "queued",
            created_at: self.at,
            limits: self.limits,
            usage: Usage {
                calls: 0,
                result_bytes: 0,
            },
            last_seq: "0",
        };
        let initial = encode(&run)?;
        run.last_seq = "1";
        let event = encode(&Event {
            run_id: self.run_id,
            seq: "1",
            r#type: "run/queued",
            at: self.at,
        })?;
        Ok((task, initial, event, encode(&run)?))
    }
}
