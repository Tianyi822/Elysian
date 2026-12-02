use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use std::{io, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

pub(crate) const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

pub(crate) async fn run(
    binary: impl AsRef<Path>,
    args: &[&str],
    input: &str,
    home: &str,
    budget: Duration,
    max_output: u64,
) -> io::Result<String> {
    let label = binary.as_ref().display().to_string();
    let output = capture(binary, args, input, home, budget, max_output).await?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let brief: String = output
        .stderr
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(512)
        .collect();
    Err(io::Error::other(format!(
        "{label}：{} {brief}",
        output.status
    )))
}

pub(crate) struct Output {
    pub status: std::process::ExitStatus,
    pub stdout: String,
    stderr: String,
}

pub(crate) async fn capture(
    binary: impl AsRef<Path>,
    args: &[&str],
    input: &str,
    home: &str,
    budget: Duration,
    max_output: u64,
) -> io::Result<Output> {
    let binary = binary.as_ref();
    let label = binary.display();
    let mut command = Command::new(binary);
    command
        .args(args)
        .env_clear()
        .env("PATH", PATH)
        .env("LANG", "C.UTF-8")
        .env("HOME", home)
        .process_group(0)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.stdin(if input.is_empty() {
        Stdio::null()
    } else {
        Stdio::piped()
    });
    timeout(budget, async {
        let mut child = command.spawn()?;
        let mut process = CommandGroup(child.id().map(|pid| Pid::from_raw(pid as i32)));
        let stdin = child.stdin.take();
        let write = async {
            if let Some(mut stdin) = stdin {
                stdin.write_all(input.as_bytes()).await?;
                stdin.shutdown().await?;
            }
            Ok::<_, io::Error>(())
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut out = child
            .stdout
            .take()
            .expect("piped stdout")
            .take(max_output + 1);
        let mut err = child
            .stderr
            .take()
            .expect("piped stderr")
            .take(max_output + 1);
        let (status, _, _, _) = tokio::try_join!(
            child.wait(),
            out.read_to_end(&mut stdout),
            err.read_to_end(&mut stderr),
            write,
        )?;
        process.0 = None;
        if (stdout.len() as u64) > max_output || (stderr.len() as u64) > max_output {
            return Err(io::Error::other(format!("{label}：输出超出读取限制")));
        }
        Ok(Output {
            status,
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        })
    })
    .await
    .map_err(|_| io::Error::other(format!("{label}：执行超时")))?
}

struct CommandGroup(Option<Pid>);

impl Drop for CommandGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = killpg(pid, Signal::SIGKILL);
        }
    }
}
