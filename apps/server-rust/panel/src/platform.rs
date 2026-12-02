use kardia::Result;
use nix::sys::statfs::statfs;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskUsage {
    pub total: u64,
    pub used: u64,
    pub free: u64,
    pub device: String,
}

// All blocking operations run on Tokio's blocking pool and finish before teardown.
pub trait HostSource: Send + Sync {
    fn now(&self) -> String;
    fn read(&self, path: &str) -> Option<String>;
    fn disk(&self, path: &Path) -> Option<DiskUsage>;
    fn interval(&self) -> Duration {
        Duration::from_millis(200)
    }
}

pub struct SystemSource;
impl HostSource for SystemSource {
    fn now(&self) -> String {
        OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .expect("UTC timestamp")
    }
    fn read(&self, path: &str) -> Option<String> {
        fs::read_to_string(path).ok()
    }
    fn disk(&self, path: &Path) -> Option<DiskUsage> {
        let stat = statfs(path).ok()?;
        let block = stat.block_size();
        if block == 0 {
            return None;
        }
        // nix exposes the native block size type (u32 on macOS, c_ulong on musl).
        #[allow(clippy::unnecessary_cast)]
        let block = block as u64;
        let blocks = stat.blocks();
        let used = blocks.checked_sub(stat.blocks_free())?;
        Some(DiskUsage {
            total: blocks.checked_mul(block)?,
            used: used.checked_mul(block)?,
            free: stat.blocks_available().checked_mul(block)?,
            device: format!("{:?}", stat.filesystem_id()),
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostSample {
    sampled_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory: Option<Memory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cpu: Option<Cpu>,
    disks: Vec<Disk>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Memory {
    total_mb: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    available_mb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    used_mb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    used_percent: Option<f64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Cpu {
    cores: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    load1: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    load5: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    load15: Option<f64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Disk {
    mount: PathBuf,
    role: &'static str,
    total_mb: f64,
    used_mb: f64,
    free_mb: f64,
    used_percent: f64,
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}
fn mb(bytes: u64) -> f64 {
    round1(bytes as f64 / 1_048_576.0)
}

fn memory(data: &str) -> Option<Memory> {
    let mut total = None;
    let mut available = None;
    for line in data.lines() {
        let mut fields = line.split_whitespace();
        let name = fields.next();
        let Some(bytes) = fields
            .next()
            .and_then(|n| n.parse::<u64>().ok())
            .map(|n| n.wrapping_mul(1024))
        else {
            continue;
        };
        if fields.next() != Some("kB") || fields.next().is_some() {
            continue;
        }
        match name.map(|s| s.strip_suffix(':').unwrap_or(s)) {
            Some("MemTotal") => total = Some(bytes),
            Some("MemAvailable") => available = Some(bytes),
            _ => {}
        }
    }
    let total = total.filter(|n| *n != 0)?;
    let available = available.filter(|n| *n <= total);
    let used = available.map(|n| total - n);
    Some(Memory {
        total_mb: mb(total),
        available_mb: available.map(mb),
        used_mb: used.map(mb),
        used_percent: used.map(|n| round1(n as f64 / total as f64 * 100.0)),
    })
}

struct Counter {
    total: u64,
    idle: u64,
    cores: usize,
}

fn counter(data: &str) -> Option<Counter> {
    let mut result = None;
    let mut cores = 0;
    for line in data.lines() {
        let mut fields = line.split_whitespace();
        let Some(name) = fields.next().and_then(|s| s.strip_prefix("cpu")) else {
            continue;
        };
        let mut fields = fields.peekable();
        if fields.peek().is_none() {
            continue;
        }
        if !name.is_empty() {
            if name.bytes().all(|c| c.is_ascii_digit()) {
                cores += 1;
            }
            continue;
        }
        let mut total = 0u64;
        let mut idle = 0u64;
        let mut count = 0;
        for (i, field) in fields.enumerate() {
            let value = field.parse::<u64>().ok()?;
            total = total.wrapping_add(value);
            if i == 3 || i == 4 {
                idle = idle.wrapping_add(value);
            }
            count += 1;
        }
        if count < 4 || total == 0 {
            return None;
        }
        result = Some((total, idle));
    }
    result.map(|(total, idle)| Counter { total, idle, cores })
}

fn load_average(data: &str) -> Option<[f64; 3]> {
    let mut fields = data.split_whitespace();
    let mut next = || {
        fields
            .next()?
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && *n >= 0.0)
    };
    Some([next()?, next()?, next()?])
}

fn cpu(first: Counter, second: Counter, loads: Option<[f64; 3]>) -> Cpu {
    let delta = second.total.checked_sub(first.total);
    let idle = second.idle.wrapping_sub(first.idle);
    Cpu {
        cores: first.cores,
        usage_percent: delta
            .filter(|d| *d != 0 && idle <= *d)
            .map(|d| round1((1.0 - idle as f64 / d as f64) * 100.0)),
        load1: loads.map(|v| v[0]),
        load5: loads.map(|v| v[1]),
        load15: loads.map(|v| v[2]),
    }
}

fn disks(source: &dyn HostSource, home: &Path) -> Vec<Disk> {
    let mut root: Option<DiskUsage> = None;
    let mut disks = Vec::new();
    for (path, role) in [(Path::new("/"), "根文件系统"), (home, "面板数据目录")] {
        let Some(d) = source.disk(path).filter(|d| d.total != 0) else {
            continue;
        };
        if root.as_ref().is_some_and(|r| {
            (!r.device.is_empty() && r.device == d.device)
                || (r.total, r.used, r.free) == (d.total, d.used, d.free)
        }) {
            continue;
        }
        let denominator = d.used.wrapping_add(d.free);
        disks.push(Disk {
            mount: path.to_owned(),
            role,
            total_mb: mb(d.total),
            used_mb: mb(d.used),
            free_mb: mb(d.free),
            used_percent: if denominator == 0 {
                0.0
            } else {
                round1(d.used as f64 / denominator as f64 * 100.0)
            },
        });
        if path == Path::new("/") {
            root = Some(d);
        }
    }
    disks
}

#[derive(Clone)]
pub struct Platform {
    source: Arc<dyn HostSource>,
    home: PathBuf,
}

#[derive(Clone, Copy)]
pub(crate) enum Scope {
    Process,
    Host,
    Both,
}

impl Platform {
    pub fn new(source: Arc<dyn HostSource>, panel_home: PathBuf) -> Self {
        Self {
            source,
            home: panel_home,
        }
    }

    pub(crate) async fn agent_sample(
        &self,
        ticket: &crate::tools::Ticket,
        cancel: CancellationToken,
        scope: Scope,
        go_memory_fields: bool,
    ) -> Result<Value> {
        let ticket = ticket.clone();
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            ticket.consume_backend(&cancel)?;
            if cancel.is_cancelled() {
                return Err("采样已取消".into());
            }
            let sample = match scope {
                Scope::Process => memory::agent_sample(go_memory_fields),
                Scope::Host => serde_json::to_value(this.host_sample(&cancel)),
                Scope::Both => memory::agent_sample(go_memory_fields).map(
                    |process| json!({ "process": process, "host": this.host_sample(&cancel) }),
                ),
            };
            if cancel.is_cancelled() {
                return Err("采样已取消".into());
            }
            sample.map_err(|error| error.to_string())
        })
        .await
        .map_err(|_| "平台采样异常退出".to_owned())?
    }

    fn host_sample(&self, cancel: &CancellationToken) -> HostSample {
        let src = self.source.as_ref();
        let sampled_at = src.now();
        let memory = src.read("/proc/meminfo").as_deref().and_then(memory);
        let first = src.read("/proc/stat").as_deref().and_then(counter);
        let cpu = first.and_then(|first| {
            if cancel.is_cancelled() {
                return None;
            }
            std::thread::sleep(src.interval());
            if cancel.is_cancelled() {
                return None;
            }
            let second = counter(&src.read("/proc/stat")?)?;
            let load = src.read("/proc/loadavg").as_deref().and_then(load_average);
            Some(cpu(first, second, load))
        });
        HostSample {
            sampled_at,
            memory,
            cpu,
            disks: disks(src, &self.home),
        }
    }
}
pub(crate) mod capacity;
pub mod dependencies;
pub mod memory;
