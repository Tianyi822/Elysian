use super::{Admin, Error, Facts, Failure, LogicalTarget};
use crate::database::provision_barrier::{Active, Write};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const TIMEOUT: u64 = 20;
const PASSWORD_SHELL: &str = r###"printf 'ACL SETUSER %s resetpass >%s\n' "$ACL_USER" "$ACL_PASSWORD" | redis-cli -h 127.0.0.1 -p 6379 --no-auth-warning --user "$ACL_ADMIN_USER" --raw"###;
const COMMANDS: &[&str] = &[
    "-@all",
    "+@read",
    "+@write",
    "+@transaction",
    "+@pubsub",
    "+hello",
    "+ping",
    "+auth",
    "+select",
    "+quit",
    "+reset",
    "+echo",
    "+client|setname",
    "+client|setinfo",
    "+client|getname",
    "+client|id",
    "-@dangerous",
    "-@scripting",
    "-randomkey",
    "-scan",
    "-dbsize",
    "-pubsub|channels",
    "-pubsub|numsub",
    "-pubsub|numpat",
    "-pubsub|shardchannels",
    "-pubsub|shardnumsub",
];

impl Admin<'_> {
    fn redis_args<'a>(&'a self, args: &[&'a str]) -> Vec<&'a str> {
        let mut command = vec![
            "redis-cli",
            "-h",
            "127.0.0.1",
            "-p",
            "6379",
            "--no-auth-warning",
            "--user",
            &self.secret.username,
        ];
        command.extend_from_slice(args);
        command
    }

    async fn redis(&self, args: &[&str]) -> Result<(i64, Vec<u8>), Error> {
        Ok(self
            .service
            .docker
            .exec(
                self.id,
                &self.redis_args(args),
                &[&format!("REDISCLI_AUTH={}", self.secret.password)],
                TIMEOUT,
            )
            .await?)
    }

    pub(super) async fn redis_inspect(&self, target: &LogicalTarget) -> Result<Facts, Error> {
        let (code, output) = self
            .redis(&["--json", "ACL", "GETUSER", &target.username])
            .await?;
        if code != 0 {
            return Err(Error::new(409, "无法核对实例内已有的用户"));
        }
        parse_acl(&output, target)
    }

    pub(super) async fn redis_create(
        &self,
        target: &LogicalTarget,
        execution: &Active,
    ) -> Result<(), Failure> {
        let (code, output) = self
            .redis(&["--raw", "CONFIG", "GET", "aclfile"])
            .await
            .map_err(|_| Failure::Preflight("无法核对 Redis ACL 文件配置"))?;
        let mut lines = output.split(|byte| *byte == b'\n');
        if code != 0
            || lines.next().map(<[u8]>::trim_ascii) != Some(b"aclfile")
            || lines.next().is_none_or(|line| line.trim_ascii().is_empty())
        {
            return Err(Failure::Preflight(
                "Redis 实例没有启用可落盘的 ACL 文件（aclfile），无法创建重启后仍然有效的用户",
            ));
        }
        let keys = format!("~{}:*", target.database);
        let channels = format!("&{}:*", target.database);
        let mut rules = self.redis_args(&[
            "--raw",
            "ACL",
            "SETUSER",
            &target.username,
            "on",
            "resetkeys",
            &keys,
            "resetchannels",
            &channels,
            "clearselectors",
        ]);
        rules.extend_from_slice(COMMANDS);
        let auth = format!("REDISCLI_AUTH={}", self.secret.password);
        let status = self
            .exec_write(
                execution,
                "redis-acl-rules",
                &rules,
                &[&auth],
                TIMEOUT,
                true,
            )
            .await?;
        confirmed(status)?;
        let status = self
            .exec_write(
                execution,
                "redis-acl-password",
                &["sh", "-c", PASSWORD_SHELL],
                &[
                    &auth,
                    &format!("ACL_ADMIN_USER={}", self.secret.username),
                    &format!("ACL_USER={}", target.username),
                    &format!("ACL_PASSWORD={}", target.password),
                ],
                TIMEOUT,
                false,
            )
            .await?;
        confirmed(status)?;
        let status = self
            .exec_write(
                execution,
                "redis-acl-save",
                &self.redis_args(&["--raw", "ACL", "SAVE"]),
                &[&auth],
                TIMEOUT,
                false,
            )
            .await?;
        confirmed(status)?;
        execution
            .write(Write {
                stage: "redis-acl-persisted".into(),
                finished: true,
                ..Write::default()
            })
            .map_err(|_| Failure::Unknown)?;
        let facts = self
            .redis_inspect(target)
            .await
            .map_err(|_| Failure::Unknown)?;
        if facts.permissions_match {
            Ok(())
        } else {
            Err(Failure::Ended)
        }
    }
}

fn confirmed((code, output): (i64, Vec<u8>)) -> Result<(), Failure> {
    if code == 0 && output.trim_ascii().eq_ignore_ascii_case(b"OK") {
        Ok(())
    } else {
        Err(Failure::Ended)
    }
}

fn parse_acl(output: &[u8], target: &LogicalTarget) -> Result<Facts, Error> {
    #[derive(Deserialize)]
    struct Acl {
        flags: Vec<String>,
        passwords: Vec<String>,
        commands: String,
        keys: String,
        channels: String,
        selectors: Vec<serde_json::Value>,
    }
    let lookup: Option<Acl> =
        serde_json::from_slice(output).map_err(|_| Error::new(409, "无法核对实例内已有的用户"))?;
    let Some(acl) = lookup else {
        return Ok(Facts::default());
    };
    if acl.flags.is_empty() || acl.commands.is_empty() {
        return Err(Error::new(409, "无法核对 Redis ACL 回执"));
    }
    let hash = format!("{:x}", Sha256::digest(target.password.as_bytes()));
    let password_matches = !target.password.is_empty() && acl.passwords.contains(&hash);
    let flags = |flag: &str| acl.flags.iter().any(|value| value == flag);
    Ok(Facts {
        user: true,
        password_matches,
        permissions_match: password_matches
            && acl.passwords.len() == 1
            && flags("on")
            && !flags("off")
            && !flags("nopass")
            && acl.keys == format!("~{}:*", target.database)
            && acl.channels == format!("&{}:*", target.database)
            && acl.selectors.is_empty()
            && acl.commands.split_whitespace().eq(COMMANDS.iter().copied()),
        ..Facts::default()
    })
}
