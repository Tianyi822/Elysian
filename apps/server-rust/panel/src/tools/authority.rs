use elysian_go_compat::escape_json_for_go;
use kardia::Result;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Binding {
    pub run: String,
    pub operation: String,
    pub dispatch: String,
    pub tool: String,
    pub arguments_digest: String,
    pub snapshot_digest: String,
    pub catalog: String,
}

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn arguments_digest(arguments: &Value) -> Result<String> {
    let encoded = serde_json::to_string(arguments).map_err(|error| error.to_string())?;
    Ok(digest(escape_json_for_go(&encoded).as_bytes()))
}

// The verifier belongs to the host. Both gates consult the same committed dispatch.
type Verify = dyn Fn(&Binding) -> Result<()> + Send + Sync;
type Recheck = dyn Fn() -> Result<()> + Send + Sync;

#[derive(Clone)]
pub struct Authority {
    verify: Arc<Verify>,
    requires_proof: bool,
}

#[derive(Clone)]
pub struct Ticket(Arc<Issued>);

struct Issued {
    authority: Authority,
    binding: Binding,
    recheck: Option<Box<Recheck>>,
    file_root: Option<RootGrant>,
    stage: AtomicU8,
}

impl Authority {
    pub fn new(verify: impl Fn(&Binding) -> Result<()> + Send + Sync + 'static) -> Self {
        Self {
            verify: Arc::new(verify),
            requires_proof: false,
        }
    }

    pub(crate) fn committed() -> Self {
        Self {
            verify: Arc::new(|_| Ok(())),
            requires_proof: true,
        }
    }
    pub fn issue(&self, binding: Binding) -> Result<Ticket> {
        self.issue_with(binding, None, None)
    }

    pub(crate) fn issue_with(
        &self,
        binding: Binding,
        recheck: Option<Box<Recheck>>,
        file_root: Option<RootGrant>,
    ) -> Result<Ticket> {
        if self.requires_proof && recheck.is_none() {
            return Err("工具派发缺少持久化凭证".into());
        }
        if [
            &binding.run,
            &binding.operation,
            &binding.dispatch,
            &binding.tool,
            &binding.arguments_digest,
            &binding.snapshot_digest,
            &binding.catalog,
        ]
        .iter()
        .any(|s| s.is_empty())
        {
            return Err("工具派发授权不完整".into());
        }
        let issued = Issued {
            authority: self.clone(),
            binding,
            recheck,
            file_root,
            stage: AtomicU8::new(0),
        };
        issued.verify()?;
        Ok(Ticket(Arc::new(issued)))
    }
    pub(crate) fn admit(
        &self,
        ticket: &Ticket,
        catalog: &str,
        name: &str,
        arguments: &str,
    ) -> Result<()> {
        let t = &ticket.0;
        if !Arc::ptr_eq(&self.verify, &t.authority.verify)
            || t.binding.catalog != catalog
            || t.binding.tool != name
            || t.binding.arguments_digest != arguments
        {
            return Err("工具调用缺少匹配的持久化派发授权".into());
        }
        t.verify()?;
        t.advance(0)
    }
}

impl Issued {
    fn verify(&self) -> Result<()> {
        (self.authority.verify)(&self.binding)?;
        if let Some(recheck) = &self.recheck {
            recheck()?;
        }
        Ok(())
    }

    fn advance(&self, stage: u8) -> Result<()> {
        self.stage
            .compare_exchange(stage, stage + 1, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| "单次工具授权无效或已使用".into())
    }
}

impl Ticket {
    pub(super) fn file_root(&self) -> Option<RootGrant> {
        self.0.file_root.clone()
    }

    pub(crate) fn binding(&self) -> &Binding {
        &self.0.binding
    }

    pub(crate) fn consume_backend(&self, cancel: &CancellationToken) -> Result<()> {
        if cancel.is_cancelled() {
            return Err("调用已取消".into());
        }
        self.0.advance(1)?;
        self.0.verify()?;
        if cancel.is_cancelled() {
            return Err("调用已取消".into());
        }
        Ok(())
    }

    pub(crate) fn recheck_backend(&self, cancel: &CancellationToken) -> Result<()> {
        if cancel.is_cancelled() || self.0.stage.load(Ordering::Acquire) != 2 {
            return Err("单次工具授权无效或已取消".into());
        }
        self.0.verify()
    }
}
use crate::files::RootGrant;
