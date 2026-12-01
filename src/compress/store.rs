use std::{
    fs::{self, File, FileTimes, Metadata, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use tempfile::Builder;

use super::{CachedOutput, DigestKey, MAX_CACHE_VALUE_BYTES};
use crate::config::Storage;

pub(super) struct SnapshotStore {
    data_dir: PathBuf,
}

impl SnapshotStore {
    pub(super) fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }

    pub(super) fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub(super) fn blob_path(&self, hash: &[u8]) -> PathBuf {
        self.data_dir.join("blobs").join(filename(hash))
    }

    fn cache_path(&self, key: &DigestKey) -> PathBuf {
        self.data_dir.join("compression-cache").join(filename(key))
    }

    pub(super) fn read_cache(&self, key: &DigestKey, storage: &Storage) -> Option<CachedOutput> {
        let path = self.cache_path(key);
        validate_directory(path.parent()?).ok()?;
        let age = Budget::cache(storage).age;
        let metadata = regular_metadata(&path).ok()?;
        if expired(&metadata, age) {
            return None;
        }
        let mut data = Vec::new();
        File::open(path)
            .ok()?
            .take((MAX_CACHE_VALUE_BYTES + 2) as u64)
            .read_to_end(&mut data)
            .ok()?;
        if data.len() > MAX_CACHE_VALUE_BYTES + 1 {
            return None;
        }
        let (flag, output) = data.split_first()?;
        let requires_snapshot = match flag {
            b'0' => false,
            b'1' => true,
            _ => return None,
        };
        Some(CachedOutput {
            text: Arc::from(std::str::from_utf8(output).ok()?),
            requires_snapshot,
        })
    }

    pub(super) fn write_cache(
        &self,
        key: &DigestKey,
        entry: &CachedOutput,
        storage: &Storage,
    ) -> io::Result<()> {
        let path = self.cache_path(key);
        write_entry(
            &path,
            entry.text.len() as u64 + 1,
            Budget::cache(storage),
            |file| {
                file.write_all(&[if entry.requires_snapshot { b'1' } else { b'0' }])?;
                file.write_all(entry.text.as_bytes())
            },
        )
    }

    pub(super) fn has_snapshot(&self, path: &Path, storage: &Storage) -> bool {
        let Some(parent) = path.parent() else {
            return false;
        };
        if validate_directory(parent).is_err() {
            return false;
        }
        let Ok(metadata) = regular_metadata(path) else {
            return false;
        };
        if expired(&metadata, Budget::blob(storage).age) {
            return false;
        }
        if expired(&metadata, Duration::from_secs(3600)) {
            let Ok(_lock) = ledger(parent) else {
                return false;
            };
            return regular_metadata(path).is_ok() && touch(path).is_ok();
        }
        true
    }

    pub(super) fn save_snapshot(
        &self,
        path: &Path,
        input: &[u8],
        storage: &Storage,
    ) -> io::Result<()> {
        write_entry(path, input.len() as u64, Budget::blob(storage), |file| {
            file.write_all(input)
        })
    }

    pub(super) fn maintain(&self, storage: &Storage) {
        for (name, budget) in [
            ("blobs", Budget::blob(storage)),
            ("compression-cache", Budget::cache(storage)),
        ] {
            let directory = self.data_dir.join(name);
            let result = (|| {
                if !directory.try_exists()? {
                    return Ok(());
                }
                let mut lock = ledger(&directory)?;
                let size = prune(&directory, budget, 0, None)?;
                store_size(&mut lock, size)
            })();
            if let Err(error) = result {
                tracing::warn!(%error, directory = %directory.display(), "Could not maintain compression storage");
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Budget {
    bytes: u64,
    age: Duration,
    evict_unexpired: bool,
}

impl Budget {
    fn blob(storage: &Storage) -> Self {
        Self {
            bytes: storage.blob_max_bytes,
            age: Duration::from_secs(storage.blob_retention_days.saturating_mul(86400)),
            evict_unexpired: false,
        }
    }

    fn cache(storage: &Storage) -> Self {
        Self {
            bytes: storage.cache_max_bytes,
            age: Duration::from_secs(storage.cache_retention_days.saturating_mul(86400)),
            evict_unexpired: true,
        }
    }
}

fn safe_entry(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return false;
        } // FILE_ATTRIBUTE_REPARSE_POINT
    }
    !metadata.file_type().is_symlink()
}

fn regular_metadata(path: &Path) -> io::Result<Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || !safe_entry(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "managed path must be a regular file",
        ));
    }
    Ok(metadata)
}

fn validate_directory(directory: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir() || !safe_entry(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "managed path must be a regular directory",
        ));
    }
    Ok(())
}

fn ledger(directory: &Path) -> io::Result<File> {
    validate_directory(directory)?;
    let path = directory.with_file_name(format!(
        ".slimgate-{}-quota",
        directory.file_name().unwrap_or_default().to_string_lossy()
    ));
    match regular_metadata(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    lock.lock()?;
    Ok(lock)
}

fn store_size(lock: &mut File, size: u64) -> io::Result<()> {
    lock.seek(SeekFrom::Start(0))?;
    lock.write_all(&size.to_le_bytes())?;
    lock.set_len(8)
}

fn touch(path: &Path) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .open(path)?
        .set_times(FileTimes::new().set_modified(SystemTime::now()))
}

fn expired(metadata: &Metadata, age: Duration) -> bool {
    metadata
        .modified()
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|elapsed| elapsed >= age)
}

fn managed_filename(name: &str) -> bool {
    name.strip_suffix(".txt")
        .is_some_and(|key| key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn prune(
    directory: &Path,
    budget: Budget,
    incoming: u64,
    protected: Option<&Path>,
) -> io::Result<u64> {
    let mut files = Vec::new();
    let mut size = 0u64;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let path = entry.path();
        let Ok(metadata) = regular_metadata(&path) else {
            continue;
        };
        if name.starts_with(".slimgate-tmp-") && expired(&metadata, Duration::from_secs(3600)) {
            let _ = fs::remove_file(&path);
        }
        if !managed_filename(name) {
            continue;
        }
        if protected != Some(path.as_path()) {
            if expired(&metadata, budget.age) && fs::remove_file(&path).is_ok() {
                continue;
            }
            if budget.evict_unexpired {
                files.push((
                    metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    metadata.len(),
                    path,
                ));
            }
        }
        size = size.saturating_add(metadata.len());
    }
    if size.saturating_add(incoming) > budget.bytes {
        files.sort_unstable();
        for (_, length, path) in files {
            if size.saturating_add(incoming) <= budget.bytes {
                break;
            }
            if fs::remove_file(path).is_ok() {
                size = size.saturating_sub(length);
            }
        }
    }
    Ok(size)
}

fn write_entry(
    path: &Path,
    size: u64,
    budget: Budget,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let directory = path
        .parent()
        .expect("managed storage entries have a parent");
    fs::create_dir_all(directory)?;
    let mut lock = ledger(directory)?;
    let existing = match regular_metadata(path) {
        Ok(metadata) if !budget.evict_unexpired && metadata.len() == size => return touch(path),
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error),
    };
    if size > budget.bytes {
        return Err(io::Error::other("entry exceeds the storage quota"));
    }
    let mut counter = [0; 8];
    let delta = size.saturating_sub(existing);
    let accounted = match lock.read_exact(&mut counter) {
        Ok(()) if u64::from_le_bytes(counter).saturating_add(delta) <= budget.bytes => {
            u64::from_le_bytes(counter)
        }
        _ => prune(directory, budget, delta, Some(path))?,
    };
    let projected = accounted.saturating_sub(existing).saturating_add(size);
    if projected > budget.bytes {
        store_size(&mut lock, accounted)?;
        return Err(io::Error::other("compression storage quota is full"));
    }
    // Reserve before publishing so a process crash can leave an overcount only.
    store_size(&mut lock, accounted.saturating_add(delta))?;
    let mut file = Builder::new()
        .prefix(".slimgate-tmp-")
        .tempfile_in(directory)?;
    write(file.as_file_mut())?;
    file.persist(path)?;
    store_size(&mut lock, projected)
}

fn filename(hash: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut name = String::with_capacity(hash.len() * 2 + 4);
    for &byte in hash {
        name.push(char::from(HEX[usize::from(byte >> 4)]));
        name.push(char::from(HEX[usize::from(byte & 0xf)]));
    }
    name.push_str(".txt");
    name
}
