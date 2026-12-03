use super::{
    Capabilities, DiscoveryInput, Problem, Profile, ProfileInput, ResolvedProfile, Service,
    ServiceInput, ServiceModel, ServiceRef, base_url, clean_text, invalid, valid_id, validate,
};
use crate::atomic_file::{ReplaceError, replace};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, OpenOptions, Permissions},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

const MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
struct Record {
    #[serde(flatten)]
    profile: Profile,
    #[serde(default)]
    credential: String,
    #[serde(default, skip_serializing_if = "super::is_false")]
    removed: bool,
}

#[derive(Deserialize, Serialize)]
struct Document<T> {
    version: i64,
    profiles: T,
}

#[derive(Clone)]
pub struct Store {
    path: Arc<PathBuf>,
    records: Arc<RwLock<Vec<Record>>>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, Problem> {
        if !path.is_absolute() {
            return Err(Problem::new(
                400,
                "invalid-profile-path",
                "模型配置必须使用绝对路径",
            ));
        }
        let dir = path.parent().ok_or_else(storage_error)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(dir)
            .map_err(|_| storage_error())?;
        let records = read_records(path)?;
        Ok(Self {
            path: Arc::new(path.into()),
            records: Arc::new(RwLock::new(records)),
        })
    }

    pub fn profiles(&self) -> Result<Vec<Profile>, Problem> {
        let records = self.records.read().map_err(|_| storage_error())?;
        let mut profiles: Vec<_> = latest(&records)
            .into_values()
            .filter(|record| !record.removed)
            .map(|record| record.profile.clone())
            .collect();
        profiles.sort_by(compare_profiles);
        Ok(profiles)
    }

    pub(crate) fn available(&self) -> Result<bool, Problem> {
        let records = self.records.read().map_err(|_| storage_error())?;
        let current = latest(&records);
        Ok(records.iter().any(|record| {
            let profile = &record.profile;
            profile.active
                && profile.capabilities.text
                && profile.capabilities.tools
                && current[profile.id.as_str()].profile.active
        }))
    }

    pub fn services(&self) -> Result<Vec<Service>, Problem> {
        let records = self.records.read().map_err(|_| storage_error())?;
        let mut services: Vec<_> = groups(&records)
            .into_values()
            .map(|group| {
                let mut service = project_service(&group);
                service
                    .models
                    .sort_by(|a, b| compare_profiles(&a.profile, &b.profile));
                service
            })
            .collect();
        services.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
        Ok(services)
    }

    pub fn create_profile(&self, input: ProfileInput) -> Result<Profile, Problem> {
        let resolved = ResolvedProfile::from_input(input, "")?;
        let record = record(resolved, new_id("model-")?, 1);
        let public = record.profile.clone();
        let mut records = self.records.write().map_err(|_| storage_error())?;
        self.append(&mut records, [record])?;
        Ok(public)
    }

    pub fn update_profile(
        &self,
        id: &str,
        revision: i64,
        input: ProfileInput,
    ) -> Result<Profile, Problem> {
        let mut records = self.records.write().map_err(|_| storage_error())?;
        let previous = find_profile(&records, id)?;
        if previous.profile.revision != revision {
            return Err(Problem::new(
                409,
                "revision-conflict",
                "模型配置已被修改，请重新读取后重试",
            ));
        }
        if previous.profile.service.is_some() || previous.removed {
            return Err(Problem::new(
                409,
                "service-managed-profile",
                "请通过模型服务配置更新该模型",
            ));
        }
        let resolved = ResolvedProfile::from_input(input, &previous.credential)?;
        let record = record(resolved, id.into(), next_revision(revision, "模型配置")?);
        let public = record.profile.clone();
        self.append(&mut records, [record])?;
        Ok(public)
    }

    pub fn resolve(
        &self,
        id: &str,
        revision: i64,
        allow_inactive: bool,
    ) -> Result<ResolvedProfile, Problem> {
        let records = self.records.read().map_err(|_| storage_error())?;
        let found = revision_record(&records, id, revision, allow_inactive)?;
        Ok(ResolvedProfile {
            profile: found.profile.clone(),
            credential: found.credential.clone(),
        })
    }

    pub(in crate::harness) fn with_active_profile<T>(
        &self,
        id: &str,
        revision: i64,
        read: impl FnOnce(&Profile) -> T,
    ) -> Result<T, Problem> {
        let records = self.records.read().map_err(|_| storage_error())?;
        Ok(read(
            &revision_record(&records, id, revision, false)?.profile,
        ))
    }

    pub fn create_service(&self, input: ServiceInput) -> Result<Service, Problem> {
        let mut records = self.records.write().map_err(|_| storage_error())?;
        let (service, additions) = service_revision(new_id("service-")?, 1, input, &[])?;
        self.append(&mut records, additions)?;
        Ok(service)
    }

    pub fn update_service(
        &self,
        id: &str,
        revision: i64,
        input: ServiceInput,
    ) -> Result<Service, Problem> {
        let mut records = self.records.write().map_err(|_| storage_error())?;
        let groups = groups(&records);
        let previous = find_service(&groups, id, revision)?;
        let (service, additions) = service_revision(
            id.into(),
            next_revision(revision, "模型服务")?,
            input,
            previous,
        )?;
        self.append(&mut records, additions)?;
        Ok(service)
    }

    pub(crate) fn discovery_profile(
        &self,
        input: DiscoveryInput,
    ) -> Result<ResolvedProfile, Problem> {
        let records = self.records.read().map_err(|_| storage_error())?;
        let groups = groups(&records);
        let mut credential = "";
        if !input.service_id.is_empty() {
            let previous = find_service(&groups, &input.service_id, input.expected_revision)?[0];
            if input.credential.is_none() {
                if previous.profile.provider != input.provider
                    || previous.profile.base_url != base_url(&input.base_url)
                {
                    return Err(Problem::new(
                        400,
                        "discovery-credential-required",
                        "服务地址已修改，请输入 API Key 后再获取模型",
                    ));
                }
                credential = &previous.credential;
            }
        } else if input.expected_revision != 0 {
            return Err(Problem::new(
                400,
                "invalid-discovery",
                "读取已保存凭据时必须提供服务编号和当前修订",
            ));
        }
        ResolvedProfile::from_input(
            ProfileInput {
                provider: input.provider,
                api_format: input.api_format,
                base_url: input.base_url,
                model: "catalog".into(),
                context_tokens: 1,
                output_tokens: 1,
                capabilities: Capabilities {
                    text: true,
                    source: "模型目录".into(),
                    ..Capabilities::default()
                },
                active: true,
                credential: input.credential,
            },
            credential,
        )
    }

    fn append(
        &self,
        records: &mut Vec<Record>,
        revisions: impl IntoIterator<Item = Record>,
    ) -> Result<(), Problem> {
        let previous_len = records.len();
        records.extend(revisions);
        let result = write_records(&self.path, records);
        if let Err((false, _)) = &result {
            records.truncate(previous_len);
        }
        result.map_err(|(_, error)| error)
    }
}

fn find_profile<'a>(records: &'a [Record], id: &str) -> Result<&'a Record, Problem> {
    records
        .iter()
        .rev()
        .find(|record| record.profile.id == id)
        .ok_or_else(|| Problem::new(404, "profile-not-found", "模型配置不存在"))
}

fn revision_record<'a>(
    records: &'a [Record],
    id: &str,
    revision: i64,
    allow_inactive: bool,
) -> Result<&'a Record, Problem> {
    let current = find_profile(records, id)?;
    let found = records
        .iter()
        .find(|record| record.profile.id == id && record.profile.revision == revision)
        .ok_or_else(|| Problem::new(404, "profile-revision-not-found", "模型配置修订不存在"))?;
    if !allow_inactive && !(current.profile.active && found.profile.active) {
        return Err(Problem::new(
            409,
            "profile-inactive",
            "模型配置已停用，不能开始新的运行",
        ));
    }
    Ok(found)
}

fn latest(records: &[Record]) -> HashMap<&str, &Record> {
    records
        .iter()
        .map(|record| (record.profile.id.as_str(), record))
        .collect()
}

fn groups(records: &[Record]) -> HashMap<&str, Vec<&Record>> {
    let mut services = HashMap::<_, Vec<_>>::new();
    for current in latest(records)
        .into_values()
        .filter(|record| !record.removed)
    {
        let profile = &current.profile;
        let id = profile
            .service
            .as_ref()
            .map_or(profile.id.as_str(), |service| service.id.as_str());
        services.entry(id).or_default().push(current);
    }
    services
}

fn find_service<'a>(
    groups: &'a HashMap<&str, Vec<&Record>>,
    id: &str,
    revision: i64,
) -> Result<&'a [&'a Record], Problem> {
    let group = groups
        .get(id)
        .ok_or_else(|| Problem::new(404, "service-not-found", "模型服务不存在"))?;
    let profile = &group[0].profile;
    if revision
        != profile
            .service
            .as_ref()
            .map_or(profile.revision, |service| service.revision)
    {
        return Err(Problem::new(
            409,
            "revision-conflict",
            "模型服务已被修改，请重新读取后重试",
        ));
    }
    Ok(group)
}

fn compare_profiles(a: &Profile, b: &Profile) -> std::cmp::Ordering {
    (&a.model, &a.id).cmp(&(&b.model, &b.id))
}

fn project_service(group: &[&Record]) -> Service {
    let profile = &group[0].profile;
    let (id, revision, name, active) = if let Some(service) = &profile.service {
        (&service.id, service.revision, &service.name, service.active)
    } else {
        (
            &profile.id,
            profile.revision,
            &profile.model,
            profile.active,
        )
    };
    Service {
        id: id.clone(),
        revision,
        name: name.clone(),
        provider: profile.provider.clone(),
        api_format: profile.api_format.clone(),
        base_url: profile.base_url.clone(),
        active,
        has_credential: profile.has_credential,
        models: group
            .iter()
            .map(|record| ServiceModel {
                enabled: record
                    .profile
                    .service
                    .as_ref()
                    .map_or(record.profile.active, |service| service.enabled),
                profile: record.profile.clone(),
            })
            .collect(),
    }
}

fn service_revision(
    id: String,
    revision: i64,
    input: ServiceInput,
    previous: &[&Record],
) -> Result<(Service, Vec<Record>), Problem> {
    let invalid_service = |message| Problem::new(400, "invalid-service", message);
    let name = input.name.trim();
    if !clean_text(name, 120) || !(1..=64).contains(&input.models.len()) {
        return Err(invalid_service("请填写服务名称，并配置 1 至 64 个模型"));
    }
    let credential = input
        .credential
        .as_deref()
        .unwrap_or_else(|| previous.first().map_or("", |row| &row.credential));
    if credential.trim().is_empty() {
        return Err(invalid("请为该服务配置 API Key"));
    }
    let service_ref = |enabled| ServiceRef {
        id: id.clone(),
        revision,
        name: name.into(),
        active: input.active,
        enabled,
    };
    let mut additions = Vec::with_capacity(input.models.len() + previous.len());
    let mut seen_models = HashSet::new();
    let mut seen_ids = HashSet::new();
    for row in input.models {
        let model = row.model.trim().to_owned();
        if !seen_models.insert(model.clone()) {
            return Err(invalid_service("同一服务不能重复配置相同模型标识"));
        }
        let old = previous.iter().find(|record| record.profile.id == row.id);
        if !row.id.is_empty() && (old.is_none() || !seen_ids.insert(row.id.clone())) {
            return Err(invalid_service("模型编号不属于当前服务或重复"));
        }
        let resolved = ResolvedProfile::from_input(
            ProfileInput {
                provider: input.provider.clone(),
                api_format: input.api_format.clone(),
                base_url: input.base_url.clone(),
                model,
                context_tokens: row.context_tokens,
                output_tokens: row.output_tokens,
                capabilities: row.capabilities,
                active: input.active && row.enabled,
                credential: None,
            },
            credential,
        )?;
        let (model_id, revision) = if let Some(old) = old {
            (row.id, next_revision(old.profile.revision, "模型")?)
        } else {
            (new_id("model-")?, 1)
        };
        let mut record = record(resolved, model_id, revision);
        record.profile.service = Some(service_ref(row.enabled));
        additions.push(record);
    }
    let public = project_service(&additions.iter().collect::<Vec<_>>());
    for old in previous
        .iter()
        .filter(|old| !seen_ids.contains(&old.profile.id))
    {
        let mut profile = old.profile.clone();
        profile.revision = next_revision(profile.revision, "模型")?;
        profile.active = false;
        profile.service = Some(service_ref(false));
        additions.push(Record {
            profile,
            credential: old.credential.clone(),
            removed: true,
        });
    }
    Ok((public, additions))
}

fn record(resolved: ResolvedProfile, id: String, revision: i64) -> Record {
    let mut profile = resolved.profile;
    profile.id = id;
    profile.revision = revision;
    Record {
        profile,
        credential: resolved.credential,
        removed: false,
    }
}

fn new_id(prefix: &str) -> Result<String, Problem> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce)
        .map_err(|_| Problem::new(503, "profile-id-unavailable", "无法分配模型配置编号"))?;
    Ok(format!("{prefix}{:032x}", u128::from_be_bytes(nonce)))
}

fn next_revision(revision: i64, subject: &str) -> Result<i64, Problem> {
    revision
        .checked_add(1)
        .ok_or_else(|| Problem::new(409, "revision-limit", format!("{subject}修订数量达到上限")))
}

fn read_records(path: &Path) -> Result<Vec<Record>, Problem> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(storage_error()),
    };
    let metadata = file.metadata().map_err(|_| storage_error())?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES as u64 {
        return Err(storage_error());
    }
    file.set_permissions(Permissions::from_mode(0o600))
        .map_err(|_| storage_error())?;
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| storage_error())?;
    if bytes.len() > MAX_BYTES {
        return Err(storage_error());
    }
    let bytes = elysian_go_compat::repair_json(&bytes);
    let mut doc: Document<Vec<Record>> = serde_json::from_slice(&bytes)
        .ok()
        .filter(|doc: &Document<_>| doc.version == 1)
        .ok_or_else(|| {
            Problem::new(
                503,
                "profile-storage",
                "模型配置文件格式无效，请检查配置文件",
            )
        })?;
    let mut revisions = HashMap::<&str, i64>::new();
    for (index, record) in doc.profiles.iter_mut().enumerate() {
        let profile = &mut record.profile;
        profile.has_credential = !record.credential.is_empty();
        let valid = valid_id(&profile.id, "model-");
        let location = || {
            if valid {
                format!("模型配置 {}（第 {} 条）", profile.id, index + 1)
            } else {
                format!("第 {} 条模型配置", index + 1)
            }
        };
        let previous = revisions.get(profile.id.as_str()).copied().unwrap_or(0);
        if !valid || previous.checked_add(1) != Some(profile.revision) {
            return Err(Problem::new(
                503,
                "profile-storage",
                format!("{}的修订号无效，请检查配置文件", location()),
            ));
        }
        if let Err(error) = validate(profile, &record.credential) {
            return Err(Problem::new(
                503,
                "profile-storage",
                format!("{}：{error}", location()),
            ));
        }
        if record.removed && profile.active {
            return Err(Problem::new(
                503,
                "profile-storage",
                format!("{}已移除但仍启用", location()),
            ));
        }
        revisions.insert(&profile.id, profile.revision);
    }
    for group in groups(&doc.profiles).into_values() {
        let first = group[0];
        let baseline = &first.profile;
        let settings =
            |service: &ServiceRef| (service.revision, service.name.clone(), service.active);
        for record in &group[1..] {
            let profile = &record.profile;
            if profile.service.as_ref().map(settings) != baseline.service.as_ref().map(settings)
                || profile.provider != baseline.provider
                || profile.api_format != baseline.api_format
                || profile.base_url != baseline.base_url
                || record.credential != first.credential
            {
                return Err(Problem::new(
                    503,
                    "profile-storage",
                    "同一模型服务的配置不一致",
                ));
            }
        }
    }
    Ok(doc.profiles)
}

fn write_records(path: &Path, records: &[Record]) -> Result<(), (bool, Problem)> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        _ => return Err((false, storage_error())),
    }
    let bytes = serde_json::to_vec(&Document {
        version: 1,
        profiles: records,
    })
    .ok()
    .filter(|bytes| bytes.len() <= MAX_BYTES)
    .ok_or_else(|| {
        (
            false,
            Problem::new(503, "profile-storage", "模型配置存储达到容量上限"),
        )
    })?;
    replace(path, &bytes).map_err(|error| match error {
        ReplaceError::BeforeRename(_) => (false, storage_error()),
        ReplaceError::DirectorySync(_) => (
            true,
            Problem::new(
                503,
                "profile-write-unconfirmed",
                "模型配置已写入但持久化结果未确认，请重新读取后检查",
            ),
        ),
    })
}

fn storage_error() -> Problem {
    Problem::new(503, "profile-storage", "模型配置读取或持久化失败")
}
