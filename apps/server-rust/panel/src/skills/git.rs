use super::{Error, LARGE, PACKAGE_LIMIT, Result, Source, TIMEOUT_ERROR, fs, package::Budget};
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use std::{io, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    time::{interval, sleep_until},
};

const FAILED: Error = Error::new(
    400,
    "git-failed",
    "Git 来源获取失败，请检查地址、修订和凭据",
);

pub(super) fn validate(source: &Source, credential: &str) -> Result<()> {
    let valid_url = reqwest::Url::parse(&source.url).ok().is_some_and(|url| {
        url.scheme() == "https"
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    }) && source.url.starts_with("https://")
        && !source.url[8..]
            .split('/')
            .next()
            .unwrap_or_default()
            .contains('@');
    if !valid_url
        || source.url.len() > 2048
        || !source.path.is_empty()
        || source.url.contains(['\\', '\r', '\n', '\t', '\0'])
    {
        return Err(Error::new(
            400,
            "invalid-git-url",
            "Git 来源必须为不含凭据、查询参数或片段的 HTTPS 地址",
        ));
    }
    let reference = &source.reference;
    if reference.is_empty()
        || reference.len() > 256
        || reference.starts_with('-')
        || reference.contains([
            ' ', '\t', '\r', '\n', '\0', '~', '^', ':', '?', '*', '[', '\\',
        ])
        || reference.contains("..")
        || reference.contains("@{")
    {
        return Err(Error::new(
            400,
            "invalid-git-ref",
            "Git 来源必须指定有效分支、标签或提交",
        ));
    }
    if credential.len() > 8192 || credential.contains(['\r', '\n', '\0']) {
        return Err(Error::new(400, "invalid-credential", "Git 凭据格式无效"));
    }
    Ok(())
}

pub(super) async fn fetch(
    source: &Source,
    credential: &str,
    destination: &Path,
    budget: &Budget,
) -> Result<String> {
    fs::directory(destination, true)?;
    run(destination, budget, &["init", "--quiet", "--template="], "").await?;
    run(
        destination,
        budget,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--depth=1",
            "--no-recurse-submodules",
            &source.url,
            &source.reference,
        ],
        credential,
    )
    .await?;
    let commit = run(
        destination,
        budget,
        &["rev-parse", "--verify", "FETCH_HEAD^{commit}"],
        "",
    )
    .await?;
    if !fs::hex(&commit, 40) && !fs::hex(&commit, 64) {
        return Err(Error::new(
            400,
            "invalid-git-commit",
            "Git 获取器未返回完整提交摘要",
        ));
    }
    run(
        destination,
        budget,
        &["checkout", "--quiet", "--detach", &commit],
        "",
    )
    .await?;
    Ok(commit)
}

async fn run(
    destination: &Path,
    budget: &Budget,
    args: &[&str],
    credential: &str,
) -> Result<String> {
    budget.check()?;
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(destination)
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| crate::system_command::PATH.into()),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "/bin/false")
        .env("GIT_ALLOW_PROTOCOL", "https")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .env("GIT_CONFIG_KEY_0", "core.hooksPath")
        .env("GIT_CONFIG_VALUE_0", "/dev/null")
        .env("GIT_CONFIG_KEY_1", "http.followRedirects")
        .env("GIT_CONFIG_VALUE_1", "false")
        .env("GIT_CONFIG_KEY_2", "protocol.file.allow")
        .env("GIT_CONFIG_VALUE_2", "never")
        .env("GIT_CONFIG_KEY_3", "protocol.ext.allow")
        .env("GIT_CONFIG_VALUE_3", "never")
        .env(
            "GIT_CONFIG_COUNT",
            if credential.is_empty() { "4" } else { "5" },
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    if !credential.is_empty() {
        command.env("GIT_CONFIG_KEY_4", "http.extraHeader").env(
            "GIT_CONFIG_VALUE_4",
            format!("Authorization: Bearer {credential}"),
        );
    }
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            Error::new(
                503,
                "git-unavailable",
                "宿主 Git 不可用，无法导入 HTTPS Git 技能",
            )
        } else {
            FAILED
        }
    })?;
    let pid = child.id().map(|pid| Pid::from_raw(pid as i32));
    let mut stdout = child.stdout.take().ok_or(FAILED)?;
    let mut output = Vec::new();
    let collect = async {
        let mut chunk = [0; 512];
        loop {
            let count = stdout.read(&mut chunk).await?;
            if count == 0 {
                return Ok::<_, io::Error>(());
            }
            output.extend_from_slice(&chunk[..count.min(256 - output.len())]);
        }
    };
    let mut checks = interval(Duration::from_millis(50));
    let check = async {
        loop {
            checks.tick().await;
            if over_limit(destination).await {
                return Err(Error::new(
                    413,
                    "skill-size-limit",
                    "Git 获取内容超过容量限额",
                ));
            }
        }
    };
    let result = tokio::select! {
        biased;
        () = budget.cancelled.cancelled() => Err(super::INTERRUPTED),
        () = sleep_until(budget.deadline) => Err(TIMEOUT_ERROR),
        result = check => result,
        result = async { tokio::try_join!(child.wait(), collect) } => {
            match result {
                Ok((status, ())) if status.success() => Ok(()),
                _ => Err(FAILED),
            }
        }
    };
    if let Err(error) = result {
        if let Some(pid) = pid {
            let _ = killpg(pid, Signal::SIGKILL);
        }
        let _ = child.wait().await;
        return Err(error);
    }
    if over_limit(destination).await {
        return Err(LARGE);
    }
    Ok(String::from_utf8_lossy(&output).trim().to_owned())
}

async fn over_limit(path: &Path) -> bool {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        fn scan(path: &Path, remaining: &mut u64) -> io::Result<bool> {
            for entry in std::fs::read_dir(path)? {
                let entry = entry?;
                let meta = std::fs::symlink_metadata(entry.path())?;
                if meta.is_dir() {
                    if scan(&entry.path(), remaining)? {
                        return Ok(true);
                    }
                } else if let Some(left) = remaining.checked_sub(meta.len()) {
                    *remaining = left;
                } else {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        scan(&path, &mut (PACKAGE_LIMIT as u64))
            .unwrap_or_else(|error| error.kind() != io::ErrorKind::NotFound)
    })
    .await
    .unwrap_or(true)
}
