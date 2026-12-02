use super::{
    INSTALL_MARKER, ROOT, UNIT,
    host::{self, Linux},
    installed, ipv6_available,
    kernel::{self, Action, Kernel},
    preflight,
    systemd::{self, Install, Systemd},
};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::Path,
};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const SYSTEMD: &str = "/etc/systemd/system";
const SYSTEMD_RUNNING: &str = "/run/systemd/system";
const HELPER: &str = "elysian";
const PREVIOUS: &str = ".elysian-previous";
const INCOMING: &str = ".elysian-incoming";

pub(super) fn systemd() -> Systemd<'static> {
    Systemd::new(Path::new(SYSTEMD), Path::new(ROOT))
}

pub(crate) async fn start(socket: &Path) -> io::Result<()> {
    let managed = Path::new(SYSTEMD_RUNNING).try_exists()?;
    if !managed && !Path::new(ROOT).try_exists()? {
        return if socket.try_exists()? {
            Err(io::Error::other("Docker 防火墙需要正式裸机部署的 systemd"))
        } else {
            // Unmanaged bare-metal smoke tests have neither systemd nor a Docker socket.
            Ok(())
        };
    }
    if !nix::unistd::geteuid().is_root() {
        return Err(io::Error::other("Docker 防火墙管理组件需要 Linux root"));
    }
    let stop = CancellationToken::new();
    let _lifecycle = host::lock(host::LIFECYCLE_LOCK, &stop).await?;
    let owned = installed()?;
    let root = Path::new(ROOT);
    let systemd = systemd();
    systemd.validate()?;
    if !owned {
        systemd.ensure_unpublished()?;
    }
    let ipv6 = ipv6_available();
    timeout(
        host::MAX_TIME,
        preflight::docker_setup(&Linux, socket, ipv6),
    )
    .await
    .map_err(|_| io::Error::other("Docker 防火墙接管预检超时"))??;

    // Hold the kernel lock for preflight and staging only. ExecStartPre acquires it itself.
    let kernel_lock = host::lock(host::LOCK, &stop).await?;
    let mut kernel = Kernel::new(ipv6);
    kernel
        .reconcile(
            &Linux,
            if owned {
                Action::TestExisting
            } else {
                Action::TestInitial
            },
        )
        .await?;
    let mut source = File::open("/proc/self/exe")?;
    if owned {
        if let Err(error) = prepare_helper(root, &mut source) {
            return Err(kernel::join(Some(error), restore_helper(root).err()));
        }
    } else {
        stage(root, &mut source)?;
    }
    drop(kernel_lock);

    let helper = root.join(HELPER);
    let mut install = Install::default();
    let result = async {
        systemd.activate(&Linux, &mut install, &helper).await?;
        let _guard = host::lock(host::LOCK, &stop).await?;
        kernel.reconcile(&Linux, Action::Sync).await
    }
    .await;
    if let Err(error) = result {
        let recovered = if owned {
            recover_existing(&systemd, &install, root).await
        } else {
            // If cleanup fails, leave the marker so an explicit retry can verify ownership.
            remove_owned(&systemd, root).await
        };
        return Err(kernel::join(Some(error), recovered.err()));
    }

    // The new independent watcher is active before removing Docker's old dependency.
    // Keep the proven watcher and restore its former executable if this handoff fails.
    if let Err(error) = systemd.retire_legacy(&Linux).await {
        let recovered = restore_helper(root);
        let result = match recovered {
            Ok(true) => systemd::ensure_watcher(&Linux, &helper).await,
            Ok(false) => Ok(()),
            Err(error) => Err(error),
        };
        return Err(kernel::join(Some(error), result.err()));
    }
    remove_if_present(&root.join(PREVIOUS))
}

pub(crate) async fn remove() -> io::Result<()> {
    let _lifecycle = host::lock(host::LIFECYCLE_LOCK, &CancellationToken::new()).await?;
    if !installed()? {
        return Ok(());
    }
    remove_owned(&systemd(), Path::new(ROOT)).await
}

async fn remove_owned(systemd: &Systemd<'_>, root: &Path) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if ![UNIT, HELPER, PREVIOUS, INCOMING]
            .iter()
            .any(|name| entry.file_name() == *name)
        {
            return Err(io::Error::other(format!(
                "Docker 防火墙目录内有额外文件：{}",
                entry.path().display()
            )));
        }
        host::trusted_file(&entry.path(), u64::MAX)?;
    }
    systemd.remove(&Linux).await?;
    let _kernel = host::lock(host::LOCK, &CancellationToken::new()).await?;
    Kernel::new(ipv6_available())
        .reconcile(&Linux, Action::Remove)
        .await?;
    for name in [INCOMING, PREVIOUS, HELPER, UNIT] {
        remove_if_present(&root.join(name))?;
    }
    fs::remove_dir(root)?;
    systemd::sync_parent(root)
}

async fn recover_existing(systemd: &Systemd<'_>, install: &Install, root: &Path) -> io::Result<()> {
    let restored = restore_helper(root)?;
    let helper = root.join(HELPER);
    systemd
        .recover(&Linux, install, restored.then_some(helper.as_path()))
        .await
}

fn stage(root: &Path, source: &mut File) -> io::Result<()> {
    let parent = root.parent().expect("helper root has parent");
    systemd::directory(parent)?;
    let temporary = parent.join(format!(".docker-firewall-{}", crate::random_id::uuid_v4()?));
    DirBuilder::new().mode(0o700).create(&temporary)?;
    let result = (|| {
        write_file(&temporary.join(HELPER), 0o700, |file| {
            io::copy(source, file).map(|_| ())
        })?;
        write_file(&temporary.join(UNIT), 0o600, |file| {
            file.write_all(INSTALL_MARKER.as_bytes())
        })?;
        File::open(&temporary)?.sync_all()?;
        fs::rename(&temporary, root)?;
        systemd::sync_parent(root)
    })();
    if temporary.exists() {
        let _ = fs::remove_file(temporary.join(HELPER));
        let _ = fs::remove_file(temporary.join(UNIT));
        let _ = fs::remove_dir(&temporary);
    }
    result
}

fn prepare_helper(root: &Path, source: &mut File) -> io::Result<()> {
    let current_path = root.join(HELPER);
    let previous = root.join(PREVIOUS);
    let incoming = root.join(INCOMING);
    remove_if_present(&incoming)?;

    let current = match host::trusted_file(&current_path, u64::MAX) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            restore_helper(root)?;
            host::trusted_file(&current_path, u64::MAX)?
        }
        Err(error) => return Err(error),
    };
    let previous_exists = match host::trusted_file(&previous, u64::MAX) {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    if current.metadata()?.mode() & 0o777 == 0o700 && identical(&current, source)? {
        return Ok(());
    }
    if !previous_exists {
        copy_helper(root, &current, &previous)?;
    }
    copy_helper(root, source, &current_path)
}

fn identical(mut left: &File, mut right: &File) -> io::Result<bool> {
    if left.metadata()?.len() != right.metadata()?.len() {
        return Ok(false);
    }
    let mut left_hash = Sha256::new();
    let mut right_hash = Sha256::new();
    io::copy(&mut left, &mut left_hash)?;
    io::copy(&mut right, &mut right_hash)?;
    use std::io::Seek;
    left.rewind()?;
    right.rewind()?;
    Ok(left_hash.finalize() == right_hash.finalize())
}

fn copy_helper(root: &Path, mut source: &File, target: &Path) -> io::Result<()> {
    let incoming = root.join(INCOMING);
    let result = (|| {
        write_file(&incoming, 0o700, |file| {
            io::copy(&mut source, file)?;
            Ok(())
        })?;
        fs::rename(&incoming, target)?;
        systemd::sync_parent(target)
    })();
    if result.is_err() {
        let _ = remove_if_present(&incoming);
    }
    result
}

fn restore_helper(root: &Path) -> io::Result<bool> {
    let path = root.join(PREVIOUS);
    match host::trusted_file(&path, u64::MAX) {
        Ok(_) => {
            fs::rename(path, root.join(HELPER))?;
            systemd::sync_parent(&root.join(HELPER))?;
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match host::trusted_file(path, u64::MAX) {
        Ok(_) => systemd::unlink(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn write_file(
    path: &Path,
    mode: u32,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(path)?;
    write(&mut file)?;
    file.sync_all()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::symlink,
        path::PathBuf,
        process::{Child, Command},
        sync::Mutex,
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "elysian-firewall-fixture-{}",
                crate::random_id::uuid_v4().unwrap()
            ));
            DirBuilder::new().mode(0o700).create(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Default)]
    struct Watcher {
        child: Mutex<Option<Child>>,
    }

    impl Drop for Watcher {
        fn drop(&mut self) {
            if let Some(child) = self.child.get_mut().unwrap().as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    struct Systemctl<'a> {
        helper: &'a Path,
        systemd: &'a Path,
        watcher: Watcher,
    }

    impl host::Host for Systemctl<'_> {
        async fn read(&self, _: &str) -> io::Result<String> {
            unreachable!()
        }

        async fn run(&self, binary: &str, args: &[&str], _: &str) -> io::Result<String> {
            assert_eq!(binary, "systemctl");
            let watch = systemd::WATCH;
            let mut child = self.watcher.child.lock().unwrap();
            match args {
                ["daemon-reload"] | ["stop", UNIT] => (),
                ["show", "--property=ExecStartPre", "--value", "docker.service"] =>
                    return Ok("argv[]=/usr/bin/env HOME=/var/lib/elysian /opt/elysian/docker-firewall/elysian docker-firewall-sync ; ignore_errors=no".into()),
                ["show", "--property=Requires", "--value", "docker.service"] => {
                    let legacy_link = self.systemd.join("docker.service.requires").join(UNIT);
                    assert!(legacy_link.symlink_metadata().is_err());
                }
                ["enable", "--now", unit] | ["restart", unit] if *unit == watch => {
                    if args[0] == "restart" && let Some(mut previous) = child.take() {
                        previous.kill()?;
                        previous.wait()?;
                    }
                    if child.is_none() {
                        *child = Some(Command::new(self.helper).arg("60").spawn()?);
                    }
                }
                ["is-active", "--quiet", unit] if *unit == watch => {
                    if child.is_none() {
                        return Err(io::Error::other("watcher inactive"));
                    }
                }
                ["show", "--property=MainPID", "--value", unit] if *unit == watch =>
                    return Ok(child.as_ref().map_or(0, Child::id).to_string()),
                ["disable", "--now", unit] if *unit == watch => {
                    if let Some(mut previous) = child.take() {
                        previous.kill()?;
                        previous.wait()?;
                    }
                }
                _ => panic!("unexpected systemctl arguments: {args:?}"),
            }
            Ok(String::new())
        }
    }

    #[tokio::test]
    #[ignore = "requires isolated Linux root for ownership and executable identity checks"]
    async fn helper_upgrade_and_recovery_keep_a_verified_watcher() {
        assert!(nix::unistd::geteuid().is_root());
        let fixture = Fixture::new();
        let root = fixture.0.join("guard");
        let unit_dir = fixture.0.join("system");
        let requires = unit_dir.join("docker.service.requires");
        fs::create_dir_all(&requires).unwrap();
        let mut old = File::open("/bin/sleep").unwrap();
        stage(&root, &mut old).unwrap();
        assert!(host::installed(&root, UNIT, INSTALL_MARKER).unwrap());

        let marker = root.join(UNIT);
        symlink(&marker, unit_dir.join(UNIT)).unwrap();
        symlink(format!("../{UNIT}"), requires.join(UNIT)).unwrap();
        let systemd = Systemd::new(&unit_dir, &root);
        systemd.validate().unwrap();
        let helper = root.join(HELPER);
        let host = Systemctl {
            helper: &helper,
            systemd: &unit_dir,
            watcher: Watcher::default(),
        };
        systemd
            .activate(&host, &mut Install::default(), &helper)
            .await
            .unwrap();
        let first_pid = host.watcher.child.lock().unwrap().as_ref().unwrap().id();
        systemd.retire_legacy(&host).await.unwrap();

        let next = fixture.0.join("payload");
        let mut next_bytes = fs::read(&helper).unwrap();
        next_bytes.push(0);
        fs::write(&next, &next_bytes).unwrap();
        let mut install = Install::default();
        prepare_helper(&root, &mut File::open(&next).unwrap()).unwrap();
        assert_eq!(fs::read(&helper).unwrap(), next_bytes);
        assert_eq!(
            fs::read(root.join(PREVIOUS)).unwrap(),
            fs::read("/bin/sleep").unwrap()
        );

        systemd
            .activate(&host, &mut install, &helper)
            .await
            .unwrap();
        let second_pid = host.watcher.child.lock().unwrap().as_ref().unwrap().id();
        assert_ne!(first_pid, second_pid);
        assert!(restore_helper(&root).unwrap());
        systemd
            .recover(&host, &install, Some(&helper))
            .await
            .unwrap();
        let recovered_pid = host.watcher.child.lock().unwrap().as_ref().unwrap().id();
        assert_ne!(second_pid, recovered_pid);
        assert_eq!(fs::read(&helper).unwrap(), fs::read("/bin/sleep").unwrap());

        let hook = unit_dir.join("docker.service.d/40-elysian-firewall.conf");
        let content = fs::read(&hook).unwrap();
        fs::write(&hook, b"administrator hook").unwrap();
        assert!(systemd.remove(&host).await.is_err());
        assert!(host.watcher.child.lock().unwrap().is_some());
        fs::write(&hook, content).unwrap();
        systemd.remove(&host).await.unwrap();
        assert!(host.watcher.child.lock().unwrap().is_none());
        assert!(!hook.exists());
        assert!(marker.exists());
    }
}
