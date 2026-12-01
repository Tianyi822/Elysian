use super::{AgentFailure, AgentReply, WorkerError};
use crate::{
    json,
    protocol::{Frame, ModelResponse, ResponseIds, Step, encode_frame},
};
use serde_json::value::RawValue;
use std::mem;

pub(super) enum CallbackReply {
    Batch(Result<Option<Box<RawValue>>, String>),
    Agent(Result<AgentReply, AgentFailure>),
}

pub(super) enum Driver {
    Batch { steps: Vec<Step>, index: usize },
    Agent(Agent),
}

#[derive(Default)]
pub(super) struct Agent {
    operation: i64,
    seen: ResponseIds,
    stage: Stage,
}

#[derive(Default)]
enum Stage {
    #[default]
    Model,
    Tools(ModelResponse, usize),
    Finalize(String),
    Complete,
}

impl Driver {
    pub(super) fn callback_panicked(&self) -> CallbackReply {
        match self {
            Self::Batch { .. } => CallbackReply::Batch(Err("父进程工具调用发生异常".into())),
            Self::Agent(_) => CallbackReply::Agent(Err(AgentFailure::Failed(
                "父进程 Agent 操作发生异常".into(),
            ))),
        }
    }

    pub(super) fn next_request(&self, start: &Frame) -> Option<Frame> {
        match self {
            Self::Batch { steps, index } => {
                let step = steps.get(*index)?;
                let mut request = start.for_run("tool/call");
                request.index = Some(*index as i64);
                request.tool = step.tool.clone();
                request.args = step.args.clone();
                Some(request)
            }
            Self::Agent(agent) => agent.next_request(start),
        }
    }

    /// 以父进程构造的请求为派发依据，子进程提供的字段只用于核对。
    pub(super) fn accepts(mut received: Frame, expected: &Frame) -> bool {
        received.kind == expected.kind
            && received.index.take() == expected.index
            && mem::take(&mut received.tool) == expected.tool
            && received.args.take().as_deref().map(RawValue::get)
                == expected.args.as_deref().map(RawValue::get)
            && received.operation.take() == expected.operation
            && mem::take(&mut received.response_id) == expected.response_id
            && mem::take(&mut received.call_id) == expected.call_id
            && received.status.is_empty()
            && received.run_only()
    }

    pub(super) fn reply(
        &mut self,
        request: &Frame,
        result: CallbackReply,
    ) -> Result<(Vec<u8>, Option<WorkerError>), String> {
        match (self, result) {
            (Self::Batch { index, .. }, CallbackReply::Batch(result)) => {
                let mut reply = request.for_run("tool/result");
                reply.index = request.index;
                reply.tool = request.tool.clone();
                let encoded = result.and_then(|value| {
                    reply.value = Some(match value {
                        Some(value) => {
                            let compact = json::parse(value.get().as_bytes())?.encode();
                            RawValue::from_string(compact).expect("已解析的 JSON")
                        }
                        None => RawValue::NULL.to_owned(),
                    });
                    encode_frame(&reply)
                });
                match encoded {
                    Ok(bytes) => {
                        *index += 1;
                        Ok((bytes, None))
                    }
                    Err(message) => {
                        reply.value = None;
                        reply.error = "父进程工具调用失败".into();
                        Ok((
                            encode_frame(&reply)?,
                            Some(WorkerError::Tool {
                                index: *index,
                                tool: request.tool.clone(),
                                message,
                            }),
                        ))
                    }
                }
            }
            (Self::Agent(agent), CallbackReply::Agent(result)) => agent.reply(request, result),
            _ => Err("父侧调用结果与驱动不符".into()),
        }
    }
}

impl Agent {
    fn next_request(&self, start: &Frame) -> Option<Frame> {
        let mut request = match &self.stage {
            Stage::Model => start.for_run("agent/model"),
            Stage::Tools(response, index) => {
                let call = &response.tool_calls[*index];
                let mut request = start.for_run("agent/tool");
                request.index = Some(*index as i64);
                request.response_id = response.id.clone();
                request.call_id = call.id.clone();
                request.tool = call.name.clone();
                request.args = call.args.clone();
                request
            }
            Stage::Finalize(response_id) => {
                let mut request = start.for_run("agent/finalize");
                request.response_id = response_id.clone();
                request
            }
            Stage::Complete => return None,
        };
        request.operation = Some(self.operation);
        Some(request)
    }

    fn reply(
        &mut self,
        request: &Frame,
        result: Result<AgentReply, AgentFailure>,
    ) -> Result<(Vec<u8>, Option<WorkerError>), String> {
        let mut reply = request.for_run("agent/result");
        reply.operation = request.operation;
        let result = result.and_then(|result| self.advance(&mut reply, result));
        match result {
            Ok(bytes) => {
                self.operation += 1;
                Ok((bytes, None))
            }
            Err(failure) => {
                let mut error = request.for_run("agent/result");
                error.operation = request.operation;
                let failure = match failure {
                    AgentFailure::WaitingApproval => {
                        error.error = "waiting-approval".into();
                        WorkerError::WaitingApproval
                    }
                    AgentFailure::Failed(message) => {
                        error.error = "父进程 Agent 操作失败".into();
                        WorkerError::Agent(message)
                    }
                };
                Ok((encode_frame(&error)?, Some(failure)))
            }
        }
    }

    fn advance(&mut self, reply: &mut Frame, result: AgentReply) -> Result<Vec<u8>, AgentFailure> {
        match (&mut self.stage, result) {
            (Stage::Model, AgentReply::Model(response)) => {
                let response = self.seen.accept(response).map_err(AgentFailure::Failed)?;
                reply.response_id = response.id.clone();
                reply.tool_calls = response.tool_calls.clone();
                reply.final_result = response.final_result;
                reply.start_index = response.start_index;
                let bytes = encode_frame(reply).map_err(AgentFailure::Failed)?;
                self.stage = if response.final_result {
                    Stage::Finalize(response.id)
                } else {
                    let index = response.start_index as usize;
                    Stage::Tools(response, index)
                };
                Ok(bytes)
            }
            (Stage::Tools(response, index), AgentReply::Confirmed) => {
                *index += 1;
                if *index == response.tool_calls.len() {
                    self.stage = Stage::Model;
                }
                encode_frame(reply).map_err(AgentFailure::Failed)
            }
            (Stage::Finalize(_), AgentReply::Confirmed) => {
                self.stage = Stage::Complete;
                encode_frame(reply).map_err(AgentFailure::Failed)
            }
            _ => Err(AgentFailure::Failed("父侧调用结果与 Agent 操作不符".into())),
        }
    }
}
