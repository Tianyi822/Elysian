mod script;

use super::{
    Config, Error, Task, Websites, artifact::relative, blocking, check_cancel, failed, invalid,
    io_failure, tool_default,
};
use crate::websites::{
    sources::{Limits, analysis::Candidate, archive::extract_docker_archive, limit},
    versions::triple,
};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};
use tokio::io::AsyncWriteExt;
use tokio_util::{io::SyncIoBridge, sync::CancellationToken};

impl Websites {
    pub(super) async fn build_source(
        &self,
        task: &Task,
        c: &Candidate,
        cfg: &Config,
        workspace: &Path,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let source = self.sources.content(task.source_id());
        let relative = relative(&c.directory)?;
        let workspace_path = workspace.to_owned();
        let source = blocking(move || {
            let input = fs::canonicalize(source).map_err(io_failure)?.join(relative);
            if fs::canonicalize(&input).map_err(io_failure)? != input {
                return Err(invalid("来源目录经过符号链接"));
            }
            fs::create_dir(workspace_path).map_err(io_failure)?;
            Ok(input)
        })
        .await?;
        self.update_deployment(task.id(), |task| {
            task.set("state", "building");
            task.set("stage", "准备精确版本构建镜像");
        })
        .await?;
        let engine = self.engine();
        let image = task.text("buildImage");
        let ((), arch) = until_cancelled(cancel, async {
            tokio::try_join!(
                engine.website_fetch_image(image),
                engine.website_build_arch()
            )
            .map_err(Error::Engine)
        })
        .await?;
        let owner = self.sources.owner().await?;
        let (command, image) = (script::render(c, cfg, arch), image.to_owned());
        let build = format!("elysian-website-deploy-{}-build", task.id());
        let checkpoint = build.clone();
        self.update_deployment(task.id(), move |task| {
            task.set("buildContainer", checkpoint);
            task.set("stage", "安装依赖、测试与构建");
        })
        .await?;
        let container = engine
            .create_website_container(&build, &build_spec(task.id(), &image, &command, &owner))
            .await
            .map_err(Error::Engine)?;
        let outcome = async {
            self.send_workspace(&container, source, cancel).await?;
            self.install_build_tool(task.id(), c, cfg, &container, workspace, cancel)
                .await?;
            self.run_builder(task.id(), &container, cancel).await?;
            let output = self
                .fetch_archive(
                    &container,
                    "/app/.elysian-export",
                    workspace.join("export"),
                    cancel,
                )
                .await?;
            let dst = workspace.join("app");
            let cancelled = cancel.clone();
            blocking(move || {
                let archive = File::open(output.join("app.tar")).map_err(io_failure)?;
                fs::create_dir(&dst).map_err(io_failure)?;
                extract_docker_archive(archive, &dst, Limits::default(), &cancelled, None)
                    .map_err(io_failure)?;
                fs::remove_dir_all(output).map_err(io_failure)
            })
            .await
        }
        .await;
        engine
            .cleanup_website_build(&build, &owner)
            .await
            .map_err(Error::Engine)?;
        self.update_deployment(task.id(), |task| task.clear("buildContainer"))
            .await?;
        outcome
    }

    async fn install_build_tool(
        &self,
        task: &str,
        c: &Candidate,
        cfg: &Config,
        build: &str,
        work: &Path,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        if c.wrapper || !matches!(c.tool.as_str(), "maven" | "gradle") {
            return Ok(());
        }
        let version = if cfg.tool_version.is_empty() {
            tool_default(c)
        } else {
            &cfg.tool_version
        };
        if !triple(version) {
            return Err(invalid("构建工具需要精确版本"));
        }
        let (image, paths) = if c.tool == "maven" {
            (
                format!("maven:{version}-eclipse-temurin-21"),
                "/usr/share/maven",
            )
        } else {
            (format!("gradle:{version}-jdk21"), "/opt/gradle")
        };
        let engine = self.engine();
        until_cancelled(cancel, async {
            engine
                .website_fetch_image(&image)
                .await
                .map_err(Error::Engine)
        })
        .await?;
        let owner = self.sources.owner().await?;
        let name = format!("elysian-website-deploy-{task}-tool");
        let checkpoint = name.clone();
        self.update_deployment(task, move |task| task.set("auxContainers", [checkpoint]))
            .await?;
        let container = engine
            .create_website_container(&name, &build_spec(task, &image, "true", &owner))
            .await
            .map_err(Error::Engine)?;
        let tree = work.join("tool");
        let files = tree.join(".elysian-tools").join(&c.tool);
        let result = async {
            self.fetch_archive(&container, paths, files, cancel).await?;
            self.send_workspace(build, tree.clone(), cancel).await?;
            tokio::fs::remove_dir_all(tree).await.map_err(io_failure)
        }
        .await;
        engine
            .cleanup_website_build(&name, &owner)
            .await
            .map_err(Error::Engine)?;
        self.update_deployment(task, |task| task.clear("auxContainers"))
            .await?;
        result
    }

    async fn run_builder(
        &self,
        task: &str,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let engine = self.engine();
        let ledger = self.deployments.clone();
        let task = task.to_owned();
        let output = blocking(move || ledger.log_file(&task)).await?;
        engine
            .set_website_container_running(id, true)
            .await
            .map_err(Error::Engine)?;
        until_cancelled(cancel, async {
            let (code, ()) = tokio::try_join!(
                engine.wait_website_container(id),
                engine.website_build_logs(id, tokio::fs::File::from_std(output)),
            )
            .map_err(Error::Engine)?;
            if code != 0 {
                return Err(failed(format!("容器执行失败，退出码 {code}")));
            }
            Ok(())
        })
        .await
    }

    async fn send_workspace(
        &self,
        id: &str,
        root: PathBuf,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let (reader, writer) = tokio::io::duplex(64 << 10);
        let bridge = SyncIoBridge::new(writer);
        let stop = cancel.clone();
        let tar = blocking(move || write_workspace(&root, bridge, &stop));
        let sent = until_cancelled(cancel, async {
            self.engine()
                .website_build_put(id, reader)
                .await
                .map_err(Error::Engine)
        });
        let (sent, packed) = tokio::join!(sent, tar);
        sent?;
        packed
    }

    async fn fetch_archive(
        &self,
        id: &str,
        from: &str,
        to: PathBuf,
        cancel: &CancellationToken,
    ) -> Result<PathBuf, Error> {
        let base = Path::new(from)
            .file_name()
            .expect("container archive directory")
            .to_owned();
        let (reader, mut writer) = tokio::io::duplex(64 << 10);
        let bridge = SyncIoBridge::new(reader);
        let stopped = cancel.clone();
        let output = to.clone();
        let limits = Limits::default();
        let unpacked = blocking(move || {
            fs::create_dir_all(&output).map_err(io_failure)?;
            extract_docker_archive(bridge, &output, limits, &stopped, Some(Path::new(&base)))
                .map_err(io_failure)
        });
        let received = until_cancelled(cancel, async move {
            let mut stream = self
                .engine()
                .website_archive(id, from)
                .await
                .map_err(Error::Engine)?;
            let mut remaining = limits
                .expanded
                .saturating_add(limits.entries.saturating_mul(1024));
            while let Some(bytes) = stream
                .next_chunk()
                .await
                .map_err(|_| failed("构建工作区导出中断"))?
            {
                remaining = remaining
                    .checked_sub(bytes.len() as u64)
                    .ok_or_else(|| failed("构建工作区导出超限"))?;
                writer.write_all(&bytes).await.map_err(io_failure)?;
            }
            Ok(())
        });
        let (received, unpacked) = tokio::join!(received, unpacked);
        unpacked?;
        received?;
        Ok(to)
    }
}

fn build_spec(task: &str, image: &str, command: &str, owner: &str) -> Value {
    json!({
        "Image": image, "WorkingDir": "/app", "User": "65532:65532",
        "Entrypoint": [], "Cmd": ["sh", "-c", command],
        "Env": [
            "HOME=/tmp", "NPM_CONFIG_PREFIX=/app/.elysian-tools/npm", "GOCACHE=/tmp/go-cache",
            "GOMODCACHE=/tmp/go-mod", "GRADLE_USER_HOME=/tmp/gradle", "MAVEN_CONFIG=/tmp/.m2"
        ],
        "Labels": {
            "elysian.managed": "true", "elysian.website.build": "true",
            "elysian.website.deployment-owner": owner, "elysian.website.deployment-job": task,
        },
        "HostConfig": {
            "Memory": limit("ELYSIAN_DEPLOY_MEMORY_BYTES", 2 << 30),
            "NanoCpus": limit("ELYSIAN_DEPLOY_CPUS", 2).saturating_mul(1_000_000_000),
            "PidsLimit": 512, "CapDrop": ["ALL"], "SecurityOpt": ["no-new-privileges:true"],
            "RestartPolicy": {"Name":"no"},
            "Tmpfs": {"/tmp": "rw,exec,nosuid,nodev,size=536870912,mode=1777"},
            "LogConfig": {"Type":"json-file", "Config":{"max-size":"10m","max-file":"1"}}
        }
    })
}

async fn until_cancelled<T>(
    cancel: &CancellationToken,
    action: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(failed("部署已停止或超过执行时限")),
        result = action => result,
    }
}

fn write_workspace(
    root: &Path,
    output: impl Write,
    cancel: &CancellationToken,
) -> Result<(), Error> {
    let mut tar = tar::Builder::new(output);
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        check_cancel(cancel)?;
        let metadata = fs::symlink_metadata(&path).map_err(io_failure)?;
        let relative = path.strip_prefix(root).expect("workspace entry");
        let name = Path::new("app").join(relative);
        let mut header = tar::Header::new_gnu();
        header.set_uid(65532);
        header.set_gid(65532);
        let mode = metadata.permissions().mode() & 0o777;
        if metadata.is_dir() {
            header.set_entry_type(tar::EntryType::Directory);
            header.set_mode(mode | 0o700);
            header.set_size(0);
            tar.append_data(&mut header, &name, io::empty())
                .map_err(io_failure)?;
            for entry in fs::read_dir(path).map_err(io_failure)? {
                let entry = entry.map_err(io_failure)?;
                if entry.file_name() != ".git" {
                    pending.push(entry.path());
                }
            }
        } else if metadata.is_file() {
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(mode | 0o600);
            header.set_size(metadata.len());
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(
                    (nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_NONBLOCK).bits(),
                )
                .open(path)
                .map_err(io_failure)?;
            let data = CancelRead(file, cancel);
            tar.append_data(&mut header, &name, data)
                .map_err(io_failure)?;
        } else {
            return Err(invalid("工作区包含链接或特殊文件"));
        }
    }
    tar.finish().map_err(io_failure)
}

struct CancelRead<'a>(File, &'a CancellationToken);

impl Read for CancelRead<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.1.is_cancelled() {
            return Err(io::Error::other("部署已停止或超过执行时限"));
        }
        self.0.read(output)
    }
}
