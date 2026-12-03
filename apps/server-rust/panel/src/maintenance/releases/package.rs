use super::{Asset, MAX_PACKAGE, REPOSITORY, Remote, arch, valid_commit, valid_digest};
use crate::system_command;
use flate2::read::MultiGzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    time::{Instant, timeout},
};

const IDLE: Duration = Duration::from_secs(120);
const BUDGET: Duration = Duration::from_secs(1800);
const MAX_EXPANDED: u64 = 512 << 20;
const MAX_MANIFEST: u64 = 64 << 10;
const BINARIES: [&str; 2] = ["elysian", "platform-helper"];
const SCRIPTS: [&str; 9] = [
    "scripts/install.sh",
    "scripts/install-release.sh",
    "scripts/uninstall.sh",
    "scripts/tui.sh",
    "scripts/platform-lifecycle.sh",
    "scripts/docker-apt.sh",
    "scripts/install-platform.mjs",
    "scripts/release-download.py",
    "scripts/README-deploy.md",
];

#[derive(Deserialize)]
struct Manifest {
    schema: String,
    repository: String,
    commit: String,
    os: String,
    arch: String,
    files: BTreeMap<String, String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::maintenance) struct Progress<'a> {
    file_name: &'a str,
    status: &'static str,
    completed_bytes: u64,
    total_bytes: u64,
    bytes_per_second: u64,
    updated_at: String,
}

pub(in crate::maintenance) async fn prepare(
    remote: &Remote,
    tag: &str,
    commit: &str,
    scratch: &Path,
    candidate: &Path,
    socket: &Path,
    mut report: impl FnMut(Progress<'_>) -> io::Result<()>,
) -> io::Result<()> {
    let asset = timeout(Duration::from_secs(20), remote.pinned_asset(tag, commit))
        .await
        .map_err(|_| io::Error::other("查询安装包超时"))??;
    DirBuilder::new().mode(0o700).create(scratch)?;
    let archive = scratch.join("release.tar.gz");
    let began = Instant::now();
    let publish =
        |status, received, report: &mut _| progress(&asset, status, received, began, report);
    publish("downloading", 0, &mut report)?;
    let result = timeout(
        BUDGET,
        download(remote, &asset, &archive, |received| {
            publish("downloading", received, &mut report)
        }),
    )
    .await;
    let digest = result.map_err(|_| io::Error::other("安装包下载超时"))??;
    publish("verifying", asset.size, &mut report)?;
    if asset
        .digest
        .as_deref()
        .and_then(|value| value.strip_prefix("sha256:"))
        != Some(&digest)
    {
        return Err(io::Error::other("安装包 SHA256 校验失败"));
    }

    let destination = candidate
        .parent()
        .ok_or_else(super::super::invalid_record)?;
    let work = staging_path(destination)?;
    let target = destination.to_owned();
    let commit = commit.to_owned();
    let verify_commit = commit.clone();
    tokio::task::spawn_blocking(move || stage(&archive, &work, &target, &commit, arch()?))
        .await??;
    let info = system_command::run(
        candidate,
        &["release-info"],
        "",
        "/var/lib/elysian",
        Duration::from_secs(30),
        1 << 20,
    )
    .await?;
    let info: serde_json::Value = serde_json::from_str(&info)?;
    if info["commit"] != verify_commit || info["os"] != "linux" || info["arch"] != arch()? {
        return Err(io::Error::other("候选程序的发布信息与所选版本不一致"));
    }
    if info["dockerFirewall"] == "v1" {
        let socket = socket.to_str().ok_or_else(super::super::invalid_record)?;
        system_command::run(
            candidate,
            &["docker-firewall-check", socket],
            "",
            "/var/lib/elysian",
            Duration::from_secs(30),
            1 << 20,
        )
        .await
        .map_err(|error| io::Error::other(format!("候选版本 Docker 防火墙预检未通过：{error}")))?;
    }
    publish("ready", asset.size, &mut report)
}

pub(in crate::maintenance) fn staging_path(destination: &Path) -> io::Result<PathBuf> {
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(super::super::invalid_record)?;
    Ok(destination.with_file_name(format!(".{name}.staging")))
}

fn progress(
    asset: &Asset,
    status: &'static str,
    received: u64,
    began: Instant,
    mut report: impl FnMut(Progress<'_>) -> io::Result<()>,
) -> io::Result<()> {
    report(Progress {
        file_name: &asset.name,
        status,
        completed_bytes: received,
        total_bytes: asset.size,
        bytes_per_second: if status == "downloading" {
            received / began.elapsed().as_secs().max(1)
        } else {
            0
        },
        updated_at: super::super::operations::now()?,
    })
}

async fn download(
    remote: &Remote,
    asset: &Asset,
    path: &Path,
    mut report: impl FnMut(u64) -> io::Result<()>,
) -> io::Result<String> {
    let idle_error = |_| io::Error::other("安装包下载连续 2 分钟未收到数据");
    let mut response = timeout(
        IDLE,
        remote.request_with_accept(&asset.url, "application/octet-stream"),
    )
    .await
    .map_err(idle_error)??;
    if response.status() != reqwest::StatusCode::OK {
        return Err(io::Error::other(format!(
            "安装包下载失败：HTTP {}",
            response.status().as_u16()
        )));
    }
    if !(1..=MAX_PACKAGE).contains(&asset.size)
        || response
            .content_length()
            .is_some_and(|size| size != asset.size)
    {
        return Err(io::Error::other("安装包大小与发布记录不一致"));
    }
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    let mut file = tokio::fs::File::from_std(file);
    let mut hash = Sha256::new();
    let mut size = 0;
    let mut last = Instant::now();
    while let Some(chunk) = timeout(IDLE, response.chunk())
        .await
        .map_err(idle_error)?
        .map_err(|error| io::Error::other(error.without_url()))?
    {
        size += chunk.len() as u64;
        if size > asset.size {
            return Err(io::Error::other("安装包大小超过发布记录"));
        }
        file.write_all(&chunk).await?;
        hash.update(&chunk);
        if last.elapsed() >= Duration::from_secs(1) {
            report(size)?;
            last = Instant::now();
        }
    }
    report(size)?;
    if size != asset.size {
        return Err(io::Error::other(format!(
            "安装包大小不符（已接收 {size} / {} 字节）",
            asset.size
        )));
    }
    file.flush().await?;
    Ok(format!("{:x}", hash.finalize()))
}

fn stage(
    archive: &Path,
    work: &Path,
    destination: &Path,
    commit: &str,
    arch: &str,
) -> io::Result<()> {
    if !valid_commit(commit) || destination.symlink_metadata().is_ok() {
        return Err(io::Error::other("候选版本路径已存在或版本标识无效"));
    }
    DirBuilder::new().recursive(true).mode(0o755).create(
        destination
            .parent()
            .ok_or_else(super::super::invalid_record)?,
    )?;
    DirBuilder::new().mode(0o700).create(work)?;
    let temporary = StageDir(work.to_owned());
    extract(archive, work, arch)?;
    validate(work, commit, arch)?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(work, fs::Permissions::from_mode(0o755))?;
    File::open(work.join("scripts"))?.sync_all()?;
    File::open(work)?.sync_all()?;
    fs::rename(work, destination)?;
    drop(temporary);
    File::open(destination.parent().unwrap())?.sync_all()
}

struct StageDir(PathBuf);

impl Drop for StageDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn extract(archive: &Path, work: &Path, arch: &str) -> io::Result<()> {
    let file = File::open(archive)?;
    let mut tar = tar::Archive::new(MultiGzDecoder::new(file).take(MAX_EXPANDED + (1 << 20)));
    DirBuilder::new().mode(0o755).create(work.join("scripts"))?;
    let mut remaining = MAX_EXPANDED;
    let mut seen = BTreeSet::new();
    let prefix = format!("elysian-linux-{arch}");
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?;
        let mut normal = PathBuf::new();
        for component in path.components() {
            match component {
                Component::CurDir => (),
                Component::Normal(name) => normal.push(name),
                _ => return Err(io::Error::other("安装包包含越界路径")),
            }
        }
        let normal = normal
            .strip_prefix(&prefix)
            .map_err(|_| io::Error::other("安装包根目录与目标架构不一致"))?;
        let name = normal.to_str().ok_or_else(super::super::invalid_record)?;
        let kind = entry.header().entry_type();
        let size = entry.size();
        if !seen.insert(normal.to_owned()) {
            return Err(io::Error::other("安装包包含重复路径"));
        }
        if kind.is_dir() && matches!(name, "" | "scripts") && size == 0 {
            continue;
        }
        let binary = BINARIES.contains(&name);
        if !kind.is_file()
            || !binary && !SCRIPTS.contains(&name) && name != "release.json"
            || name == "release.json" && size > MAX_MANIFEST
        {
            return Err(io::Error::other("安装包包含清单以外的路径或文件类型"));
        }
        remaining = remaining
            .checked_sub(size)
            .ok_or_else(|| io::Error::other("安装包解压超过大小限制"))?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(if binary { 0o755 } else { 0o644 })
            .open(work.join(normal))?;
        if io::copy(&mut entry, &mut output)? != size {
            return Err(io::Error::other("安装包文件未完整解压"));
        }
        output.sync_all()?;
    }
    let mut gzip = tar.into_inner();
    let mut tail = [0; 8192];
    loop {
        let count = gzip.read(&mut tail)?;
        if count == 0 {
            if gzip.limit() == 0 {
                return Err(io::Error::other("安装包解压超过大小限制"));
            }
            return Ok(());
        }
        if tail[..count].iter().any(|byte| *byte != 0) {
            return Err(io::Error::other("安装包包含多余数据"));
        }
    }
}

fn validate(directory: &Path, commit: &str, arch: &str) -> io::Result<()> {
    let mut raw = Vec::new();
    File::open(directory.join("release.json"))?
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_MANIFEST {
        return Err(io::Error::other("安装包发布清单超过读取上限"));
    }
    let manifest: Manifest = serde_json::from_slice(&raw)?;
    if manifest.schema != "elysian-release/v1"
        || manifest.repository != REPOSITORY
        || manifest.commit != commit
        || manifest.os != "linux"
        || manifest.arch != arch
        || manifest.files.len() != BINARIES.len() + SCRIPTS.len()
    {
        return Err(io::Error::other(
            "安装包提交、平台、架构或文件清单与已检查目标不一致",
        ));
    }
    for name in BINARIES.into_iter().chain(SCRIPTS) {
        let mut file = File::open(directory.join(name))?;
        let mut hash = Sha256::new();
        io::copy(&mut file, &mut hash)?;
        let expected = manifest
            .files
            .get(name)
            .filter(|digest| valid_digest(digest));
        if expected != Some(&format!("{:x}", hash.finalize())) {
            return Err(io::Error::other(format!(
                "安装包文件 SHA256 校验失败：{name}"
            )));
        }
        if BINARIES.contains(&name) {
            check_elf(File::open(directory.join(name))?, arch)
                .map_err(|error| io::Error::other(format!("{name} 的 ELF 校验失败：{error}")))?;
        }
    }
    Ok(())
}

fn check_elf(mut file: File, arch: &str) -> io::Result<()> {
    let mut header = [0; 64];
    file.read_exact(&mut header)?;
    let word = |offset| u16::from_le_bytes([header[offset], header[offset + 1]]);
    let offset = u64::from_le_bytes(header[32..40].try_into().unwrap());
    let entries = u64::from(word(56));
    let width = u64::from(word(54));
    let machine = match arch {
        "amd64" => 62,
        "arm64" => 183,
        _ => return Err(io::Error::other("安装包架构不受支持")),
    };
    if &header[..7] != b"\x7fELF\x02\x01\x01"
        || !matches!(header[7], 0 | 3)
        || !matches!(word(16), 2 | 3)
        || word(18) != machine
        || header[20..24] != [1, 0, 0, 0]
        || word(52) != 64
        || offset < 64
        || width != 56
        || entries == 0
        || offset
            .checked_add(entries * width)
            .is_none_or(|end| end > file.metadata().map_or(0, |info| info.len()))
    {
        return Err(io::Error::other("可执行文件格式或架构无效"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use serde_json::json;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn elf(arch: &str) -> Vec<u8> {
        let mut bytes = vec![0; 120];
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        bytes[16] = 2;
        bytes[18] = if arch == "amd64" { 62 } else { 183 };
        bytes[20] = 1;
        bytes[32] = 64;
        bytes[52] = 64;
        bytes[54] = 56;
        bytes[56] = 1;
        bytes[64] = 1;
        bytes
    }

    fn fixture(path: &Path, arch: &str, damage: Option<&str>) {
        let mut payload: BTreeMap<_, _> = BINARIES
            .into_iter()
            .chain(SCRIPTS)
            .map(|name| {
                (
                    name,
                    if BINARIES.contains(&name) {
                        elf(arch)
                    } else {
                        name.as_bytes().to_vec()
                    },
                )
            })
            .collect();
        let digests: BTreeMap<_, _> = payload
            .iter()
            .map(|(name, bytes)| (*name, format!("{:x}", Sha256::digest(bytes))))
            .collect();
        let manifest = json!({
            "schema": "elysian-release/v1", "repository": REPOSITORY, "os": "linux",
            "arch": arch, "commit": COMMIT, "files": digests,
        });
        payload.insert("release.json", serde_json::to_vec(&manifest).unwrap());
        match damage {
            Some("digest") => payload.get_mut("platform-helper").unwrap()[119] = 10,
            Some("extra") => {
                payload.insert("scripts/extra", vec![0]);
            }
            _ => (),
        }
        let encoder = GzEncoder::new(File::create(path).unwrap(), Compression::fast());
        let mut archive = tar::Builder::new(encoder);
        for (name, bytes) in &payload {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o755);
            archive
                .append_data(
                    &mut header,
                    format!("elysian-linux-{arch}/{name}"),
                    bytes.as_slice(),
                )
                .unwrap();
        }
        if damage == Some("symlink") {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            archive
                .append_link(
                    &mut header,
                    format!("elysian-linux-{arch}/scripts/foreign"),
                    "/etc/passwd",
                )
                .unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap();
    }

    #[test]
    fn packages_follow_the_manifest_and_leave_no_failed_stage() {
        let root = StageDir(std::env::temp_dir().join(crate::random_id::uuid_v4().unwrap()));
        fs::create_dir(&root.0).unwrap();
        let archive = root.0.join("payload.tar.gz");
        let destination = root.0.join("release");
        let work = root.0.join(".release.staging");
        for damage in [Some("digest"), Some("extra"), Some("symlink"), None] {
            fixture(&archive, "arm64", damage);
            let result = stage(&archive, &work, &destination, COMMIT, "arm64");
            assert_eq!(result.is_ok(), damage.is_none(), "{result:?}");
            assert!(!work.exists());
            assert_eq!(destination.is_dir(), damage.is_none());
        }
        assert!(validate(&destination, COMMIT, "arm64").is_ok());
        assert!(validate(&destination, &"a".repeat(40), "arm64").is_err());
        assert!(check_elf(File::open(destination.join("elysian")).unwrap(), "amd64").is_err());
        assert!(stage(&archive, &work, &destination, COMMIT, "arm64").is_err());
    }
}
