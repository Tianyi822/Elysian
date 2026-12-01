use super::{Engine, Kind, LIST_TIMEOUT, MAX_JSON, Mode};
use serde_json::Value;
use std::{collections::HashMap, fs, io};

pub(super) async fn inspect(engine: &Engine, mode: Mode) -> (String, &'static str) {
    let (cgroup, hostname, containerized) = tokio::task::spawn_blocking(move || {
        let cgroup = read_cgroups().unwrap_or_default();
        let hostname = fs::read_to_string("/proc/sys/kernel/hostname")
            .unwrap_or_default()
            .trim_end_matches('\n')
            .to_owned();
        let containerized = mode == Mode::Container
            || ["/.dockerenv", "/run/.containerenv"].iter().any(|file| {
                !fs::metadata(file).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
            });
        (cgroup, hostname, containerized)
    })
    .await
    .unwrap_or_default();
    let entries =
        match tokio::time::timeout(LIST_TIMEOUT, engine.json(Kind::Container.list(), MAX_JSON))
            .await
        {
            Ok(Ok(response)) if response.status.is_success() => response.value,
            _ => Value::Null,
        };
    let ids = entries
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry["Id"].as_str());
    let self_id = resolve(ids, &cgroup, &hostname);
    let cgroup = cgroup.to_ascii_lowercase();
    let runtime = if !self_id.is_empty() {
        "container"
    } else if cgroup.is_empty()
        || containerized
        || [
            "/docker/",
            "docker-",
            "kubepods",
            "/containerd/",
            "cri-containerd-",
            "libpod-",
            "/lxc/",
        ]
        .iter()
        .any(|marker| cgroup.contains(marker))
    {
        "unknown"
    } else {
        "host"
    };
    (self_id, runtime)
}

fn read_cgroups() -> io::Result<String> {
    Ok(format!(
        "{}\n{}",
        fs::read_to_string("/proc/1/cgroup")?,
        fs::read_to_string("/proc/self/cgroup")?
    ))
}

pub(super) fn resolve<'a>(
    ids: impl Iterator<Item = &'a str>,
    cgroup: &str,
    hostname: &str,
) -> String {
    let by_lower: HashMap<_, _> = ids
        .filter(|id| id.len() == 64)
        .map(|id| (id.to_ascii_lowercase(), id))
        .collect();
    for matched in cgroup
        .as_bytes()
        .split(|byte| !byte.is_ascii_hexdigit())
        .flat_map(|group| group.as_chunks::<64>().0.iter())
    {
        let text = std::str::from_utf8(matched).expect("hex is ASCII");
        if let Some(id) = by_lower.get(&text.to_ascii_lowercase()) {
            return (*id).into();
        }
    }
    if hostname.len() != 12
        || !hostname
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return String::new();
    }
    let mut matches = by_lower
        .iter()
        .filter(|(lower, _)| lower.starts_with(hostname));
    match (matches.next(), matches.next()) {
        (Some((_, id)), None) => (*id).into(),
        _ => String::new(),
    }
}
