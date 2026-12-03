mod disk;
mod validation;

use elysian_execution::network::{Endpoint, Scope};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{collections::BTreeMap, path::Path};

pub(crate) use disk::Store;

pub(crate) type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Error {
    pub status: u16,
    pub code: &'static str,
    pub message: &'static str,
}

impl Error {
    const fn new(status: u16, code: &'static str, message: &'static str) -> Self {
        Self {
            status,
            code,
            message,
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Document {
    schema: u8,
    profiles: Vec<Profile>,
    grants: Vec<Grant>,
}

#[derive(Default)]
pub(crate) struct Selection {
    pub(crate) profiles: Vec<Profile>,
    pub(crate) grants: Vec<Grant>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Profile {
    #[serde(flatten)]
    identity: Identity,
    #[serde(flatten)]
    input: ProfileInput,
}

impl Profile {
    pub(crate) fn enabled(&self) -> bool {
        self.input.enabled
    }

    pub(crate) fn interpreter(&self) -> &str {
        &self.input.runtime
    }

    pub(crate) fn command(&self) -> &[String] {
        &self.input.command
    }

    pub(crate) fn limits(&self) -> elysian_execution::engine::Profile {
        elysian_execution::engine::Profile {
            image: self.input.image.clone(),
            platform: None,
            timeout: std::time::Duration::from_secs(self.input.timeout_seconds as u64),
            cpu_millis: self.input.cpu_millis as u32,
            memory_bytes: self.input.memory_bytes as u64,
            pids: self.input.pids as u32,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct ProfileInput {
    enabled: bool,
    name: String,
    image: String,
    runtime: String,
    #[serde(deserialize_with = "array")]
    command: Vec<String>,
    timeout_seconds: i64,
    cpu_millis: i64,
    memory_bytes: i64,
    pids: i64,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Grant {
    #[serde(flatten)]
    identity: Identity,
    #[serde(flatten)]
    input: GrantInput,
}

impl Grant {
    pub(crate) fn key(&self) -> (&str, i64) {
        self.identity.key()
    }

    pub(crate) fn enabled(&self) -> bool {
        self.input.enabled
    }

    pub(crate) fn serialize_execution<S: serde::Serializer>(
        grant: &Option<Self>,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Frozen<'a> {
            id: &'a str,
            revision: i64,
            enabled: bool,
            name: &'a str,
            directories: Option<&'a [Directory]>,
            network: Option<&'a [Endpoint]>,
            private_cidrs: Option<&'a [String]>,
            #[serde(skip_serializing_if = "<[Resource]>::is_empty")]
            resources: &'a [Resource],
            created_at: &'a str,
        }
        grant
            .as_ref()
            .map(|grant| Frozen {
                id: &grant.identity.id,
                revision: grant.identity.revision,
                enabled: grant.input.enabled,
                name: &grant.input.name,
                directories: (!grant.input.directories.is_empty())
                    .then_some(grant.input.directories.as_slice()),
                network: (!grant.input.network.is_empty())
                    .then_some(grant.input.network.as_slice()),
                private_cidrs: (!grant.input.private_cidrs.is_empty())
                    .then_some(grant.input.private_cidrs.as_slice()),
                resources: &grant.input.resources,
                created_at: &grant.identity.created_at,
            })
            .serialize(serializer)
    }

    pub(crate) fn has_network(&self) -> bool {
        !self.input.network.is_empty()
    }

    pub(crate) fn directories(&self) -> Result<Vec<elysian_execution::engine::DirectoryGrant>> {
        use elysian_execution::engine::{DirectoryAccess, DirectoryGrant};
        self.input
            .directories
            .iter()
            .map(|directory| {
                let access = match directory.access.as_str() {
                    "ro" => DirectoryAccess::Ro,
                    "rw" => DirectoryAccess::Rw,
                    _ => {
                        return Err(Error::new(
                            400,
                            "execution_invalid_directory",
                            "目录授权只能指定只读或读写",
                        ));
                    }
                };
                Ok(DirectoryGrant {
                    path: directory.path.clone(),
                    access,
                })
            })
            .collect()
    }

    pub(crate) fn network(&self) -> Result<Scope> {
        Scope::new(self.input.network.clone(), self.input.private_cidrs.clone())
            .map_err(|error| Error::new(400, error.code(), error.message()))
    }

    fn probe_access(
        &self,
        latest: &Self,
    ) -> Result<(Vec<elysian_execution::engine::DirectoryGrant>, Scope)> {
        if !self.input.enabled || !latest.input.enabled {
            return Err(Error::new(
                403,
                "execution-grant-disabled",
                "执行授权已停用",
            ));
        }
        Ok((self.directories()?, self.network()?))
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct GrantInput {
    enabled: bool,
    name: String,
    #[serde(deserialize_with = "array")]
    directories: Vec<Directory>,
    #[serde(deserialize_with = "array")]
    network: Vec<Endpoint>,
    #[serde(deserialize_with = "array")]
    private_cidrs: Vec<String>,
    #[serde(deserialize_with = "array", skip_serializing_if = "Vec::is_empty")]
    resources: Vec<Resource>,
}

fn array<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<T>, D::Error> {
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Directory {
    path: String,
    access: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Resource {
    domain: String,
    id: String,
    access: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Identity {
    id: String,
    revision: i64,
    created_at: String,
}

impl Identity {
    pub(crate) fn key(&self) -> (&str, i64) {
        (&self.id, self.revision)
    }
}

pub(crate) trait Record: Clone + Serialize + Send + 'static {
    type Input: DeserializeOwned + Send;
    const PREFIX: &'static str;
    const CREATE_ID: &'static str;
    const UPDATE_ID: &'static str;
    const INPUT_FIELDS: &'static [&'static str];
    const NOT_FOUND: Error;
    const REVISION_NOT_FOUND: Error;
    const INVALID_DOCUMENT: Error;

    fn rows(document: &mut Document) -> &mut Vec<Self>;
    fn identity(&self) -> &Identity;
    fn identity_mut(&mut self) -> &mut Identity;
    fn from_input(input: Self::Input, mount_root: &Path) -> Result<Self>;
    fn set_enabled(&mut self, enabled: bool, mount_root: &Path) -> Result<()>;
    fn validate(&self, mount_root: &Path) -> Result<()>;
}

impl Record for Profile {
    type Input = ProfileInput;
    const PREFIX: &'static str = "profile-";
    const CREATE_ID: &'static str = "新建执行配置不能指定编号";
    const UPDATE_ID: &'static str = "执行配置编号与路径不一致";
    const INPUT_FIELDS: &'static [&'static str] = &[
        "enabled",
        "name",
        "image",
        "runtime",
        "command",
        "timeoutSeconds",
        "cpuMillis",
        "memoryBytes",
        "pids",
    ];
    const NOT_FOUND: Error = Error::new(404, "execution_profile_not_found", "执行环境配置不存在");
    const REVISION_NOT_FOUND: Error = Error::new(
        404,
        "execution_profile_revision_not_found",
        "执行环境配置修订不存在",
    );
    const INVALID_DOCUMENT: Error = Error::new(
        503,
        "execution_config_invalid",
        "执行环境配置修订或字段无效",
    );

    fn rows(document: &mut Document) -> &mut Vec<Self> {
        &mut document.profiles
    }
    fn identity(&self) -> &Identity {
        &self.identity
    }
    fn identity_mut(&mut self) -> &mut Identity {
        &mut self.identity
    }

    fn from_input(mut input: Self::Input, _: &Path) -> Result<Self> {
        input.name = input.name.trim().into();
        input.apply_defaults();
        input.validate()?;
        Ok(Self {
            identity: Identity::default(),
            input,
        })
    }

    fn set_enabled(&mut self, enabled: bool, _: &Path) -> Result<()> {
        self.input.enabled = enabled;
        Ok(())
    }

    fn validate(&self, _: &Path) -> Result<()> {
        self.input.validate()
    }
}

impl Record for Grant {
    type Input = GrantInput;
    const PREFIX: &'static str = "grant-";
    const CREATE_ID: &'static str = "新建执行授权不能指定编号";
    const UPDATE_ID: &'static str = "执行授权编号与路径不一致";
    const INPUT_FIELDS: &'static [&'static str] = &[
        "enabled",
        "name",
        "directories",
        "network",
        "privateCidrs",
        "resources",
    ];
    const NOT_FOUND: Error = Error::new(404, "execution_grant_not_found", "执行授权不存在");
    const REVISION_NOT_FOUND: Error = Error::new(
        404,
        "execution_grant_revision_not_found",
        "执行授权修订不存在",
    );
    const INVALID_DOCUMENT: Error = Error::new(
        503,
        "execution_config_invalid",
        "执行授权配置修订或字段无效",
    );

    fn rows(document: &mut Document) -> &mut Vec<Self> {
        &mut document.grants
    }
    fn identity(&self) -> &Identity {
        &self.identity
    }
    fn identity_mut(&mut self) -> &mut Identity {
        &mut self.identity
    }

    fn from_input(mut input: Self::Input, mount_root: &Path) -> Result<Self> {
        input.name = input.name.trim().into();
        for endpoint in &mut input.network {
            endpoint.host = endpoint.host.to_lowercase();
        }
        input.validate_current(mount_root)?;
        Ok(Self {
            identity: Identity::default(),
            input,
        })
    }

    fn set_enabled(&mut self, enabled: bool, mount_root: &Path) -> Result<()> {
        if enabled {
            self.input.validate_current(mount_root)?;
        }
        self.input.enabled = enabled;
        Ok(())
    }

    fn validate(&self, mount_root: &Path) -> Result<()> {
        self.input.validate(mount_root)
    }
}

fn latest<R: Record>(rows: &[R]) -> Vec<R> {
    rows.iter()
        .map(|row| (&row.identity().id, row))
        .collect::<BTreeMap<_, _>>()
        .into_values()
        .cloned()
        .collect()
}

fn find<R: Record>(rows: &[R], id: &str, revision: i64) -> Result<R> {
    let mut matches = rows.iter().rev().filter(|row| row.identity().id == id);
    let latest = matches.next().ok_or(R::NOT_FOUND)?;
    if revision == 0 || latest.identity().revision == revision {
        return Ok(latest.clone());
    }
    matches
        .find(|row| row.identity().revision == revision)
        .cloned()
        .ok_or(R::REVISION_NOT_FOUND)
}

fn verify<R: Record>(rows: &[R], mount_root: &Path) -> Result<()> {
    let mut revisions = BTreeMap::new();
    for row in rows {
        let identity = row.identity();
        let previous = revisions.entry(&identity.id).or_insert(0_i64);
        let valid_id = identity.id.strip_prefix(R::PREFIX).is_some_and(|hex| {
            hex.len() == 32
                && hex
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        });
        if !valid_id
            || previous.checked_add(1) != Some(identity.revision)
            || row.validate(mount_root).is_err()
        {
            return Err(R::INVALID_DOCUMENT);
        }
        *previous = identity.revision;
    }
    Ok(())
}
