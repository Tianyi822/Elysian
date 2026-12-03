use super::{FailureKind, Result};
use nix::{
    dir::Dir,
    fcntl::{AtFlags, OFlag, open, openat},
    sys::stat::{Mode, SFlag, fstat, fstatat},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    os::fd::OwnedFd,
    path::{Component, Path, PathBuf},
};

const DIR: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);
const ENTRY_LIMIT: usize = 4096;
const DEPTH_LIMIT: usize = 32;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DirectoryGrant {
    pub path: String,
    pub access: Access,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    Ro,
    Rw,
}

impl DirectoryGrant {
    pub(super) fn read_only(&self) -> bool {
        self.access == Access::Ro
    }
}

pub(super) async fn inspect(root: Option<PathBuf>, grants: Vec<DirectoryGrant>) -> Result<()> {
    if grants.is_empty() {
        return Ok(());
    }
    tokio::task::spawn_blocking(move || validate(root.as_deref(), &grants))
        .await
        .map_err(|_| FailureKind::Directory)?
        .map_err(Into::into)
}

fn validate(
    root: Option<&Path>,
    grants: &[DirectoryGrant],
) -> std::result::Result<(), FailureKind> {
    let root = root
        .filter(|path| canonical(path) && *path != Path::new("/"))
        .ok_or(FailureKind::Directory)?;
    if grants.len() > 16 {
        return Err(FailureKind::Directory);
    }
    let mut seen = HashSet::new();
    for grant in grants {
        let path = Path::new(&grant.path);
        if !allowed_path(root, path, &grant.path) || !seen.insert(path) {
            return Err(FailureKind::Directory);
        }
        let mut count = 0;
        scan(&open_trusted(path)?, 0, &mut count)?;
    }
    Ok(())
}

fn canonical(path: &Path) -> bool {
    path.is_absolute()
        && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
}

fn allowed_path(root: &Path, path: &Path, text: &str) -> bool {
    const BLOCKED: &[&str] = &[
        "/etc",
        "/proc",
        "/sys",
        "/dev",
        "/run",
        "/root",
        "/usr",
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/boot",
        "/var/run",
        "/var/log",
        "/var/cache",
        "/var/spool",
        "/var/lib/docker",
        "/var/lib/containerd",
        "/var/lib/elysian",
        "/var/lib/apt",
        "/var/lib/dpkg",
        "/var/lib/systemd",
    ];
    text.len() <= 4096
        && !text.chars().any(char::is_control)
        && !text.contains(':')
        && canonical(path)
        && path.starts_with(root)
        && path != root
        && !BLOCKED
            .iter()
            .any(|dir| path.starts_with(dir) || Path::new(dir).starts_with(path))
        && !text
            .split('/')
            .any(|part| matches!(part, ".Elysian" | ".ssh" | ".aws" | ".docker"))
}

fn open_trusted(path: &Path) -> std::result::Result<OwnedFd, FailureKind> {
    let mut fd = open("/", DIR, Mode::empty()).map_err(|_| FailureKind::Directory)?;
    for part in path.components() {
        if let Component::Normal(part) = part {
            let stat = fstat(&fd).map_err(|_| FailureKind::Directory)?;
            // The Docker daemon resolves the host path separately. Each ancestor
            // must keep the checked directory from being replaced in that gap.
            if stat.st_uid != 0 || stat.st_mode & 0o022 != 0 {
                return Err(FailureKind::Directory);
            }
            fd = openat(&fd, part, DIR, Mode::empty()).map_err(|_| FailureKind::Directory)?;
        }
    }
    Ok(fd)
}

fn scan(dir: &OwnedFd, depth: usize, count: &mut usize) -> std::result::Result<(), FailureKind> {
    if depth > DEPTH_LIMIT {
        return Err(FailureKind::Directory);
    }
    let mut listing =
        Dir::openat(dir, ".", DIR, Mode::empty()).map_err(|_| FailureKind::Directory)?;
    for entry in listing.iter() {
        let entry = entry.map_err(|_| FailureKind::Directory)?;
        let name = entry.file_name();
        let bytes = name.to_bytes();
        if matches!(bytes, b"." | b"..") {
            continue;
        }
        *count += 1;
        if *count > ENTRY_LIMIT || secret_name(&String::from_utf8_lossy(bytes)) {
            return Err(FailureKind::Directory);
        }
        let before =
            fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(|_| FailureKind::Directory)?;
        let kind = SFlag::from_bits_truncate(before.st_mode) & SFlag::S_IFMT;
        if !matches!(kind, SFlag::S_IFREG | SFlag::S_IFDIR)
            || (kind == SFlag::S_IFREG && before.st_nlink != 1)
        {
            return Err(FailureKind::Directory);
        }
        let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
        let fd = openat(dir, name, flags, Mode::empty()).map_err(|_| FailureKind::Directory)?;
        let after = fstat(&fd).map_err(|_| FailureKind::Directory)?;
        if before.st_dev != after.st_dev
            || before.st_ino != after.st_ino
            || (after.st_mode & SFlag::S_IFMT.bits()) != kind.bits()
            || (kind == SFlag::S_IFREG && after.st_nlink != 1)
        {
            return Err(FailureKind::Directory);
        }
        if kind == SFlag::S_IFDIR {
            scan(&fd, depth + 1, count)?;
        }
    }
    Ok(())
}

fn secret_name(name: &str) -> bool {
    let name = name.to_lowercase();
    name.starts_with(".env")
        || name.starts_with(".elysian-")
        || matches!(
            name.as_str(),
            ".ssh"
                | ".aws"
                | ".azure"
                | ".config"
                | ".docker"
                | ".elysian"
                | ".git"
                | "credentials"
                | "secrets"
                | "node_modules"
        )
        || [".pem", ".key", ".p12", ".pfx", ".keystore", ".kdbx"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
        || ["credential", "private_key", "secret"]
            .iter()
            .any(|part| name.contains(part))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    #[test]
    fn grant_requires_an_exact_business_subdirectory_and_refuses_unsafe_paths() {
        let root = Path::new("/srv");
        assert!(allowed_path(
            root,
            Path::new("/srv/projects/site"),
            "/srv/projects/site"
        ));
        for path in [
            "/srv",
            "/srv-other/site",
            "/srv/projects/../site",
            "/srv/projects//site",
            "/srv/.aws/site",
            "/srv/projects:site",
            "/srv/projects/site/",
        ] {
            assert!(!allowed_path(root, Path::new(path), path), "{path}");
        }
        assert!(!allowed_path(
            Path::new("/var"),
            Path::new("/var/lib"),
            "/var/lib"
        ));
    }

    #[test]
    fn directory_scan_accepts_business_files_and_rejects_secret_names_and_links() {
        let fixture = super::super::tests::Fixture::new();
        let path = &fixture.0;
        let sub = path.join("site");
        fs::create_dir(&sub).unwrap();
        let data = sub.join("data.txt");
        fs::write(&data, "fixture").unwrap();
        let fd = open(path, DIR, Mode::empty()).unwrap();
        let inspect = || {
            let mut count = 0;
            scan(&fd, 0, &mut count)
        };
        assert_eq!(inspect(), Ok(()));

        let name = sub.join(".ENV.production");
        fs::write(&name, "fixture").unwrap();
        assert_eq!(inspect(), Err(FailureKind::Directory));
        fs::remove_file(name).unwrap();

        let name = sub.join("reference");
        symlink(&data, &name).unwrap();
        assert_eq!(inspect(), Err(FailureKind::Directory));
        fs::remove_file(&name).unwrap();

        fs::hard_link(&data, &name).unwrap();
        assert_eq!(inspect(), Err(FailureKind::Directory));
        fs::remove_file(name).unwrap();
        assert_eq!(inspect(), Ok(()));

        fs::create_dir(sub.join("other")).unwrap();
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o777)).unwrap();
        let canonical = sub.canonicalize().unwrap();
        assert!(matches!(
            open_trusted(&canonical.join("other")),
            Err(FailureKind::Directory)
        ));
    }
}
