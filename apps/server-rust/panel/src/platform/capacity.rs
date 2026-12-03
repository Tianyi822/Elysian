use super::HostSource;
use serde::Serialize;
use std::{path::Path, sync::Arc};

const MIB: u64 = 1 << 20;
const NOTE: &str = "读数为 Linux 内核视角，容器内不代表物理宿主；可用量不含交换空间；核数、负载与根文件系统余量仅供参考，只有内存参与放行判定";
const UNAVAILABLE: &str = "当前运行环境不提供宿主容量读数";
const UNREADABLE: &str = "无法读取宿主内存读数";

pub(crate) struct ResourceTier {
    pub(crate) name: &'static str,
    pub(crate) memory_bytes: u64,
    pub(crate) nano_cpus: u64,
}

impl ResourceTier {
    pub(crate) fn named(name: &str) -> Option<&'static Self> {
        RESOURCE_TIERS.iter().find(|tier| tier.name == name)
    }
}

const RESOURCE_TIERS: [ResourceTier; 3] = [
    ResourceTier {
        name: "small",
        memory_bytes: 512 * MIB,
        nano_cpus: 500_000_000,
    },
    ResourceTier {
        name: "medium",
        memory_bytes: 1024 * MIB,
        nano_cpus: 1_000_000_000,
    },
    ResourceTier {
        name: "large",
        memory_bytes: 2048 * MIB,
        nano_cpus: 2_000_000_000,
    },
];

#[derive(Clone)]
pub(crate) struct HostCapacity(Arc<dyn HostSource>);

impl HostCapacity {
    pub(crate) fn new(source: Arc<dyn HostSource>) -> Self {
        Self(source)
    }

    pub(crate) fn sample(&self) -> Report {
        let sampled_at = self.0.now();
        let Some(memory) = self
            .0
            .read("/proc/meminfo")
            .as_deref()
            .and_then(parse_memory)
        else {
            return Report::unreadable();
        };
        let cores = self.0.read("/proc/stat").as_deref().map_or(0, |stat| {
            stat.lines()
                .filter(|line| {
                    line.split_once(' ')
                        .and_then(|(name, _)| name.strip_prefix("cpu"))
                        .is_some_and(|index| index.parse::<i64>().is_ok())
                })
                .count()
        });
        let load1 = self.0.read("/proc/loadavg").and_then(|load| {
            let first = load.split_whitespace().next()?.parse::<f64>().ok()?;
            (first.is_finite() && first >= 0.0).then_some(first)
        });
        let root_free_mib = self.0.disk(Path::new("/")).map(|disk| disk.free / MIB);
        let (total, available) = memory;
        let reserve = (256 * MIB).max(total / 10);
        let usable = available.saturating_sub(reserve);
        Report {
            sampled_at,
            available: true,
            reason: None,
            memory_total_mib: nonzero(total / MIB),
            memory_available_mib: nonzero(available / MIB),
            reserve_mib: nonzero(reserve / MIB),
            usable_mib: nonzero(usable / MIB),
            usable_bytes: usable,
            cores: (cores != 0).then_some(cores),
            load1,
            root_free_mib,
            tiers: RESOURCE_TIERS
                .iter()
                .map(|tier| TierVerdict {
                    tier: tier.name,
                    memory_mib: tier.memory_bytes / MIB,
                    cpu_millis: tier.nano_cpus / 1_000_000,
                    fits: usable >= tier.memory_bytes,
                })
                .collect(),
            note: NOTE,
        }
    }
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Report {
    sampled_at: String,
    available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
    #[serde(rename = "memoryTotalMiB", skip_serializing_if = "Option::is_none")]
    memory_total_mib: Option<u64>,
    #[serde(rename = "memoryAvailableMiB", skip_serializing_if = "Option::is_none")]
    memory_available_mib: Option<u64>,
    #[serde(rename = "reserveMiB", skip_serializing_if = "Option::is_none")]
    reserve_mib: Option<u64>,
    #[serde(rename = "usableMiB", skip_serializing_if = "Option::is_none")]
    usable_mib: Option<u64>,
    #[serde(skip)]
    usable_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    cores: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    load1: Option<f64>,
    #[serde(rename = "rootFreeMiB", skip_serializing_if = "Option::is_none")]
    root_free_mib: Option<u64>,
    tiers: Vec<TierVerdict>,
    note: &'static str,
}

impl Report {
    pub(crate) fn unavailable_reason(&self) -> Option<&'static str> {
        self.reason
    }

    pub(crate) fn usable_mib(&self) -> u64 {
        self.usable_mib.unwrap_or_default()
    }

    pub(crate) fn fits_smallest(&self) -> bool {
        self.tiers.first().is_some_and(|tier| tier.fits)
    }

    pub(crate) fn require_container(&self, need: &str, required: u64) -> Result<(), String> {
        if let Some(reason) = self.reason {
            return Err(format!(
                "{reason}，未创建容器；请与用户确认资源情况或稍后重试"
            ));
        }
        if self.usable_bytes >= required {
            return Ok(());
        }
        let fitting = self
            .tiers
            .iter()
            .filter(|tier| tier.fits)
            .map(|tier| tier.tier)
            .collect::<Vec<_>>()
            .join("、");
        let fitting = if fitting.is_empty() { "无" } else { &fitting };
        Err(format!(
            "宿主可用内存 {} MiB，扣除系统保留 {} MiB 后不足以容纳{need}（需要 {} MiB）；当前可容纳的档位：{fitting}。未创建容器，请与用户确认降低档位、释放内存或取消",
            self.memory_available_mib.unwrap_or_default(),
            self.reserve_mib.unwrap_or_default(),
            required / MIB,
        ))
    }

    pub(crate) fn require_tier(&self, tier: &ResourceTier) -> Result<(), String> {
        if let Some(reason) = self.reason {
            return Err(format!("无法确认宿主容量（{reason}），未创建实例"));
        }
        if self
            .tiers
            .iter()
            .any(|candidate| candidate.tier == tier.name && candidate.fits)
        {
            return Ok(());
        }
        let fits = self
            .tiers
            .iter()
            .filter(|candidate| candidate.fits)
            .map(|candidate| candidate.tier)
            .collect::<Vec<_>>();
        Err(format!(
            "宿主可用内存 {} MiB，{} 档需要 {} MiB，当前可容纳档位：{}；未创建实例",
            self.usable_mib(),
            tier.name,
            tier.memory_bytes / MIB,
            if fits.is_empty() {
                "无".into()
            } else {
                fits.join("、")
            },
        ))
    }

    pub(crate) fn smallest_tier() -> (&'static str, u64) {
        let tier = &RESOURCE_TIERS[0];
        (tier.name, tier.memory_bytes / MIB)
    }

    pub(crate) fn unavailable() -> Self {
        Self {
            reason: Some(UNAVAILABLE),
            note: NOTE,
            ..Self::default()
        }
    }

    fn unreadable() -> Self {
        Self {
            reason: Some(UNREADABLE),
            note: NOTE,
            ..Self::default()
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TierVerdict {
    tier: &'static str,
    #[serde(rename = "memoryMiB")]
    memory_mib: u64,
    cpu_millis: u64,
    fits: bool,
}

fn nonzero(value: u64) -> Option<u64> {
    (value != 0).then_some(value)
}

fn parse_memory(data: &str) -> Option<(u64, u64)> {
    let (mut total, mut available) = (0, 0);
    for line in data.lines() {
        let mut fields = line.split_whitespace();
        let name = fields.next();
        let Some(bytes) = fields
            .next()
            .and_then(|field| field.parse::<u64>().ok())
            .and_then(|kib| kib.checked_mul(1024))
        else {
            continue;
        };
        if fields.next() != Some("kB") || fields.next().is_some() {
            continue;
        }
        match name.map(|field| field.trim_end_matches(':')) {
            Some("MemTotal") => total = bytes,
            Some("MemAvailable") => available = bytes,
            _ => (),
        }
    }
    (total > 0 && available > 0 && available <= total).then_some((total, available))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::DiskUsage;

    struct Source(Option<&'static str>);
    impl HostSource for Source {
        fn now(&self) -> String {
            "2026-11-26T11:00:00Z".into()
        }
        fn read(&self, path: &str) -> Option<String> {
            match path {
                "/proc/meminfo" => self.0.map(str::to_owned),
                "/proc/stat" => Some("cpu 1\ncpu0 1\ncpu1 1\n".into()),
                "/proc/loadavg" => Some("0 1 1".into()),
                _ => None,
            }
        }
        fn disk(&self, path: &Path) -> Option<DiskUsage> {
            assert_eq!(path, Path::new("/"));
            Some(DiskUsage {
                total: MIB,
                used: MIB,
                free: 0,
                device: "fixture".into(),
            })
        }
    }

    #[test]
    fn capacity_uses_exact_thresholds_and_omits_unavailable_measurements() {
        for (memory, available, fits, reserve) in [
            (
                Some("MemTotal: 2621440 kB\nMemAvailable: 1310720 kB\n"),
                true,
                vec![true, true, false],
                Some(256),
            ),
            (
                Some("MemTotal: 4194304 kB\nMemAvailable: 943718 kB\nSwapFree: 99999999 kB"),
                true,
                vec![false, false, false],
                Some(409),
            ),
            (
                Some("MemTotal: 1024 kB\nMemAvailable: 1025 kB\n"),
                false,
                vec![],
                None,
            ),
            (
                Some("MemTotal: 18446744073709551615 kB\nMemFree: 10 kB\n"),
                false,
                vec![],
                None,
            ),
            (None, false, vec![], None),
        ] {
            let report = HostCapacity::new(Arc::new(Source(memory))).sample();
            assert_eq!(report.available, available);
            assert_eq!(report.reserve_mib, reserve);
            assert_eq!(
                report
                    .tiers
                    .iter()
                    .map(|tier| tier.fits)
                    .collect::<Vec<_>>(),
                fits
            );
            if available {
                assert_eq!(report.root_free_mib, Some(0));
                assert_eq!(report.cores, Some(2));
                assert_eq!(report.load1, Some(0.0));
            } else {
                assert_eq!(report.reason, Some(UNREADABLE));
                assert!(report.sampled_at.is_empty());
            }
        }
    }
}
