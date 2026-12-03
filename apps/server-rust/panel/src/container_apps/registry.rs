use super::{
    Error, Result, Service, files::FileEntry, lock_error, normalize_relative, timestamp,
    validate_slug,
};
use crate::atomic_file::atomic_write;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, ErrorKind},
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    time::SystemTime,
};

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct Record {
    slug: String,
    display_name: String,
    created_at: String,
    directory: PathBuf,
}

#[derive(Serialize)]
pub(crate) struct AppView {
    #[serde(flatten)]
    pub(super) record: Record,
    pub(crate) files: Vec<FileEntry>,
}

impl Service {
    fn load(&self) -> Result<Vec<Record>> {
        let bytes = match fs::read(&self.registry) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut records: Vec<Record> = serde_json::from_slice::<Option<_>>(&bytes)
            .map_err(|_| {
                io::Error::other(format!(
                    "容器工作区登记表损坏，请在服务器上检查 {}",
                    self.registry.display()
                ))
            })?
            .unwrap_or_default();
        for (index, record) in records.iter().enumerate() {
            if validate_slug(&record.slug).is_err() {
                return Err(io::Error::other(format!(
                    "容器工作区登记表第 {} 条记录的标识无效",
                    index + 1
                ))
                .into());
            }
            if record.directory.as_os_str().is_empty() || record.created_at.is_empty() {
                return Err(io::Error::other(format!(
                    "容器工作区登记表第 {} 条记录缺少必要字段",
                    index + 1
                ))
                .into());
            }
        }
        records.sort_by(|left, right| left.slug.cmp(&right.slug));
        Ok(records)
    }

    fn save(&self, records: &[Record]) -> Result<()> {
        let mut bytes = serde_json::to_vec_pretty(records).map_err(io::Error::other)?;
        bytes.push(b'\n');
        atomic_write(&self.registry, &bytes)?;
        Ok(())
    }

    fn view(&self, mut record: Record) -> Result<AppView> {
        record.directory = self.root.join(&record.slug);
        let files = super::files::list(&record.directory)?;
        Ok(AppView { record, files })
    }

    pub(crate) fn list(&self) -> Result<Vec<AppView>> {
        let records = {
            let _guard = self.records.lock().map_err(lock_error)?;
            self.load()?
        };
        records
            .into_iter()
            .map(|record| self.view(record))
            .collect()
    }

    pub(crate) fn create(
        &self,
        slug: &str,
        display_name: &str,
        now: SystemTime,
    ) -> Result<AppView> {
        validate_slug(slug)?;
        let display_name = if display_name.trim().is_empty() {
            slug
        } else {
            display_name
        };
        if display_name.len() > 80 {
            return Err(Error::Invalid("工作区展示名不得超过 80 个字符".into()));
        }
        let alphanumeric =
            |ch: char| ch.is_ascii_alphanumeric() || ('\u{4e00}'..='\u{9fa5}').contains(&ch);
        let mut chars = display_name.chars();
        if !chars.next().is_some_and(alphanumeric)
            || !chars.all(|ch| alphanumeric(ch) || matches!(ch, ' ' | '.' | '_' | '-'))
        {
            return Err(Error::Invalid("工作区展示名包含不允许的字符".into()));
        }
        let _guard = self.records.lock().map_err(lock_error)?;
        let mut records = self.load()?;
        if records.iter().any(|record| record.slug == slug) {
            return Err(Error::Conflict(format!(
                "工作区名称已存在，请换一个：{slug}"
            )));
        }
        let directory = self.root.join(slug);
        let record = Record {
            slug: slug.into(),
            display_name: display_name.into(),
            created_at: timestamp(now)?,
            directory,
        };
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.root)?;
        match fs::DirBuilder::new().mode(0o700).create(&record.directory) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                return Err(Error::Conflict(format!(
                    "目录 {} 已存在但不属于面板工作区，请先在服务器上确认它再新建同名工作区",
                    record.directory.display()
                )));
            }
            Err(error) => return Err(error.into()),
        }
        records.push(record);
        let record = records.last().expect("appended record");
        if let Err(error) = self.save(&records) {
            let _ = fs::remove_dir(&record.directory);
            return Err(error);
        }
        self.view(records.pop().expect("appended record"))
    }

    pub(super) fn lookup(&self, slug: &str) -> Result<Record> {
        validate_slug(slug)?;
        let _guard = self.records.lock().map_err(lock_error)?;
        self.load()?
            .into_iter()
            .find(|record| record.slug == slug)
            .ok_or_else(|| Error::missing_workspace(slug))
    }

    pub(super) fn agent_records(&self) -> Result<Vec<Record>> {
        let _guard = self.records.lock().map_err(lock_error)?;
        self.load()
    }

    pub(crate) fn list_files(&self, slug: &str) -> Result<Vec<FileEntry>> {
        Ok(self.view(self.lookup(slug)?)?.files)
    }

    pub(crate) fn remove(&self, slug: &str) -> Result<()> {
        validate_slug(slug)?;
        let _guard = self.records.lock().map_err(lock_error)?;
        let mut records = self.load()?;
        let index = records
            .iter()
            .position(|record| record.slug == slug)
            .ok_or_else(|| Error::missing_workspace(slug))?;
        let directory = self.root.join(slug);
        // remove_dir_all does not follow symlinks, including links inside the workspace.
        match fs::remove_dir_all(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        records.remove(index);
        self.save(&records)
    }

    pub(crate) fn resolve_path<'a>(&self, slug: &str, path: &'a str) -> Result<(PathBuf, &'a str)> {
        Ok((self.directory(slug)?, normalize_relative(path)?))
    }

    pub(crate) fn directory(&self, slug: &str) -> Result<PathBuf> {
        let record = self.lookup(slug)?;
        let directory = self.root.join(record.slug);
        match fs::symlink_metadata(&directory) {
            Ok(info) if info.is_dir() => {}
            Ok(_) => return Err(io::Error::other("工作区路径不是目录").into()),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Err(Error::missing_workspace(slug));
            }
            Err(error) => return Err(error.into()),
        };
        Ok(directory)
    }
}
