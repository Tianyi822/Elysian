use super::*;
use crate::http::{
    Entry, Ingress,
    agent::{Agent, route},
};
use axum::body::{Body, to_bytes};
use std::{
    fs,
    io::{Cursor, Write},
    path::PathBuf,
    time::Duration,
};

const SKILL: &str = "---\nname: fixture-skill\ndescription: 仅用于导入测试\nmetadata:\n  rev: 01\n---\n\nRead the fixture.\n";
const GO_DIGEST: &str = "9815f7d4460de013c1d666441f9aacfa5ef3e4f9f0ecfbba97b6d02c36bc612c";

struct Fixture {
    root: PathBuf,
    store: Arc<Store>,
}

impl Fixture {
    fn open() -> Self {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(crate::random_id::uuid_v4().unwrap());
        fs::create_dir(&root).unwrap();
        let store =
            Arc::new(Store::open(&root.join("skills.json"), &root.join("packages-data")).unwrap());
        Self { root, store }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        content_type: &str,
        body: Vec<u8>,
    ) -> (StatusCode, Value) {
        let req = Request::builder()
            .uri(path)
            .method(method)
            .header(header::HOST, "127.0.0.1:48100")
            .header(header::ORIGIN, "http://127.0.0.1:48100")
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from(body))
            .unwrap();
        let response = route(
            Agent {
                skills: Some(self.store.clone()),
                ..Default::default()
            },
            req,
            path.split('?').next().unwrap(),
            Ingress {
                entry: Entry::Public,
                frontend_port: 48100,
            },
            None,
        )
        .await;
        let status = response.status();
        let location = response.headers().get(header::LOCATION).cloned();
        let body = serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
            .unwrap();
        if let Some(location) = location {
            let task: &Value = &body;
            assert_eq!(
                location.to_str().unwrap(),
                format!("/api/agent/skills/imports/{}", task["id"].as_str().unwrap())
            );
        }
        (status, body)
    }

    async fn json(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        self.request(
            method,
            path,
            "application/json",
            serde_json::to_vec(&body).unwrap(),
        )
        .await
    }

    async fn finish(&self, task: &Value) -> Value {
        let path = format!("/skills/imports/{}", task["id"].as_str().unwrap());
        tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                let (status, task) = self.json(Method::GET, &path, Value::Null).await;
                assert_eq!(status, StatusCode::OK, "{task}");
                if !matches!(task["state"].as_str().unwrap(), "queued" | "running") {
                    return task;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in files {
        writer
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn multipart_body(request: &str, archive: &[u8], extra: bool) -> Vec<u8> {
    let metadata = json!({"requestId":request,"source":{"kind":"zip"},"enabled":true});
    let mut body = format!("--fixture\r\nContent-Disposition: form-data; name=\"metadata\"\r\n\r\n{metadata}\r\n--fixture\r\nContent-Disposition: form-data; name=\"archive\"; filename=\"skill.zip\"\r\nContent-Type: application/zip\r\n\r\n").into_bytes();
    body.extend(archive);
    if extra {
        body.extend(
            b"\r\n--fixture\r\nContent-Disposition: form-data; name=\"trailing\"\r\n\r\nextra",
        );
    }
    body.extend(b"\r\n--fixture--\r\n");
    body
}

#[tokio::test]
async fn skill_routes_import_both_sources_and_keep_immutable_revisions() {
    let fixture = Fixture::open();
    let source = fixture.root.join("source");
    fs::create_dir_all(source.join("notes")).unwrap();
    fs::write(source.join("SKILL.md"), SKILL).unwrap();
    fs::write(source.join("notes/bin"), b"binary\0").unwrap();
    let input = json!({"requestId":"directory-1","source":{"kind":"directory","path":source},"enabled":true});
    let (status, task) = fixture
        .json(Method::POST, "/skills/imports", input.clone())
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{task}");
    let task = fixture.finish(&task).await;
    assert_eq!(task["state"], "succeeded", "{task}");
    let (status, repeated) = fixture
        .json(Method::POST, "/skills/imports", input.clone())
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(task, repeated);
    let mut changed = input;
    changed["enabled"] = false.into();
    let (status, conflict) = fixture.json(Method::POST, "/skills/imports", changed).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["code"], "request-conflict");
    let path = format!("/skills/{}", task["skillId"].as_str().unwrap());
    let (_, revision) = fixture.json(Method::GET, &path, Value::Null).await;
    assert_eq!(revision["manifest"]["metadata"]["rev"], "01");
    assert_eq!(revision["digest"], GO_DIGEST);
    let (_, modified) = fixture
        .json(
            Method::PUT,
            &path,
            json!({"expectedRevision":1,"enabled":false}),
        )
        .await;
    assert_eq!(modified["enabled"], false);
    assert_eq!(modified["revision"], 2);
    let (_, older) = fixture
        .json(Method::GET, &format!("{path}?revision=1"), Value::Null)
        .await;
    assert_eq!(older, revision);
    let (_, preview) = fixture
        .json(
            Method::GET,
            &format!("{path}/files?revision=1&path=SKILL.md"),
            Value::Null,
        )
        .await;
    assert_eq!(preview["content"], SKILL);
    let (_, preview) = fixture
        .json(
            Method::GET,
            &format!("{path}/files?revision=1&path=notes%2Fbin"),
            Value::Null,
        )
        .await;
    assert_eq!(preview["reason"], "binary");

    let zip = archive(&[("notes/bin", b"binary\0"), ("SKILL.md", SKILL.as_bytes())]);
    let (status, zip_task) = fixture
        .request(
            Method::POST,
            "/skills/imports",
            "multipart/form-data; boundary=fixture",
            multipart_body("zip-1", &zip, false),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{zip_task}");
    let zip_task = fixture.finish(&zip_task).await;
    assert_eq!(zip_task["state"], "succeeded", "{zip_task}");
    let (_, skill) = fixture
        .json(
            Method::GET,
            &format!("/skills/{}", zip_task["skillId"].as_str().unwrap()),
            Value::Null,
        )
        .await;
    assert_eq!(skill["digest"], revision["digest"]);
    let (_, page) = fixture
        .json(Method::GET, "/skills/imports?limit=1", Value::Null)
        .await;
    assert_eq!(page["items"][0]["id"], zip_task["id"]);
    assert_eq!(page["nextCursor"], "1");

    let config = fixture.root.join("skills.json");
    let root = fixture.root.join("packages-data");
    assert!(matches!(Store::open(&config, &root), Err(error) if error.code == "skill-store-busy"));
    fixture.store.close().await;
    let reopened = Store::open(&config, &root).unwrap();
    assert_eq!(
        serde_json::to_value(reopened.list().unwrap())
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(
        fs::read_dir(root.join(".staging"))
            .unwrap()
            .next()
            .is_none()
    );
}

#[tokio::test]
async fn rejects_extra_multipart_parts_and_zip_paths_without_publishing_skills() {
    let fixture = Fixture::open();
    let path = "/skills/imports";
    let media = "multipart/form-data; boundary=fixture";
    let good = archive(&[("SKILL.md", SKILL.as_bytes())]);
    let (status, reply) = fixture
        .request(
            Method::POST,
            path,
            media,
            multipart_body("extra", &good, true),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(reply["code"], "invalid-upload");
    let invalid = archive(&[("../outside", b"invalid"), ("SKILL.md", SKILL.as_bytes())]);
    let (status, task) = fixture
        .request(
            Method::POST,
            path,
            media,
            multipart_body("unsafe-zip", &invalid, false),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let task = fixture.finish(&task).await;
    assert_eq!(task["state"], "failed", "{task}");
    assert_eq!(task["error"]["code"], "invalid-path");
    let mut duplicate = archive(&[
        ("OTHER.md", b"second entry"),
        ("SKILL.md", SKILL.as_bytes()),
    ]);
    // ZipWriter rejects duplicate names, so rename the entry in both ZIP headers.
    let matches: Vec<_> = duplicate
        .windows(8)
        .enumerate()
        .filter_map(|(index, name)| (name == b"OTHER.md").then_some(index))
        .collect();
    assert_eq!(matches.len(), 2);
    for index in matches {
        duplicate[index..index + 8].copy_from_slice(b"SKILL.md");
    }
    let (status, repeated) = fixture
        .request(
            Method::POST,
            path,
            media,
            multipart_body("duplicate-file-names", &duplicate, false),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let repeated = fixture.finish(&repeated).await;
    assert_eq!(repeated["error"]["code"], "duplicate-file");
    let (_, skills) = fixture.json(Method::GET, "/skills", Value::Null).await;
    assert_eq!(skills, json!([]));
    let (status, deleted) = fixture
        .json(
            Method::DELETE,
            &format!("{path}/{}", task["id"].as_str().unwrap()),
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deleted, task);
    fixture.store.close().await;
    assert!(
        fs::read_dir(fixture.root.join("packages-data/.staging"))
            .unwrap()
            .next()
            .is_none()
    );
}

#[tokio::test]
async fn frozen_go_skill_configuration_recovers_inflight_import_and_replays_existing_receipt() {
    let mut fixture = Fixture::open();
    fixture.store.close().await;
    let config = fixture.root.join("skills.json");
    let packages = fixture.root.join("packages-data");
    fs::write(
        &config,
        include_bytes!("../../../../../compat/skills-store.json"),
    )
    .unwrap();
    let staged = packages.join(".staging/import-00000000000000000000000000000002");
    fs::create_dir(&staged).unwrap();
    fixture.store = Arc::new(Store::open(&config, &packages).unwrap());
    assert!(!staged.exists());
    let (_, imports) = fixture
        .json(Method::GET, "/skills/imports", Value::Null)
        .await;
    assert_eq!(imports["items"][0]["state"], "interrupted");
    assert_eq!(imports["items"][0]["error"]["code"], "import-interrupted");
    assert_eq!(imports["items"][1]["state"], "succeeded");
    let (status, old) = fixture.json(Method::POST, "/skills/imports",
        json!({"requestId":"go-skill-1","source":{"kind":"directory","path":"/fixture/source"},"enabled":true})).await;
    assert_eq!(status, StatusCode::OK, "{old}");
    assert_eq!(old, imports["items"][1]);
    let (status, cancelled) = fixture
        .json(
            Method::POST,
            "/skills/imports/import-00000000000000000000000000000002/cancel",
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cancelled, imports["items"][0]);
    let (_, skills) = fixture.json(Method::GET, "/skills", Value::Null).await;
    assert_eq!(skills[0]["digest"], GO_DIGEST);
    fixture.store.close().await;
}
