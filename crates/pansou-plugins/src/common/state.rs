use anyhow::{Context, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    path::{Path as FsPath, PathBuf},
};

pub(crate) struct AccountDirectory {
    pub root: PathBuf,
    _lock: File,
}

impl AccountDirectory {
    pub fn open(cache: &FsPath) -> Result<Self> {
        let root = cache.join("accounts");
        let legacy = cache.join("accounts-rust-v1");
        let lock = if legacy.try_exists()? {
            let lock = lock_directory(&legacy)?;
            ensure!(
                !root.try_exists()?,
                "Conflicting account directories under {}",
                cache.display()
            );
            fs::rename(legacy, &root)?;
            sync_directory(cache)?;
            lock
        } else {
            lock_directory(&root)?
        };
        Ok(Self { root, _lock: lock })
    }
}

pub(crate) fn lock_directory(root: &FsPath) -> Result<File> {
    private_directory(root)?;
    let mut options = File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join("state.lock"))?;
    lock.try_lock()
        .context("Plugin state directory already in use")?;
    Ok(lock)
}

pub(crate) fn private_directory(root: &FsPath) -> Result<()> {
    let parent = root
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| FsPath::new("."));
    fs::create_dir_all(parent)?;
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(root) {
        Ok(()) => sync_directory(parent)?,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    let metadata = fs::symlink_metadata(root)?;
    ensure!(metadata.is_dir(), "Plugin state path must be a directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            metadata.permissions().mode() & 0o077 == 0,
            "Plugin state directory must be private"
        );
    }
    Ok(())
}

pub(crate) fn move_record(source: &FsPath, destination: &FsPath, limit: u64) -> Result<()> {
    let from = fs::symlink_metadata(source)?;
    ensure!(from.is_file(), "Invalid legacy plugin state record");
    match fs::hard_link(source, destination) {
        Ok(()) => (),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let to = fs::symlink_metadata(destination)?;
            ensure!(
                to.is_file()
                    && from.len() == to.len()
                    && to.len() <= limit
                    && fs::read(source)? == fs::read(destination)?,
                "Plugin state migration conflicts with an existing record"
            );
        }
        Err(error) => return Err(error.into()),
    }
    sync_directory(
        destination
            .parent()
            .context("Missing destination directory")?,
    )?;
    fs::remove_file(source)?;
    sync_directory(source.parent().context("Missing source directory")?)
}

pub(crate) fn read_record<T: DeserializeOwned>(path: &FsPath, limit: u64) -> Result<Option<T>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit, "Plugin state record too large");
    Ok(Some(serde_json::from_slice(&bytes)?))
}

pub(crate) fn write_record(
    root: &FsPath,
    name: &str,
    value: &impl Serialize,
    limit: u64,
) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() as u64 <= limit, "Plugin state record too large");
    let file = tempfile::NamedTempFile::new_in(root)?;
    file.as_file().write_all(&bytes)?;
    file.as_file().sync_all()?;
    file.persist(root.join(name)).map_err(|error| error.error)?;
    sync_directory(root)
}

pub(crate) fn sync_directory(path: &FsPath) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
