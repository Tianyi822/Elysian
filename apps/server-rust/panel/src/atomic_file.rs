use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
};

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    match replace(path, bytes) {
        Ok(()) => Ok(()),
        Err(ReplaceError::BeforeRename(error)) => Err(error),
        Err(ReplaceError::DirectorySync(error)) => {
            eprintln!("面板目录同步失败：{error}");
            Ok(())
        }
    }
}

pub(crate) enum ReplaceError {
    BeforeRename(io::Error),
    DirectorySync(io::Error),
}

impl From<io::Error> for ReplaceError {
    fn from(error: io::Error) -> Self {
        Self::BeforeRename(error)
    }
}

pub(crate) fn replace(path: &Path, bytes: &[u8]) -> Result<(), ReplaceError> {
    let dir = path.parent().expect("file has parent");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|err| io::Error::other(err.to_string()))?;
    let tmp = dir.join(format!(".panel-{:032x}.tmp", u128::from_ne_bytes(nonce)));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&tmp);
        return Err(error.into());
    }
    File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(ReplaceError::DirectorySync)
}
