//! Container execution protocol and PID 1 supervisor. Authorization belongs to the parent.
pub mod engine;
pub mod network;
mod protocol;
mod supervisor;
#[cfg(test)]
mod tests;
mod workspace;

pub use supervisor::serve;

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;

fn protocol_error() -> Error {
    "执行容器协议无效或超过限制".into()
}
