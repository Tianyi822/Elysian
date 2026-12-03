use crate::task_records::{self, Reference, State, hex_id};
use elysian_go_compat::compact_json;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::{io, path::Path};

pub(crate) const DOMAIN: &str = "database";
const LIMIT: u64 = 1 << 20;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Receipt {
    id: String,
    request_id: String,
    action: String,
    pub(crate) state: State,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<ResultFields>,
    #[serde(default)]
    cancel_requested: bool,
    #[serde(default)]
    pub(crate) message: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
struct ResultFields {
    id: String,
    action: String,
    engine: String,
    name: String,
    container_id: String,
    version: String,
}

impl Receipt {
    pub(crate) fn reference(&self, original: &Reference) -> Reference {
        Reference {
            id: self.id.clone(),
            request_id: self.request_id.clone(),
            ..original.clone()
        }
    }
}

fn task_id(request_id: &str) -> String {
    format!("{:x}", Sha256::digest(request_id.as_bytes()))
}

pub(crate) fn bind(tool: &str, version: &str, raw: &str, task: &Reference) -> Option<Reference> {
    if task.domain != DOMAIN
        || !task.id.is_empty() && !hex_id(&task.id)
        || !task.request_id.is_empty() && !hex_id(&task.request_id)
    {
        return None;
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Arguments {
        id: String,
        request_id: Option<String>,
        task_id: Option<String>,
    }
    let arguments: Arguments = serde_json::from_str(raw).ok()?;
    if arguments.id.is_empty() || !task.target.is_empty() && task.target != arguments.id {
        return None;
    }
    let mut bound = task.clone();
    match (tool, version) {
        ("database_create" | "database_reconcile", "2") => {
            let request = arguments.request_id.filter(|request| hex_id(request))?;
            if !task.request_id.is_empty() && task.request_id != request
                || !task.id.is_empty() && task.id != task_id(&request)
            {
                return None;
            }
            bound.request_id = request;
        }
        ("database_task_cancel", "1") => {
            let id = arguments.task_id.filter(|id| hex_id(id))?;
            if (!task.id.is_empty() && task.id != id)
                || (!task.request_id.is_empty() && task_id(&task.request_id) != id)
            {
                return None;
            }
            bound.id = id;
        }
        _ => return None,
    }
    Some(bound)
}

pub(crate) fn read(root: &Path, reference: &Reference) -> io::Result<Option<Receipt>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Record {
        #[serde(flatten)]
        receipt: Receipt,
        input: Box<RawValue>,
        digest: String,
        #[serde(default)]
        registration_id: String,
    }
    #[derive(Deserialize)]
    struct Input {
        action: String,
    }

    let invalid = || io::Error::other("旧数据库任务记录无效或身份不匹配");
    if reference.domain != DOMAIN
        || !reference.request_id.is_empty() && !hex_id(&reference.request_id)
    {
        return Err(invalid());
    }
    let id = if reference.id.is_empty() && !reference.request_id.is_empty() {
        task_id(&reference.request_id)
    } else if hex_id(&reference.id) {
        reference.id.clone()
    } else {
        return Err(invalid());
    };
    let path = root.join("agent-database-tasks").join(format!("{id}.json"));
    let raw = match task_records::read_file(&path, LIMIT) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let Record {
        mut receipt,
        input,
        digest,
        registration_id,
    } = serde_json::from_slice(&raw)?;
    let action: Input = serde_json::from_str(input.get())?;
    if receipt.id != id
        || !hex_id(&receipt.request_id)
        || task_id(&receipt.request_id) != id
        || !reference.request_id.is_empty() && reference.request_id != receipt.request_id
        || !matches!(receipt.action.as_str(), "create" | "reconcile")
        || action.action != receipt.action
        || format!("{:x}", Sha256::digest(compact_json(input.get()).as_bytes())) != digest
    {
        return Err(invalid());
    }
    match receipt.state {
        State::Succeeded
            if receipt.result.as_ref().is_some_and(|result| {
                !result.id.is_empty()
                    && (receipt.action != "create" || result.id == registration_id)
            }) => {}
        State::Running => {
            receipt.state = State::Unknown;
            receipt.message = "旧数据库任务已停止调度，原操作结果尚未核实".into();
        }
        State::Unknown => {}
        _ => return Err(invalid()),
    }
    Ok(Some(receipt))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, value::to_raw_value};
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn reads_frozen_receipts_by_either_identity_without_changing_the_record() {
        struct Scratch(std::path::PathBuf);

        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let root =
            Scratch(nix::unistd::mkdtemp(&std::env::temp_dir().join("ely-db.XXXXXXXX")).unwrap());
        let directory = root.0.join("agent-database-tasks");
        fs::create_dir(&directory).unwrap();
        let request_id = "a".repeat(64);
        let id = task_id(&request_id);
        let path = directory.join(format!("{id}.json"));
        let input = r#"{ "action": "create", "name": "< 数据库 >", "legacy": 1e+2 }"#;
        let compact = r#"{"action":"create","name":"< 数据库 >","legacy":1e+2}"#;
        let digest = format!("{:x}", Sha256::digest(compact.as_bytes()));
        let mut record = json!({"id": id, "requestId": request_id, "action": "create",
            "state": "running", "digest": digest, "registrationId": "db-fixture",
            "internalCredential": "fixture-secret"});
        let write = |record: &serde_json::Value| {
            let mut encoded = record.to_string();
            encoded.pop();
            let bytes = format!(r#"{encoded},"input":{input}}}"#).into_bytes();
            task_records::write(&path, &bytes).unwrap();
            bytes
        };
        let original = write(&record);
        let by_id = Reference {
            domain: DOMAIN.into(),
            id: id.clone(),
            request_id: String::new(),
            target: String::new(),
            digest: String::new(),
        };
        let by_request = Reference {
            id: String::new(),
            request_id: request_id.clone(),
            ..by_id.clone()
        };
        for reference in [&by_id, &by_request] {
            let receipt = read(&root.0, reference).unwrap().unwrap();
            assert_eq!(receipt.state, State::Unknown);
            assert_eq!(receipt.reference(reference).id, id);
            assert_eq!(receipt.reference(reference).request_id, request_id);
            assert!(
                !to_raw_value(&receipt)
                    .unwrap()
                    .get()
                    .contains("fixture-secret")
            );
        }
        assert_eq!(fs::read(&path).unwrap(), original);

        record["state"] = json!("succeeded");
        record["result"] = json!({"id":"db-fixture","action":"create","engine":"Redis","name":"cache","containerId":"fixture","version":"7"});
        let settled = write(&record);
        assert_eq!(
            read(&root.0, &by_id).unwrap().unwrap().state,
            State::Succeeded
        );
        assert_eq!(fs::read(&path).unwrap(), settled);
        assert!(
            read(
                &root.0,
                &Reference {
                    request_id: "b".repeat(64),
                    ..by_id.clone()
                }
            )
            .is_err()
        );
        record["result"]["id"] = json!("wrong");
        write(&record);
        assert!(read(&root.0, &by_request).is_err());
        record["result"]["id"] = json!("db-fixture");
        record["digest"] = json!("0".repeat(64));
        write(&record);
        assert!(read(&root.0, &by_request).is_err());
        record["digest"] = json!(digest);
        write(&record);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read(&root.0, &by_id).is_err());
    }
}
