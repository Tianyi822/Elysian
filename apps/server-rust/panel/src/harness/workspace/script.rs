use super::{Store, Version};
use elysian_execution::engine::{self, Engine, Mode, Output, Request};
use serde::Serialize;
use std::{fs::File, io};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

pub struct Invocation {
    pub identity: String,
    pub task: String,
    pub base: Option<Version>,
    pub profile: engine::Profile,
    pub command: Vec<String>,
    pub skill: Option<File>,
    pub directories: Vec<engine::DirectoryGrant>,
    pub network: elysian_execution::network::Scope,
}

#[derive(Debug)]
pub enum Failure {
    Prepare(io::Error),
    Execution(engine::Failure),
    Receive(io::Error),
    Import { receipt: Result, error: io::Error },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Result {
    pub container_id: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub workspace_bytes: usize,
}

pub struct Completion {
    pub receipt: Result,
    pub version: Version,
}

impl Store {
    /// Stage a confirmed script result. The caller publishes the version and
    /// its receipt together in a session-store transaction.
    pub async fn run_script(
        &self,
        engine: &Engine,
        invocation: Invocation,
        cancel: &CancellationToken,
    ) -> std::result::Result<Completion, Failure> {
        self.run_script_after(engine, invocation, cancel, || Ok(()))
            .await
    }

    pub(crate) async fn run_script_after(
        &self,
        engine: &Engine,
        invocation: Invocation,
        cancel: &CancellationToken,
        authorize: impl FnOnce() -> io::Result<()> + Send + 'static,
    ) -> std::result::Result<Completion, Failure> {
        let Invocation {
            identity,
            task,
            base,
            profile,
            command,
            skill,
            directories,
            network,
        } = invocation;
        if !super::valid_task(&task) || base.as_ref().is_some_and(|base| base.task_id != task) {
            return Err(Failure::Prepare(super::Error::conflict().into()));
        }
        let root = self.path().to_owned();
        let (workspace, output, base) = tokio::task::spawn_blocking({
            let root = root.clone();
            let cancel = cancel.clone();
            move || {
                let store = Store::new(root);
                let workspace = store.export(base.as_ref(), &cancel)?;
                let output = store.temporary(&cancel)?;
                authorize()?;
                Ok::<_, io::Error>((workspace, output, base))
            }
        })
        .await
        .map_err(|error| Failure::Prepare(io::Error::other(error)))?
        .map_err(Failure::Prepare)?;
        let request = Request {
            identity,
            server_revision: None,
            profile,
            mode: Mode::Script {
                skill,
                workspace: Some(workspace),
            },
            command,
            environment: Default::default(),
            directories,
            network,
        };
        let mut output = tokio::fs::File::from_std(output);
        let mut process = engine
            .open(request, cancel)
            .await
            .map_err(Failure::Execution)?;
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        while let Some(frame) = process.next().await {
            match frame {
                Output::Stdout(bytes) => stdout.extend(bytes),
                Output::Stderr(bytes) => stderr.extend(bytes),
                Output::Workspace(bytes) => {
                    if let Err(error) = output.write_all(&bytes).await {
                        process.stop().await.map_err(Failure::Execution)?;
                        return Err(Failure::Receive(error));
                    }
                }
            }
        }
        let exit = process.wait().await.map_err(Failure::Execution)?;
        let receipt = Result {
            container_id: exit.container_id,
            exit_code: exit.code,
            stdout: elysian_go_compat::repair_utf8(&stdout),
            stderr: elysian_go_compat::repair_utf8(&stderr),
            workspace_bytes: exit.workspace_bytes,
        };
        let written = async {
            output.flush().await?;
            if output.metadata().await?.len() != exit.workspace_bytes as u64 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            Ok::<_, io::Error>(())
        }
        .await;
        if let Err(error) = written {
            return Err(Failure::Import { receipt, error });
        }
        let output = output.into_std().await;
        // Once the supervisor confirms exit, finish staging the observed
        // output even if the requesting Worker disconnects.
        let version = tokio::task::spawn_blocking(move || {
            Store::new(root).prepare_import(
                &task,
                base.as_ref(),
                &output,
                &CancellationToken::new(),
            )
        })
        .await
        .map_err(io::Error::other)
        .and_then(|result| result);
        match version {
            Ok(version) => Ok(Completion { receipt, version }),
            Err(error) => Err(Failure::Import { receipt, error }),
        }
    }
}
