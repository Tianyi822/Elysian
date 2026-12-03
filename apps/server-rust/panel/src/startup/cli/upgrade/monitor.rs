use super::{Result, phase_label, state_label};
use crate::startup::cli::{
    panel::Task,
    terminal::{Key, Terminal, safe},
};
use std::{
    cell::RefCell,
    io::{self, Write},
    time::Instant,
};
use tokio::sync::mpsc;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Retry {
    #[default]
    None,
    Submit,
    Registration,
}

pub(super) struct Monitor<'a> {
    terminal: Option<&'a Terminal>,
    display: RefCell<Display>,
    started: Instant,
}

#[derive(Default)]
struct Display {
    status: String,
    notice: String,
    logs: String,
    retry: Retry,
    top: Option<usize>,
}

impl<'a> Monitor<'a> {
    pub(super) fn new(terminal: Option<&'a Terminal>) -> Self {
        Self {
            terminal,
            display: RefCell::default(),
            started: Instant::now(),
        }
    }

    pub(super) fn status(&self, task: &Task, logs: &str) -> io::Result<()> {
        let status = format!(
            "{} · {} · {}",
            safe(&task.id),
            state_label(&task.state),
            phase_label(&task.phase)
        );
        let logs = safe(logs);
        let mut display = self.display.borrow_mut();
        if self.terminal.is_none() {
            if status != display.status {
                println!("{status}");
            }
            if !logs.is_empty() {
                let mut out = io::stdout().lock();
                out.write_all(logs.as_bytes())?;
                out.flush()?;
            }
        } else {
            display.logs.push_str(&logs);
            const LIMIT: usize = 128 << 10;
            if display.logs.len() > LIMIT {
                let start = display.logs.ceil_char_boundary(display.logs.len() - LIMIT);
                let offset = display.logs[..start]
                    .bytes()
                    .filter(|&byte| byte == b'\n')
                    .count();
                display.logs.drain(..start);
                display.top = display.top.map(|top| top.saturating_sub(offset));
            }
        }
        display.status = status;
        display.notice.clear();
        drop(display);
        self.render()
    }

    pub(super) fn notice(&self, message: &str, retry: Retry) -> io::Result<()> {
        let message = safe(message);
        let mut display = self.display.borrow_mut();
        if self.terminal.is_none() && message != display.notice {
            println!("{message}");
        }
        display.notice = message;
        display.retry = retry;
        drop(display);
        self.render()
    }

    pub(super) fn disable_retry(&self) {
        self.display.borrow_mut().retry = Retry::None;
    }

    pub(super) async fn keys(&self, terminal: &Terminal, retry: mpsc::Sender<()>) -> Result<i32> {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            let key = terminal.key();
            tokio::pin!(key);
            loop {
                tokio::select! {
                    _ = tick.tick() => self.render()?,
                    key = &mut key => {
                        match key? {
                            Key::Interrupt => return Ok(130),
                            Key::Back => return Ok(i32::from(self.display.borrow().retry == Retry::Registration)),
                            Key::Byte(b'r') if self.display.borrow().retry != Retry::None => { let _ = retry.try_send(()); }
                            key => self.scroll(key, terminal.rows()),
                        }
                        break;
                    }
                }
            }
            self.render()?;
        }
    }

    fn scroll(&self, key: Key, rows: usize) {
        let mut display = self.display.borrow_mut();
        let page = display.log_rows(rows);
        let last = display.logs.lines().count().saturating_sub(page);
        let top = display.top.unwrap_or(last);
        display.top = match key {
            Key::Up | Key::Byte(b'k') => Some(top.saturating_sub(1)),
            Key::Down | Key::Byte(b'j') => Some((top + 1).min(last)),
            Key::PageUp => Some(top.saturating_sub(page)),
            Key::PageDown => Some((top + page).min(last)),
            Key::End => None,
            _ => display.top,
        };
    }

    fn render(&self) -> io::Result<()> {
        let Some(terminal) = self.terminal else {
            return Ok(());
        };
        let display = self.display.borrow();
        let page = display.log_rows(terminal.rows());
        let last = display.logs.lines().count().saturating_sub(page);
        let top = display.top.unwrap_or(last).min(last);
        let logs = display
            .logs
            .lines()
            .skip(top)
            .take(page)
            .collect::<Vec<_>>()
            .join("\n");
        let retry = if display.retry == Retry::None {
            ""
        } else {
            "r 重试 · "
        };
        let notice = if display.notice.is_empty() {
            String::new()
        } else {
            format!("{}\n", display.notice)
        };
        terminal.screen(&format!("Elysian / 面板更新\n{} · 已用 {} 秒\n{notice}\n任务日志\n{logs}\n\n{retry}PgUp/PgDn 日志 · End 跟随 · Esc / Ctrl+C 退出\n", display.status, self.started.elapsed().as_secs()))
    }
}

impl Display {
    fn log_rows(&self, rows: usize) -> usize {
        rows.saturating_sub(7 + self.notice.lines().count()).max(1)
    }
}
