use super::{super::Error, *};
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::PathBuf,
};
use tar::{Archive, Builder, EntryType, Header};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().canonicalize().unwrap();
        let dir = root.join(crate::random_id::uuid_v4().unwrap());
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn store(&self) -> Store {
        Store::new(self.0.join("workspace"))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tar(entries: &[(EntryType, &str, &[u8])]) -> Vec<u8> {
    let mut archive = Builder::new(Vec::new());
    for &(kind, path, body) in entries {
        let mut header = Header::new_gnu();
        header.set_entry_type(kind);
        header.set_mode(0o600);
        header.set_size(body.len() as u64);
        if kind.is_symlink() {
            header.set_link_name("outside").unwrap();
        }
        archive.append_data(&mut header, path, body).unwrap();
    }
    archive.into_inner().unwrap()
}

#[test]
fn container_archive_preserves_contents_and_replaces_removed_paths() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let cancel = CancellationToken::new();
    let base = store
        .prepare(
            "task",
            None,
            super::super::Change::Write("removed", &mut &b"old"[..]),
            &cancel,
        )
        .unwrap();
    let mut exported = Archive::new(store.export(Some(&base), &cancel).unwrap());
    let mut items = exported.entries().unwrap();
    let mut item = items.next().unwrap().unwrap();
    assert_eq!(item.path_bytes().as_ref(), b"removed");
    let mut body = Vec::new();
    item.read_to_end(&mut body).unwrap();
    assert_eq!(body, b"old");
    assert!(items.next().is_none());

    let name = format!("nested/{}/result", "x".repeat(240));
    let binary = b"utf8\0\xff";
    let bytes = tar(&[
        (EntryType::Directory, "nested/", b""),
        (EntryType::Regular, &name, binary),
    ]);
    let mut received = store.temporary(&cancel).unwrap();
    assert_eq!(received.metadata().unwrap().nlink(), 0);
    received.write_all(&bytes).unwrap();
    let version = store
        .prepare_import("task", Some(&base), &received, &cancel)
        .unwrap();
    assert_eq!(version.base_revision, base.revision);
    assert_eq!(version.file_count, 1);
    assert_eq!(version.bytes, binary.len() as u64);
    assert_eq!(
        store
            .read("task", Some(&version), &name, &cancel)
            .unwrap()
            .2,
        binary
    );
    assert!(
        store
            .read("task", Some(&version), "removed", &cancel)
            .is_err()
    );
    assert_eq!(
        store
            .read("task", Some(&base), "removed", &cancel)
            .unwrap()
            .2,
        b"old"
    );
    assert!(fs::read_dir(store.path()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".stage-")
    }));
}

#[test]
fn container_archive_rejects_unsafe_incomplete_and_ambiguous_results() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let cancel = CancellationToken::new();
    let file = (EntryType::Regular, "dir/file", &b"a"[..]);
    let mut truncated = tar(&[file]);
    truncated.truncate(truncated.len() - 512);
    let mut trailing = tar(&[file]);
    trailing.extend(tar(&[(EntryType::Regular, "trailing", b"x")]));
    for (archive, expected) in [
        (truncated, "workspace_invalid_archive"),
        (trailing, "workspace_invalid_archive"),
        (tar(&[file, file]), "workspace_duplicate_path"),
        (
            tar(&[(EntryType::Symlink, "link", b"")]),
            "workspace_unsafe_archive",
        ),
        (
            tar(&[(EntryType::Regular, super::super::MANIFEST, b"")]),
            "workspace_reserved_path",
        ),
        (
            tar(&[
                (EntryType::Regular, "dir", b"a"),
                (EntryType::Directory, "dir/child/", b""),
            ]),
            "workspace_path_conflict",
        ),
    ] {
        let mut input = store.temporary(&cancel).unwrap();
        input.write_all(&archive).unwrap();
        let error = store
            .prepare_import("task", None, &input, &cancel)
            .unwrap_err();
        assert_eq!(Error::storage(error).code, expected);
    }
    let mut empty = store.temporary(&cancel).unwrap();
    empty.write_all(&tar(&[])).unwrap();
    let version = store.prepare_import("task", None, &empty, &cancel).unwrap();
    assert_eq!(version.revision, 1);
    assert_eq!(version.file_count, 0);
}

#[tokio::test]
#[ignore = "requires local Docker, a pinned image and the Linux supervisor"]
async fn live_nonzero_script_stages_confirmed_workspace_changes() {
    let socket = std::env::var_os("ELYSIAN_TEST_EXECUTION_SOCKET")
        .map_or_else(|| PathBuf::from("/var/run/docker.sock"), PathBuf::from);
    let supervisor = PathBuf::from(std::env::var_os("ELYSIAN_TEST_EXECUTION_SUPERVISOR").unwrap());
    let image = std::env::var("ELYSIAN_TEST_EXECUTION_IMAGE").unwrap();
    let fixture = Fixture::new();
    let engine = Engine::new(socket, supervisor).unwrap();
    let runtime = engine.resolve_mcp_runtime(&image).await.unwrap();
    assert!(!runtime.requires_download);
    let store = fixture.store();
    let cancel = CancellationToken::new();
    let base = store
        .prepare(
            "task",
            None,
            super::super::Change::Write("input", &mut &b"before"[..]),
            &cancel,
        )
        .unwrap();
    let mut skill = store.temporary(&cancel).unwrap();
    skill
        .write_all(&tar(&[(
            EntryType::Regular,
            "scripts/run.sh",
            b"cat input; printf diagnostic >&2; mv input output; exit 7\n",
        )]))
        .unwrap();
    std::io::Seek::rewind(&mut skill).unwrap();
    let completion = store
        .run_script(
            &engine,
            Invocation {
                identity: crate::random_id::uuid_v4().unwrap(),
                task: "task".into(),
                base: Some(base.clone()),
                profile: runtime.limits(),
                command: ["/bin/sh", "/bundle/skill/scripts/run.sh"]
                    .map(String::from)
                    .to_vec(),
                skill: Some(skill),
                directories: Vec::new(),
                network: Default::default(),
            },
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(completion.receipt.stdout, "before");
    assert_eq!(completion.receipt.stderr, "diagnostic");
    assert_eq!(completion.receipt.exit_code, 7);
    assert!(completion.receipt.workspace_bytes >= 1024);
    assert_eq!(completion.version.base_revision, base.revision);
    assert_eq!(completion.version.file_count, 1);
    assert_eq!(
        store
            .read("task", Some(&completion.version), "output", &cancel)
            .unwrap()
            .2,
        b"before"
    );
    assert!(
        store
            .read("task", Some(&completion.version), "input", &cancel)
            .is_err()
    );
}
