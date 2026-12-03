use kardia::{BoxFuture, Result};
use serde_json::Value;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct Call {
    pub id: String,
    pub name: &'static str,
    pub arguments: Value,
}

#[derive(Clone, Debug)]
pub enum ToolError {
    Internal(String),
    Business {
        code: &'static str,
        message: String,
        not_dispatched: bool,
    },
    TemporaryRead {
        code: &'static str,
        message: String,
    },
}

impl From<String> for ToolError {
    fn from(message: String) -> Self {
        Self::Internal(message)
    }
}

impl From<&str> for ToolError {
    fn from(message: &str) -> Self {
        Self::Internal(message.into())
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Internal(message)
            | Self::Business { message, .. }
            | Self::TemporaryRead { message, .. } => out.write_str(message),
        }
    }
}

pub type Outcome = std::result::Result<Value, ToolError>;
#[derive(Debug)]
pub struct Report {
    pub outcome: Outcome,
    pub audit_errors: Vec<String>,
}

impl Report {
    pub fn into_result(self) -> Outcome {
        if self.audit_errors.is_empty() {
            return self.outcome;
        }
        let mut errors = self.audit_errors;
        if let Err(error) = self.outcome {
            errors.insert(0, error.to_string());
        }
        Err(ToolError::Internal(errors.join("\n")))
    }
}
pub type Next<'a, T, E = String> =
    Box<dyn FnOnce() -> BoxFuture<'a, std::result::Result<T, E>> + Send + 'a>;
pub type ToolNext<'a> = Next<'a, Value, ToolError>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Registered,
    Removed,
}

pub trait Listener: Send + Sync {
    fn pre<'a>(&'a self, _call: &'a Call, next: Next<'a, ()>) -> BoxFuture<'a, Result<()>> {
        next()
    }
    fn execute<'a>(&'a self, _call: &'a Call, next: ToolNext<'a>) -> BoxFuture<'a, Outcome> {
        next()
    }
    fn post<'a>(
        &'a self,
        _call: &'a Call,
        _outcome: &'a Outcome,
        next: ToolNext<'a>,
    ) -> BoxFuture<'a, Outcome> {
        next()
    }
    fn result(&self, _call: &Call, _outcome: &Outcome) -> Result<()> {
        Ok(())
    }
    fn change<'a>(
        &'a self,
        _catalog: &'a str,
        _name: &'a str,
        _kind: Change,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

pub(super) type Listeners = Vec<Arc<dyn Listener>>;

pub(super) async fn dispatch<'a>(
    call: &'a Call,
    hooks: &'a Listeners,
    terminal: ToolNext<'a>,
) -> Report {
    let mut pre: Next<'_, ()> = Box::new(|| Box::pin(async { Ok(()) }));
    for hook in hooks.iter().rev() {
        pre = Box::new(move || hook.pre(call, pre));
    }
    let outcome = match pre().await {
        Err(denied) => Err(denied.into()),
        Ok(()) => {
            let mut execute = terminal;
            for hook in hooks.iter().rev() {
                execute = Box::new(move || hook.execute(call, execute));
            }
            let original = execute().await;
            let mut post: ToolNext<'_> = Box::new(|| Box::pin(async { original.clone() }));
            for hook in hooks.iter().rev() {
                let original = &original;
                post = Box::new(move || hook.post(call, original, post));
            }
            post().await
        }
    };
    let audit_errors = hooks
        .iter()
        .filter_map(|hook| hook.result(call, &outcome).err())
        .collect::<Vec<_>>();
    Report {
        outcome,
        audit_errors,
    }
}
