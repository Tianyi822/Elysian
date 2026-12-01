//! 长驻 Agent Worker。模型、工具、审批和持久化由父进程拥有。
pub mod process;
pub mod protocol;
use elysian_go_compat::json;

use protocol::{
    Frame, ModelResponse, ResponseIds, copy_steps, identifier, read_frame, write_frame,
};
use std::io::{BufRead, Write};

#[derive(Debug)]
enum Stop {
    Closed,
    Cancelled,
    Failed,
    Suspended,
    Protocol(String),
}
impl From<String> for Stop {
    fn from(message: String) -> Self {
        Self::Protocol(message)
    }
}

struct Pipe<I, O> {
    input: I,
    output: O,
    start: Frame,
    operation: i64,
}
impl<I: BufRead, O: Write> Pipe<I, O> {
    fn reply(&mut self, request: &Frame, agent: bool) -> Result<Frame, Stop> {
        write_frame(&mut self.output, request)?;
        let result = read_frame(&mut self.input)?.ok_or(Stop::Closed)?;
        result.basic(&self.start.generation)?;
        if result.kind == "shutdown" && result.control_only() {
            return Err(Stop::Closed);
        }
        if result.run_id != self.start.run_id || result.request_id != self.start.request_id {
            return Err(Stop::Protocol(
                if agent {
                    "Agent 消息不属于当前运行"
                } else {
                    "工作进程消息不属于当前运行"
                }
                .into(),
            ));
        }
        if result.kind == "run/cancel" && result.run_only() && result.status.is_empty() {
            return Err(Stop::Cancelled);
        }
        Ok(result)
    }
    fn batch(&mut self) -> Result<(), Stop> {
        let steps = copy_steps(&self.start.steps)?;
        for (index, step) in steps.into_iter().enumerate() {
            let mut call = self.start.for_run("tool/call");
            call.index = Some(index as i64);
            call.tool = step.tool;
            call.args = step.args;
            let result = self.reply(&call, false)?;
            if result.kind != "tool/result"
                || result.index != call.index
                || result.tool != call.tool
                || result.args.is_some()
                || !result.steps.is_empty()
                || !result.status.is_empty()
                || !result.driver.is_empty()
                || result.driver_version != 0
                || !result.no_agent_fields()
                || result.value.is_none() == result.error.is_empty()
            {
                return Err(Stop::Protocol("工作进程工具结果无效或步骤越序".into()));
            }
            if !result.error.is_empty() {
                return Err(Stop::Failed);
            }
        }
        Ok(())
    }
    fn exchange(&mut self, mut request: Frame) -> Result<Frame, Stop> {
        request.operation = Some(self.operation);
        let result = self.reply(&request, true)?;
        if result.kind != "agent/result"
            || result.operation != Some(self.operation)
            || result.index.is_some()
            || !result.tool.is_empty()
            || result.args.is_some()
            || !result.steps.is_empty()
            || result.value.is_some()
            || !result.status.is_empty()
            || !result.driver.is_empty()
            || result.driver_version != 0
            || !result.call_id.is_empty()
        {
            return Err(Stop::Protocol("Agent 操作结果无效或越序".into()));
        }
        let has_response = !result.response_id.is_empty()
            || !result.tool_calls.is_empty()
            || result.final_result
            || result.start_index != 0;
        if !result.error.is_empty() {
            if has_response {
                return Err(Stop::Protocol("Agent 错误结果包含执行指令".into()));
            }
            return Err(if result.error == "waiting-approval" {
                Stop::Suspended
            } else {
                Stop::Failed
            });
        }
        if request.kind != "agent/model" && has_response {
            return Err(Stop::Protocol("Agent 确认消息包含多余执行指令".into()));
        }
        self.operation += 1;
        Ok(result)
    }
    fn agent(&mut self) -> Result<(), Stop> {
        let mut seen = ResponseIds::default();
        loop {
            let result = self.exchange(self.start.for_run("agent/model"))?;
            let response = seen.accept(ModelResponse {
                id: result.response_id,
                tool_calls: result.tool_calls,
                final_result: result.final_result,
                start_index: result.start_index,
            })?;
            if response.final_result {
                let mut request = self.start.for_run("agent/finalize");
                request.response_id = response.id;
                self.exchange(request)?;
                return Ok(());
            }
            for (index, call) in response
                .tool_calls
                .into_iter()
                .enumerate()
                .skip(response.start_index as usize)
            {
                let mut request = self.start.for_run("agent/tool");
                request.response_id = response.id.clone();
                request.index = Some(index as i64);
                request.call_id = call.id;
                request.tool = call.name;
                request.args = call.args;
                self.exchange(request)?;
            }
        }
    }
}

/// 返回错误时退出进程，禁止重投未知结果的工具操作。
pub fn serve(input: impl BufRead, output: impl Write) -> Result<(), String> {
    let mut pipe = Pipe {
        input,
        output,
        start: Frame::default(),
        operation: 0,
    };
    let Some(hello) = read_frame(&mut pipe.input)? else {
        return Ok(());
    };
    if hello.kind != "hello"
        || !identifier(&hello.generation)
        || hello.version != 1
        || !hello.control_only()
    {
        return Err("工作进程握手消息无效".into());
    }
    write_frame(&mut pipe.output, &Frame::new(&hello.generation, "ready"))?;
    let mut completed: Option<Frame> = None;
    while let Some(start) = read_frame(&mut pipe.input)? {
        start.basic(&hello.generation)?;
        if start.kind == "shutdown" && start.control_only() {
            return Ok(());
        }
        if start.kind == "run/cancel"
            && start.run_only()
            && start.status.is_empty()
            && completed.as_ref().is_some_and(|prior| {
                prior.run_id == start.run_id && prior.request_id == start.request_id
            })
        {
            continue;
        }
        if start.kind != "run/start"
            || !identifier(&start.run_id)
            || !identifier(&start.request_id)
            || start.index.is_some()
            || !start.tool.is_empty()
            || start.args.is_some()
            || start.value.is_some()
            || !start.error.is_empty()
            || !start.status.is_empty()
            || !start.no_agent_fields()
        {
            return Err("工作进程任务开始消息无效".into());
        }
        let agent = match (start.driver.as_str(), start.driver_version) {
            ("tool-batch", 1) => false,
            ("agent", 1 | 2) => true,
            _ => return Err("任务驱动名称或版本不受支持".into()),
        };
        if agent && !start.steps.is_empty() {
            return Err("Agent 驱动不接受预设工具步骤".into());
        }
        pipe.start = start;
        pipe.operation = 0;
        let result = if agent { pipe.agent() } else { pipe.batch() };
        let mut finished = pipe.start.for_run("run/finished");
        finished.status = match result {
            Ok(()) => "succeeded",
            Err(Stop::Cancelled) => "cancelled",
            Err(Stop::Failed) => "failed",
            Err(Stop::Suspended) => "waiting-approval",
            Err(Stop::Closed) => return Ok(()),
            Err(Stop::Protocol(error)) => return Err(error),
        }
        .into();
        write_frame(&mut pipe.output, &finished)?;
        completed = Some(finished);
    }
    Ok(())
}

pub fn run(input: impl BufRead, output: impl Write, mut diagnostics: impl Write) -> i32 {
    match serve(input, output) {
        Ok(()) => 0,
        Err(error) => {
            let bytes = error.as_bytes();
            let _ = diagnostics.write_all(&bytes[..bytes.len().min(4096)]);
            let _ = diagnostics.write_all(b"\n");
            1
        }
    }
}
