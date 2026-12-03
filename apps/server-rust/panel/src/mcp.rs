mod catalog;
mod http;
mod stdio;
mod store;

pub(crate) use catalog::{Catalog, Prompt, Tool, alias};
pub(crate) use http::{CallError, CallResult};
pub(crate) use stdio::{prepare as prepare_container, probe_container};
pub(crate) use store::ProbeCommand;
pub(crate) use store::{
    ContainerInvocation, Input, Invocation, LegacyStdio, Server, Store, update_input,
};

pub(crate) const VERSION: &str = "2025-11-25";

#[derive(Clone, Copy, Debug)]
pub(crate) struct Error {
    pub(crate) status: u16,
    pub(crate) code: &'static str,
    pub(crate) message: &'static str,
}

impl Error {
    pub(crate) const fn new(status: u16, code: &'static str, message: &'static str) -> Self {
        Self {
            status,
            code,
            message,
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

pub(crate) const CANCELLED: Error = Error::new(408, "request-cancelled", "MCP 探测已取消或超时");

fn storage() -> Error {
    Error::new(503, "mcp-storage", "MCP 配置读取或持久化失败")
}

fn protocol() -> Error {
    Error::new(502, "mcp-protocol", "MCP 响应不符合协议或超过限制")
}

fn clean(text: &str, limit: usize) -> bool {
    !text.is_empty() && text.len() <= limit && !text.chars().any(char::is_control)
}
