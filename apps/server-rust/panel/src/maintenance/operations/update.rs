use super::{
    Error, Input, Maintenance, Path, PathBuf, System, fs, invalid_record, io, json, valid_id,
    write_durable,
};
use crate::harness::sessionstore::{Inspector, sqlite::SqliteInspector};
use crate::maintenance::{
    recovery::INSTALL,
    releases::{Channel, REPOSITORY, Remote, Source, Update, valid_commit, valid_tag},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, os::unix::fs::DirBuilderExt, time::Duration};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

pub(in crate::maintenance) const DELIVERY: &str = "precompiled/v1";
const REQUIRED_MEMORY: u64 = 128 << 20;
const REQUIRED_DISK: u64 = 1 << 30;
const TTL: Duration = Duration::from_secs(300);
const REMOTE_BUDGET: Duration = Duration::from_secs(20);
const RESOURCE_ERROR: &str =
    "预编译更新需要至少 128 MiB 可用内存和 1 GiB 可用磁盘，请释放资源后重新检查；不会停止其他业务";
const CHECK_FIRST: &str = "请先检查更新，再提交已检查的目标版本";
const STALE_PREFLIGHT: &str = "资源预检已失效或更新目标已变化，请重新检查";

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Plan {
    preflight_id: String,
    targets: Option<Vec<String>>,
    #[serde(default)]
    stop_panel: bool,
}

impl Plan {
    pub(super) fn same_as(plan: Option<&Self>, recorded: &Value) -> bool {
        serde_json::from_value::<Option<Self>>(recorded.clone())
            .is_ok_and(|prior| prior.as_ref() == plan)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Selection {
    pub(super) channel: Channel,
    pub(super) source: Source,
}

impl Selection {
    pub(super) fn parse(channel: &str, source: &str) -> Result<Self, Error> {
        Ok(Self {
            channel: Channel::parse(channel).ok_or(Error::Invalid("更新策略无效"))?,
            source: Source::parse(source)
                .ok_or(Error::Invalid("更新来源无效，请选择 GitHub 或 Gitee"))?,
        })
    }

    fn file(self, root: &Path) -> PathBuf {
        root.join("state").join(format!(
            "panel-update-check-{}-{}.json",
            self.source.name(),
            self.channel.name()
        ))
    }

    pub(super) fn check(self, root: &Path, input: &Input, commit: &str) -> Result<(), Error> {
        if self.channel != Channel::Release {
            return Err(Error::Invalid("仅支持正式发版，请重新检查更新"));
        }
        let update = fs::read(self.file(root))
            .ok()
            .and_then(|raw| serde_json::from_slice::<Update>(&raw).ok())
            .filter(|update| {
                update.available
                    && update.repository == REPOSITORY
                    && update.channel == self.channel
                    && update.source == self.source
                    && update.current_commit == commit
                    && update.target_commit == input.target_commit
                    && update.release_tag == input.release_tag
                    && valid_commit(&input.target_commit)
                    && valid_tag(&input.release_tag)
            });
        update.ok_or(Error::Invalid(CHECK_FIRST)).map(|_| ())
    }

    pub(super) fn validate_plan(self, dir: &Path, input: &Input) -> Result<(), Error> {
        let Some(plan) = &input.resource_plan else {
            return Ok(());
        };
        if !valid_id(&plan.preflight_id) {
            return Err(Error::Invalid("资源预检或停止清单无效"));
        }
        if plan.stop_panel
            || plan
                .targets
                .as_ref()
                .is_some_and(|targets| !targets.is_empty())
        {
            return Err(Error::Invalid("预编译更新不接受业务停止清单"));
        }
        let record = fs::read(preflight_path(dir, &plan.preflight_id))
            .ok()
            .and_then(|raw| serde_json::from_slice::<Preflight>(&raw).ok())
            .filter(|record| {
                record.id == plan.preflight_id
                    && record.delivery == DELIVERY
                    && record.blocked_reason.is_empty()
                    && !record.needs_release
                    && !record.stop_panel_recommended
                    && OffsetDateTime::parse(&record.expires_at, &Rfc3339)
                        .is_ok_and(|expiration| expiration > OffsetDateTime::now_utc())
                    && record.target_commit == input.target_commit
                    && record.release_tag == input.release_tag
                    && record.channel == self.channel
                    && record.source == self.source
            });
        record.ok_or(Error::Invalid(STALE_PREFLIGHT)).map(|_| ())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Memory {
    total_bytes: u64,
    available_bytes: u64,
    required_bytes: u64,
    swap_total_bytes: u64,
    swap_free_bytes: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Disk {
    available_bytes: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Preflight {
    id: String,
    expires_at: String,
    memory: Memory,
    disk: Disk,
    load: [f64; 3],
    active_agent_runs: i64,
    candidates: Vec<Value>,
    needs_release: bool,
    stop_panel_recommended: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    blocked_reason: String,
    delivery: String,
    source: Source,
    channel: Channel,
    target_commit: String,
    release_tag: String,
}

impl Maintenance {
    pub(crate) async fn check_update(
        &self,
        channel: &str,
        source: &str,
        commit: &str,
    ) -> Result<Value, Error> {
        let selection = Selection::parse(channel, source)?;
        self.require_system()?;
        let update = read_update(selection, commit).await?;
        self.ensure_dir()?;
        let root = self.dir.ancestors().nth(2).ok_or_else(invalid_record)?;
        write_durable(&selection.file(root), &update).map_err(Error::Upstream)?;
        Ok(serde_json::to_value(update).map_err(io::Error::other)?)
    }

    pub(crate) async fn update_history(
        &self,
        channel: &str,
        source: &str,
        commit: &str,
    ) -> Result<Value, Error> {
        let selection = Selection::parse(channel, source)?;
        self.require_system()?;
        read_history(selection, commit, 50).await
    }

    pub(crate) async fn agent_check_update(
        &self,
        channel: &str,
        commit: &str,
    ) -> Result<Value, Error> {
        let selection = Selection::parse(channel, "github")?;
        let update = read_update(selection, commit).await?;
        Ok(serde_json::to_value(update).map_err(io::Error::other)?)
    }

    pub(crate) async fn agent_update_history(
        &self,
        channel: &str,
        commit: &str,
        limit: u16,
    ) -> Result<Value, Error> {
        let selection = Selection::parse(channel, "github")?;
        read_history(selection, commit, limit).await
    }

    pub(crate) async fn preflight_update(
        &self,
        input: Input,
        commit: &str,
    ) -> Result<Value, Error> {
        self.require_system()?;
        let selection = Selection::parse(&input.channel, &input.source)?;
        if selection.channel != Channel::Release
            || input.resource_plan.is_some()
            || !input.request_id.is_empty()
        {
            return Err(Error::Invalid("资源预检参数无效"));
        }
        let root = self
            .dir
            .ancestors()
            .nth(2)
            .ok_or_else(invalid_record)?
            .to_owned();
        selection.check(&root, &input, commit)?;
        let observed = root.clone();
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let _cancel_on_drop = cancel.drop_guard();
        let (memory, disk, load, active) = timeout(
            REMOTE_BUDGET,
            tokio::task::spawn_blocking(move || {
                let (memory, disk) = resources(&observed)?;
                let load = load_average(&fs::read_to_string("/proc/loadavg")?)?;
                let active =
                    SqliteInspector.active_runs(&observed.join("data/harness.sqlite"), &token)?;
                Ok::<_, io::Error>((memory, disk, load, active))
            }),
        )
        .await
        .map_err(|_| Error::Unavailable("资源预检超时"))?
        .map_err(io::Error::other)??;
        let blocked = is_blocked(&memory, &disk);
        let record = Preflight {
            id: crate::random_id::uuid_v4()?.replace('-', ""),
            expires_at: (OffsetDateTime::now_utc() + TTL)
                .format(&Rfc3339)
                .map_err(io::Error::other)?,
            memory,
            disk,
            load,
            active_agent_runs: active,
            candidates: Vec::new(),
            needs_release: false,
            stop_panel_recommended: false,
            blocked_reason: if blocked {
                RESOURCE_ERROR.into()
            } else {
                String::new()
            },
            delivery: DELIVERY.into(),
            source: selection.source,
            channel: selection.channel,
            target_commit: input.target_commit,
            release_tag: input.release_tag,
        };
        let path = preflight_path(&self.dir, &record.id);
        let dir = path.parent().ok_or_else(invalid_record)?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        write_durable(&path, &record)?;
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                if entry.path().extension().is_some_and(|ext| ext == "json")
                    && entry
                        .metadata()
                        .ok()
                        .filter(fs::Metadata::is_file)
                        .and_then(|info| info.modified().ok())
                        .and_then(|time| time.elapsed().ok())
                        .is_some_and(|age| age > TTL)
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        let mut out = serde_json::to_value(record).map_err(io::Error::other)?;
        for key in [
            "delivery",
            "source",
            "channel",
            "targetCommit",
            "releaseTag",
        ] {
            out.as_object_mut().expect("preflight object").remove(key);
        }
        Ok(out)
    }

    fn require_system(&self) -> Result<(), Error> {
        if self.system.as_ref().is_some_and(System::available) {
            Ok(())
        } else {
            Err(Error::Unavailable("仅支持 systemd 安装版"))
        }
    }
}

async fn read_update(selection: Selection, commit: &str) -> Result<Update, Error> {
    let remote = Remote::new(selection.source)?;
    timeout(REMOTE_BUDGET, remote.check(selection.channel, commit))
        .await
        .map_err(|_| Error::Upstream(io::Error::other("检查更新超时")))?
        .map_err(Error::Upstream)
}

async fn read_history(selection: Selection, commit: &str, limit: u16) -> Result<Value, Error> {
    let remote = Remote::new(selection.source)?;
    let commits = timeout(
        REMOTE_BUDGET,
        remote.history(selection.channel, commit, limit),
    )
    .await
    .map_err(|_| Error::Upstream(io::Error::other("读取更新日志超时")))?
    .map_err(Error::Upstream)?;
    Ok(json!(commits))
}

fn preflight_path(dir: &Path, id: &str) -> PathBuf {
    dir.join("preflights").join(format!("{id}.json"))
}

pub(in crate::maintenance) fn require_resources(root: &Path) -> io::Result<()> {
    let (memory, disk) = resources(root)?;
    if is_blocked(&memory, &disk) {
        return Err(io::Error::other(RESOURCE_ERROR));
    }
    Ok(())
}

fn is_blocked(memory: &Memory, disk: &Disk) -> bool {
    memory.available_bytes < REQUIRED_MEMORY || disk.available_bytes < REQUIRED_DISK
}

fn resources(root: &Path) -> io::Result<(Memory, Disk)> {
    let memory = memory(&fs::read_to_string("/proc/meminfo")?)?;
    let mut disk = u64::MAX;
    for path in [Path::new("/var/tmp"), Path::new(INSTALL), root] {
        let existing = path
            .ancestors()
            .find(|path| path.exists())
            .ok_or_else(|| io::Error::other("无法核对构建磁盘空间"))?;
        let stat = nix::sys::statvfs::statvfs(existing)?;
        let blocks: u128 = stat.blocks_available().into();
        let block_size: u128 = stat.fragment_size().into();
        disk = disk.min(u64::try_from(blocks * block_size).unwrap_or(u64::MAX));
    }
    Ok((
        memory,
        Disk {
            available_bytes: disk,
        },
    ))
}

fn memory(raw: &str) -> io::Result<Memory> {
    let values: BTreeMap<_, _> = raw
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_ascii_whitespace();
            let name = parts.next()?;
            let value: u64 = parts.next()?.parse().ok()?;
            (parts.next() == Some("kB") && parts.next().is_none())
                .then_some((name, value.checked_mul(1024)?))
        })
        .collect();
    let (Some(&total), Some(&available)) = (values.get("MemTotal:"), values.get("MemAvailable:"))
    else {
        return Err(io::Error::other(
            "无法确认 MemTotal／MemAvailable，未开始更新",
        ));
    };
    let swap_total = values.get("SwapTotal:").copied().unwrap_or(0);
    let swap_free = values.get("SwapFree:").copied().unwrap_or(0);
    if total == 0 || available > total || swap_free > swap_total {
        return Err(io::Error::other("宿主内存读数无效"));
    }
    Ok(Memory {
        total_bytes: total,
        available_bytes: available,
        required_bytes: REQUIRED_MEMORY,
        swap_total_bytes: swap_total,
        swap_free_bytes: swap_free,
    })
}

fn load_average(raw: &str) -> io::Result<[f64; 3]> {
    let mut fields = raw.split_ascii_whitespace();
    let mut load = [0.0; 3];
    for number in &mut load {
        *number = fields
            .next()
            .and_then(|field| field.parse::<f64>().ok())
            .filter(|value| value.is_finite() && *value >= 0.0)
            .ok_or_else(|| io::Error::other("系统负载读数无效"))?;
    }
    Ok(load)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_budget_ignores_swap_and_uses_the_smallest_disk_capacity() {
        let raw = "MemTotal: 1048576 kB\nMemAvailable: 131071 kB\nSwapTotal: 2097152 kB\nSwapFree: 2000000 kB";
        let roomy = Disk {
            available_bytes: REQUIRED_DISK,
        };
        let tight = Disk {
            available_bytes: REQUIRED_DISK - 1,
        };
        assert!(is_blocked(&memory(raw).unwrap(), &roomy));
        let enough = memory(&raw.replace("131071", "131072")).unwrap();
        assert!(is_blocked(&enough, &tight));
        assert!(!is_blocked(&enough, &roomy));
        assert!(memory("MemTotal: 8 kB\nMemAvailable: 9 kB").is_err());
        assert!(load_average("0.0 NaN 1.0").is_err());
    }
}
