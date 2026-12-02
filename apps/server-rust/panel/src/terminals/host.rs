use super::{
    protocol::{Close, DATA_BYTES},
    session::{INITIAL_SIZE, Session},
};
use nix::{
    errno::Errno,
    fcntl::OFlag,
    libc,
    pty::{OpenptyResult, Winsize},
    sys::signal::{Signal, kill, killpg},
    unistd::{Pid, Uid, User},
};
use std::{
    io,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::process::ExitStatusExt,
    },
    path::PathBuf,
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{Interest, unix::AsyncFd},
    process::{Child, Command},
};

pub(super) struct Identity {
    pub(super) user: String,
    pub(super) host_label: String,
    home: PathBuf,
}

impl Identity {
    pub(super) fn resolve() -> Self {
        let uid = Uid::current();
        let login = User::from_uid(uid).ok().flatten();
        let user = match login.as_ref().map(|login| login.name.as_str()) {
            Some(name) if !name.is_empty() && name != "unknown" => name.to_owned(),
            _ if uid.is_root() => "root".to_owned(),
            _ => uid.to_string(),
        };
        let home = login
            .map(|login| login.dir)
            .filter(|dir| !dir.as_os_str().is_empty())
            .or_else(std::env::home_dir)
            .unwrap_or_else(|| PathBuf::from("/"));
        let host_label = nix::unistd::gethostname()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self {
            user,
            host_label,
            home,
        }
    }
}

#[derive(Clone)]
pub(super) struct Pty(Arc<AsyncFd<OwnedFd>>);

impl Pty {
    pub(super) async fn write(&self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            match self
                .0
                .async_io(Interest::WRITABLE, |master| {
                    nix::unistd::write(master, bytes).map_err(Into::into)
                })
                .await
            {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => bytes = &bytes[n..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub(super) async fn resize(&self, size: [u16; 2]) -> io::Result<()> {
        set_size(self.0.get_ref(), size)
    }

    async fn drain(&self, session: &Session) -> io::Result<()> {
        let mut bytes = vec![0; DATA_BYTES];
        loop {
            match self
                .0
                .async_io(Interest::READABLE, |master| {
                    nix::unistd::read(master, &mut bytes).map_err(Into::into)
                })
                .await
            {
                Ok(0) => return Ok(()),
                Ok(n) => session.output(&bytes[..n]),
                // Linux signals the final slave close with EIO.
                Err(error) if error.raw_os_error() == Some(libc::EIO) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}

pub(super) async fn run(session: &Session, identity: Identity) {
    if session.cancelled().is_cancelled() {
        session.reaped.cancel();
        return;
    }
    let (mut child, pty) = match start(identity) {
        Ok(started) => started,
        Err(_) => {
            session.end(Close(1011, "终端进程启动失败"));
            session.reaped.cancel();
            return;
        }
    };
    let io = super::session::Pty::Host(pty.clone());
    let outcome = if session.install(io.clone()).await.is_err() {
        session.end(Close(1011, "终端进程启动失败"));
        None
    } else {
        let output =
            async { tokio::try_join!(pty.drain(session), child.wait()).map(|(_, status)| status) };
        tokio::select! {
            biased;
            _ = session.cancelled().cancelled() => None,
            result = output => {
                match result {
                    Ok(status) => Some(status),
                    Err(_) => {
                        session.end(Close(1011, "终端进程异常"));
                        None
                    }
                }
            }
            result = session.write_input(&io) => {
                if result.is_err() {
                    session.end(Close(1011, "终端输入写入失败"));
                }
                None
            }
        }
    };
    if outcome.is_none()
        && let Some(pid) = child.id()
    {
        let pid = Pid::from_raw(pid as i32);
        if killpg(pid, Signal::SIGKILL).is_err() {
            let _ = kill(pid, Signal::SIGKILL);
        }
    }
    session.release_io();
    drop(io);
    drop(pty);
    if let Some(status) = outcome {
        session.exit(exit_code(status));
    } else {
        // Keep the isolated slot while the kernel has yet to confirm exit.
        while child.wait().await.is_err() {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    session.reaped.cancel();
}

fn start(identity: Identity) -> io::Result<(Child, Pty)> {
    let OpenptyResult { master, slave } = open_pty()?;
    set_size(&master, INITIAL_SIZE)?;
    // The AsyncFd owns the descriptor and keeps it open until deregistration.
    let master = Pty(Arc::new(
        unsafe { AsyncFd::register(master) }.map_err(|error| error.into_parts().1)?,
    ));
    let path = format!(
        "{}/.bun/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        identity.home.display()
    );
    let mut command = Command::new("/bin/bash");
    command
        .arg("-i")
        .current_dir(&identity.home)
        .env_clear()
        .env("HOME", &identity.home)
        .env("PATH", path)
        .env("TERM", "xterm-256color")
        .env("LANG", "C.UTF-8")
        .env("HISTFILE", "/dev/null")
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave))
        .kill_on_drop(true);
    // The slave is already stdin here. Enter a new session before making it
    // the controlling TTY. Only async-signal-safe syscalls run after fork.
    unsafe {
        command.pre_exec(|| {
            nix::unistd::setsid()?;
            if libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok((command.spawn()?, master))
}

fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}

fn set_size(fd: &OwnedFd, [cols, rows]: [u16; 2]) -> io::Result<()> {
    let size = Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // TIOCSWINSZ takes a pointer valid for the duration of this call.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCSWINSZ, &size) })?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_pty() -> io::Result<OpenptyResult> {
    use nix::{
        fcntl::open,
        pty::{grantpt, posix_openpt, ptsname_r, unlockpt},
        sys::stat::Mode,
    };
    let flags = OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
    let master = posix_openpt(flags | OFlag::O_NONBLOCK)?;
    grantpt(&master)?;
    unlockpt(&master)?;
    let slave = open(ptsname_r(&master)?.as_str(), flags, Mode::empty())?;
    Ok(OpenptyResult {
        master: master.into(),
        slave,
    })
}

#[cfg(not(target_os = "linux"))]
fn open_pty() -> io::Result<OpenptyResult> {
    use nix::{
        fcntl::{FcntlArg, FdFlag, fcntl},
        pty::openpty,
    };
    let pty = openpty(None, None)?;
    fcntl(&pty.master, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    fcntl(&pty.slave, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    let flags = OFlag::from_bits_truncate(fcntl(&pty.master, FcntlArg::F_GETFL)?);
    fcntl(&pty.master, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
    Ok(pty)
}
