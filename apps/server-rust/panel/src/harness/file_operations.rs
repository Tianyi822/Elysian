use super::{
    dispatch::bound_access_digest,
    state::{
        chat::{RevisionRef, encode},
        tool_execution::{Access, FileChange, FileContent, Operation},
    },
};
use crate::{files::RootGrant, tools::digest};
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use std::{
    io,
    path::{Component, Path, PathBuf},
};

#[derive(PartialEq, Eq)]
pub struct FileRequest {
    pub(crate) path: String,
    pub(crate) writable: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct FileIdentity {
    pub(crate) path: String,
    pub(crate) writable: bool,
    pub(crate) device: u64,
    pub(crate) inode: u64,
}

impl FileIdentity {
    pub(crate) fn from_grant(grant: &RootGrant) -> Self {
        let (path, writable, device, inode) = grant.identity();
        Self {
            path: path.into(),
            writable,
            device,
            inode,
        }
    }

    pub(crate) fn matches(&self, request: &FileRequest) -> bool {
        self.path == request.path && self.writable == request.writable && self.inode != 0
    }

    pub(crate) fn grant(&self) -> kardia::Result<RootGrant> {
        RootGrant::from_persisted(self.path.clone(), self.writable, self.device, self.inode)
    }
}

#[derive(Deserialize, PartialEq, Serialize)]
pub(crate) struct Directory {
    pub(crate) path: String,
    pub(crate) access: String,
}

#[derive(Deserialize)]
pub(crate) struct ConfiguredGrant {
    pub id: String,
    pub revision: i64,
    pub enabled: bool,
    directories: Option<Vec<Directory>>,
}

impl ConfiguredGrant {
    pub(crate) fn matches(&self, reference: &RevisionRef) -> bool {
        self.enabled
            && !self.id.is_empty()
            && self.revision > 0
            && self.id == reference.id
            && self.revision == reference.revision
            && self
                .directories
                .as_deref()
                .unwrap_or_default()
                .iter()
                .all(|directory| {
                    directory.path.starts_with('/')
                        && !directory.path.contains('\0')
                        && joined(&directory.path, "") == directory.path
                        && matches!(directory.access.as_str(), "ro" | "rw")
                })
    }

    pub(crate) fn covers(&self, path: &str, write: bool) -> bool {
        self.directories
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|directory| {
                (!write || directory.access == "rw") && Path::new(path).starts_with(&directory.path)
            })
    }
}

impl From<&FileIdentity> for Directory {
    fn from(root: &FileIdentity) -> Self {
        Self {
            path: root.path.clone(),
            access: if root.writable { "rw" } else { "ro" }.into(),
        }
    }
}

// Field order follows Go's Capability.MarshalJSON for the six host file descriptors.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Capability {
    name: String,
    description: String,
    parameters: Box<RawValue>,
    source: String,
    #[serde(rename = "ref")]
    reference: RevisionRef,
    catalog_digest: String,
    read_only: bool,
    metadata: Box<RawValue>,
}

pub(crate) fn access_digest(operation: &Operation, access: &Access) -> kardia::Result<String> {
    let root = operation
        .file_root
        .as_ref()
        .ok_or("操作缺少已固定的文件根目录")?;
    let capability: Capability =
        serde_json::from_str(operation.capability.get()).map_err(|error| error.to_string())?;
    let capability = to_raw_value(&capability).map_err(|error| error.to_string())?;
    let root = to_raw_value(root).map_err(|error| error.to_string())?;
    bound_access_digest(
        &operation.id,
        &operation.run_id,
        &operation.arguments_json,
        &operation.snapshot_digest,
        &capability,
        operation.execution.as_deref(),
        Some(&root),
        access,
    )
}

pub(crate) fn freeze_access(
    operation: &mut Operation,
    root: FileIdentity,
    session_allowed: bool,
) -> io::Result<()> {
    let empty = || RawValue::from_string("[]".into()).ok();
    let mut access = Access {
        revision: 1,
        digest: String::new(),
        scope_key: String::new(),
        kind: "file".into(),
        directories: Some(to_raw_value(&[Directory::from(&root)])?),
        network: empty(),
        private_cidrs: empty(),
        resources: empty(),
        runtime: None,
        session_allowed,
        reason: String::new(),
    };
    let capability: Capability = serde_json::from_str(operation.capability.get())?;
    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct Scope<'a> {
        profile: Option<()>,
        tool: &'a str,
        #[serde(rename = "Ref")]
        reference: &'a RevisionRef,
        catalog: &'a str,
        arguments: &'static str,
        access: Access,
        file_root: &'a FileIdentity,
    }
    access.scope_key = digest(
        encode(&Scope {
            profile: None,
            tool: &capability.name,
            reference: &capability.reference,
            catalog: &capability.catalog_digest,
            arguments: "",
            access: Access {
                revision: 0,
                ..access.clone()
            },
            file_root: &root,
        })?
        .as_bytes(),
    );
    operation.file_root = Some(root);
    access.digest = access_digest(operation, &access).map_err(io::Error::other)?;
    operation.access = Some(access);
    Ok(())
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Arguments {
    pub(crate) root: String,
    pub(crate) path: String,
    pub(crate) target: String,
    pub(crate) expected: String,
    pub(crate) content: String,
}

impl Arguments {
    pub(crate) fn scoped(&self, grants: &[ConfiguredGrant], write: bool) -> bool {
        self.within_root()
            && [
                &self.root,
                &joined(&self.root, &self.path),
                &joined(&self.root, &self.target),
            ]
            .into_iter()
            .all(|path| grants.iter().any(|grant| grant.covers(path, write)))
    }

    pub(crate) fn within_root(&self) -> bool {
        let root = Path::new(&self.root);
        root.is_absolute()
            && [&self.path, &self.target].into_iter().all(|path| {
                !Path::new(path).is_absolute()
                    && Path::new(&joined(&self.root, path)).starts_with(root)
            })
    }

    pub(crate) fn preview(&self, tool: &str, known: Option<&str>) -> Vec<FileChange> {
        let before = (self.expected != "missing").then(|| {
            known
                .map(|body| FileContent::from_bytes(body.as_bytes()))
                .unwrap_or_else(|| FileContent {
                    bytes: None,
                    digest: self.expected.clone(),
                    text: None,
                })
        });
        let path = || joined(&self.root, &self.path);
        let target = || joined(&self.root, &self.target);
        match tool {
            "file_write" => vec![FileChange::new(
                path(),
                before,
                Some(FileContent::from_bytes(self.content.as_bytes())),
            )],
            "file_delete" => vec![FileChange::new(path(), before, None)],
            "file_copy" => vec![FileChange::new(target(), None, before)],
            "file_move" => vec![
                FileChange::new(path(), before.clone(), None),
                FileChange::new(target(), None, before),
            ],
            _ => Vec::new(),
        }
    }
}

fn joined(root: &str, path: &str) -> String {
    let mut cleaned = PathBuf::from("/");
    for component in Path::new(root)
        .components()
        .chain(Path::new(path).components())
    {
        match component {
            Component::ParentDir => {
                cleaned.pop();
            }
            Component::Normal(part) => cleaned.push(part),
            _ => {}
        }
    }
    cleaned.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::{Arguments, ConfiguredGrant};
    use crate::harness::state::chat::RevisionRef;

    #[test]
    fn only_relative_paths_inside_the_granted_root_are_admissible() {
        let mut args = Arguments {
            root: "/srv/project".into(),
            ..Default::default()
        };
        for path in ["", ".", "dir/file"] {
            args.path = path.into();
            assert!(args.within_root(), "{path}");
        }
        for path in [
            "/srv/project/file",
            "../other/file",
            "../project-other/file",
        ] {
            args.target = path.into();
            assert!(!args.within_root(), "{path}");
        }
    }

    #[test]
    fn configured_scope_requires_an_enabled_exact_revision_and_write_access() {
        let grant: ConfiguredGrant = serde_json::from_str(
            r#"{
            "id":"grant-a","revision":1,"enabled":true,
            "directories":[{"path":"/srv/project","access":"ro"}]
        }"#,
        )
        .unwrap();
        let mut reference = RevisionRef {
            id: "grant-a".into(),
            revision: 1,
            ..Default::default()
        };
        assert!(grant.matches(&reference));
        reference.revision = 2;
        assert!(!grant.matches(&reference));
        let grants = [grant];
        let mut args = Arguments {
            root: "/srv/project/subdir".into(),
            path: "file.txt".into(),
            ..Default::default()
        };
        assert!(args.scoped(&grants, false));
        assert!(!args.scoped(&grants, true));
        args.root = "/srv/project-other".into();
        assert!(!args.scoped(&grants, false));
    }
}
