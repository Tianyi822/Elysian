use super::{Error, Kind, MAX_JSON, Result, Service};
use axum::http::StatusCode;
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(30);
const LIMIT: usize = 200;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Inventory<T> {
    items: Vec<T>,
    truncated: bool,
    membership_available: bool,
}

#[derive(Clone, Serialize)]
struct Member {
    id: String,
    name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Network {
    id: String,
    name: String,
    driver: String,
    scope: String,
    internal: bool,
    attachable: bool,
    subnets: Vec<Subnet>,
    containers: Vec<Member>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    compose: BTreeMap<&'static str, String>,
}

#[derive(Serialize)]
struct Subnet {
    #[serde(skip_serializing_if = "String::is_empty")]
    subnet: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    gateway: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Volume {
    name: String,
    driver: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    created_at: String,
    used_by: Vec<Member>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    compose: BTreeMap<&'static str, String>,
}

enum MembershipKind {
    Network,
    Volume,
}

impl Service {
    pub(crate) async fn networks(&self) -> Result<Inventory<Network>> {
        within_deadline(async {
            let raw = self
                .inventory_request("/networks", "读取 Docker 网络失败")
                .await?;
            if !raw.is_array() {
                return Err(shape("网络"));
            }
            let refs = self.inventory_members(MembershipKind::Network).await?;
            networks(raw, refs, LIMIT)
        })
        .await
    }

    pub(crate) async fn volumes(&self) -> Result<Inventory<Volume>> {
        within_deadline(async {
            let raw = self
                .inventory_request("/volumes", "读取 Docker 卷失败")
                .await?;
            if !raw.is_object() || !(raw["Volumes"].is_null() || raw["Volumes"].is_array()) {
                return Err(shape("卷"));
            }
            let refs = self.inventory_members(MembershipKind::Volume).await?;
            volumes(raw, refs, LIMIT)
        })
        .await
    }

    async fn inventory_members(&self, kind: MembershipKind) -> Result<Option<Membership>> {
        if self.panel_runtime() == "unknown" {
            return Ok(None);
        }
        let raw = self
            .inventory_request(Kind::Container.list(), "读取容器引用关系失败")
            .await?;
        membership(&raw, self.self_id(), kind).map(Some)
    }

    async fn inventory_request(&self, path: &str, message: &'static str) -> Result<Value> {
        let response = self
            .engine
            .json(path, MAX_JSON)
            .await
            .map_err(|_| Error::observation(message))?;
        if response.status != StatusCode::OK {
            return Err(Error::observation(message));
        }
        Ok(response.value)
    }
}

async fn within_deadline<T>(read: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(TIMEOUT, read)
        .await
        .map_err(|_| Error::message("Docker 请求超时"))?
}

fn networks(raw: Value, refs: Option<Membership>, limit: usize) -> Result<Inventory<Network>> {
    let mut items = Vec::new();
    for row in raw.as_array().ok_or_else(|| shape("网络"))? {
        let id = text(&row["Id"]);
        let name = text(&row["Name"]);
        if id.is_empty() || name.is_empty() {
            return Err(shape("网络"));
        }
        items.push(Network {
            id: id.into(),
            name: name.into(),
            driver: text(&row["Driver"]).into(),
            scope: text(&row["Scope"]).into(),
            internal: row["Internal"] == true,
            attachable: row["Attachable"] == true,
            subnets: array(&row["IPAM"]["Config"])
                .iter()
                .map(|entry| Subnet {
                    subnet: text(&entry["Subnet"]).into(),
                    gateway: text(&entry["Gateway"]).into(),
                })
                .collect(),
            containers: Vec::new(),
            compose: compose(&row["Labels"]),
        });
    }
    items.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    Ok(join(items, refs, limit, |item| {
        (&item.id, &mut item.containers)
    }))
}

fn volumes(raw: Value, refs: Option<Membership>, limit: usize) -> Result<Inventory<Volume>> {
    let mut items = Vec::new();
    for row in array(&raw["Volumes"]) {
        let name = text(&row["Name"]);
        if name.is_empty() {
            return Err(shape("卷"));
        }
        items.push(Volume {
            name: name.into(),
            driver: text(&row["Driver"]).into(),
            created_at: text(&row["CreatedAt"]).into(),
            used_by: Vec::new(),
            compose: compose(&row["Labels"]),
        });
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(join(items, refs, limit, |item| {
        (&item.name, &mut item.used_by)
    }))
}

type Membership = HashMap<String, Vec<Member>>;

fn membership(raw: &Value, self_id: &str, kind: MembershipKind) -> Result<Membership> {
    let mut links = Membership::new();
    for row in raw.as_array().ok_or_else(|| shape("容器"))? {
        let id = text(&row["Id"]);
        if !valid_container_id(id) {
            return Err(shape("容器"));
        }
        if id == self_id || !visible(&row["Labels"]) {
            continue;
        }
        let name = text(&row["Names"][0]);
        let member = Member {
            id: id.into(),
            name: name.strip_prefix('/').unwrap_or(name).into(),
        };
        match kind {
            MembershipKind::Network => {
                if let Some(endpoints) = row["NetworkSettings"]["Networks"].as_object() {
                    for endpoint in endpoints.values() {
                        let network = text(&endpoint["NetworkID"]);
                        if !network.is_empty() {
                            links
                                .entry(network.into())
                                .or_default()
                                .push(member.clone());
                        }
                    }
                }
            }
            MembershipKind::Volume => {
                for mount in array(&row["Mounts"]) {
                    let name = text(&mount["Name"]);
                    if mount["Type"] == "volume" && !name.is_empty() {
                        links.entry(name.into()).or_default().push(member.clone());
                    }
                }
            }
        }
    }
    Ok(links)
}

fn join<T>(
    mut items: Vec<T>,
    refs: Option<Membership>,
    limit: usize,
    link: impl Fn(&mut T) -> (&str, &mut Vec<Member>),
) -> Inventory<T> {
    let mut truncated = items.len() > limit;
    items.truncate(limit);
    let membership_available = refs.is_some();
    let mut refs = refs.unwrap_or_default();
    let mut budget = limit;
    for item in &mut items {
        let (key, target) = link(item);
        if let Some(members) = refs.get_mut(key) {
            members.sort_by(|a, b| a.id.cmp(&b.id));
            members.dedup_by(|a, b| a.id == b.id);
            truncated |= members.len() > budget;
            let count = members.len().min(budget);
            target.extend_from_slice(&members[..count]);
            budget -= count;
        }
    }
    Inventory {
        items,
        truncated,
        membership_available,
    }
}

fn valid_container_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn visible(raw: &Value) -> bool {
    if raw.is_null() {
        return true;
    }
    let Some(labels) = raw.as_object() else {
        return false;
    };
    let (mut database, mut website, mut template) = (false, false, false);
    for (key, value) in labels.iter().filter(|(key, _)| key.starts_with("elysian.")) {
        match key.as_str() {
            "elysian.managed" if value == "true" => (),
            "elysian.database"
            | "elysian.database.engine"
            | "elysian.database.version"
            | "elysian.database.volume"
            | "elysian.database.tier" => database = true,
            "elysian.website"
            | "elysian.website.project"
            | "elysian.website.kind"
            | "elysian.website.version" => website = true,
            "elysian.agent.template" | "elysian.agent.create-digest" => template = true,
            _ => return false,
        }
    }
    u8::from(database) + u8::from(website) + u8::from(template) <= 1
}

fn compose(labels: &Value) -> BTreeMap<&'static str, String> {
    [
        "project",
        "service",
        "network",
        "volume",
        "container-number",
    ]
    .into_iter()
    .filter_map(|key| {
        let value = text(&labels[format!("com.docker.compose.{key}")]);
        (!value.is_empty()).then(|| (key, value.into()))
    })
    .collect()
}

fn array(raw: &Value) -> &[Value] {
    raw.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn text(raw: &Value) -> &str {
    raw.as_str().unwrap_or_default()
}

fn shape(name: &str) -> Error {
    Error::observation(format!("Docker {name}清单响应格式无效"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, to_value};

    #[test]
    fn inventory_joins_stopped_members_and_filters_private_fields() {
        let user = "c".repeat(64);
        let self_id = "d".repeat(64);
        let database = "e".repeat(64);
        let mut rows = vec![json!({"Id":user,"Names":["/frp"],"State":"exited",
            "NetworkSettings":{"Networks":{"edge":{"NetworkID":"net"},"alias":{"NetworkID":"net"}}},
            "Mounts":[{"Type":"volume","Name":"config"},{"Type":"volume","Name":"config"},
                      {"Type":"bind","Name":"bind-hidden"}]})];
        for (id, labels) in [
            (self_id.clone(), Value::Null),
            ("a".repeat(64), json!({"elysian.agent.execution":"true"})),
            ("b".repeat(64), json!({"elysian.managed":"false"})),
            (
                "f".repeat(64),
                json!({"elysian.database":"true","elysian.website":"true"}),
            ),
            ("0".repeat(64), json!(["malformed-labels"])),
            (
                database,
                json!({"elysian.managed":"true","elysian.database":"true"}),
            ),
        ] {
            rows.push(json!({"Id":id,"Labels":labels,"Names":["/other"],
                "NetworkSettings":{"Networks":{"other":{"NetworkID":"net"}}},
                "Mounts":[{"Type":"volume","Name":"config"}]}));
        }
        let rows = Value::Array(rows);
        let network_refs = membership(&rows, &self_id, MembershipKind::Network).unwrap();
        let result = networks(json!([{"Id":"n2","Name":"zzz"},{"Id":"net","Name":"edge",
            "Driver":"bridge","Scope":"local","Internal":true,"IPAM":{"Config":[{"Subnet":"10.0.0.0/24","Gateway":"10.0.0.1"}]}}]),
            Some(network_refs), 1).unwrap();
        assert_eq!(
            to_value(result).unwrap(),
            json!({"items":[{"id":"net","name":"edge",
            "driver":"bridge","scope":"local","internal":true,"attachable":false,
            "subnets":[{"subnet":"10.0.0.0/24","gateway":"10.0.0.1"}],
            "containers":[{"id":user,"name":"frp"}]}],"truncated":true,"membershipAvailable":true})
        );
        let volume_refs = membership(&rows, &self_id, MembershipKind::Volume).unwrap();
        let result = volumes(json!({"Volumes":[{"Name":"config","Driver":"local",
            "Mountpoint":"/hidden","Options":{"password":"secret"},
            "Labels":{"com.docker.compose.project":"edge","com.docker.compose.unknown":"hidden"}}]}),
            Some(volume_refs), 2).unwrap();
        assert_eq!(
            to_value(result).unwrap(),
            json!({"items":[{"name":"config","driver":"local",
            "usedBy":[{"id":user,"name":"frp"},{"id":"e".repeat(64),"name":"other"}],
            "compose":{"project":"edge"}}],"truncated":false,"membershipAvailable":true})
        );
    }

    #[test]
    fn inventories_keep_bounded_links_and_distinguish_unknown_membership() {
        let id = "a".repeat(64);
        let raw = json!([{"Id":id,"Mounts":[{"Type":"volume","Name":"a"},
                                            {"Type":"volume","Name":"b"}]}]);
        let rows = json!({"Volumes":[{"Name":"a"},{"Name":"b"}]});
        let mut refs = membership(&raw, "", MembershipKind::Volume).unwrap();
        refs.get_mut("a").unwrap().push(Member {
            id: "b".repeat(64),
            name: String::new(),
        });
        let result = to_value(volumes(rows.clone(), Some(refs), 2).unwrap()).unwrap();
        assert_eq!(result["items"][0]["usedBy"].as_array().unwrap().len(), 2);
        assert_eq!(result["items"][1]["usedBy"], json!([]));
        assert_eq!(result["truncated"], true);
        let result = to_value(volumes(rows, None, 2).unwrap()).unwrap();
        assert_eq!(result["items"][0]["usedBy"], json!([]));
        assert_eq!(result["membershipAvailable"], false);
        assert_eq!(result["truncated"], false);
        assert!(membership(&json!([{"Id":"abc"}]), "", MembershipKind::Volume).is_err());
    }
}
