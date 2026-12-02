use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{collections::BTreeMap, io, time::Duration};

pub(super) mod package;

pub(super) const REPOSITORY: &str = "Tianyi822/Elysian";
const GITEE_REPOSITORY: &str = "Chentyit/Elysian";
const MAX_METADATA: usize = 4 << 20;
const MAX_PACKAGE: u64 = 256 << 20;
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Source {
    Github,
    Gitee,
}

impl Source {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "" | "auto" | "github" => Some(Self::Github),
            "gitee" => Some(Self::Gitee),
            _ => None,
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Gitee => "gitee",
        }
    }

    fn api(self) -> String {
        match self {
            Self::Github => format!("https://api.github.com/repos/{REPOSITORY}"),
            Self::Gitee => format!("https://gitee.com/api/v5/repos/{GITEE_REPOSITORY}"),
        }
    }

    fn permits(self, url: &Url) -> bool {
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() || url.port().is_some() {
            return false;
        }
        match self {
            Self::Github => matches!(url.host_str(), Some("api.github.com" | "github.com" | "release-assets.githubusercontent.com" | "objects.githubusercontent.com")),
            Self::Gitee => matches!(url.host_str(), Some("gitee.com" | "foruda.gitee.com")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Channel {
    Commit,
    Release,
}

impl Channel {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "" | "release" => Some(Self::Release),
            "commit" => Some(Self::Commit),
            _ => None,
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Release => "release",
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Update {
    pub(super) channel: Channel,
    pub(super) source: Source,
    pub(super) release_tag: String,
    pub(super) repository: String,
    pub(super) branch: String,
    pub(super) current_commit: String,
    pub(super) target_commit: String,
    pub(super) message: String,
    pub(super) available: bool,
}

#[derive(Deserialize)]
struct Release {
    #[serde(rename = "tag_name")]
    tag: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    draft: Option<bool>,
    #[serde(default)]
    prerelease: Option<bool>,
    #[serde(default)]
    id: u64,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
pub(super) struct Asset {
    name: String,
    #[serde(rename = "browser_download_url")]
    url: String,
    #[serde(default)]
    digest: Option<String>,
    size: u64,
    #[serde(default)]
    state: String,
}

#[derive(Deserialize)]
struct Index {
    schema: String,
    repository: String,
    commit: String,
    os: String,
    artifacts: BTreeMap<String, Indexed>,
}

#[derive(Deserialize)]
struct Indexed {
    name: String,
    size: u64,
    sha256: String,
}

pub(super) struct Remote {
    source: Source,
    client: Client,
}

impl Remote {
    pub(super) fn new(source: Source) -> io::Result<Self> {
        let client = Client::builder()
            .user_agent("Elysian-panel-updater")
            .connect_timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() > 5 || !source.permits(attempt.url()) {
                    return attempt.error("安装包重定向地址不允许");
                }
                attempt.follow()
            }))
            .build()
            .map_err(io::Error::other)?;
        Ok(Self { source, client })
    }

    pub(super) async fn check(&self, channel: Channel, commit: &str, verify: bool) -> io::Result<Update> {
        let selected = match self.source {
            Source::Github => self.github_latest().await?,
            Source::Gitee => self.gitee_latest().await?,
        };
        let mut update = Update {
            channel, source: self.source, release_tag: String::new(), repository: REPOSITORY.into(),
            branch: String::new(), current_commit: commit.into(), target_commit: String::new(),
            message: "上游仓库暂无正式发版".into(), available: false,
        };
        if let Some((release, target)) = selected {
            if channel == Channel::Release {
                update.release_tag = release.tag;
            }
            update.message = release.name;
            update.target_commit = target;
            update.available = update.target_commit != commit;
            if verify && update.available && self.source == Source::Github {
                self.github_asset(&update.target_commit).await?;
            }
        } else if self.source == Source::Gitee && channel == Channel::Commit {
            return Err(io::Error::other("暂无已发布的 Gitee 预编译安装包；仅 v* 标签触发构建"));
        }
        Ok(update)
    }

    pub(super) async fn history(&self, channel: Channel, commit: &str) -> io::Result<Vec<CommitLog>> {
        let update = self.check(channel, commit, false).await?;
        if update.target_commit.is_empty() {
            return Ok(Vec::new());
        }
        let endpoint = format!("{}/commits?sha={}&per_page=50", self.source.api(), update.target_commit);
        let rows: Vec<CommitRow> = self.json(&endpoint).await?;
        rows.into_iter().map(|row| {
            if !valid_commit(&row.sha) || time::OffsetDateTime::parse(&row.commit.author.date, &time::format_description::well_known::Rfc3339).is_err() {
                return Err(io::Error::other("提交列表无效"));
            }
            Ok(CommitLog {
                sha: row.sha, message: row.commit.message.split('\n').next().unwrap_or_default().into(), time: row.commit.author.date
            })
        }).collect()
    }

    async fn github_latest(&self) -> io::Result<Option<(Release, String)>> {
        let api = self.source.api();
        let Some(mut release): Option<Release> = self.optional_json(&format!("{api}/releases/latest"), MAX_METADATA).await? else {
            #[derive(Deserialize)]
            struct Repository { default_branch: String }
            let repository: Repository = self.json(&api).await?;
            if repository.default_branch.is_empty() {
                return Err(io::Error::other("GitHub 仓库信息无效"));
            }
            return Ok(None);
        };
        if !valid_tag(&release.tag) || release.draft != Some(false) || release.prerelease != Some(false) {
            return Err(io::Error::other("GitHub 正式发版信息无效"));
        }
        let commit = self.github_tag(&release.tag).await?;
        if release.name.is_empty() {
            release.name.clone_from(&release.tag);
        }
        Ok(Some((release, commit)))
    }

    async fn github_tag(&self, tag: &str) -> io::Result<String> {
        #[derive(Deserialize)]
        struct Ref { object: GitObject }
        #[derive(Deserialize)]
        struct GitObject { #[serde(rename = "type")] kind: String, sha: String }
        let api = self.source.api();
        let mut endpoint = format!("{api}/git/ref/tags/{}", encoded(tag));
        for _ in 0..8 {
            let reference: Ref = self.json(&endpoint).await?;
            let object = reference.object;
            if !valid_commit(&object.sha) {
                return Err(io::Error::other("发版标签对应的提交无效"));
            }
            match object.kind.as_str() {
                "commit" => return Ok(object.sha),
                "tag" => endpoint = format!("{api}/git/tags/{}", object.sha),
                _ => return Err(io::Error::other("发版标签未指向提交")),
            }
        }
        Err(io::Error::other("发版标签嵌套过深"))
    }

    async fn github_asset(&self, sha: &str) -> io::Result<Asset> {
        let tag = format!("build-{sha}");
        let release: Release = self.json(&format!("{}/releases/tags/{tag}", self.source.api())).await?;
        let name = package_name(arch()?);
        let expected = format!("https://github.com/{REPOSITORY}/releases/download/{tag}/{name}");
        if release.tag != tag || release.draft != Some(false) {
            return Err(io::Error::other("GitHub 预编译版本信息无效"));
        }
        let mut assets = release.assets.into_iter().filter(|asset| asset.name == name);
        let asset = assets.next().ok_or_else(|| io::Error::other("目标提交尚未发布本架构的安装包"))?;
        if assets.next().is_some() || asset.url != expected || asset.state != "uploaded" || !(1..=MAX_PACKAGE).contains(&asset.size)
            || !asset.digest.as_deref().and_then(|value| value.strip_prefix("sha256:")).is_some_and(valid_digest)
        {
            return Err(io::Error::other("GitHub 安装包地址、大小或 SHA256 摘要无效"));
        }
        Ok(asset)
    }

    async fn gitee_latest(&self) -> io::Result<Option<(Release, String)>> {
        for page in 1..=100 {
            let rows: Vec<Release> = self.json(&format!("{}/releases?direction=desc&per_page=100&page={page}", self.source.api())).await?;
            let size = rows.len();
            for release in rows {
                if !valid_tag(&release.tag) || release.prerelease != Some(false) {
                    continue;
                }
                let commit = self.gitee_tag(&release.tag).await?;
                if self.gitee_asset(&release.tag, &commit).await?.is_some() {
                    return Ok(Some((release, commit)));
                }
            }
            if size < 100 {
                break;
            }
        }
        Ok(None)
    }

    async fn gitee_tag(&self, expected: &str) -> io::Result<String> {
        #[derive(Deserialize)]
        struct Tag { name: String, commit: Sha }
        #[derive(Deserialize)]
        struct Sha { sha: String }
        for page in 1..=100 {
            let rows: Vec<Tag> = self.json(&format!("{}/tags?per_page=100&page={page}", self.source.api())).await?;
            let size = rows.len();
            if let Some(tag) = rows.into_iter().find(|tag| tag.name == expected) {
                if valid_commit(&tag.commit.sha) {
                    return Ok(tag.commit.sha);
                }
                break;
            }
            if size < 100 {
                break;
            }
        }
        Err(io::Error::other("Gitee 发版标签不存在或对应提交无效"))
    }

    async fn gitee_asset(&self, tag: &str, sha: &str) -> io::Result<Option<Asset>> {
        let encoded = encoded(tag);
        let api = self.source.api();
        let release: Release = self.json(&format!("{api}/releases/tags/{encoded}")).await?;
        if release.tag != tag || release.prerelease != Some(false) || release.id == 0 {
            return Err(io::Error::other("Gitee 正式发版信息无效"));
        }
        let entries: Vec<Asset> = self.json(&format!("{api}/releases/{}/attach_files?per_page=100", release.id)).await?;
        let mut assets = BTreeMap::new();
        for entry in entries {
            if assets.insert(entry.name.clone(), entry).is_some() {
                return Err(io::Error::other("Gitee 安装包附件重名"));
            }
        }
        let Some(marker) = assets.get("release-index.json") else {
            return Ok(None);
        };
        let base = format!("https://gitee.com/{GITEE_REPOSITORY}/releases/download/{encoded}/");
        if marker.url != format!("{base}release-index.json") || !(1..=65536).contains(&marker.size) {
            return Err(io::Error::other("Gitee 发布索引地址或大小无效"));
        }
        let marker_response = self.request(&marker.url).await?;
        let bytes = read_limited(marker_response, marker.size as usize).await?;
        if bytes.len() as u64 != marker.size {
            return Err(io::Error::other("Gitee 发布索引大小无效"));
        }
        let index: Index = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        let Some(current) = validate_index(&base, sha, &assets, &index)? else {
            return Ok(None);
        };
        if self.gitee_tag(tag).await? != sha {
            return Err(io::Error::other("Gitee 发版标签与提交不一致"));
        }
        let item = &index.artifacts[current];
        let mut asset = assets.remove(&item.name).expect("validated attachment");
        asset.digest = Some(format!("sha256:{}", item.sha256));
        Ok(Some(asset))
    }

    pub(super) async fn pinned_asset(&self, tag: &str, sha: &str) -> io::Result<Asset> {
        if !valid_tag(tag) || !valid_commit(sha) {
            return Err(io::Error::other("更新任务的标签或目标提交无效"));
        }
        match self.source {
            Source::Github => {
                if self.github_tag(tag).await? != sha {
                    return Err(io::Error::other("GitHub 发版标签与已检查提交不一致"));
                }
                self.github_asset(sha).await
            }
            Source::Gitee => self.gitee_asset(tag, sha).await?.ok_or_else(|| io::Error::other("Gitee 双架构预编译安装包尚未就绪")),
        }
    }

    async fn request(&self, address: &str) -> io::Result<reqwest::Response> {
        let url = Url::parse(address).map_err(io::Error::other)?;
        if !self.source.permits(&url) {
            return Err(io::Error::other("更新地址不允许"));
        }
        let accept = match self.source {
            Source::Github => "application/vnd.github+json",
            Source::Gitee => "application/json",
        };
        self.client.get(url).header(reqwest::header::ACCEPT, accept).send().await
            .map_err(|error| io::Error::other(error.without_url()))
    }

    async fn optional_json<T: DeserializeOwned>(&self, address: &str, limit: usize) -> io::Result<Option<T>> {
        let response = self.request(address).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let bytes = read_limited(response, limit).await?;
        serde_json::from_slice(&bytes).map(Some).map_err(io::Error::other)
    }

    async fn json<T: DeserializeOwned>(&self, address: &str) -> io::Result<T> {
        self.optional_json(address, MAX_METADATA).await?.ok_or_else(|| io::Error::other("更新仓库尚未公开或目标版本不存在"))
    }
}

#[derive(Serialize)]
pub(super) struct CommitLog { sha: String, message: String, time: String }
#[derive(Deserialize)]
struct CommitRow { sha: String, commit: CommitContent }
#[derive(Deserialize)]
struct CommitContent { message: String, author: CommitAuthor }
#[derive(Deserialize)]
struct CommitAuthor { date: String }

async fn read_limited(mut response: reqwest::Response, limit: usize) -> io::Result<Vec<u8>> {
    if response.status() != StatusCode::OK {
        return Err(io::Error::other(format!("更新请求失败：HTTP {}", response.status().as_u16())));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| io::Error::other(error.without_url()))? {
        if chunk.len() > limit.saturating_sub(bytes.len()) {
            return Err(io::Error::other("发布元数据超过读取上限"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn validate_index<'a>(base: &str, sha: &str, assets: &BTreeMap<String, Asset>, index: &'a Index) -> io::Result<Option<&'a str>> {
    if index.schema != "elysian-release-index/v1" || index.repository != REPOSITORY || index.commit != sha || index.os != "linux" || index.artifacts.len() != 2 {
        return Err(io::Error::other("Gitee 发布索引身份无效"));
    }
    for target in ["amd64", "arm64"] {
        let name = package_name(target);
        let checksum = format!("{name}.sha256");
        let Some(item) = index.artifacts.get(target) else {
            return Err(io::Error::other("Gitee 发布索引缺少目标架构"));
        };
        let (Some(asset), Some(digest)) = (assets.get(&name), assets.get(&checksum)) else {
            return Ok(None);
        };
        if item.name != name || !valid_digest(&item.sha256) || !(1..=100_000_000).contains(&item.size)
            || asset.size != item.size || asset.url != format!("{base}{name}")
            || digest.url != format!("{base}{checksum}") || !(1..=1024).contains(&digest.size)
        {
            return Err(io::Error::other("Gitee 安装包大小、地址或摘要无效"));
        }
    }
    Ok(Some(arch()?))
}

fn encoded(tag: &str) -> percent_encoding::PercentEncode<'_> {
    utf8_percent_encode(tag, SEGMENT)
}

fn package_name(arch: &str) -> String {
    format!("elysian-linux-{arch}.tar.gz")
}

pub(super) fn valid_tag(tag: &str) -> bool {
    tag.starts_with('v') && tag.len() <= 1024 && !tag.chars().any(char::is_control)
}

pub(super) fn valid_commit(commit: &str) -> bool {
    matches!(commit.len(), 40 | 64) && lower_hex(commit)
}

fn lower_hex(value: &str) -> bool {
    value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64 && lower_hex(value)
}

fn arch() -> io::Result<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Ok("amd64"),
        "aarch64" => Ok("arm64"),
        _ => Err(io::Error::other("预编译更新仅支持 Linux amd64／arm64")),
    }
}
