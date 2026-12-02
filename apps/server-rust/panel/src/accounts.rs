use elysian_go_compat::repair_utf8;
use std::{collections::HashMap, io, time::Duration};
use tokio::process::Command;

pub(crate) async fn owners() -> io::Result<HashMap<u32, String>> {
    let mut owners = HashMap::new();
    let text = passwd(None).await?;
    for row in records(&text) {
        owners.entry(row.uid).or_insert_with(|| row.name.into());
    }
    Ok(owners)
}

pub(crate) async fn owner(name: &str) -> io::Result<Option<(u32, u32)>> {
    let text = passwd(Some(name)).await?;
    Ok(records(&text).next().map(|row| (row.uid, row.gid)))
}

async fn passwd(name: Option<&str>) -> io::Result<String> {
    let mut args = vec!["passwd"];
    args.extend(name);
    getent(&args).await
}

pub(crate) async fn getent(args: &[&str]) -> io::Result<String> {
    let mut command = Command::new("getent");
    command.arg("--").args(args).kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "系统命令执行超时"))??;
    if output.status.code() == Some(2) {
        return Ok(String::new());
    }
    if !output.status.success() {
        let stderr = repair_utf8(&output.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            io::Error::other(output.status.to_string())
        } else {
            io::Error::other(detail)
        });
    }
    Ok(repair_utf8(&output.stdout))
}

pub(crate) struct Passwd<'a> {
    pub(crate) name: &'a str,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) gecos: &'a str,
    pub(crate) home: &'a str,
    pub(crate) shell: &'a str,
}

pub(crate) fn records(text: &str) -> impl Iterator<Item = Passwd<'_>> {
    text.lines().filter_map(|line| {
        let mut fields = line.trim().split(':');
        let field = std::array::from_fn(|_| fields.next().unwrap_or(""));
        let [name, _, uid, gid, gecos, home, shell] = field;
        if name.is_empty()
            || home.is_empty()
            || shell.is_empty()
            || !uid.bytes().all(|byte| byte.is_ascii_digit())
            || !gid.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        Some(Passwd {
            name,
            uid: uid.parse().ok()?,
            gid: gid.parse().ok()?,
            gecos,
            home,
            shell,
        })
    })
}
