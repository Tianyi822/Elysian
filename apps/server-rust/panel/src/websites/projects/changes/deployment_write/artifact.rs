use super::{
    Config, Error, Source, SourceMode, Task, Websites, blocking, check_cancel, invalid, io_failure,
};
use crate::websites::sources::analysis::{Candidate, java::jar_info};
use regex::Regex;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

impl Websites {
    pub(super) async fn prepare_artifact(
        &self,
        task: &Task,
        source: &Source,
        candidate: &Candidate,
        config: &Config,
        cancel: &CancellationToken,
    ) -> Result<Option<(PathBuf, String)>, Error> {
        let workspace = self.deployments.work(task.id());
        let app = workspace.join("app");
        if !regular(&workspace.join(".ready")).await? {
            if matches!(source.mode, SourceMode::Artifact) || candidate.kind == "html" {
                let content = self.sources.content(task.source_id());
                let relative = relative(&candidate.directory)?;
                let destination = app.clone();
                let root = workspace.clone();
                let cancelled = cancel.clone();
                blocking(move || {
                    let input = fs::canonicalize(content)
                        .map_err(io_failure)?
                        .join(relative);
                    if fs::canonicalize(&input).map_err(io_failure)? != input {
                        return Err(invalid("来源目录经过符号链接"));
                    }
                    fs::create_dir(&root).map_err(io_failure)?;
                    copy_tree(&input, &destination, &cancelled)
                })
                .await?;
                self.deployment_log(task.id(), "已构建产物或静态目录：跳过测试与构建")
                    .await;
            } else {
                self.build_source(task, candidate, config, &workspace, cancel)
                    .await?;
            }
            let ready = workspace.join(".ready");
            blocking(move || {
                crate::atomic_file::atomic_write(&ready, b"ready").map_err(io_failure)
            })
            .await?;
        }
        check_cancel(cancel)?;
        if task.text("testResult") == "pending" {
            self.update_deployment(task.id(), |task| task.set("testResult", "passed"))
                .await?;
        }
        let root = app.clone();
        let pattern = artifact_pattern(candidate, config).to_owned();
        let target = config.target.clone();
        let artifacts = blocking(move || find_artifacts(&root, &pattern, &target)).await?;
        if artifacts.len() != 1 {
            self.update_deployment(task.id(), move |task| {
                task.set("state", "awaiting-config");
                task.set("stage", "请选择唯一部署产物");
                task.set("artifacts", artifacts);
            })
            .await?;
            return Ok(None);
        }
        let root = app.clone();
        let matched = artifacts[0].clone();
        let c = candidate.clone();
        let cfg = (
            config.entry.clone(),
            config.runtime_version.clone(),
            config.target.clone(),
        );
        let suggestion = blocking(move || suggest(&root, &matched, &c, cfg)).await?;
        if config.target == "service"
            && (config.command.is_empty()
                || (candidate.kind == "java"
                    && candidate.suggested_command.is_empty()
                    && config.artifact.is_empty()))
        {
            self.update_deployment(task.id(), move |task| {
                task.set("state", "awaiting-config");
                task.set("stage", "确认产物与启动命令");
                task.set("artifacts", artifacts);
                task.set("suggestedCommand", suggestion);
            })
            .await?;
            return Ok(None);
        }
        Ok(Some((
            app,
            artifacts.into_iter().next().expect("one artifact"),
        )))
    }

    pub(super) async fn deployment_log(&self, id: &str, text: &str) {
        let ledger = self.deployments.clone();
        let id = id.to_owned();
        let bytes = format!("{text}\n");
        if let Err(error) = blocking(move || ledger.append_log(&id, bytes.as_bytes())).await {
            eprintln!("网站部署日志写入失败：{error}");
        }
    }
}

async fn regular(path: &Path) -> Result<bool, Error> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(invalid("构建产物完成标记无效")),
        Err(cause) if cause.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(cause) => Err(io_failure(cause)),
    }
}

pub(super) fn relative(name: &str) -> Result<PathBuf, Error> {
    if name.contains(['\\', '\0']) || name.as_bytes().get(1) == Some(&b':') {
        return Err(invalid("压缩包包含不安全路径"));
    }
    let mut clean = PathBuf::new();
    for component in Path::new(name).components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir if clean.pop() => {}
            _ => return Err(invalid("压缩包包含路径穿越")),
        }
    }
    Ok(clean)
}

fn artifact_pattern<'a>(candidate: &Candidate, config: &'a Config) -> &'a str {
    if !config.artifact.is_empty() {
        return &config.artifact;
    }
    match candidate.tool.as_str() {
        "javac" => "app.jar",
        "maven" => "target/*.jar",
        "gradle" if candidate.build_steps.len() > 1 => "build/install/*",
        "gradle" => "build/libs/*.jar",
        "go" => "server",
        "npm" | "pnpm" | "yarn" | "bun" if config.target == "static" => "*",
        _ => ".",
    }
}

fn find_artifacts(root: &Path, pattern: &str, target: &str) -> Result<Vec<String>, Error> {
    let pattern = relative(pattern)?;
    let mut paths = vec![root.to_path_buf()];
    for part in pattern.components() {
        let part = part
            .as_os_str()
            .to_str()
            .ok_or_else(|| invalid("产物路径模式无效"))?;
        let mut next = Vec::new();
        let match_name = part
            .contains(['*', '?', '['])
            .then(|| glob(part))
            .transpose()?;
        for base in paths {
            if !base.is_dir() {
                continue;
            }
            if let Some(matcher) = &match_name {
                for entry in fs::read_dir(base).map_err(io_failure)? {
                    let entry = entry.map_err(io_failure)?;
                    if entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| matcher.is_match(name))
                    {
                        next.push(entry.path());
                    }
                }
            } else {
                next.push(base.join(part));
            }
        }
        paths = next;
    }
    paths.sort_unstable();
    let mut result = Vec::new();
    for path in paths {
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_file() && !metadata.is_dir() {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .expect("artifact is below workspace");
        let name = relative.to_str().ok_or_else(|| invalid("产物路径无效"))?;
        if ["-sources.jar", "-javadoc.jar", ".original"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
        {
            continue;
        }
        if target != "static" || (metadata.is_dir() && is_file(&path.join("index.html"))) {
            result.push(if name.is_empty() {
                ".".into()
            } else {
                name.into()
            });
        }
    }
    if result.is_empty() && target == "static" {
        result.extend(
            ["dist", "build", "out", "."]
                .into_iter()
                .filter(|dir| is_file(&root.join(dir).join("index.html")))
                .map(str::to_owned),
        );
    }
    Ok(result)
}

fn glob(pattern: &str) -> Result<Regex, Error> {
    let mut output = String::from("(?s)^");
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '*' => output.push_str(".*"),
            '?' => output.push('.'),
            '[' => {
                output.push('[');
                let mut any = false;
                for ch in chars.by_ref() {
                    if ch == ']' {
                        any = true;
                        break;
                    }
                    if matches!(ch, '[' | '&' | '~' | '|') {
                        output.push('\\');
                    }
                    output.push(ch);
                }
                if !any {
                    return Err(invalid("产物路径模式无效"));
                }
                output.push(']');
            }
            _ => output.push_str(&regex::escape(ch.encode_utf8(&mut [0; 4]))),
        }
    }
    output.push('$');
    Regex::new(&output).map_err(|_| invalid("产物路径模式无效"))
}

fn is_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
}

fn suggest(
    root: &Path,
    artifact: &str,
    candidate: &Candidate,
    config: (String, String, String),
) -> Result<String, Error> {
    let (entry, runtime, target) = config;
    if target == "static" {
        return Ok(String::new());
    }
    if candidate.kind != "java" {
        return Ok(candidate.suggested_command.clone());
    }
    let path = root.join(relative(artifact)?);
    if artifact.ends_with(".jar") {
        let (main, version) = jar_info(&path).map_err(|_| invalid("JAR 产物损坏"))?;
        if u64::from(version) > super::request::major(&runtime) {
            return Err(invalid(
                "构建产物的 Java 字节码版本高于所选 JRE，请调整运行版本后重新部署",
            ));
        }
        let classpath = |name| format!("java -cp '/app/app.jar:/app/lib/*' {name}");
        if !main.is_empty() {
            if path.with_file_name("dependencies").is_dir() || root.join("lib").is_dir() {
                return Ok(classpath(&main));
            }
            return Ok("java -jar /app/app.jar".into());
        }
        let entry = if entry.is_empty() && candidate.entries.len() == 1 {
            &candidate.entries[0]
        } else {
            &entry
        };
        return Ok(if entry.is_empty() {
            String::new()
        } else {
            classpath(entry)
        });
    }
    if let Ok(mut entries) = fs::read_dir(path.join("bin"))
        && let (Some(Ok(entry)), None) = (entries.next(), entries.next())
    {
        return Ok(format!("/app/bin/{}", entry.file_name().to_string_lossy()));
    }
    Ok(String::new())
}

pub(super) fn copy_release(
    root: &Path,
    artifact: &str,
    destination: &Path,
    kind: &str,
    cancel: &CancellationToken,
) -> Result<(), Error> {
    let source = root.join(relative(artifact)?);
    let metadata = fs::symlink_metadata(&source).map_err(io_failure)?;
    if metadata.is_dir() {
        return copy_tree(&source, destination, cancel);
    }
    fs::create_dir(destination).map_err(io_failure)?;
    let original = source.file_name().ok_or_else(|| invalid("产物路径无效"))?;
    let filename = if kind == "java" && artifact.ends_with(".jar") {
        std::ffi::OsStr::new("app.jar")
    } else if kind == "go" {
        std::ffi::OsStr::new("server")
    } else {
        original
    };
    let output = destination.join(filename);
    copy_file(&source, &output, cancel)?;
    if kind == "go" {
        fs::set_permissions(&output, fs::Permissions::from_mode(0o755)).map_err(io_failure)?;
    }
    if kind == "java" {
        for libraries in [source.with_file_name("dependencies"), root.join("lib")] {
            if fs::symlink_metadata(&libraries).is_ok_and(|meta| meta.is_dir()) {
                let lib = destination.join("lib");
                if !lib.exists() {
                    fs::create_dir(&lib).map_err(io_failure)?;
                }
                copy_contents(&libraries, &lib, cancel)?;
            }
        }
    }
    Ok(())
}

fn copy_tree(source: &Path, target: &Path, cancel: &CancellationToken) -> Result<(), Error> {
    fs::create_dir(target).map_err(io_failure)?;
    copy_contents(source, target, cancel)
}

fn copy_contents(source: &Path, target: &Path, cancel: &CancellationToken) -> Result<(), Error> {
    let mut pending = vec![(source.to_path_buf(), target.to_path_buf())];
    while let Some((source, target)) = pending.pop() {
        check_cancel(cancel)?;
        for entry in fs::read_dir(source).map_err(io_failure)? {
            let entry = entry.map_err(io_failure)?;
            if entry.file_name() == ".git" {
                continue;
            }
            let path = entry.path();
            let output = target.join(entry.file_name());
            if entry.file_type().map_err(io_failure)?.is_dir() {
                fs::create_dir_all(&output).map_err(io_failure)?;
                pending.push((path, output));
            } else {
                copy_file(&path, &output, cancel)?;
            }
        }
    }
    Ok(())
}

fn copy_file(source: &Path, target: &Path, cancel: &CancellationToken) -> Result<(), Error> {
    let flags = (nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_NONBLOCK).bits();
    let mut input = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(source)
        .map_err(io_failure)?;
    let metadata = input.metadata().map_err(io_failure)?;
    if !metadata.is_file() {
        return Err(invalid("产物包含链接或特殊文件"));
    }
    let mut output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(metadata.permissions().mode() & 0o777)
        .open(target)
        .map_err(io_failure)?;
    let mut buffer = [0_u8; 64 << 10];
    loop {
        check_cancel(cancel)?;
        let n = input.read(&mut buffer).map_err(io_failure)?;
        if n == 0 {
            break;
        }
        output.write_all(&buffer[..n]).map_err(io_failure)?;
    }
    File::sync_all(&output).map_err(io_failure)
}
