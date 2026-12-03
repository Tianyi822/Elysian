mod fs;
mod git;
mod package;
mod store;

use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path, time::Duration};

pub(crate) use store::{Archive, Store};

pub(crate) const ARCHIVE_LIMIT: usize = 64 << 20;
const PACKAGE_LIMIT: usize = 64 << 20;
const FILE_LIMIT: usize = 2048;
const TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy)]
pub(crate) struct Error {
    pub(crate) status: u16,
    pub(crate) code: &'static str,
    pub(crate) message: &'static str,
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

const STORAGE: Error = Error::new(503, "skill-storage", "技能存储不可用");
const LARGE: Error = Error::new(413, "skill-size-limit", "技能文件超过读取限额");
const TIMEOUT_ERROR: Error = Error::new(408, "import-timeout", "技能导入超过时间限制");
const INTERRUPTED: Error = Error::new(503, "import-interrupted", "技能导入因服务关闭中断");
const CONFLICT: Error = Error::new(409, "skill-revision-conflict", "技能修订已变化，请重新读取");
type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Source {
    #[serde(default)]
    kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    url: String,
    #[serde(default, rename = "ref", skip_serializing_if = "String::is_empty")]
    reference: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    subdirectory: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    commit: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Input {
    #[serde(default)]
    request_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    skill_id: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    expected_revision: i64,
    #[serde(default)]
    source: Source,
    #[serde(default)]
    enabled: bool,
    #[serde(default, skip_serializing)]
    credential: String,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

impl Input {
    pub(crate) fn is_zip(&self) -> bool {
        self.source.kind == "zip"
    }

    fn validate(&self) -> Result<()> {
        if !crate::harness::state::valid_request_id(&self.request_id) {
            return Err(Error::new(
                400,
                "invalid-request-id",
                "请求标识必须为 1 到 128 位字母、数字或 ._:-",
            ));
        }
        if (self.skill_id.is_empty() && self.expected_revision != 0)
            || (!self.skill_id.is_empty()
                && (!fs::valid_id(&self.skill_id, "skill-") || self.expected_revision < 1))
        {
            return Err(Error::new(
                400,
                "invalid-skill-revision",
                "技能更新必须指定有效编号和预期修订",
            ));
        }
        let source = &self.source;
        if !source.commit.is_empty() {
            return Err(Error::new(
                400,
                "invalid-source",
                "Git commit 由导入服务解析，不接受调用者预填",
            ));
        }
        if !source.subdirectory.is_empty() {
            fs::relative(&source.subdirectory)?;
        }
        match source.kind.as_str() {
            "directory" => {
                if !Path::new(&source.path).is_absolute()
                    || !source.url.is_empty()
                    || !source.reference.is_empty()
                    || !self.credential.is_empty()
                {
                    return Err(Error::new(
                        400,
                        "invalid-source",
                        "本地技能来源必须为绝对目录且不包含 Git 配置",
                    ));
                }
            }
            "zip" => {
                if !source.path.is_empty()
                    || !source.url.is_empty()
                    || !source.reference.is_empty()
                    || !source.subdirectory.is_empty()
                    || !self.credential.is_empty()
                {
                    return Err(Error::new(
                        400,
                        "invalid-source",
                        "ZIP 技能来源只接受上传内容",
                    ));
                }
            }
            "git" => git::validate(source, &self.credential)?,
            _ => {
                return Err(Error::new(
                    400,
                    "invalid-source",
                    "技能来源仅支持 directory、zip 或 git",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Manifest {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    license: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    compatibility: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    metadata: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    allowed_tools: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PackageFile {
    pub path: String,
    size: u64,
    pub(crate) digest: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Skill {
    pub id: String,
    pub revision: i64,
    created_at: String,
    pub enabled: bool,
    source: Source,
    pub manifest: Manifest,
    pub digest: String,
    pub bytes: u64,
    pub files: Vec<PackageFile>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum State {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImportTask {
    id: String,
    request_id: String,
    state: State,
    source: Source,
    created_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    started_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    ended_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    cancel_requested_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    skill_id: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<Failure>,
}

impl ImportTask {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }
    pub(crate) fn pending(&self) -> bool {
        matches!(self.state, State::Queued | State::Running)
    }

    fn fail(&mut self, state: State, error: Error) {
        self.state = state;
        self.error = Some(Failure {
            code: error.code.into(),
            message: error.message.into(),
        });
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Failure {
    code: String,
    message: String,
}
