use super::{Admin, Engine, Error, Facts, Failure, LogicalTarget};
use crate::database::provision_barrier::Active;

const TIMEOUT: u64 = 30;
const MYSQL_SHELL: &str = r###"printf '%s' "$MYSQL_SCRIPT" | mysql --protocol=TCP -h127.0.0.1 -P3306 -u"$MYSQL_ADMIN_USER" --batch --raw --skip-column-names"###;
const MARIADB_SHELL: &str = r###"printf '%s' "$MYSQL_SCRIPT" | mariadb --protocol=TCP -h127.0.0.1 -P3306 -u"$MYSQL_ADMIN_USER" --batch --raw --skip-column-names"###;

impl Admin<'_> {
    async fn sql(
        &self,
        username: &str,
        password: &str,
        query: &str,
    ) -> Result<(i64, Vec<u8>), Error> {
        let client = if self.engine == Engine::MariaDb {
            "mariadb"
        } else {
            "mysql"
        };
        Ok(self
            .service
            .docker
            .exec(
                self.id,
                &[
                    client,
                    "--protocol=TCP",
                    "-h127.0.0.1",
                    "-P3306",
                    &format!("-u{username}"),
                    "--connect-timeout=5",
                    "--batch",
                    "--raw",
                    "--skip-column-names",
                    "-e",
                    query,
                ],
                &[&format!("MYSQL_PWD={password}")],
                TIMEOUT,
            )
            .await?)
    }

    async fn grant_database(&self, database: &str) -> Result<String, Error> {
        if !database.contains('_') {
            return Ok(database.into());
        }
        if self.engine == Engine::MySql {
            let (code, output) = self
                .sql(
                    &self.secret.username,
                    &self.secret.password,
                    "SELECT @@GLOBAL.partial_revokes",
                )
                .await?;
            match (code, output.trim_ascii()) {
                (0, b"1") => return Ok(database.into()),
                (0, b"0") => {}
                _ => return Err(Error::new(409, "无法确认 MySQL 库级授权语义")),
            }
        }
        Ok(database.replace('_', "\\_"))
    }

    pub(super) async fn mysql_inspect(&self, target: &LogicalTarget) -> Result<Facts, Error> {
        let LogicalTarget {
            database,
            username,
            password,
        } = target;
        let check = || Error::new(409, "无法核对实例内已有的库与用户");
        let (code, output) = self.sql(&self.secret.username, &self.secret.password, &format!(
            "SELECT CONCAT((SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME='{database}'), ':', (SELECT COUNT(*) FROM mysql.user WHERE BINARY User='{username}'))"
        )).await?;
        let (databases, users) = std::str::from_utf8(output.trim_ascii())
            .ok()
            .filter(|_| code == 0)
            .and_then(|line| line.split_once(':'))
            .ok_or_else(check)?;
        let mut facts = Facts {
            database: databases.parse::<u64>().map_err(|_| check())? != 0,
            user: users.parse::<u64>().map_err(|_| check())? != 0,
            ..Facts::default()
        };
        if facts.user && !password.is_empty() {
            let (code, account) = self
                .sql(username, password, "SELECT CURRENT_USER()")
                .await?;
            facts.password_matches =
                code == 0 && account.trim_ascii() == format!("{username}@%").as_bytes();
            if facts.password_matches && facts.database {
                let grant = self.grant_database(database).await?;
                let (code, output) = self
                    .sql(
                        &self.secret.username,
                        &self.secret.password,
                        &format!("SHOW GRANTS FOR '{username}'@'%'"),
                    )
                    .await?;
                facts.permissions_match = code == 0 && exact_grants(&output, &grant, username);
            }
        }
        Ok(facts)
    }

    pub(super) async fn mysql_create(
        &self,
        target: &LogicalTarget,
        execution: &Active,
    ) -> Result<(), Failure> {
        let LogicalTarget {
            database,
            username,
            password,
        } = target;
        let grant = self
            .grant_database(database)
            .await
            .map_err(|_| Failure::Preflight("无法确认 MySQL 库级授权语义"))?;
        let script = format!(
            "CREATE DATABASE IF NOT EXISTS `{database}`; CREATE USER IF NOT EXISTS '{username}'@'%' IDENTIFIED BY '{password}'; ALTER USER '{username}'@'%' IDENTIFIED BY '{password}'; GRANT ALL PRIVILEGES ON `{grant}`.* TO '{username}'@'%'; \
             SELECT CONCAT((SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE BINARY SCHEMA_NAME='{database}'), ':', (SELECT COUNT(*) FROM mysql.user WHERE BINARY User='{username}' AND Host='%')); SHOW GRANTS FOR '{username}'@'%';"
        );
        let shell = if self.engine == Engine::MariaDb {
            MARIADB_SHELL
        } else {
            MYSQL_SHELL
        };
        let (code, output) = self
            .exec_write(
                execution,
                "mysql-logical",
                &["sh", "-c", shell],
                &[
                    &format!("MYSQL_PWD={}", self.secret.password),
                    &format!("MYSQL_ADMIN_USER={}", self.secret.username),
                    &format!("MYSQL_SCRIPT={script}"),
                ],
                TIMEOUT,
                true,
            )
            .await?;
        if code == 0
            && output
                .split(|byte| *byte == b'\n')
                .any(|line| line.trim_ascii_end() == b"1:1")
            && exact_grants(&output, &grant, username)
        {
            Ok(())
        } else {
            Err(Failure::Ended)
        }
    }
}

fn exact_grants(output: &[u8], database: &str, username: &str) -> bool {
    let Ok(output) = std::str::from_utf8(output) else {
        return false;
    };
    let mut found = false;
    for line in output
        .trim()
        .lines()
        .map(str::trim)
        .filter(|line| *line != "1:1")
    {
        let matches = ['\'', '`'].into_iter().any(|quote| {
            let account = format!("{quote}{username}{quote}@{quote}%{quote}");
            if line == format!("GRANT ALL PRIVILEGES ON `{database}`.* TO {account}") {
                found = true;
                return true;
            }
            let base = format!("GRANT USAGE ON *.* TO {account}");
            line == base
                || line
                    .strip_prefix(&format!("{base} IDENTIFIED BY PASSWORD '*"))
                    .and_then(|hash| hash.strip_suffix('\''))
                    .is_some_and(|hash| {
                        hash.len() == 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
        });
        if !matches {
            return false;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_global_grants_other_accounts_and_wildcard_variants() {
        let exact = b"1:1\nGRANT USAGE ON *.* TO 'tenant'@'%'\nGRANT ALL PRIVILEGES ON `my\\_db`.* TO 'tenant'@'%'\n";
        assert!(exact_grants(exact, "my\\_db", "tenant"));
        assert!(!exact_grants(exact, "my_db", "tenant"));
        assert!(!exact_grants(exact, "my\\_db", "other"));
        let mut excessive = exact.to_vec();
        excessive.extend_from_slice(b"GRANT SELECT ON *.* TO 'tenant'@'%'\n");
        assert!(!exact_grants(&excessive, "my\\_db", "tenant"));
    }
}
