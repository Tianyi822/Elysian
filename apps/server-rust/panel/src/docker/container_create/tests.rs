use super::{input, mounts::Mount};
use crate::docker::Error;
use serde_json::json;
use std::{fs, os::unix::fs::symlink, path::PathBuf};

#[test]
fn command_uses_literal_arguments_and_preserves_empty_words() {
    let source = r#"prog a"中 b" 'c\ d' "" \$literal d\ e trailing\"#;
    assert_eq!(
        input::argv(source).unwrap(),
        [
            "prog",
            "a中 b",
            "c\\ d",
            "",
            "$literal",
            "d e",
            "trailing\\"
        ]
    );
    for source in ["a\nb", "'unfinished", "\"unfinished\\"] {
        assert!(input::argv(source).is_err());
    }
}

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn mount_creates_missing_descendants_handles_shared_parents_and_rechecks_before_use() {
    let fixture = Fixture(
        fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!(
                "ely-mount-{}",
                crate::random_id::uuid_v4().unwrap()
            )),
    );
    fs::create_dir(&fixture.0).unwrap();
    let root = fixture.0.join("root");
    let outside = fixture.0.join("outside");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::create_dir(root.join("existing")).unwrap();
    let plan = |path: &str| {
        let source = root.join(path);
        Mount::plan(
            input::Volume {
                host: source.to_str().unwrap(),
                target: "/data".into(),
            },
            root.to_str().unwrap(),
        )
    };
    let one = plan("existing/nested/one").unwrap();
    let two = plan("existing/nested/two").unwrap();
    one.prepare().unwrap();
    two.prepare().unwrap();
    assert!(root.join("existing/nested/one").is_dir());
    assert!(root.join("existing/nested/two").is_dir());
    let stale = plan("existing/nested/three").unwrap();
    fs::rename(root.join("existing"), root.join("original")).unwrap();
    symlink(&outside, root.join("existing")).unwrap();
    assert!(stale.prepare().is_err());
    assert!(!outside.join("nested/three").exists());
    assert_eq!(
        plan("existing/file")
            .err()
            .as_ref()
            .map(Error::to_string)
            .as_deref(),
        Some("挂载路径超出允许范围")
    );
    symlink(root.join("original"), root.join("alias")).unwrap();
    assert!(plan("alias/nested/one").unwrap().prepare().is_ok());
}

#[test]
fn request_validation_uses_frozen_null_and_number_rules() {
    let good = json!({"imageId":"abc","ports":null,"env":[{"key":"EMPTY","value":null}],
        "volumes":null, "restartPolicy":null, "command":false});
    let parsed = input::Input::parse(&good).unwrap();
    assert!(parsed.ports.is_empty());
    assert_eq!(parsed.env, ["EMPTY="]);
    assert_eq!(parsed.restart, "no");
    assert!(parsed.command.is_empty());
    let good = json!({"imageId":"abc","ports":[{"containerPort":80.0,"hostPort":8080.0,"protocol":false}]});
    assert_eq!(input::Input::parse(&good).unwrap().ports[0].protocol, "tcp");
    let bad = json!({"imageId":"abc","env":[{"key":"MISSING"}]});
    assert_eq!(
        input::Input::parse(&bad).err().unwrap().to_string(),
        "env[0].value 无效"
    );
}

#[test]
fn live_firewall_confirmation_uses_engine_network_settings_and_keeps_address_families() {
    let id = "a".repeat(64);
    let mut inspect = json!({"Id":id,"HostConfig":{"PortBindings":{
        "80/tcp":[{"HostPort":"8090","HostIp":"0.0.0.0"}]
    }}});
    assert!(super::published_ports::inspect(&id, &inspect, false).is_err());
    inspect["NetworkSettings"] = json!({"Ports":{"81/tcp":null,"80/tcp":[
        {"HostPort":"8080","HostIp":"0.0.0.0"},{"HostPort":"8080","HostIp":"::"}
    ]}});
    let ports = super::published_ports::inspect(&id, &inspect, false).unwrap();
    assert_eq!(
        ports
            .iter()
            .map(|port| (port.host_port, port.host_ip.as_str()))
            .collect::<Vec<_>>(),
        [(8080, "0.0.0.0"), (8080, "::")]
    );
    inspect["NetworkSettings"]["Ports"]["80/tcp"][1]["HostPort"] = json!("0");
    assert!(super::published_ports::inspect(&id, &inspect, false).is_err());
}
