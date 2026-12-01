use super::{
    Credentials, append_password_audit, hash_bytes, lock, next_epoch, read_credentials,
    save_credentials,
};
use elysian_go_compat::utf16_len;
use nix::{
    sys::termios::{self, SetArg, Termios},
    unistd::{User, getuid},
};
use std::{
    fs,
    io::{self, BufRead, IsTerminal, Read, StdinLock, Write},
    os::unix::fs::DirBuilderExt,
    path::Path,
};

const SHORT: &str = "密码至少需要 8 位";
const MISMATCH: &str = "两次输入的密码不一致";
const CHANGED: &str = "账号凭据已发生变化，请重新登录后再试";

enum Failed {
    Invalid(&'static str),
    Cancelled,
    InputEnded,
    Io(io::Error),
}

impl From<io::Error> for Failed {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub(crate) fn run(root: &Path, dev: bool) -> i32 {
    let path = root.join("config/panel-credentials.json");
    let result = reset(
        &path,
        dev,
        &mut io::stdin().lock(),
        &mut io::stdout().lock(),
    );
    let reason = match &result {
        Ok(()) => None,
        Err(Failed::Invalid(reason)) => Some(*reason),
        Err(Failed::InputEnded) => Some("输入已结束，未读到密码"),
        Err(Failed::Cancelled) => Some("已取消改密"),
        Err(Failed::Io(_)) => Some("凭据或终端不可用"),
    };
    let uid = getuid();
    let actor = User::from_uid(uid)
        .ok()
        .flatten()
        .filter(|user| !user.name.is_empty())
        .map_or_else(
            || format!("uid={uid}"),
            |user| format!("{}({uid})", user.name),
        );
    if let Err(error) = append_password_audit(
        &root.join("logs/panel-password-audit.jsonl"),
        "cli-resetpwd",
        &actor,
        reason,
    ) {
        eprintln!("面板改密审计不可用：{error}");
    }
    match result {
        Ok(()) => 0,
        Err(Failed::Cancelled) => {
            println!("\n− 已取消，密码未修改。");
            1
        }
        Err(failure) => {
            if let Failed::Io(error) = failure {
                eprintln!("\n✗ 重置失败：{error}");
            } else if let Some(reason) = reason {
                eprintln!("\n✗ 重置失败：{reason}");
            }
            1
        }
    }
}

fn reset(
    path: &Path,
    dev: bool,
    input: &mut StdinLock<'_>,
    output: &mut impl Write,
) -> Result<(), Failed> {
    writeln!(output, "Elysian | 重置密码\n")?;
    let current = read_credentials(path)?;
    let username = current
        .as_ref()
        .map_or("admin", |row| row.username.as_str());
    let tty = input.is_terminal();
    writeln!(output, "管理员：{username}")?;
    if tty {
        writeln!(
            output,
            "密码至少 8 位，输入不回显。\n保存后全部登录会话失效；Ctrl+C 取消。\n"
        )?;
    } else {
        writeln!(
            output,
            "非交互输入：按顺序读取新密码和确认密码，共两行。\n密码至少 8 位，保存后全部登录会话失效。\n"
        )?;
    }
    loop {
        let first = prompt(input, output, tty, "新密码：")?;
        if tty && utf16_len(&first) < 8 {
            writeln!(output, "! {SHORT}，请重新输入。\n")?;
            continue;
        }
        let second = prompt(input, output, tty, "确认密码：")?;
        match update(path, &first, &second) {
            Err(Failed::Invalid(reason)) if tty => {
                writeln!(output, "! {reason}，请重新输入。\n")?;
            }
            result => {
                result?;
                break;
            }
        }
    }
    writeln!(
        output,
        "\n✓ 密码已重置\n全部现有登录会话已失效。\n请使用新密码重新登录。"
    )?;
    if dev {
        writeln!(output, "开发固定账号不受影响（仅开发环境可用）。")?;
    }
    Ok(())
}

fn update(path: &Path, first: &[u8], second: &[u8]) -> Result<(), Failed> {
    if first != second {
        return Err(Failed::Invalid(MISMATCH));
    }
    if utf16_len(first) < 8 {
        return Err(Failed::Invalid(SHORT));
    }
    let current = read_credentials(path)?;
    let hash = hash_bytes(first)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path.parent().unwrap())?;
    let _lock = lock(&path.with_extension("json.write.lock"))?;
    if read_credentials(path)? != current {
        return Err(Failed::Invalid(CHANGED));
    }
    save_credentials(
        path,
        &Credentials {
            version: 1,
            username: current
                .as_ref()
                .map_or("admin", |row| row.username.as_str())
                .into(),
            password_hash: hash,
            password_changed_at: next_epoch(current.as_ref())?,
        },
    )?;
    Ok(())
}

fn prompt(
    input: &mut StdinLock<'_>,
    output: &mut impl Write,
    tty: bool,
    label: &str,
) -> Result<Vec<u8>, Failed> {
    if tty {
        let original = termios::tcgetattr(&*input).map_err(io::Error::from)?;
        let mut raw = original.clone();
        termios::cfmakeraw(&mut raw);
        termios::tcsetattr(&*input, SetArg::TCSANOW, &raw).map_err(io::Error::from)?;
        let terminal = Terminal { input, original };
        let result = (|| {
            write!(output, "{label}")?;
            output.flush()?;
            read_hidden(terminal.input)
        })();
        let _ = write!(output, "\r\n").and_then(|()| output.flush());
        result
    } else {
        write!(output, "{label}")?;
        output.flush()?;
        let mut bytes = Vec::new();
        let count = input.read_until(b'\n', &mut bytes);
        writeln!(output)?;
        if count? == 0 {
            return Err(Failed::InputEnded);
        }
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
        }
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
        Ok(bytes)
    }
}

struct Terminal<'a, 'b> {
    input: &'a mut StdinLock<'b>,
    original: Termios,
}

impl Drop for Terminal<'_, '_> {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(&*self.input, SetArg::TCSANOW, &self.original);
    }
}

fn read_hidden(input: &mut impl Read) -> Result<Vec<u8>, Failed> {
    let mut bytes = Vec::new();
    let mut byte = [0];
    loop {
        if input.read(&mut byte)? == 0 {
            return Err(Failed::InputEnded);
        }
        match byte[0] {
            3 => return Err(Failed::Cancelled),
            4 => return Err(Failed::InputEnded),
            b'\r' | b'\n' => return Ok(bytes),
            8 | 127 if !bytes.is_empty() => {
                let end = bytes.len();
                let start = (end.saturating_sub(4)..end)
                    .find(|&i| {
                        std::str::from_utf8(&bytes[i..]).is_ok_and(|s| s.chars().count() == 1)
                    })
                    .unwrap_or(end - 1);
                bytes.truncate(start);
            }
            8 | 127 => {}
            value => bytes.push(value),
        }
    }
}
