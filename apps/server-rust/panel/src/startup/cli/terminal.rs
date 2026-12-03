use nix::{
    sys::termios::{self, SetArg, SpecialCharacterIndices, Termios},
    unistd,
};
use std::{
    io::{self, Write},
    os::fd::{AsRawFd, OwnedFd},
    time::Duration,
};
use tokio::io::{Interest, unix::AsyncFd};

pub(super) enum Key {
    Up,
    Down,
    PageUp,
    PageDown,
    End,
    Accept,
    Back,
    Interrupt,
    Tab,
    Backspace,
    Byte(u8),
    Other,
}

pub(super) struct Terminal {
    input: AsyncFd<OwnedFd>,
    original: Termios,
}

impl Terminal {
    pub(super) fn open() -> io::Result<Self> {
        let fd = unistd::dup(io::stdin())?;
        // The registration owns the duplicate and keeps the same descriptor until drop.
        let input = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE)? };
        let original = termios::tcgetattr(input.get_ref())?;
        let mut raw = original.clone();
        termios::cfmakeraw(&mut raw);
        raw.output_flags = original.output_flags;
        raw.control_chars[SpecialCharacterIndices::VMIN as usize] = 0;
        raw.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;
        termios::tcsetattr(input.get_ref(), SetArg::TCSANOW, &raw)?;
        Ok(Self { input, original })
    }

    async fn read(&self) -> io::Result<u8> {
        let mut byte = [0];
        loop {
            let mut ready = self.input.readable().await?;
            match unistd::read(self.input.get_ref(), &mut byte) {
                Ok(0) if ready.ready().is_read_closed() => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "终端输入已结束",
                    ));
                }
                Ok(0) | Err(nix::errno::Errno::EAGAIN) => ready.clear_ready(),
                Ok(_) => return Ok(byte[0]),
                Err(nix::errno::Errno::EINTR) => (),
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub(super) async fn key(&self) -> io::Result<Key> {
        Ok(match self.read().await? {
            3 | 4 => Key::Interrupt,
            8 | 127 => Key::Backspace,
            b'\r' | b'\n' => Key::Accept,
            b'\t' => Key::Tab,
            27 => {
                // A standalone Escape closes the current view. Cursor keys share its prefix.
                let sequence = async {
                    let first = self.read().await?;
                    if !matches!(first, b'[' | b'O') {
                        return Ok::<_, io::Error>(Key::Other);
                    }
                    let second = self.read().await?;
                    Ok(match second {
                        b'A' => Key::Up,
                        b'B' => Key::Down,
                        b'F' => Key::End,
                        b'Z' => Key::Tab,
                        b'5' if self.read().await? == b'~' => Key::PageUp,
                        b'6' if self.read().await? == b'~' => Key::PageDown,
                        b'4' | b'8' if self.read().await? == b'~' => Key::End,
                        _ => Key::Other,
                    })
                };
                match tokio::time::timeout(Duration::from_millis(45), sequence).await {
                    Ok(result) => result?,
                    Err(_) => Key::Back,
                }
            }
            value => Key::Byte(value),
        })
    }

    pub(super) fn rows(&self) -> usize {
        use nix::libc::{TIOCGWINSZ, ioctl, winsize};
        let mut size = winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // TIOCGWINSZ writes a winsize into the provided buffer and leaves the terminal unchanged.
        let result = unsafe { ioctl(self.input.get_ref().as_raw_fd(), TIOCGWINSZ, &mut size) };
        if result == 0 && size.ws_row > 0 {
            usize::from(size.ws_row)
        } else {
            24
        }
    }

    pub(super) fn screen(&self, content: &str) -> io::Result<()> {
        let mut output = io::stdout().lock();
        write!(output, "\x1b[H\x1b[2J{content}")?;
        output.flush()
    }

    pub(super) async fn text(&self, title: &str, body: &str) -> io::Result<bool> {
        let lines: Vec<_> = body.lines().collect();
        let mut start = 0usize;
        loop {
            let page = self.rows().saturating_sub(4).max(1);
            let last = lines.len().saturating_sub(page);
            start = start.min(last);
            let visible = lines[start..(start + page).min(lines.len())].join("\n");
            self.screen(&format!(
                "Elysian / {title}\n\n{visible}\n\n↑/↓ 滚动 · Enter / Esc 返回\n"
            ))?;
            match self.key().await? {
                Key::Up | Key::Byte(b'k') => start = start.saturating_sub(1),
                Key::Down | Key::Byte(b'j') => start = (start + 1).min(last),
                Key::PageUp => start = start.saturating_sub(page),
                Key::PageDown => start = (start + page).min(last),
                Key::Accept | Key::Back => return Ok(true),
                Key::Interrupt => return Ok(false),
                _ => (),
            }
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(self.input.get_ref(), SetArg::TCSANOW, &self.original);
    }
}

pub(super) fn safe(text: &str) -> String {
    text.chars()
        .filter(|&value| {
            matches!(value, '\n' | '\t')
                || (!value.is_control()
                    && !matches!(value, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        })
        .collect()
}

pub(super) fn list(items: &[impl AsRef<str>], selected: usize, page: usize) -> String {
    let first = selected.saturating_sub(page.saturating_sub(1));
    items
        .iter()
        .enumerate()
        .skip(first)
        .take(page)
        .map(|(index, item)| {
            let marker = if index == selected { "❯" } else { " " };
            format!("{marker} {}\n", item.as_ref())
        })
        .collect()
}

pub(super) enum Choice {
    Pick(usize),
    Details(usize),
    Back,
    Interrupt,
}

pub(super) async fn choose(
    terminal: &Terminal,
    title: &str,
    body: &str,
    items: &[impl AsRef<str>],
    details: bool,
    mut selected: usize,
) -> io::Result<Choice> {
    loop {
        let rows = terminal.rows();
        let summary = body
            .lines()
            .take(rows.saturating_sub(8))
            .collect::<Vec<_>>()
            .join("\n");
        let page = rows.saturating_sub(summary.lines().count() + 6).max(1);
        let hint = if details { " · d 更新说明" } else { "" };
        terminal.screen(&format!(
            "Elysian / {title}\n\n{summary}\n\n{}\n↑/↓ 选择 · Enter 确认 · Esc 返回{hint}\n",
            list(items, selected, page)
        ))?;
        match terminal.key().await? {
            Key::Up | Key::Byte(b'k') => selected = (selected + items.len() - 1) % items.len(),
            Key::Down | Key::Byte(b'j') => selected = (selected + 1) % items.len(),
            Key::PageUp => selected = selected.saturating_sub(page),
            Key::PageDown => selected = (selected + page).min(items.len() - 1),
            Key::Accept => return Ok(Choice::Pick(selected)),
            Key::Byte(b'd') if details => return Ok(Choice::Details(selected)),
            Key::Back => return Ok(Choice::Back),
            Key::Interrupt => return Ok(Choice::Interrupt),
            _ => (),
        }
    }
}
