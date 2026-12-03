use super::{Flow, Options, Result, hex, service};
use crate::startup::cli::{
    panel::ResourcePlan,
    terminal::{Choice, Terminal, choose, safe},
};
use serde::Deserialize;
use std::collections::BTreeMap;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Preflight {
    id: String,
    expires_at: String,
    memory: Memory,
    disk: Disk,
    load: [f64; 3],
    active_agent_runs: i64,
    #[serde(default)]
    candidates: Option<Vec<Candidate>>,
    #[serde(default)]
    needs_release: bool,
    #[serde(default)]
    stop_panel_recommended: bool,
    #[serde(default)]
    blocked_reason: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Memory {
    total_bytes: u64,
    available_bytes: u64,
    required_bytes: u64,
    swap_total_bytes: u64,
    swap_free_bytes: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Disk {
    available_bytes: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Candidate {
    id: String,
    kind: String,
    name: String,
    memory_bytes: Option<u64>,
    recommended: bool,
    #[serde(default)]
    disabled_reason: String,
}

pub(super) async fn select(
    report: Preflight,
    options: &Options,
    terminal: Option<&Terminal>,
) -> Result<Flow<(ResourcePlan, String)>> {
    let invalid = "更新资源预检响应无效，未提交更新";
    let expiry = OffsetDateTime::parse(&report.expires_at, &Rfc3339).map_err(|_| invalid)?;
    let Preflight {
        id,
        memory,
        disk,
        load,
        active_agent_runs,
        candidates,
        needs_release,
        stop_panel_recommended,
        blocked_reason,
        ..
    } = report;
    if id.is_empty()
        || memory.required_bytes == 0
        || memory.total_bytes == 0
        || memory.available_bytes > memory.total_bytes
        || memory.swap_free_bytes > memory.swap_total_bytes
    {
        return Err(invalid.into());
    }
    if OffsetDateTime::now_utc() > expiry {
        return Err("更新资源预检已过期，请重新运行更新".into());
    }
    let mib = |value: u64| value / (1024 * 1024);
    let [short, medium, long] = load;
    let summary = format!(
        "可用内存：{} MiB / 更新门槛 {} MiB（总内存 {} MiB）\nswap：可用 {} / {} MiB（不计入门槛）\n磁盘可用：{} MiB\n负载：{short:.2} / {medium:.2} / {long:.2}\n非终态 Agent 运行：{active_agent_runs}",
        mib(memory.available_bytes),
        mib(memory.required_bytes),
        mib(memory.total_bytes),
        mib(memory.swap_free_bytes),
        mib(memory.swap_total_bytes),
        mib(disk.available_bytes)
    );
    if !blocked_reason.is_empty() {
        println!("{summary}");
        return Err(blocked_reason.into());
    }
    let candidates = candidates.unwrap_or_default();
    let mut by_id = BTreeMap::new();
    for candidate in &candidates {
        let valid = match candidate.id.split_once(':') {
            Some(("container", id)) if candidate.kind == "container" => id.len() == 64 && hex(id),
            Some(("service", id)) if candidate.kind == "service" => service(id),
            _ => false,
        };
        if !valid || by_id.insert(&candidate.id, candidate).is_some() {
            return Err("更新预检停机清单响应无效，未提交更新".into());
        }
    }
    let mut selected = options.targets.clone();
    let mut stop_panel = options.stop_panel;
    for id in &selected {
        let candidate = by_id
            .get(id)
            .ok_or_else(|| format!("停机对象不在当前预检清单：{id}"))?;
        if !candidate.disabled_reason.is_empty() {
            return Err(format!("不能停止 {id}：{}", candidate.disabled_reason).into());
        }
    }
    if let Some(terminal) = terminal.filter(|_| needs_release || options.stops_business()) {
        if !options.stops_business() {
            stop_panel = stop_panel_recommended;
            selected.extend(
                candidates
                    .iter()
                    .filter(|candidate| {
                        candidate.recommended && candidate.disabled_reason.is_empty()
                    })
                    .map(|candidate| candidate.id.clone()),
            );
        }
        let mut cursor = 0;
        loop {
            let mark = |selected| if selected { "[✓]" } else { "[ ]" };
            let mut choices = vec![
                "取消更新".into(),
                "确认上述停机范围".into(),
                format!("{} 面板及 Agent（构建期间离线）", mark(stop_panel)),
            ];
            choices.extend(candidates.iter().map(|entry| {
                let memory = entry
                    .memory_bytes
                    .map_or_else(|| "占用未知".into(), |bytes| format!("{} MiB", mib(bytes)));
                let reason = if entry.disabled_reason.is_empty() {
                    String::new()
                } else {
                    format!(" · 不可选择：{}", safe(&entry.disabled_reason))
                };
                format!(
                    "{} {} · {memory} · {}{reason}",
                    mark(selected.contains(&entry.id)),
                    safe(&entry.name),
                    entry.id
                )
            }));
            match choose(terminal, "更新停机清单", &summary, &choices, false, cursor).await? {
                Choice::Pick(1) => break,
                Choice::Pick(2) => {
                    stop_panel = !stop_panel;
                    cursor = 2;
                }
                Choice::Pick(index) if index >= 3 => {
                    let entry = &candidates[index - 3];
                    if entry.disabled_reason.is_empty() && !selected.remove(&entry.id) {
                        selected.insert(entry.id.clone());
                    }
                    cursor = index;
                }
                Choice::Interrupt => return Ok(Flow::Exit(130)),
                _ => return Ok(Flow::Exit(0)),
            }
        }
    } else if needs_release && !options.stops_business() {
        println!("{summary}\n当前内存不足。建议停机对象：");
        if stop_panel_recommended {
            println!("  --stop-panel（构建期间面板与 Agent 离线）");
        }
        for entry in candidates
            .iter()
            .filter(|entry| entry.recommended && entry.disabled_reason.is_empty())
        {
            println!(
                "  --stop-{} {}（{}）",
                entry.kind,
                &entry.id[entry.kind.len() + 1..],
                safe(&entry.name)
            );
        }
        return Err("--yes 不授权停止业务；请明确提供 --stop-container、--stop-service 或 --stop-panel 后重试".into());
    }
    if OffsetDateTime::now_utc() > expiry {
        return Err("更新资源预检已过期，未提交更新；请重新检查".into());
    }
    if stop_panel {
        println!("已允许提前停止面板及 Agent；构建期间连接会暂时中断。");
    }
    for id in &selected {
        println!("已允许临时停止：{id}");
    }
    Ok(Flow::Continue((
        ResourcePlan {
            preflight_id: id,
            targets: selected.into_iter().collect(),
            stop_panel,
        },
        summary,
    )))
}
