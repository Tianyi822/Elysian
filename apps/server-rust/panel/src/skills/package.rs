use super::{
    Error, FILE_LIMIT, LARGE, Manifest, PACKAGE_LIMIT, PackageFile, Result, STORAGE, TIMEOUT_ERROR,
    fs,
};
use nix::{
    dir::{Dir, Type},
    fcntl::AtFlags,
    sys::stat::{SFlag, fstatat},
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::{Read, Write},
    os::fd::OwnedFd,
    path::{Path, PathBuf},
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use yaml_rust2::{
    parser::{Event, Parser},
    scanner::TScalarStyle,
};

const INVALID_SKILL: Error = Error::new(400, "invalid-skill", "技能包根目录缺少有效的 SKILL.md");
const FRONT: Error = Error::new(
    400,
    "invalid-frontmatter",
    "技能元数据格式无效或包含不支持字段",
);
const ZIP: Error = Error::new(400, "invalid-zip", "技能 ZIP 无效");
const DUPLICATE: Error = Error::new(400, "duplicate-file", "技能包包含重复文件路径");
const SOURCE: Error = Error::new(400, "invalid-source", "技能来源目录不可读取");
const TOO_MANY: Error = Error::new(413, "skill-file-limit", "技能包文件数量超过限额");

pub(super) struct Budget {
    pub(super) cancelled: CancellationToken,
    pub(super) deadline: Instant,
}
impl Budget {
    pub(super) fn check(&self) -> Result<()> {
        if self.cancelled.is_cancelled() {
            return Err(super::INTERRUPTED);
        }
        if Instant::now() >= self.deadline {
            return Err(TIMEOUT_ERROR);
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Builder {
    pub(super) bytes: usize,
    pub(super) files: Vec<PackageFile>,
    seen: HashSet<String>,
}

impl Builder {
    pub(super) fn directory(
        &mut self,
        source: &Path,
        destination: &Path,
        budget: &Budget,
    ) -> Result<()> {
        self.walk(
            fs::directory(source, false)?.into(),
            "",
            destination,
            budget,
        )
    }

    fn walk(
        &mut self,
        source: OwnedFd,
        prefix: &str,
        destination: &Path,
        budget: &Budget,
    ) -> Result<()> {
        let copy = source.try_clone().map_err(|_| SOURCE)?;
        let mut entries = Dir::from_fd(source).map_err(|_| SOURCE)?;
        for entry in entries.iter() {
            budget.check()?;
            let entry = entry.map_err(|_| SOURCE)?;
            let name = entry.file_name().to_str().map_err(|_| SOURCE)?;
            if matches!(name, "." | "..") {
                continue;
            }
            let name_os = std::ffi::OsStr::new(name);
            let kind = match entry.file_type() {
                Some(Type::Directory) => SFlag::S_IFDIR,
                Some(Type::File) => SFlag::S_IFREG,
                None => SFlag::from_bits_truncate(
                    fstatat(&copy, name_os, AtFlags::AT_SYMLINK_NOFOLLOW)
                        .map_err(|_| SOURCE)?
                        .st_mode
                        & nix::libc::S_IFMT,
                ),
                _ => return Err(fs::UNSAFE_FILE),
            };
            if kind == SFlag::S_IFDIR && name == ".git" {
                continue;
            }
            let relative = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            fs::relative(&relative)?;
            match kind {
                SFlag::S_IFDIR => self.walk(
                    fs::subdirectory(&copy, name_os, false)?,
                    &relative,
                    destination,
                    budget,
                )?,
                SFlag::S_IFREG => self.add(
                    &relative,
                    fs::regular(&copy, name_os).map_err(|_| fs::UNSAFE_FILE)?,
                    destination,
                    budget,
                )?,
                _ => return Err(fs::UNSAFE_FILE),
            }
        }
        Ok(())
    }

    pub(super) fn archive(
        &mut self,
        source: &Path,
        destination: &Path,
        budget: &Budget,
    ) -> Result<()> {
        let mut archive = zip::ZipArchive::new(fs::open_file(source)?).map_err(|_| ZIP)?;
        if archive.has_duplicate_names() {
            return Err(DUPLICATE);
        }
        if archive.len() > FILE_LIMIT * 2 {
            return Err(TOO_MANY);
        }
        for index in 0..archive.len() {
            budget.check()?;
            let file = archive.by_index(index).map_err(|_| ZIP)?;
            let raw = std::str::from_utf8(file.name_raw()).map_err(|_| ZIP)?;
            let name = raw.strip_suffix('/').unwrap_or(raw).to_owned();
            fs::relative(&name)?;
            let unix_type = file.unix_mode().unwrap_or(0) & 0o170000;
            if unix_type == 0o040000 || (unix_type == 0 && raw.ends_with('/')) {
                continue;
            }
            if unix_type != 0 && unix_type != 0o100000 {
                return Err(fs::UNSAFE_FILE);
            }
            if file.size() > (PACKAGE_LIMIT - self.bytes) as u64 {
                return Err(LARGE);
            }
            self.add(&name, file, destination, budget)?;
        }
        Ok(())
    }

    fn add(
        &mut self,
        name: &str,
        mut reader: impl Read,
        destination: &Path,
        budget: &Budget,
    ) -> Result<()> {
        if !self.seen.insert(name.into()) {
            return Err(DUPLICATE);
        }
        if self.files.len() == FILE_LIMIT {
            return Err(TOO_MANY);
        }
        let mut file = fs::create_file(&destination.join(name))?;
        let mut hash = Sha256::new();
        let mut size = 0;
        let mut buffer = [0; 32 << 10];
        loop {
            budget.check()?;
            let count = reader.read(&mut buffer).map_err(|_| SOURCE)?;
            if count == 0 {
                break;
            }
            size += count;
            if size > PACKAGE_LIMIT - self.bytes {
                return Err(LARGE);
            }
            hash.update(&buffer[..count]);
            file.write_all(&buffer[..count]).map_err(|_| STORAGE)?;
        }
        file.sync_all().map_err(|_| STORAGE)?;
        self.bytes += size;
        self.files.push(PackageFile {
            path: name.into(),
            size: size as u64,
            digest: format!("{:x}", hash.finalize()),
        });
        Ok(())
    }

    pub(super) fn finish(
        &mut self,
        destination: &Path,
        budget: &Budget,
    ) -> Result<(Manifest, String)> {
        let raw = fs::open_file(&destination.join("SKILL.md"))
            .and_then(|file| fs::read(file, 1 << 20))
            .map_err(|_| INVALID_SKILL)?;
        let manifest = manifest(&raw)?;
        self.files.sort_by(|a, b| a.path.cmp(&b.path));
        let mut hash = Sha256::new();
        let mut dirs = BTreeSet::from([destination.to_owned()]);
        for file in &self.files {
            hash.update(format!(
                "{}:{}:{}:{}\n",
                file.path.len(),
                file.path,
                file.size,
                file.digest
            ));
            let path = PathBuf::from(&file.path);
            for parent in path.ancestors().skip(1) {
                dirs.insert(destination.join(parent));
            }
        }
        for dir in dirs.iter().rev() {
            budget.check()?;
            fs::directory(dir, false)?.sync_all().map_err(|_| STORAGE)?;
        }
        Ok((manifest, format!("{:x}", hash.finalize())))
    }
}

fn manifest(raw: &[u8]) -> Result<Manifest> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| INVALID_SKILL)?
        .replace("\r\n", "\n");
    if text.contains('\0') {
        return Err(INVALID_SKILL);
    }
    let (yaml, body) = text
        .strip_prefix("---\n")
        .and_then(|text| text.split_once("\n---\n"))
        .ok_or(FRONT)?;
    if yaml.len() > 64 << 10 {
        return Err(FRONT);
    }
    let mut reader = Frontmatter {
        parser: Parser::new_from_str(yaml),
        anchors: HashMap::new(),
    };
    if reader.next()? != Event::StreamStart
        || reader.next()? != Event::DocumentStart
        || !matches!(reader.next()?, Event::MappingStart(..))
    {
        return Err(FRONT);
    }
    let mut result = Manifest::default();
    let mut seen = HashSet::new();
    loop {
        let event = reader.next()?;
        if event == Event::MappingEnd {
            break;
        }
        let field = reader.scalar(event)?;
        if !seen.insert(field.clone()) {
            return Err(FRONT);
        }
        let value = reader.next()?;
        let target = match field.as_str() {
            "name" => &mut result.name,
            "description" => &mut result.description,
            "license" => &mut result.license,
            "compatibility" => &mut result.compatibility,
            "allowed-tools" => &mut result.allowed_tools,
            "metadata" => {
                result.metadata = reader.metadata(value)?;
                continue;
            }
            _ => return Err(FRONT),
        };
        *target = reader.scalar(value)?;
    }
    let name_ok = result.name.len() <= 64
        && result.name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        });
    if !name_ok
        || result.description.trim().is_empty()
        || fs::invisible(&result.description)
        || result.description.chars().count() > 1024
        || result.compatibility.chars().count() > 500
    {
        return Err(Error::new(
            400,
            "invalid-frontmatter",
            "技能 name、description 或 compatibility 不符合格式与长度要求",
        ));
    }
    if body.trim().is_empty() {
        return Err(Error::new(
            400,
            "invalid-skill",
            "SKILL.md 必须包含技能指令正文",
        ));
    }
    Ok(result)
}

struct Frontmatter<'a> {
    parser: Parser<std::str::Chars<'a>>,
    anchors: HashMap<usize, String>,
}

impl Frontmatter<'_> {
    fn next(&mut self) -> Result<Event> {
        self.parser
            .next_token()
            .map(|value| value.0)
            .map_err(|_| FRONT)
    }

    fn scalar(&mut self, event: Event) -> Result<String> {
        match event {
            Event::Scalar(mut value, style, anchor, tag) => {
                let null = if let Some(tag) = tag {
                    matches!(tag.handle.as_str(), "tag:yaml.org,2002:" | "!!")
                        && tag.suffix == "null"
                } else {
                    style == TScalarStyle::Plain
                        && matches!(value.as_str(), "~" | "null" | "Null" | "NULL")
                };
                if null {
                    value.clear();
                }
                if anchor != 0 {
                    self.anchors.insert(anchor, value.clone());
                }
                Ok(value)
            }
            Event::Alias(anchor) => self.anchors.get(&anchor).cloned().ok_or(FRONT),
            _ => Err(FRONT),
        }
    }

    fn metadata(&mut self, event: Event) -> Result<BTreeMap<String, String>> {
        let mut values = BTreeMap::new();
        if !matches!(event, Event::MappingStart(..)) {
            return match event {
                Event::Scalar(_, TScalarStyle::Plain, _, _) if self.scalar(event)?.is_empty() => {
                    Ok(values)
                }
                _ => Err(FRONT),
            };
        }
        loop {
            let key = self.next()?;
            if key == Event::MappingEnd {
                return Ok(values);
            }
            let key = self.scalar(key)?;
            let value = self.next()?;
            if values.insert(key, self.scalar(value)?).is_some() {
                return Err(FRONT);
            }
        }
    }
}
