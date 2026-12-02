use super::{Mode, command, run};
use async_compression::tokio::bufread::GzipDecoder;
use nix::{fcntl::OFlag, libc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, LazyLock},
    time::Duration,
};
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};
use tokio::{
    fs::{self, OpenOptions},
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    sync::Mutex,
    time::timeout,
};

const SCAN_BYTES: u64 = 128 << 20;
const LINE_BYTES: usize = 1 << 20;
const LIST_ROWS: usize = 2000;
const UNTIMED_ROWS: usize = 10000;
const CACHE_TIME: Duration = Duration::from_secs(5);
const READ_TIME: Duration = Duration::from_secs(25);
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

static SYSLOG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([A-Z][a-z]{2})[ \t]+([0-9]{1,2})[ \t]+([0-9]{2}):([0-9]{2}):([0-9]{2})[ \t]+[^ \t\r\n\x0c]+[ \t]+(?:sshd|sshd-session)\[[0-9]+\]:[ \t]+(.*)$").unwrap()
});
static AUTH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(Accepted|Failed)[ \t]+(?:publickey|password|keyboard-interactive(?:/pam)?)[ \t]+for[ \t]+(?:invalid[ \t]+user[ \t]+)?([^ \t\r\n\x0c]+)[ \t]+from[ \t]+([^ \t\r\n\x0c]+)[ \t]+port[ \t]+([0-9]+)").unwrap()
});

#[derive(Default, Serialize)]
struct Counts {
    succeeded: u64,
    failed: u64,
}

impl Counts {
    fn add(&mut self, succeeded: bool) {
        if succeeded {
            self.succeeded += 1;
        } else {
            self.failed += 1;
        }
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Stats {
    today: Counts,
    yesterday: Counts,
    last_7_days: Counts,
}

#[derive(Serialize)]
pub(super) struct Info {
    status: &'static str,
    warning: Option<String>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(super) struct Row {
    at: String,
    id: String,
    ip: String,
    port: i64,
    user: String,
    result: &'static str,
    #[serde(skip)]
    untimed: bool,
}

pub(super) struct Snapshot {
    pub(super) records: Vec<Row>,
    pub(super) stats: Stats,
    pub(super) info: Info,
}

#[derive(Default)]
pub(super) struct History(Mutex<Cache>);

#[derive(Default)]
struct Cache {
    latest: Option<(tokio::time::Instant, Arc<Snapshot>)>,
    untimed: HashMap<String, String>,
}

impl History {
    pub(super) async fn snapshot(&self, mode: Mode, log: &Path) -> Arc<Snapshot> {
        let mut cache = self.0.lock().await;
        if let Some((stored, snapshot)) = &cache.latest
            && stored.elapsed() < CACHE_TIME
        {
            return snapshot.clone();
        }
        let now = OffsetDateTime::now_utc();
        let mut builder = Builder::new(now, &mut cache.untimed);
        let result = timeout(READ_TIME, async {
            if mode == Mode::Docker {
                return read_files(&mut builder, [log.to_owned()]).await;
            }
            let journal_result = read_journal(&mut builder).await;
            if !builder.rows.is_empty() {
                return journal_result;
            }
            let files = auth_files(Path::new("/var/log")).await?;
            if files.is_empty() {
                return journal_result;
            }
            read_files(&mut builder, files).await
        })
        .await
        .unwrap_or_else(|_| {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "读取 SSH 登录日志超时",
            ))
        });
        let snapshot = Arc::new(builder.finish(result.err()));
        cache.latest = Some((tokio::time::Instant::now(), snapshot.clone()));
        snapshot
    }
}

struct Builder<'a> {
    now: OffsetDateTime,
    now_text: String,
    local_year: i32,
    local_month: i32,
    window: [i64; 3],
    rows: BinaryHeap<Reverse<Row>>,
    stats: Stats,
    seen: &'a mut HashMap<String, String>,
    seen_full: bool,
}

impl<'a> Builder<'a> {
    fn new(now: OffsetDateTime, seen: &'a mut HashMap<String, String>) -> Self {
        let seconds = now.unix_timestamp();
        // libc::tm has integer and nullable pointer members. Both calls write to this value.
        let mut local: libc::tm = unsafe { std::mem::zeroed() };
        unsafe {
            if libc::localtime_r(&seconds, &mut local).is_null() {
                libc::gmtime_r(&seconds, &mut local);
            }
        }
        let window = [0, 1, 6].map(|days| {
            civil_seconds(local.tm_year, local.tm_mon, local.tm_mday - days, [0, 0, 0])
        });
        Self {
            now,
            now_text: iso(now),
            local_year: local.tm_year,
            local_month: local.tm_mon,
            window,
            rows: BinaryHeap::new(),
            stats: Stats::default(),
            seen,
            seen_full: false,
        }
    }

    fn add(&mut self, raw: &str, source_id: &str, timestamp: Option<OffsetDateTime>) {
        let source = raw.trim();
        let mut message = source;
        let mut normalized = String::new();
        let mut parsed_time = None;
        let mut fields = source.split_whitespace();
        if let (Some(stamp), Some(_), Some(program)) = (fields.next(), fields.next(), fields.next())
            && (program.starts_with("sshd[") || program.starts_with("sshd-session["))
            && let Ok(stamp) = OffsetDateTime::parse(stamp, &Rfc3339)
        {
            parsed_time = Some(stamp);
            for field in fields {
                if !normalized.is_empty() {
                    normalized.push(' ');
                }
                normalized.push_str(field);
            }
            message = &normalized;
        }
        if let Some(prefix) = SYSLOG.captures(message) {
            let Some(month) = MONTHS.iter().position(|month| *month == &prefix[1]) else {
                return;
            };
            let month = month as i32;
            let year = self.local_year - i32::from(month > self.local_month);
            let day = prefix[2].parse().unwrap_or_default();
            let clock = [3, 4, 5].map(|index| prefix[index].parse().unwrap_or_default());
            parsed_time =
                OffsetDateTime::from_unix_timestamp(civil_seconds(year, month, day, clock)).ok();
            message = prefix.get(6).expect("syslog message capture").as_str();
        }
        let Some(fields) = AUTH.captures(message) else {
            return;
        };
        let id = log_id(source_id, if timestamp.is_some() { "" } else { source });
        let explicit = timestamp.or(parsed_time);
        let (stamp, at) = match explicit {
            Some(stamp) => (stamp, iso(stamp)),
            None => {
                let first = if let Some(previous) = self.seen.get(&id) {
                    previous.clone()
                } else {
                    if self.seen.len() < UNTIMED_ROWS {
                        self.seen.insert(id.clone(), self.now_text.clone());
                    } else {
                        self.seen_full = true;
                    }
                    self.now_text.clone()
                };
                (
                    OffsetDateTime::parse(&first, &Rfc3339).unwrap_or(self.now),
                    first,
                )
            }
        };
        let seconds = stamp.unix_timestamp();
        if seconds < self.window[2]
            || stamp.unix_timestamp_nanos() / 1_000_000
                > self.now.unix_timestamp_nanos() / 1_000_000
        {
            return;
        }
        let allowed = &fields[1] == "Accepted";
        if seconds >= self.window[0] {
            self.stats.today.add(allowed);
        } else if seconds >= self.window[1] {
            self.stats.yesterday.add(allowed);
        }
        self.stats.last_7_days.add(allowed);
        self.rows.push(Reverse(Row {
            id,
            at,
            ip: fields[3].to_owned(),
            port: fields[4].parse().unwrap_or(i64::MAX),
            user: fields[2].to_owned(),
            result: if allowed { "succeeded" } else { "failed" },
            untimed: explicit.is_none(),
        }));
        if self.rows.len() > LIST_ROWS {
            self.rows.pop();
        }
    }

    fn finish(self, error: Option<io::Error>) -> Snapshot {
        let records: Vec<_> = self
            .rows
            .into_sorted_vec()
            .into_iter()
            .map(|row| row.0)
            .collect();
        if self.seen_full {
            self.seen.clear();
            for row in records.iter().filter(|row| row.untimed) {
                self.seen.insert(row.id.clone(), row.at.clone());
            }
        }
        let status = match (error.is_some(), records.is_empty()) {
            (false, _) => "ready",
            (true, false) => "partial",
            (true, true) => "unavailable",
        };
        Snapshot {
            records,
            stats: self.stats,
            info: Info {
                status,
                warning: error.map(|error| format!("日志读取未完成：{error}")),
            },
        }
    }
}

fn civil_seconds(year: i32, month: i32, day: i32, clock: [i32; 3]) -> i64 {
    // libc::tm has integer and nullable pointer members.
    let mut local: libc::tm = unsafe { std::mem::zeroed() };
    local.tm_year = year;
    local.tm_mon = month;
    local.tm_mday = day;
    [local.tm_hour, local.tm_min, local.tm_sec] = clock;
    local.tm_isdst = -1;
    // mktime normalizes month/day arithmetic and applies the offset for that date.
    unsafe { libc::mktime(&mut local) }
}

pub(super) fn iso(stamp: OffsetDateTime) -> String {
    let stamp = stamp.to_offset(UtcOffset::UTC);
    format!(
        "{}T{:02}:{:02}:{:02}.{:03}Z",
        stamp.date(),
        stamp.hour(),
        stamp.minute(),
        stamp.second(),
        stamp.millisecond()
    )
}

// File identities include the line number and original trimmed message. Journald supplies a cursor.
fn log_id(source: &str, line: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(source);
    hash.update(line);
    let mut id = String::from("login-");
    for byte in &hash.finalize()[..12] {
        use std::fmt::Write;
        write!(id, "{byte:02x}").expect("writing to a string");
    }
    id
}

async fn scan(input: impl AsyncRead + Unpin, mut line: impl FnMut(&str, usize)) -> io::Result<()> {
    let mut input = BufReader::new(input.take(SCAN_BYTES + 1));
    let mut raw = Vec::new();
    let mut index = 0;
    let mut read = 0;
    loop {
        let available = input.fill_buf().await?;
        if available.is_empty() {
            if !raw.is_empty() {
                line(&elysian_go_compat::repair_utf8(&raw), index + 1);
            }
            return Ok(());
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let end = newline.unwrap_or(available.len());
        let count = end + usize::from(newline.is_some());
        read += count as u64;
        if read > SCAN_BYTES {
            return Err(io::Error::other("日志超过单次 128 MiB 读取上限"));
        }
        if raw.len() + end > LINE_BYTES {
            return Err(io::Error::other("SSH 日志单行超过 1 MiB 读取上限"));
        }
        raw.extend_from_slice(&available[..end]);
        input.consume(count);
        if newline.is_some() {
            index += 1;
            line(&elysian_go_compat::repair_utf8(&raw), index);
            raw.clear();
        }
    }
}

async fn auth_files(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut dir = match fs::read_dir(root).await {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let (mut auth, mut secure) = (Vec::new(), Vec::new());
    while let Some(entry) = dir.next_entry().await? {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("auth.log") {
            auth.push(entry.path());
        } else if name.starts_with("secure") {
            secure.push(entry.path());
        }
    }
    let mut paths = if auth.is_empty() { secure } else { auth };
    paths.sort();
    Ok(paths)
}

async fn read_files(
    builder: &mut Builder<'_>,
    paths: impl IntoIterator<Item = PathBuf>,
) -> io::Result<()> {
    let mut errors = Vec::new();
    let mut found = false;
    for path in paths {
        found = true;
        if let Err(error) = read_file(builder, &path).await {
            errors.push(format!("{}：{error}", path.display()));
        }
    }
    if !errors.is_empty() {
        return Err(io::Error::other(errors.join("；")));
    }
    if !found {
        return Err(io::Error::other("未找到可读取的 SSH 认证日志"));
    }
    Ok(())
}

async fn read_file(builder: &mut Builder<'_>, path: &Path) -> io::Result<()> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(OFlag::O_NONBLOCK.bits())
        .open(path)
        .await?;
    if !file.metadata().await?.is_file() {
        return Err(io::Error::other("SSH 认证日志不是普通文件"));
    }
    let mut add = |line: &str, index| {
        builder.add(line, &format!("{}:{index}:", path.display()), None);
    };
    if path.extension().is_some_and(|ext| ext == "gz") {
        let mut decoder = GzipDecoder::new(BufReader::new(file));
        decoder.multiple_members(true);
        scan(decoder, &mut add).await
    } else {
        scan(file, &mut add).await
    }
}

#[derive(Deserialize)]
struct Journal<'a> {
    #[serde(rename = "MESSAGE")]
    message: std::borrow::Cow<'a, str>,
    #[serde(rename = "__REALTIME_TIMESTAMP")]
    stamp: &'a str,
    #[serde(rename = "__CURSOR", default)]
    cursor: &'a str,
}

async fn read_journal(builder: &mut Builder<'_>) -> io::Result<()> {
    let since = format!("@{}", builder.window[2]);
    let until = format!(
        "@{}.{:03}",
        builder.now.unix_timestamp(),
        builder.now.millisecond()
    );
    let mut child = command("journalctl")
        .args([
            "--no-pager",
            "--quiet",
            "--all",
            "-o",
            "json",
            "--since",
            &since,
            "--until",
            &until,
            "-t",
            "sshd",
            "-t",
            "sshd-session",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| io::Error::other(format!("无法读取系统 SSH journal：{error}")))?;
    let stdout = child.stdout.take().expect("journal stdout is piped");
    scan(stdout, |raw, index| {
        let Ok(entry) = serde_json::from_str::<Journal<'_>>(raw) else {
            return;
        };
        let Some(time) = entry.stamp.parse::<i64>().ok().and_then(|micros| {
            OffsetDateTime::from_unix_timestamp_nanos(i128::from(micros) * 1000).ok()
        }) else {
            return;
        };
        let generated;
        let id = if entry.cursor.is_empty() {
            generated = format!("{}:{index}:{}", entry.stamp, entry.message);
            &generated
        } else {
            entry.cursor
        };
        for line in entry.message.lines() {
            builder.add(line, id, Some(time));
        }
    })
    .await?;
    let exit = child.wait().await?;
    if !exit.success() {
        return Err(io::Error::other(format!("系统 SSH journal 不可读：{exit}")));
    }
    if builder.rows.is_empty() {
        let probe = run(
            "journalctl",
            &[
                "--no-pager",
                "--quiet",
                "-n",
                "1",
                "-o",
                "json",
                "--output-fields=__CURSOR",
            ],
            None,
        )
        .await?;
        if probe.trim().is_empty() {
            return Err(io::Error::other(
                "系统没有可读取的 journal 日志，请检查 journald 或认证日志服务",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn login_history_keeps_window_totals_and_preserves_first_observation() {
        let now = datetime!(2026-01-03 12:00 UTC);
        let mut seen = HashMap::new();
        let mut builder = Builder::new(now, &mut seen);
        builder.add(
            "Dec 31 01:02:03 test sshd[12]: Failed publickey for invalid user visitor from 192.0.2.1 port 51000 ssh2",
            "auth.log.1:1:", None,
        );
        builder.add(
            "2026-01-03T11:58:01Z   test sshd-session[12]: Accepted keyboard-interactive/pam for admin from 2001:db8::2 port 51002 ssh2",
            "auth.log:1:", None,
        );
        builder.add(
            "2026-01-03T12:01:00Z test sshd[12]: Accepted password for future from 192.0.2.1 port 51000 ssh2",
            "auth.log:2:", None,
        );
        let raw = "Accepted publickey for fixture from 192.0.2.1 port 51003 ssh2";
        builder.add(raw, "sshd.log:1:", None);
        let first = builder.finish(None);
        assert_eq!(first.records.len(), 3);
        assert_eq!(first.records[0].at, "2026-01-03T12:00:00.000Z");
        assert_eq!(first.records[1].ip, "2001:db8::2");
        assert!(first.records[2].at.starts_with("2025-"));

        let mut later = Builder::new(now + time::Duration::seconds(10), &mut seen);
        later.add(raw, "sshd.log:1:", None);
        for index in 1..=2100 {
            later.add(
                "Failed password for another from 192.0.2.1 port 51004 ssh2",
                &format!("auth.log.2:{index}:"),
                Some(now - time::Duration::minutes(1)),
            );
        }
        let result = later.finish(Some(io::Error::other("truncated source")));
        assert_eq!(result.records.len(), 2000);
        assert_eq!(
            (&result.records[0].id, &result.records[0].at),
            (&first.records[0].id, &first.records[0].at)
        );
        assert_eq!(
            (
                result.stats.last_7_days.succeeded,
                result.stats.last_7_days.failed
            ),
            (1, 2100)
        );
        assert_eq!(result.info.status, "partial");
    }

    #[tokio::test]
    async fn log_scan_reports_an_overlong_line_after_delivering_prior_rows() {
        let bytes = [b"prior\r\n", vec![b'a'; LINE_BYTES + 1].as_slice()].concat();
        let mut lines = Vec::new();
        let error = scan(bytes.as_slice(), |line, index| {
            lines.push((line.trim().to_owned(), index))
        })
        .await
        .unwrap_err();
        assert_eq!(lines, [("prior".into(), 1)]);
        assert_eq!(error.to_string(), "SSH 日志单行超过 1 MiB 读取上限");
    }
}
