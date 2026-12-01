//! A fresh generation owns each installation, its calls, and its reverse-order cleanup.
use futures_util::FutureExt;
use std::{collections::HashSet, future::Future, panic::AssertUnwindSafe, pin::Pin};
use tokio::{runtime::Handle, task::JoinHandle};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub type Result<T> = std::result::Result<T, String>;
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
type Cleanup = Box<dyn FnOnce() -> BoxFuture<'static, Result<()>> + Send>;

#[derive(Clone, Default)]
pub struct Generation {
    lifetime: CancellationToken,
    tasks: TaskTracker,
}

impl Generation {
    pub fn active(&self) -> bool {
        !self.lifetime.is_cancelled()
    }

    /// Retire old lookup handles synchronously, before handing cleanup to a task.
    pub fn revoke(&self) {
        self.lifetime.cancel();
    }

    /// A cancelled waiter can leave, but teardown still waits for the handler to return.
    pub async fn run<T, F, Fut>(&self, caller: CancellationToken, handler: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send,
    {
        let admission = self.tasks.token();
        if !self.active() || caller.is_cancelled() {
            return Err("插件或调用已停用".into());
        }
        let call = self.lifetime.child_token();
        let _cancel_on_drop = call.clone().drop_guard();
        tokio::spawn(async move {
            let _admission = admission;
            let work = handler(call.clone());
            tokio::pin!(work);
            tokio::select! {
                biased;
                _ = caller.cancelled() => {
                    call.cancel();
                    work.await?;
                    Err("调用已取消".into())
                }
                result = &mut work => match result {
                    Ok(_) if call.is_cancelled() => Err("调用已取消".into()),
                    result => result,
                },
            }
        })
        .await
        .map_err(|_| "插件调用异常退出".to_owned())?
    }
}

pub trait Plugin {
    const NAME: &'static str;
    const REQUIRES: &'static [&'static str];
    type Dependencies;
    type Service;
    fn activate(
        scope: &mut Installation,
        deps: Self::Dependencies,
    ) -> impl Future<Output = Result<Self::Service>> + Send;
}

// Only the installer can add effects. Clients retain a generation, never the effect stack.
pub struct Installation {
    runtime: Handle,
    generation: Generation,
    services: HashSet<&'static str>,
    cleanups: Vec<Cleanup>,
}

impl Default for Installation {
    fn default() -> Self {
        Self {
            runtime: Handle::current(),
            generation: Generation::default(),
            services: HashSet::new(),
            cleanups: Vec::new(),
        }
    }
}

impl Installation {
    pub fn generation(&self) -> Generation {
        self.generation.clone()
    }

    pub fn defer<F, Fut>(&mut self, cleanup: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.cleanups.push(Box::new(move || Box::pin(cleanup())));
    }

    pub async fn install<P: Plugin>(&mut self, deps: P::Dependencies) -> Result<P::Service> {
        if !self.generation.active() || self.services.contains(P::NAME) {
            return Err(format!("插件 {} 已停用或重复装载", P::NAME));
        }
        for dependency in P::REQUIRES {
            if !self.services.contains(dependency) {
                return Err(format!("插件 {} 缺少依赖 {dependency}", P::NAME));
            }
        }
        let service = AssertUnwindSafe(async { P::activate(self, deps).await })
            .catch_unwind()
            .await
            .unwrap_or_else(|_| Err(format!("插件 {} 初始化异常退出", P::NAME)))
            .inspect_err(|_| self.generation.revoke())?;
        self.services.insert(P::NAME);
        Ok(service)
    }

    fn start_cleanup(&mut self) -> JoinHandle<Result<()>> {
        self.generation.revoke();
        self.generation.tasks.close();
        let tasks = self.generation.tasks.clone();
        let mut cleanups = std::mem::take(&mut self.cleanups);
        self.runtime.spawn(async move {
            tasks.wait().await;
            let mut errors = Vec::new();
            while let Some(cleanup) = cleanups.pop() {
                let result = AssertUnwindSafe(async { cleanup().await })
                    .catch_unwind()
                    .await;
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => errors.push(error),
                    Err(_) => errors.push("插件清理异常退出".into()),
                }
            }
            if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("\n"))
            }
        })
    }

    pub async fn close(mut self) -> Result<()> {
        self.start_cleanup()
            .await
            .map_err(|_| "插件清理任务异常退出".to_owned())?
    }
}

impl Drop for Installation {
    fn drop(&mut self) {
        self.generation.revoke();
        if !self.cleanups.is_empty() {
            self.start_cleanup();
        }
    }
}
