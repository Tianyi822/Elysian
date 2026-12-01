use super::{missing, virtual_path};
use nix::{
    dir::Dir,
    errno::Errno,
    fcntl::{AtFlags, OFlag, open, openat},
    sys::stat::{FileStat, Mode, SFlag, fstat, fstatat},
};
use std::{
    ffi::{OsStr, OsString},
    os::{
        fd::{AsFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::{Component, Path},
};
use tokio_util::sync::CancellationToken;

pub(super) const MAX_NODES: usize = 50_000;
pub(super) const MAX_DEPTH: usize = 64;
const DIR_FLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_CLOEXEC);
const ANCHORED_FLAGS: OFlag = DIR_FLAGS.union(OFlag::O_NOFOLLOW);

pub(super) fn directory(path: &Path) -> nix::Result<OwnedFd> {
    open(path, DIR_FLAGS, Mode::empty())
}

pub(super) fn open_directory(path: &Path) -> nix::Result<OwnedFd> {
    open_descendant(directory(Path::new("/"))?, path)
}

pub(super) fn open_directory_at(dir: &OwnedFd, path: &Path) -> nix::Result<OwnedFd> {
    open_descendant(openat(dir, ".", DIR_FLAGS, Mode::empty())?, path)
}

fn open_descendant(mut fd: OwnedFd, path: &Path) -> nix::Result<OwnedFd> {
    for component in path.components() {
        match component {
            Component::Normal(name) => fd = openat(&fd, name, ANCHORED_FLAGS, Mode::empty())?,
            Component::RootDir => (),
            _ => return Err(Errno::EINVAL),
        }
    }
    Ok(fd)
}

pub(super) fn names(dir: &impl AsFd, cancel: &CancellationToken) -> nix::Result<Vec<OsString>> {
    let mut listing = Dir::openat(dir, ".", DIR_FLAGS, Mode::empty())?;
    let mut names = Vec::new();
    for entry in listing.iter() {
        if cancel.is_cancelled() {
            return Err(Errno::EINTR);
        }
        let name = entry?;
        let raw = name.file_name().to_bytes();
        if !matches!(raw, b"." | b"..") {
            names.push(OsStr::from_bytes(raw).to_owned());
        }
    }
    names.sort_unstable();
    Ok(names)
}

pub(super) fn is_dir(stat: &FileStat) -> bool {
    stat.st_mode & SFlag::S_IFMT.bits() == SFlag::S_IFDIR.bits()
}

pub(super) enum WalkError {
    Limit,
    Io,
    Virtual,
}

impl From<Errno> for WalkError {
    fn from(_: Errno) -> Self {
        Self::Io
    }
}

pub(super) struct Traversal<'a, Prune> {
    cancel: &'a CancellationToken,
    prune: Prune,
    visited: usize,
    reject_virtual: bool,
}

impl<'a, Prune: Fn(&Path) -> bool> Traversal<'a, Prune> {
    pub(super) fn new(cancel: &'a CancellationToken, prune: Prune) -> Self {
        Self {
            cancel,
            prune,
            visited: 0,
            reject_virtual: false,
        }
    }

    pub(super) fn reject_virtual(mut self) -> Self {
        self.reject_virtual = true;
        self
    }

    pub(super) fn descendants(
        mut self,
        root: &OwnedFd,
        path: &Path,
        mut visit: impl FnMut(&OwnedFd, &OsStr, &Path, &FileStat) -> nix::Result<bool>,
    ) -> Result<(), WalkError> {
        self.walk(root, path, 1, &mut visit)?;
        Ok(())
    }

    fn walk(
        &mut self,
        dir: &OwnedFd,
        base: &Path,
        depth: usize,
        visit: &mut impl FnMut(&OwnedFd, &OsStr, &Path, &FileStat) -> nix::Result<bool>,
    ) -> Result<bool, WalkError> {
        let mut children = Vec::new();
        for name in names(dir, self.cancel)? {
            if self.cancel.is_cancelled() {
                return Err(WalkError::Io);
            }
            if self.visited == MAX_NODES {
                return Err(WalkError::Limit);
            }
            let stats = match fstatat(dir, name.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(stats) => stats,
                Err(error) if missing(error) => continue,
                Err(error) => return Err(error.into()),
            };
            self.visited += 1;
            let path = base.join(&name);
            if is_dir(&stats) {
                if virtual_path(&path) {
                    if self.reject_virtual {
                        return Err(WalkError::Virtual);
                    }
                    continue;
                }
                if (self.prune)(&path) {
                    continue;
                }
                if depth == MAX_DEPTH {
                    return Err(WalkError::Limit);
                }
                children.push((name.clone(), stats.st_dev, stats.st_ino));
            }
            if !visit(dir, &name, &path, &stats)? {
                return Ok(false);
            }
        }
        // Match Go's reverse sibling order for descendant directories.
        for (name, device, inode) in children.into_iter().rev() {
            if self.cancel.is_cancelled() {
                return Err(WalkError::Io);
            }
            let child = match openat(dir, name.as_os_str(), ANCHORED_FLAGS, Mode::empty()) {
                Ok(child) => child,
                Err(error) if missing(error) || error == Errno::ELOOP => continue,
                Err(error) => return Err(error.into()),
            };
            let actual = fstat(&child)?;
            if actual.st_dev == device
                && actual.st_ino == inode
                && !self.walk(&child, &base.join(name), depth + 1, visit)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
