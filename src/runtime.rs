use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
};

pub fn directory() -> io::Result<PathBuf> {
    resolve(true)
}
pub fn existing_directory() -> io::Result<PathBuf> {
    resolve(false)
}
fn resolve(create: bool) -> io::Result<PathBuf> {
    let dir = match std::env::var_os(crate::brand::STATE_ENV) {
        Some(value) => PathBuf::from(value),
        None => {
            PathBuf::from(std::env::var_os("HOME").ok_or_else(|| io::Error::other("missing HOME"))?)
                .join(format!(".{}", crate::brand::SLUG))
        }
    };
    if !dir.is_absolute() {
        return Err(io::Error::other("private directory must be absolute"));
    }
    if create {
        match DirBuilder::new().mode(0o700).create(&dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
    }
    let meta = dir.symlink_metadata()?;
    // SAFETY: geteuid has no preconditions.
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "expected private user-owned directory (0700)",
        ));
    }
    Ok(dir)
}

pub(crate) fn lock(dir: &Path) -> io::Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .write(true)
        .open(dir.join("lock"))?;
    lock.try_lock().map_err(io::Error::from)?;
    Ok(lock)
}
pub fn bind(dir: &Path) -> io::Result<(File, UnixListener)> {
    let lock = prepare(dir)?;
    Ok((lock, UnixListener::bind(dir.join("socket"))?))
}
pub(crate) fn prepare(dir: &Path) -> io::Result<File> {
    // A concurrent fork can briefly retain the previous daemon's descriptor
    // until exec. Never touch the socket until we hold the exclusive lock.
    let mut retries = 10;
    let lock = loop {
        match lock(dir) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && retries > 0 => {
                retries -= 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            result => break result?,
        }
    };
    let socket = dir.join("socket");
    match socket.symlink_metadata() {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&socket)?,
        Ok(_) => return Err(io::Error::other("unexpected socket path")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(lock)
}

#[cfg(test)]
mod tests {
    #[test]
    fn preparing_does_not_advertise_readiness() {
        let dir = tempfile::tempdir().unwrap();
        let _lock = super::prepare(dir.path()).unwrap();
        assert!(!dir.path().join("socket").exists());
        assert!(super::lock(dir.path()).is_err());
    }
    #[test]
    fn only_lock_owner_can_replace_socket() {
        let dir = tempfile::tempdir().unwrap();
        let owner = super::bind(dir.path()).unwrap();
        assert!(super::bind(dir.path()).is_err());
        let client = std::os::unix::net::UnixStream::connect(dir.path().join("socket")).unwrap();
        let (server, _) = owner.1.accept().unwrap();
        for socket in [&client, &server] {
            assert_eq!(
                crate::ipc::authenticate(socket).unwrap(),
                std::process::id()
            );
        }
        drop(owner);
        assert!(super::bind(dir.path()).is_ok());
    }
}
