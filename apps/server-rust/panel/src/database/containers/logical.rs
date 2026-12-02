mod mysql;
mod redis;

use super::{Engine, Error, Secret, Service};
use crate::database::provision_barrier::{Active, Write};
use std::time::Duration;

pub(super) struct Admin<'a> {
    pub(super) service: &'a Service,
    pub(super) engine: Engine,
    pub(super) id: &'a str,
    pub(super) secret: &'a Secret,
}

pub(super) struct LogicalTarget {
    pub(super) database: String,
    pub(super) username: String,
    pub(super) password: String,
}

#[derive(Default)]
pub(super) struct Facts {
    pub(super) database: bool,
    pub(super) user: bool,
    pub(super) password_matches: bool,
    pub(super) permissions_match: bool,
}

pub(super) enum Failure {
    Preflight(&'static str),
    Ended,
    Unknown,
}

impl LogicalTarget {
    pub(super) fn validate_database(engine: Engine, database: &str) -> Result<(), Error> {
        if !identifier(database, 64) {
            return Err(Error::new(
                400,
                "数据库名只能使用英文字母、数字和下划线，须以字母开头且不超过 64 个字符",
            ));
        }
        if engine != Engine::Redis
            && matches!(
                database.to_ascii_lowercase().as_str(),
                "mysql" | "sys" | "information_schema" | "performance_schema"
            )
        {
            return Err(Error::new(
                400,
                "数据库名不能使用系统保留库（mysql、sys、information_schema、performance_schema）",
            ));
        }
        Ok(())
    }

    pub(super) fn validate(&self, engine: Engine, admin: &str) -> Result<(), Error> {
        Self::validate_database(engine, &self.database)?;
        if !identifier(&self.username, 32) {
            return Err(Error::new(
                400,
                "数据库用户名只能使用英文字母、数字和下划线，须以字母开头且不超过 32 个字符",
            ));
        }
        if self.username.eq_ignore_ascii_case("root")
            || self.username == admin
            || (engine == Engine::Redis && self.username == "default")
        {
            return Err(Error::new(400, "数据库用户名不能是管理员或系统保留账号"));
        }
        Ok(())
    }
}

fn identifier(value: &str, length: usize) -> bool {
    value.len() <= length
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

impl Admin<'_> {
    pub(super) async fn wait_ready(&self, execution: &Active) -> Result<(), Error> {
        let (seconds, pause) = if self.engine == Engine::Redis {
            (60, 1)
        } else {
            (120, 2)
        };
        let ready = tokio::time::timeout(Duration::from_secs(seconds), async {
            loop {
                if self
                    .service
                    .verify(self.id, self.engine, self.secret)
                    .await
                    .is_ok()
                {
                    return Ok(());
                }
                execution
                    .check_running()
                    .map_err(|_| Error::new(409, "数据库部署已收到停止请求"))?;
                tokio::time::sleep(Duration::from_secs(pause)).await;
            }
        })
        .await;
        ready.map_err(|_| Error::new(409, "数据库实例在限定时间内未就绪，未执行建库建用户"))?
    }

    pub(super) async fn inspect(&self, target: &LogicalTarget) -> Result<Facts, Error> {
        target.validate(self.engine, &self.secret.username)?;
        match self.engine {
            Engine::Redis => self.redis_inspect(target).await,
            _ => self.mysql_inspect(target).await,
        }
    }

    pub(super) async fn create(
        &self,
        target: &LogicalTarget,
        execution: &Active,
    ) -> Result<(), Failure> {
        target
            .validate(self.engine, &self.secret.username)
            .map_err(|_| Failure::Preflight("数据库身份无法核对"))?;
        if target.password.len() != 48
            || !target.password.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(Failure::Preflight("专属账号的待确认凭据格式无效"));
        }
        match self.engine {
            Engine::Redis => self.redis_create(target, execution).await,
            _ => self.mysql_create(target, execution).await,
        }
    }

    async fn exec_write(
        &self,
        execution: &Active,
        stage: &str,
        args: &[&str],
        env: &[&str],
        seconds: u64,
        first: bool,
    ) -> Result<(i64, Vec<u8>), Failure> {
        // Mark the boundary before Docker starts the command. The completion record
        // requires a complete multiplexed response and an inspected exit.
        use std::sync::atomic::{AtomicBool, Ordering};
        let starting = AtomicBool::new(false);
        let result = self
            .service
            .docker
            .exec_observed(self.id, args, env, seconds, |exec_id, finished| {
                starting.store(true, Ordering::Relaxed);
                execution.write(Write {
                    stage: stage.into(),
                    instance_id: self.id.into(),
                    exec_id: exec_id.into(),
                    finished,
                    ..Write::default()
                })
            })
            .await;
        result.map_err(|_| {
            if starting.load(Ordering::Relaxed) {
                Failure::Unknown
            } else if first {
                Failure::Preflight("容器内管理命令未启动")
            } else {
                Failure::Ended
            }
        })
    }
}
