use serde::Serialize;
use std::{fs, io, path::Path};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const KIB_PER_MIB: f64 = 1024.0;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Source {
    SmapsRollup,
    Smaps,
    Statm,
    Unavailable,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemorySample {
    runtime: &'static str,
    rss_mb: Option<f64>,
    rss_source: Source,
    system_total_mb: Option<f64>,
    sampled_at: String,
}

pub fn sample() -> MemorySample {
    let page_size = nix::unistd::sysconf(nix::unistd::SysconfVar::PAGE_SIZE)
        .ok()
        .flatten()
        .and_then(|size| u64::try_from(size).ok());
    sample_from(|path| fs::read(path), page_size, OffsetDateTime::now_utc)
}

pub(super) fn agent_sample(go_fields: bool) -> serde_json::Result<serde_json::Value> {
    let mut result = serde_json::to_value(sample())?;
    if go_fields {
        let fields = result.as_object_mut().expect("memory sample is an object");
        for name in [
            "heapUsedMb",
            "heapTotalMb",
            "heapUnusedMb",
            "heapRetainedMb",
            "heapReleasedMb",
            "runtimeOtherMb",
            "heapLiveMb",
            "gcCount",
        ] {
            fields.insert(name.into(), serde_json::Value::Null);
        }
    }
    Ok(result)
}

fn sample_from(
    read: impl Fn(&Path) -> io::Result<Vec<u8>>,
    page_size: Option<u64>,
    now: impl FnOnce() -> OffsetDateTime,
) -> MemorySample {
    let (rss_mb, rss_source) = [
        ("/proc/self/smaps_rollup", Source::SmapsRollup),
        ("/proc/self/smaps", Source::Smaps),
        ("/proc/self/statm", Source::Statm),
    ]
    .into_iter()
    .find_map(|(path, source)| {
        let contents = read(Path::new(path)).ok()?;
        let data = String::from_utf8_lossy(&contents);
        let mib = match source {
            Source::Statm => {
                let pages: u64 = data.split_whitespace().nth(1)?.parse().ok()?;
                pages as f64 * page_size.filter(|size| *size > 0)? as f64 / 1_048_576.0
            }
            _ => rss_kib(&data)? as f64 / KIB_PER_MIB,
        };
        Some((Some(mib), source))
    })
    .unwrap_or((None, Source::Unavailable));
    let system_total_mb = read(Path::new("/proc/meminfo")).ok().and_then(|contents| {
        let data = String::from_utf8_lossy(&contents);
        let total_kib = data.lines().find_map(|line| {
            let mut fields = line.split_whitespace();
            (fields.next() == Some("MemTotal:")).then(|| kib_field(fields))
        })??;
        (total_kib != 0).then_some(total_kib as f64 / KIB_PER_MIB)
    });

    MemorySample {
        runtime: "rust",
        rss_mb,
        rss_source,
        system_total_mb,
        sampled_at: now().format(&Rfc3339).expect("UTC timestamp"),
    }
}

fn kib_field<'a>(mut fields: impl Iterator<Item = &'a str>) -> Option<u64> {
    let n = fields.next()?.parse().ok()?;
    (fields.next() == Some("kB") && fields.next().is_none()).then_some(n)
}

fn rss_kib(contents: &str) -> Option<u64> {
    let mut total = None::<u64>;
    for line in contents.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("Rss:") {
            total = Some(total.unwrap_or(0).checked_add(kib_field(fields)?)?);
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resident_sources_fall_back_and_only_report_real_readings() {
        for (files, expected) in [
            (
                vec![
                    ("/proc/self/smaps_rollup", "Rss: 512 kB"),
                    ("/proc/self/smaps", "Rss: 1024 kB"),
                ],
                (json!(0.5), "smaps-rollup"),
            ),
            (
                vec![
                    ("/proc/self/smaps_rollup", "Rss: 512 MB"),
                    ("/proc/self/smaps", "Rss: 1024 kB\nRss: 512 kB"),
                ],
                (json!(1.5), "smaps"),
            ),
            (vec![("/proc/self/statm", "512 128")], (json!(0.5), "statm")),
            (vec![], (json!(null), "unavailable")),
        ] {
            let value = serde_json::to_value(sample_from(
                |p| {
                    files
                        .iter()
                        .find(|(name, _)| p == Path::new(name))
                        .map(|(_, text)| text.as_bytes().to_owned())
                        .ok_or(io::ErrorKind::NotFound.into())
                },
                Some(4096),
                || OffsetDateTime::UNIX_EPOCH,
            ))
            .unwrap();
            assert_eq!(
                value,
                json!({
                    "runtime": "rust", "rssMb": expected.0, "rssSource": expected.1,
                    "systemTotalMb": null, "sampledAt": "1970-01-01T00:00:00Z"
                })
            );
        }
    }
}
