use serde::Serialize;
use std::{fs, io};
use time::OffsetDateTime;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Point {
    pub(super) ts: i64,
    #[serde(flatten)]
    pub(super) metrics: Readings,
}

#[derive(Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Readings {
    pub(super) cpu: f64,
    pub(super) memory: f64,
    pub(super) network_io: f64,
    pub(super) network_rx: f64,
    pub(super) network_tx: f64,
    pub(super) disk_io: f64,
    pub(super) disk_read: f64,
    pub(super) disk_write: f64,
}

#[derive(Serialize)]
pub(super) struct Load {
    pub(super) m1: f64,
    pub(super) m5: f64,
    pub(super) m15: f64,
}

pub(super) struct Snapshot {
    stat: String,
    net: String,
    disk: String,
    at: i64,
}

pub(super) fn sample(previous: Option<&Snapshot>) -> io::Result<(Point, Load, Snapshot)> {
    read_sample(|path| fs::read_to_string(path), previous, now_ms)
}

pub(super) fn now_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

fn read_sample(
    read: impl Fn(&str) -> io::Result<String>,
    previous: Option<&Snapshot>,
    now: impl FnOnce() -> i64,
) -> io::Result<(Point, Load, Snapshot)> {
    let load = read("/proc/loadavg")?;
    let mem = read("/proc/meminfo")?;
    let stat = read("/proc/stat")?;
    let net = read("/proc/net/dev")?;
    let disk = read("/proc/diskstats")?;
    let mut load = load
        .split_whitespace()
        .map(|v| v.parse::<f64>().ok().filter(|v| v.is_finite()));
    let [Some(Some(m1)), Some(Some(m5)), Some(Some(m15))] = [load.next(), load.next(), load.next()]
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "loadavg 负载值无法解析",
        ));
    };
    let mut total = None;
    let mut available = None;
    for line in mem.lines() {
        let mut fields = line.split_whitespace();
        let (Some(key), Some(reading)) = (fields.next(), fields.next()) else {
            continue;
        };
        if key.eq_ignore_ascii_case("MemTotal:") {
            total = reading.parse::<i64>().ok().filter(|v| *v > 0);
        } else if key.eq_ignore_ascii_case("MemAvailable:") {
            available = Some(reading.parse::<i64>().unwrap_or(0));
        }
    }
    let (Some(total), Some(available)) = (total, available) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "meminfo 缺少可用内存数据",
        ));
    };
    let at = now();
    let mut readings = Readings {
        memory: (total.wrapping_sub(available) as f64 / total as f64 * 100.0).round(),
        ..Readings::default()
    };
    if let Some(prev) = previous {
        let cpu_error = || io::Error::new(io::ErrorKind::InvalidData, "stat 缺少 cpu 聚合行");
        let (old_total, old_idle) = cpu_counters(&prev.stat).ok_or_else(cpu_error)?;
        let (total, idle) = cpu_counters(&stat).ok_or_else(cpu_error)?;
        if total > old_total {
            readings.cpu = ((1.0 - (idle - old_idle) / (total - old_total)) * 100.0)
                .clamp(0.0, 100.0)
                .round();
        }
        let elapsed = at.wrapping_sub(prev.at).max(1);
        let [old_rx, old_tx] = network(&prev.net);
        let [rx, tx] = network(&net);
        readings.network_rx = rate(rx.wrapping_sub(old_rx), elapsed);
        readings.network_tx = rate(tx.wrapping_sub(old_tx), elapsed);
        readings.network_io = readings.network_rx + readings.network_tx;
        let [old_read, old_write] = disks(&prev.disk);
        let [read, write] = disks(&disk);
        readings.disk_read = rate(read.wrapping_sub(old_read).wrapping_mul(512), elapsed);
        readings.disk_write = rate(write.wrapping_sub(old_write).wrapping_mul(512), elapsed);
        readings.disk_io = readings.disk_read + readings.disk_write;
    }
    Ok((
        Point {
            ts: at,
            metrics: readings,
        },
        Load { m1, m5, m15 },
        Snapshot {
            stat,
            disk,
            net,
            at,
        },
    ))
}

fn cpu_counters(data: &str) -> Option<(f64, f64)> {
    let fields = data.lines().find_map(|line| line.strip_prefix("cpu "))?;
    let mut total = 0.0;
    let mut idle = 0.0;
    let mut count = 0;
    for (index, field) in fields.split_whitespace().enumerate() {
        let value = field.parse::<f64>().ok().filter(|n| n.is_finite())?;
        total += value;
        if matches!(index, 3 | 4) {
            idle += value;
        }
        count += 1;
    }
    (count >= 4).then_some((total, idle))
}

fn network(data: &str) -> [i64; 2] {
    let mut result = [0_i64; 2];
    for line in data.lines() {
        let line = line.trim();
        let Some((interface, _)) = line.split_once(':') else {
            continue;
        };
        if interface.is_empty() || interface == "lo" || interface.contains([' ', '\t', '|']) {
            continue;
        }
        let mut fields = line.split_whitespace();
        if let Some(rx) = fields.nth(1).and_then(|v| v.parse::<i64>().ok()) {
            result[0] = result[0].wrapping_add(rx);
        }
        if let Some(tx) = fields.nth(7).and_then(|v| v.parse::<i64>().ok()) {
            result[1] = result[1].wrapping_add(tx);
        }
    }
    result
}

fn disks(data: &str) -> [i64; 2] {
    let mut result = [0_i64; 2];
    for line in data.lines() {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        if fields.len() < 11 || fields[1].parse::<i64>() != Ok(0) {
            continue;
        }
        if let Ok(read) = fields[5].parse::<i64>() {
            result[0] = result[0].wrapping_add(read);
        }
        if let Ok(write) = fields[9].parse::<i64>() {
            result[1] = result[1].wrapping_add(write);
        }
    }
    result
}

fn rate(delta: i64, elapsed: i64) -> f64 {
    (delta.max(0) as f64 / elapsed as f64) * 1000.0 / 1_048_576.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consecutive_samples_match_go_golden_values() {
        let reader = |next| {
            move |path: &str| {
                Ok(match path {
                    "/proc/loadavg" => "0.18 0.11 0.06 1/567 12345".into(),
                    "/proc/meminfo" => "MemTotal: 16384256 kB\nMemAvailable: 8192128 kB".into(),
                    "/proc/stat" if next => "cpu  120 0 110 760 110 0 0 0 0 0".into(),
                    "/proc/stat" => "cpu  100 0 100 700 100 0 0 0 0 0".into(),
                    "/proc/net/dev" if next => {
                        "eth0: 2097152 200 0 0 0 0 0 0 2097152 100\nlo: 555 0".into()
                    }
                    "/proc/net/dev" => "eth0: 1048576 100 0 0 0 0 0 0 1048576 50".into(),
                    "/proc/diskstats" if next => "8 0 sda 600 150 6144 90 150 30 4096 60 0".into(),
                    "/proc/diskstats" => "8 0 sda 500 100 4096 80 100 20 2048 40 0".into(),
                    _ => panic!("unexpected file"),
                })
            }
        };
        let (first, _, snapshot) = read_sample(reader(false), None, || 0).unwrap();
        assert_eq!(first.metrics.cpu, 0.0);
        let (delta, load, _) = read_sample(reader(true), Some(&snapshot), || 1000).unwrap();
        assert_eq!(delta.metrics.cpu, 30.0);
        assert_eq!(delta.metrics.memory, 50.0);
        assert_eq!(delta.metrics.network_io, 2.0);
        assert_eq!(delta.metrics.disk_io, 2.0);
        assert_eq!(load.m1, 0.18);
    }
}
