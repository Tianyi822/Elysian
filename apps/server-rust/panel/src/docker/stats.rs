use super::{Error, Result, Service, inventory::within_deadline};
use serde::Serialize;
use serde_json::Value;

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Stats {
    id: String,
    status: String,
    cpu_percent: Option<f64>,
    #[serde(rename = "memoryMiB")]
    memory_mib: Option<f64>,
    memory_limit_bytes: Option<i64>,
    pids: Option<i64>,
    pids_limit: Option<i64>,
    network_rx_bytes: Option<i64>,
    network_tx_bytes: Option<i64>,
    block_read_bytes: Option<i64>,
    block_write_bytes: Option<i64>,
}

impl Service {
    pub(crate) async fn agent_stats(&self, id: &str) -> Result<Stats> {
        within_deadline(async {
            let (inspect, _) = self.read_host_target(id).await?;
            let state = &inspect.value["State"];
            let mut result = Stats {
                id: id.into(),
                status: state["Status"].as_str().unwrap_or_default().into(),
                ..Stats::default()
            };
            if state["Running"] == true || result.status == "running" {
                let raw = self
                    .inventory_request(
                        &format!("/containers/{id}/stats?stream=false"),
                        "读取容器统计失败",
                    )
                    .await?;
                result.merge(&raw)?;
            }
            Ok(result)
        })
        .await
    }
}

impl Stats {
    fn merge(&mut self, raw: &Value) -> Result<()> {
        if !raw.is_object() {
            return Err(Error::observation("容器统计响应格式无效"));
        }
        self.cpu_percent = cpu_percent(raw);
        let memory = &raw["memory_stats"];
        self.memory_mib = memory_mib(raw);
        self.memory_limit_bytes = integer(&memory["limit"]);
        self.pids = integer(&raw["pids_stats"]["current"]);
        self.pids_limit = integer(&raw["pids_stats"]["limit"]);
        if let Some(networks) = raw["networks"].as_object() {
            for network in networks.values() {
                add_counter(&mut self.network_rx_bytes, &network["rx_bytes"]);
                add_counter(&mut self.network_tx_bytes, &network["tx_bytes"]);
            }
        }
        if let Some(operations) = raw["blkio_stats"]["io_service_bytes_recursive"].as_array() {
            for entry in operations {
                match entry["op"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "read" => add_counter(&mut self.block_read_bytes, &entry["value"]),
                    "write" => add_counter(&mut self.block_write_bytes, &entry["value"]),
                    _ => (),
                }
            }
        }
        Ok(())
    }
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|number| number.is_finite())
}

pub(super) fn integer(value: &Value) -> Option<i64> {
    // The frozen Engine parser reads JSON numbers as doubles before projection.
    let value = number(value)?;
    (value >= i64::MIN as f64 && value < -(i64::MIN as f64) && value.fract() == 0.0)
        .then_some(value as i64)
}

fn add_counter(total: &mut Option<i64>, increment: &Value) {
    if let Some(value) = integer(increment).filter(|value| *value >= 0) {
        *total = Some(total.unwrap_or_default().saturating_add(value));
    }
}

pub(super) fn memory_mib(raw: &Value) -> Option<f64> {
    let memory = &raw["memory_stats"];
    let usage = number(&memory["usage"])?;
    let cache = number(&memory["stats"]["inactive_file"])
        .or_else(|| number(&memory["total_inactive_file"]))
        .or_else(|| number(&memory["cache"]))
        .unwrap_or_default();
    Some(((usage - cache).max(0.0) / 1_048_576.0).round())
}

pub(super) fn cpu_percent(raw: &Value) -> Option<f64> {
    let current = &raw["cpu_stats"];
    let previous = &raw["precpu_stats"];
    let cpu = number(&current["cpu_usage"]["total_usage"])?
        - number(&previous["cpu_usage"]["total_usage"])?;
    let system = number(&current["system_cpu_usage"])? - number(&previous["system_cpu_usage"])?;
    let cores = number(&current["online_cpus"])
        .filter(|cores| *cores > 0.0)
        .unwrap_or_else(|| {
            current["cpu_usage"]["percpu_usage"]
                .as_array()
                .map_or(0, Vec::len) as f64
        });
    if system <= 0.0 || cores <= 0.0 {
        return None;
    }
    let percent = cpu / system * cores * 100.0;
    percent
        .is_finite()
        .then(|| (percent.clamp(0.0, 100.0) * 10.0).round() / 10.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stats_matches_frozen_cpu_memory_and_optional_counter_projection() {
        let mut stats = Stats::default();
        stats.merge(&json!({
            "cpu_stats":{"cpu_usage":{"total_usage":50,"percpu_usage":[0,0]},"system_cpu_usage":300},
            "precpu_stats":{"cpu_usage":{"total_usage":0},"system_cpu_usage":100},
            "memory_stats":{"usage":10485760,"stats":{"inactive_file":2097152},"limit":20000000},
            "pids_stats":{"current":0,"limit":1.5},
            "networks":{"a":{"rx_bytes":9},"b":{"rx_bytes":-1}},
            "blkio_stats":{"io_service_bytes_recursive":[{"op":"READ","value":12}]}
        })).unwrap();
        assert_eq!(stats.cpu_percent, Some(50.0));
        assert_eq!(stats.memory_mib, Some(8.0));
        assert_eq!(serde_json::to_value(&stats).unwrap()["memoryMiB"], 8.0);
        assert_eq!(stats.memory_limit_bytes, Some(20_000_000));
        assert_eq!((stats.pids, stats.pids_limit), (Some(0), None));
        assert_eq!(
            (stats.network_rx_bytes, stats.network_tx_bytes),
            (Some(9), None)
        );
        assert_eq!(
            (stats.block_read_bytes, stats.block_write_bytes),
            (Some(12), None)
        );
        assert!(stats.merge(&json!([])).is_err());
    }
}
