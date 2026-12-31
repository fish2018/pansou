use super::{
    Database, EXPIRY, Entry, META, META_BYTES, META_GENERATION, META_SCHEMA, ROWS, now, prune,
};
use anyhow::{Context, Result, ensure};
use pansou_core::Config;
use redb::{ReadableDatabase, ReadableTable};
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

// Layout v1 uses FNV-1a 64, independent of Rust's randomized HashMap seed.
pub(super) fn index(key: &str, count: usize) -> usize {
    let hash = key.bytes().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    (hash as usize) & (count - 1)
}
fn path(dir: &Path, name: &str, count: usize, id: usize) -> PathBuf {
    if count == 1 {
        dir.join(format!("{name}.redb"))
    } else {
        dir.join(format!("{name}-{count:02}-{id:02}.redb"))
    }
}

fn make_private(path: &Path, create: bool) -> Result<()> {
    let mut options = File::options();
    options.read(true).write(true).create(create);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata()?.permissions().mode() & 0o777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

fn share(total: usize, count: usize, id: usize) -> usize {
    total / count + usize::from(id < total % count)
}
fn valid(count: usize) -> bool {
    matches!(count, 1 | 2 | 4 | 8)
}

pub(super) struct Partition {
    pub db: Database,
    pub path: PathBuf,
    pub limit: usize,
    pub pages: usize,
    pub high: u64,
    pub bytes: u64,
}

fn lock_directory(dir: &Path, name: &str) -> Result<File> {
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(format!("{name}.lock")))?;
    lock.try_lock()
        .with_context(|| format!("{name} cache directory already in use"))?;
    Ok(lock)
}

fn move_legacy(source: &Path, target: &Path) -> Result<()> {
    if source.try_exists()? {
        ensure!(
            !target.try_exists()?,
            "cache migration conflict at {}",
            target.display()
        );
        fs::rename(source, target)?;
    }
    Ok(())
}

// Move the nested check store first. Every step is resumable if startup stops
// before the search directory (the last migration marker) has moved.
pub(super) fn migrate_directories(root: &Path) -> Result<()> {
    let old = root.join("rust-v1");
    if !old.try_exists()? {
        return Ok(());
    }
    ensure!(
        old.symlink_metadata()?.is_dir(),
        "invalid legacy cache directory"
    );
    let _lock = lock_directory(&old, "search")?;
    let search = root.join("search");
    ensure!(
        !search.try_exists()?,
        "conflicting search cache directories"
    );
    let nested = old.join("checks-v1");
    if nested.try_exists()? {
        ensure!(
            nested.symlink_metadata()?.is_dir(),
            "invalid legacy check directory"
        );
        let checks = root.join("checks");
        ensure!(!checks.try_exists()?, "conflicting check cache directories");
        let lock_name = if nested.join("checks.lock").try_exists()? {
            "checks"
        } else {
            "search"
        };
        let _checks_lock = lock_directory(&nested, lock_name)?;
        for ext in ["redb", "layout", "lock"] {
            move_legacy(
                &nested.join(format!("search.{ext}")),
                &nested.join(format!("checks.{ext}")),
            )?;
        }
        #[cfg(unix)]
        File::open(&nested)?.sync_all()?;
        fs::rename(&nested, checks)?;
    }
    for count in [2, 4, 8] {
        for id in 0..count {
            let file = old.join(format!("search-v1-{count:02}-{id:02}.redb"));
            move_legacy(&file, &path(&old, "search", count, id))?;
        }
    }
    move_legacy(&old.join("adaptive-v1.json"), &old.join("adaptive.json"))?;
    #[cfg(unix)]
    File::open(&old)?.sync_all()?;
    fs::rename(old, search)?;
    #[cfg(unix)]
    File::open(root)?.sync_all()?;
    Ok(())
}

pub(super) fn open(dir: &Path, config: &Config, name: &str) -> Result<(File, Vec<Partition>)> {
    let count = config.cache_shards;
    ensure!(valid(count), "CACHE_SHARDS must be 1, 2, 4 or 8");
    fs::create_dir_all(dir)?;
    let lock = lock_directory(dir, name)?;
    let manifest = dir.join(format!("{name}.layout"));
    let previous = if manifest.try_exists()? {
        let raw = fs::read_to_string(&manifest)?;
        let count = raw
            .trim()
            .strip_prefix("v1:")
            .context("unknown search cache layout")?
            .parse()?;
        ensure!(valid(count), "invalid search cache layout");
        Some(count)
    } else if path(dir, name, 1, 0).try_exists()? {
        Some(1)
    } else {
        None
    };
    if let Some(old) = previous
        && old != count
    {
        migrate(dir, name, old, config)?;
    }
    let mut shards = Vec::with_capacity(count);
    for id in 0..count {
        let pages = share(config.budget.redb_bytes, count, id);
        let limit = share(config.cache_bytes, count, id);
        let path = path(dir, name, count, id);
        let mut builder = Database::builder();
        builder.set_cache_size(pages);
        // A missing file can be rebuilt independently of the other shards.
        let create = previous.is_none() || !path.try_exists()?;
        make_private(&path, create)?;
        let db = if create {
            builder.create(&path)
        } else {
            builder.open(&path)
        }
        .with_context(|| format!("opening {}", path.display()))?;
        let (high, bytes) = initialize(&db, limit)?;
        shards.push(Partition {
            db,
            path,
            limit,
            pages,
            high,
            bytes,
        });
    }
    if previous != Some(count) || !manifest.try_exists()? {
        let mut marker = tempfile::NamedTempFile::new_in(dir)?;
        writeln!(marker, "v1:{count}")?;
        marker.as_file().sync_all()?;
        #[cfg(unix)]
        File::open(dir)?.sync_all()?;
        marker.persist(manifest)?;
        #[cfg(unix)]
        File::open(dir)?.sync_all()?;
        tracing::info!(?previous, count, "activated search cache layout");
    }
    Ok((lock, shards))
}

fn metadata(read: &redb::ReadTransaction) -> Result<Option<(u64, u64)>> {
    let meta = match read.open_table(META) {
        Ok(meta) => meta,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let Some(schema) = meta.get(META_SCHEMA)? else {
        return Ok(None);
    };
    ensure!(schema.value() == 1, "unsupported search metadata schema");
    let high = meta
        .get(META_GENERATION)?
        .context("missing generation")?
        .value();
    ensure!(high < u64::MAX, "invalid generation");
    let bytes = meta
        .get(META_BYTES)?
        .context("missing logical size")?
        .value();
    Ok(Some((high, bytes)))
}

fn initialize(db: &Database, limit: usize) -> Result<(u64, u64)> {
    // The common restart path needs no table scan or write transaction.
    if let Some((high, bytes)) = metadata(&db.begin_read()?)?
        && bytes <= limit as u64
    {
        return Ok((high, bytes));
    }
    let init = db.begin_write()?;
    let total;
    let mut high = 0;
    {
        let mut metadata = init.open_table(META)?;
        let mut expiry = init.open_table(EXPIRY)?;
        if metadata.get(META_SCHEMA)?.is_none() {
            let mut rows = init.open_table(ROWS)?;
            let mut bytes = 0;
            let mut invalid = Vec::new();
            for row in rows.iter()? {
                let (key, value) = row?;
                if let Some(entry) = Entry::parse(value.value()) {
                    high = high.max(entry.generation);
                    bytes += value.value().len() + key.value().len();
                    expiry.insert(
                        (entry.expires_at, key.value()),
                        (value.value().len() + key.value().len()) as u64,
                    )?;
                } else {
                    invalid.push(key.value().to_owned());
                }
            }
            for key in invalid {
                rows.remove(key.as_str())?;
            }
            metadata.insert(META_SCHEMA, 1)?;
            metadata.insert(META_GENERATION, high)?;
            metadata.insert(META_BYTES, bytes as u64)?;
        } else {
            high = metadata
                .get(META_GENERATION)?
                .map_or(0, |value| value.value());
        }
        let bytes = metadata.get(META_BYTES)?.map_or(0, |value| value.value());
        total = prune(&mut init.open_table(ROWS)?, &mut expiry, bytes, limit)?;
        metadata.insert(META_BYTES, total)?;
    }
    init.commit()?;

    ensure!(high < u64::MAX, "invalid generation");
    Ok((high, total))
}

// Replace only inactive files. The manifest switches after every target has
// closed and reopened successfully. An interrupted move can start over.
fn migrate(dir: &Path, name: &str, old: usize, config: &Config) -> Result<()> {
    let count = config.cache_shards;
    let staging = tempfile::Builder::new()
        .prefix("reshard-")
        .tempdir_in(dir)?;
    let pages = config.budget.redb_bytes / (count + 1);
    let targets = (0..count)
        .map(|id| {
            let path = path(staging.path(), name, count, id);
            make_private(&path, true)?;
            Ok(Database::builder().set_cache_size(pages).create(path)?)
        })
        .collect::<Result<Vec<_>>>()?;
    let txns = targets
        .iter()
        .map(Database::begin_write)
        .collect::<Result<Vec<_>, _>>()?;
    let mut tables = txns
        .iter()
        .map(|txn| Ok((txn.open_table(ROWS)?, txn.open_table(EXPIRY)?, 0_u64)))
        .collect::<Result<Vec<_>>>()?;
    let mut high = 0;
    let cutoff = now();
    for id in 0..old {
        // A clean legacy file needs only one read pass. Build the new indexes
        // in staging, so even a failed migration leaves the source intact.
        let file = path(dir, name, old, id);
        if !file.try_exists()? {
            continue;
        }
        make_private(&file, false)?;
        let mut builder = Database::builder();
        builder.set_cache_size(pages);
        let source = match builder.open_read_only(&file) {
            Err(redb::DatabaseError::RepairAborted) => {
                builder.open(&file)?.close()?;
                builder.open_read_only(&file)?
            }
            other => other?,
        };
        let read = source.begin_read()?;
        let meta = metadata(&read)?;
        if let Some((generation, _)) = meta {
            high = high.max(generation);
        }
        let rows = match read.open_table(ROWS) {
            Ok(rows) => rows,
            Err(redb::TableError::TableDoesNotExist(_)) if meta.is_none() => continue,
            Err(err) => return Err(err.into()),
        };
        for row in rows.iter()? {
            let (key, value) = row?;
            let key = key.value();
            let value = value.value();
            let Some(entry) = Entry::parse(value) else {
                continue;
            };
            high = high.max(entry.generation);
            let dest = index(key, count);
            let size = value.len() + key.len();
            if entry.expires_at <= cutoff || size > share(config.cache_bytes, count, dest) {
                continue;
            }
            let (data, expiry, bytes) = &mut tables[dest];
            data.insert(key, value)?;
            expiry.insert((entry.expires_at, key), size as u64)?;
            *bytes += size as u64;
        }
        drop(rows);
        drop(read);
        source.close()?;
    }
    ensure!(high < u64::MAX, "invalid generation");
    let mut sizes = Vec::with_capacity(count);
    for (id, (mut data, mut expiry, bytes)) in tables.into_iter().enumerate() {
        sizes.push(prune(
            &mut data,
            &mut expiry,
            bytes,
            share(config.cache_bytes, count, id),
        )?);
    }
    for (txn, bytes) in txns.into_iter().zip(sizes) {
        {
            let mut meta = txn.open_table(META)?;
            meta.insert(META_SCHEMA, 1)?;
            meta.insert(META_GENERATION, high)?;
            meta.insert(META_BYTES, bytes)?;
        }
        txn.commit()?;
    }
    for (id, db) in targets.into_iter().enumerate() {
        db.close()?;
        fs::rename(
            path(staging.path(), name, count, id),
            path(dir, name, count, id),
        )?;
    }
    // The new files are complete before the manifest switches. Remove the
    // inactive source layout so old single-file caches do not linger beside
    // the active shards indefinitely.
    for id in 0..old {
        let source = path(dir, name, old, id);
        if source != path(dir, name, count, id) && source.try_exists()? {
            fs::remove_file(source)?;
        }
    }
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}
