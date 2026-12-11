use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    thread,
    time::Duration,
};

use tempfile::NamedTempFile;
use tracing::{info, warn};

const STARTUP_LOCK_ATTEMPTS: usize = 6;
const STARTUP_LOCK_RETRY_DELAY: Duration = Duration::from_millis(10);

/// Sidecar backup path for a canonical cache file (`<canonical>.bak`).
pub fn backup_path(canonical_path: &Path) -> PathBuf {
    append_suffix(canonical_path, ".bak")
}

/// Sidecar advisory lock path for a canonical cache file (`<canonical>.lock`).
pub fn lock_path(canonical_path: &Path) -> PathBuf {
    append_suffix(canonical_path, ".lock")
}

#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    #[error("cache lock is held by another writer")]
    Contended,
    #[error("cache I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("cache serialization error: {0}")]
    Serialize(savefile::SavefileError),
    #[error("existing cache file uses an unsupported version or schema: {0}")]
    IncompatiblePrimary(String),
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheSource {
    Canonical,
    Backup,
    Legacy,
    Default,
}

#[derive(Debug)]
pub struct LoadedCache<T> {
    pub value: T,
    pub persistence_enabled: bool,
    #[cfg_attr(not(test), allow(dead_code))]
    pub source: CacheSource,
    #[cfg_attr(not(test), allow(dead_code))]
    pub contended: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SaveStep {
    BeforeBackupPersist,
    BeforePrimaryPersist,
}

enum DecodeIssue {
    Incompatible(String),
    Corrupt(String),
}

enum CandidateRead<T> {
    Valid(T),
    Missing,
    Incompatible(String),
    Corrupt(String),
    IoError(io::Error),
}

struct SidecarLockGuard {
    file: File,
}

impl Drop for SidecarLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

struct ExactSavefile<T>(T);

impl<T: savefile::WithSchema> savefile::WithSchema for ExactSavefile<T> {
    fn schema(version: u32, context: &mut savefile::WithSchemaContext) -> savefile::Schema {
        T::schema(version, context)
    }
}

impl<T: savefile::Deserialize> savefile::Deserialize for ExactSavefile<T> {
    fn deserialize(
        deserializer: &mut savefile::Deserializer<impl Read>,
    ) -> Result<Self, savefile::SavefileError> {
        let value = T::deserialize(deserializer)?;
        let mut trailing = [0u8; 1];
        if deserializer.reader.read(&mut trailing)? != 0 {
            return Err(savefile::SavefileError::GeneralError {
                msg: "unexpected trailing bytes in savefile payload".into(),
            });
        }
        Ok(Self(value))
    }
}

fn decode_savefile_bytes<T>(bytes: &[u8], version: u32) -> Result<T, savefile::SavefileError>
where
    T: savefile::WithSchema + savefile::Deserialize,
{
    savefile::load_from_mem::<ExactSavefile<T>>(bytes, version).map(|wrapped| wrapped.0)
}

/// Load a Savefile-backed cache with priority `canonical -> validated backup -> legacy`
/// (with legacy checked only when canonical is missing), never destroying or mutating
/// source files on load.
pub fn load_savefile_cache<T>(
    canonical_path: &Path,
    legacy_path: Option<&Path>,
    version: u32,
    label: &str,
) -> LoadedCache<T>
where
    T: savefile::WithSchema + savefile::Deserialize + Default,
{
    let backup = backup_path(canonical_path);
    let lock = lock_path(canonical_path);
    let parent = parent_dir(canonical_path);

    let (lock_guard, contended) = match fs::create_dir_all(parent) {
        Ok(()) => match try_acquire_startup_shared_lock(&lock) {
            Ok(guard) => (Some(guard), false),
            Err(CacheError::Contended) => {
                warn!(
                    cache = label,
                    lock_path = %lock.display(),
                    "Cache lock is held by another process; reading in read-only mode"
                );
                (None, true)
            }
            Err(error) => {
                warn!(
                    cache = label,
                    lock_path = %lock.display(),
                    error = %error,
                    "Failed to acquire cache lock; falling back to read-only mode"
                );
                (None, false)
            }
        },
        Err(error) => {
            warn!(
                cache = label,
                directory = %parent.display(),
                error = %error,
                "Failed to prepare cache directory; falling back to read-only mode"
            );
            (None, false)
        }
    };

    let persistence_enabled = lock_guard.is_some();

    match try_read_and_decode::<T>(canonical_path, version) {
        CandidateRead::Valid(value) => LoadedCache {
            value,
            persistence_enabled,
            source: CacheSource::Canonical,
            contended,
        },
        CandidateRead::Incompatible(reason) => {
            warn!(
                cache = label,
                path = %canonical_path.display(),
                reason = %reason,
                "Canonical cache has an unsupported version or schema; disabling writes to preserve it"
            );
            load_backup_or_default(&backup, version, label, false, contended)
        }
        CandidateRead::IoError(error) => {
            warn!(
                cache = label,
                path = %canonical_path.display(),
                error_kind = ?error.kind(),
                error = %error,
                "Failed to read canonical cache; disabling writes to preserve it"
            );
            load_backup_or_default(&backup, version, label, false, contended)
        }
        CandidateRead::Corrupt(reason) => {
            warn!(
                cache = label,
                path = %canonical_path.display(),
                reason = %reason,
                "Canonical cache is corrupt or truncated; attempting backup recovery"
            );
            load_backup_or_default(&backup, version, label, persistence_enabled, contended)
        }
        CandidateRead::Missing => {
            if let Some(loaded) =
                try_load_backup(&backup, version, label, persistence_enabled, contended)
            {
                return loaded;
            }

            if let Some(legacy) =
                legacy_path.filter(|legacy| !paths_match_lexically(legacy, canonical_path))
            {
                match try_read_and_decode::<T>(legacy, version) {
                    CandidateRead::Valid(value) => {
                        info!(
                            cache = label,
                            legacy_path = %legacy.display(),
                            "Loaded legacy cache in memory; will save to canonical path"
                        );
                        return LoadedCache {
                            value,
                            persistence_enabled,
                            source: CacheSource::Legacy,
                            contended,
                        };
                    }
                    CandidateRead::Incompatible(reason) => {
                        warn!(
                            cache = label,
                            legacy_path = %legacy.display(),
                            reason = %reason,
                            "Legacy cache has an unsupported version or schema; using defaults"
                        );
                    }
                    CandidateRead::IoError(error) => {
                        warn!(
                            cache = label,
                            legacy_path = %legacy.display(),
                            error_kind = ?error.kind(),
                            error = %error,
                            "Failed to read legacy cache; using defaults"
                        );
                    }
                    CandidateRead::Corrupt(reason) => {
                        warn!(
                            cache = label,
                            legacy_path = %legacy.display(),
                            reason = %reason,
                            "Legacy cache is corrupt or truncated; using defaults"
                        );
                    }
                    CandidateRead::Missing => {}
                }
            }

            LoadedCache {
                value: T::default(),
                persistence_enabled,
                source: CacheSource::Default,
                contended,
            }
        }
    }
}

fn try_load_backup<T>(
    backup: &Path,
    version: u32,
    label: &str,
    persistence_enabled: bool,
    contended: bool,
) -> Option<LoadedCache<T>>
where
    T: savefile::WithSchema + savefile::Deserialize + Default,
{
    match try_read_and_decode::<T>(backup, version) {
        CandidateRead::Valid(value) => {
            info!(
                cache = label,
                path = %backup.display(),
                "Recovered cache from backup"
            );
            Some(LoadedCache {
                value,
                persistence_enabled,
                source: CacheSource::Backup,
                contended,
            })
        }
        CandidateRead::Incompatible(reason) => {
            warn!(
                cache = label,
                path = %backup.display(),
                reason = %reason,
                "Backup cache has an unsupported version or schema; disabling writes to preserve it"
            );
            Some(LoadedCache {
                value: T::default(),
                persistence_enabled: false,
                source: CacheSource::Default,
                contended,
            })
        }
        CandidateRead::IoError(error) => {
            warn!(
                cache = label,
                path = %backup.display(),
                error_kind = ?error.kind(),
                error = %error,
                "Failed to read backup cache; disabling writes to preserve it"
            );
            Some(LoadedCache {
                value: T::default(),
                persistence_enabled: false,
                source: CacheSource::Default,
                contended,
            })
        }
        CandidateRead::Corrupt(reason) => {
            warn!(
                cache = label,
                path = %backup.display(),
                reason = %reason,
                "Backup cache is corrupt or truncated; ignoring malformed backup"
            );
            None
        }
        CandidateRead::Missing => None,
    }
}

fn load_backup_or_default<T>(
    backup: &Path,
    version: u32,
    label: &str,
    persistence_enabled: bool,
    contended: bool,
) -> LoadedCache<T>
where
    T: savefile::WithSchema + savefile::Deserialize + Default,
{
    try_load_backup(backup, version, label, persistence_enabled, contended).unwrap_or_else(|| {
        LoadedCache {
            value: T::default(),
            persistence_enabled,
            source: CacheSource::Default,
            contended,
        }
    })
}

/// Atomically save a Savefile-backed cache using a sidecar advisory lock and `.bak` rotation.
pub fn save_savefile_cache<T>(
    canonical_path: &Path,
    value: &T,
    version: u32,
) -> Result<(), CacheError>
where
    T: savefile::WithSchema + savefile::Serialize + savefile::Deserialize,
{
    save_savefile_cache_with_hook(canonical_path, value, version, |_| Ok(()))
}

fn save_savefile_cache_with_hook<T, F>(
    canonical_path: &Path,
    value: &T,
    version: u32,
    mut hook: F,
) -> Result<(), CacheError>
where
    T: savefile::WithSchema + savefile::Serialize + savefile::Deserialize,
    F: FnMut(SaveStep) -> io::Result<()>,
{
    let mut new_bytes = Vec::new();
    savefile::save_compressed(&mut new_bytes, version, value).map_err(CacheError::Serialize)?;

    let parent = parent_dir(canonical_path);
    fs::create_dir_all(parent).map_err(CacheError::Io)?;
    let lock = lock_path(canonical_path);
    let _lock_guard = try_acquire_sidecar_lock(&lock)?;

    let backup = backup_path(canonical_path);
    let backup_payload: Option<Vec<u8>> = match fs::read(canonical_path) {
        Ok(prev_bytes) => match decode_savefile_bytes::<T>(&prev_bytes, version) {
            Ok(_) => Some(prev_bytes),
            Err(error) => match classify_savefile_error(&error) {
                DecodeIssue::Incompatible(reason) => {
                    return Err(CacheError::IncompatiblePrimary(reason));
                }
                DecodeIssue::Corrupt(_) => {
                    if should_seed_backup::<T>(&backup, version)? {
                        Some(new_bytes.clone())
                    } else {
                        None
                    }
                }
            },
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if should_seed_backup::<T>(&backup, version)? {
                Some(new_bytes.clone())
            } else {
                None
            }
        }
        Err(error) => return Err(CacheError::Io(error)),
    };

    if let Some(backup_bytes) = backup_payload {
        write_atomic_bytes_with_hook(&backup, &backup_bytes, || {
            hook(SaveStep::BeforeBackupPersist)
        })?;
    }

    write_atomic_bytes_with_hook(canonical_path, &new_bytes, || {
        hook(SaveStep::BeforePrimaryPersist)
    })?;

    Ok(())
}

fn should_seed_backup<T>(backup: &Path, version: u32) -> Result<bool, CacheError>
where
    T: savefile::WithSchema + savefile::Deserialize,
{
    match try_read_and_decode::<T>(backup, version) {
        CandidateRead::Valid(_) => Ok(false),
        CandidateRead::Incompatible(reason) => Err(CacheError::IncompatiblePrimary(reason)),
        CandidateRead::IoError(error) => Err(CacheError::Io(error)),
        CandidateRead::Corrupt(_) | CandidateRead::Missing => Ok(true),
    }
}

fn try_read_and_decode<T>(path: &Path, version: u32) -> CandidateRead<T>
where
    T: savefile::WithSchema + savefile::Deserialize,
{
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return CandidateRead::Missing,
        Err(error) => return CandidateRead::IoError(error),
    };

    match decode_savefile_bytes::<T>(&bytes, version) {
        Ok(value) => CandidateRead::Valid(value),
        Err(error) => match classify_savefile_error(&error) {
            DecodeIssue::Incompatible(reason) => CandidateRead::Incompatible(reason),
            DecodeIssue::Corrupt(reason) => CandidateRead::Corrupt(reason),
        },
    }
}

fn classify_savefile_error(error: &savefile::SavefileError) -> DecodeIssue {
    match error {
        savefile::SavefileError::WrongVersion { msg } => {
            DecodeIssue::Incompatible(format!("unsupported version: {msg}"))
        }
        savefile::SavefileError::IncompatibleSchema { message } => {
            DecodeIssue::Incompatible(format!("incompatible schema: {message}"))
        }
        savefile::SavefileError::IncompatibleSavefileLibraryVersion => {
            DecodeIssue::Incompatible("incompatible savefile library version".into())
        }
        savefile::SavefileError::CompressionSupportNotCompiledIn => {
            DecodeIssue::Incompatible("bzip2 compression support is not compiled in".into())
        }
        savefile::SavefileError::GeneralError { msg }
            if msg.contains("future, incompatible version") =>
        {
            DecodeIssue::Incompatible(msg.clone())
        }
        savefile::SavefileError::IOError { io_error } => DecodeIssue::Corrupt(format!(
            "truncated or unreadable compressed stream ({:?})",
            io_error.kind()
        )),
        other => DecodeIssue::Corrupt(other.to_string()),
    }
}

fn try_acquire_startup_shared_lock(lock: &Path) -> Result<SidecarLockGuard, CacheError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock)?;

    for attempt in 0..STARTUP_LOCK_ATTEMPTS {
        match file.try_lock_shared() {
            Ok(()) => return Ok(SidecarLockGuard { file }),
            Err(TryLockError::WouldBlock) if attempt + 1 < STARTUP_LOCK_ATTEMPTS => {
                thread::sleep(STARTUP_LOCK_RETRY_DELAY);
            }
            Err(TryLockError::WouldBlock) => return Err(CacheError::Contended),
            Err(TryLockError::Error(error)) => return Err(CacheError::Io(error)),
        }
    }

    Err(CacheError::Contended)
}

fn try_acquire_sidecar_lock(lock: &Path) -> Result<SidecarLockGuard, CacheError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock)?;

    match file.try_lock() {
        Ok(()) => Ok(SidecarLockGuard { file }),
        Err(TryLockError::WouldBlock) => Err(CacheError::Contended),
        Err(TryLockError::Error(error)) => Err(CacheError::Io(error)),
    }
}

fn write_atomic_bytes_with_hook(
    destination: &Path,
    bytes: &[u8],
    before_persist: impl FnOnce() -> io::Result<()>,
) -> Result<(), CacheError> {
    let parent = parent_dir(destination);
    fs::create_dir_all(parent)?;

    let mut temporary = NamedTempFile::new_in(parent)?;
    temporary.write_all(bytes)?;
    temporary.flush()?;
    temporary.as_file().sync_all()?;

    let temp_path = temporary.into_temp_path();
    before_persist()?;

    temp_path
        .persist(destination)
        .map_err(|error| CacheError::Io(error.error))?;
    sync_parent_dir(parent)?;
    Ok(())
}

/// Copy a legacy persistent file to its canonical path without replacing either
/// the original file or a canonical file created by another process.
pub fn copy_legacy_if_missing(legacy_path: &Path, canonical_path: &Path) -> io::Result<()> {
    if paths_match_lexically(legacy_path, canonical_path) || path_exists(canonical_path)? {
        return Ok(());
    }

    let contents = match fs::read(legacy_path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };

    let parent = parent_dir(canonical_path);
    fs::create_dir_all(parent)?;

    let mut temporary = NamedTempFile::new_in(parent)?;
    temporary.write_all(&contents)?;
    temporary.flush()?;
    temporary.as_file().sync_all()?;

    let temp_path = temporary.into_temp_path();
    match temp_path.persist_noclobber(canonical_path) {
        Ok(()) => {
            sync_parent_dir(parent)?;
            Ok(())
        }
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.error),
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    value.into()
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

#[cfg(unix)]
fn sync_parent_dir(parent: &Path) -> io::Result<()> {
    File::open(parent)?.sync_all()
}

#[cfg(not(unix))]
fn sync_parent_dir(_parent: &Path) -> io::Result<()> {
    Ok(())
}

fn path_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn paths_match_lexically(left: &Path, right: &Path) -> bool {
    normalize_path(left) == normalize_path(right)
}

fn normalize_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };

    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized.file_name().is_some() {
                    normalized.pop();
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn missing_legacy_file_does_not_create_canonical_file_or_parent() {
        let directory = tempdir().unwrap();
        let legacy = directory.path().join("legacy.bin");
        let canonical = directory.path().join("new").join("canonical.bin");

        copy_legacy_if_missing(&legacy, &canonical).unwrap();

        assert!(!canonical.exists());
        assert!(!canonical.parent().unwrap().exists());
    }

    #[test]
    fn legacy_bytes_are_copied_exactly_and_source_is_preserved() {
        let directory = tempdir().unwrap();
        let legacy = directory.path().join("legacy.bin");
        let canonical = directory.path().join("canonical.bin");
        let contents = b"legacy bytes, including\0binary data";
        fs::write(&legacy, contents).unwrap();

        copy_legacy_if_missing(&legacy, &canonical).unwrap();

        assert_eq!(fs::read(&canonical).unwrap(), contents);
        assert_eq!(fs::read(&legacy).unwrap(), contents);
    }

    #[test]
    fn canonical_file_wins_and_legacy_file_is_untouched() {
        let directory = tempdir().unwrap();
        let legacy = directory.path().join("legacy.bin");
        let canonical = directory.path().join("canonical.bin");
        fs::write(&legacy, b"old contents").unwrap();
        fs::write(&canonical, b"canonical contents").unwrap();

        copy_legacy_if_missing(&legacy, &canonical).unwrap();

        assert_eq!(fs::read(&canonical).unwrap(), b"canonical contents");
        assert_eq!(fs::read(&legacy).unwrap(), b"old contents");
    }

    #[test]
    fn repeated_migration_is_idempotent() {
        let directory = tempdir().unwrap();
        let legacy = directory.path().join("legacy.bin");
        let canonical = directory.path().join("canonical.bin");
        fs::write(&legacy, b"original").unwrap();

        copy_legacy_if_missing(&legacy, &canonical).unwrap();
        fs::write(&canonical, b"later canonical update").unwrap();
        copy_legacy_if_missing(&legacy, &canonical).unwrap();

        assert_eq!(fs::read(&canonical).unwrap(), b"later canonical update");
        assert_eq!(fs::read(&legacy).unwrap(), b"original");
    }

    #[test]
    fn copy_failure_preserves_legacy_bytes() {
        let directory = tempdir().unwrap();
        let legacy = directory.path().join("legacy.bin");
        let blocked_parent = directory.path().join("not-a-directory");
        fs::write(&legacy, b"source survives errors").unwrap();
        fs::write(&blocked_parent, b"block directory creation").unwrap();
        let canonical = blocked_parent.join("canonical.bin");

        assert!(copy_legacy_if_missing(&legacy, &canonical).is_err());
        assert_eq!(fs::read(&legacy).unwrap(), b"source survives errors");
        assert!(!canonical.exists());
    }

    #[test]
    fn equivalent_lexical_paths_are_a_no_op() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("same.bin");
        fs::write(&file, b"unchanged").unwrap();
        let equivalent = directory.path().join("nested").join("..").join("same.bin");

        copy_legacy_if_missing(&file, &equivalent).unwrap();

        assert_eq!(fs::read(&file).unwrap(), b"unchanged");
    }

    #[derive(Debug, Clone, PartialEq, Eq, Default, savefile::prelude::Savefile)]
    struct SampleCache {
        label: String,
        count: u32,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Default, savefile::prelude::Savefile)]
    struct DifferentSchemaCache {
        count: u32,
        flag: bool,
    }

    fn write_sample(path: &Path, version: u32, value: &SampleCache) {
        let mut bytes = Vec::new();
        savefile::save_compressed(&mut bytes, version, value).unwrap();
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn first_save_seeds_backup_and_second_save_rotates_exact_previous_primary() {
        let directory = tempdir().unwrap();
        let canonical = directory.path().join("cache.bin");
        let backup = backup_path(&canonical);

        let v1 = SampleCache {
            label: "first".into(),
            count: 1,
        };
        save_savefile_cache(&canonical, &v1, 1).unwrap();
        let v1_bytes = fs::read(&canonical).unwrap();
        assert_eq!(fs::read(&backup).unwrap(), v1_bytes);

        let v2 = SampleCache {
            label: "second".into(),
            count: 2,
        };
        save_savefile_cache(&canonical, &v2, 1).unwrap();
        let v2_bytes = fs::read(&canonical).unwrap();
        assert_ne!(v2_bytes, v1_bytes);
        assert_eq!(fs::read(&backup).unwrap(), v1_bytes);

        let v3 = SampleCache {
            label: "third".into(),
            count: 3,
        };
        save_savefile_cache(&canonical, &v3, 1).unwrap();
        assert_eq!(fs::read(&backup).unwrap(), v2_bytes);

        let loaded = load_savefile_cache::<SampleCache>(&canonical, None, 1, "sample");
        assert_eq!(loaded.value, v3);
        assert!(loaded.persistence_enabled);
        assert_eq!(loaded.source, CacheSource::Canonical);
        assert!(!loaded.contended);

        // No leftover temporary files besides canonical, backup, and lock.
        let entries: Vec<_> = fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries.len(), 3);
    }

    #[test]
    fn valid_primary_wins_over_backup_and_legacy() {
        let directory = tempdir().unwrap();
        let canonical = directory.path().join("cache.bin");
        let backup = backup_path(&canonical);
        let legacy = directory.path().join("legacy.bin");

        let primary_val = SampleCache {
            label: "primary".into(),
            count: 10,
        };
        let backup_val = SampleCache {
            label: "backup".into(),
            count: 5,
        };
        let legacy_val = SampleCache {
            label: "legacy".into(),
            count: 1,
        };
        write_sample(&canonical, 1, &primary_val);
        write_sample(&backup, 1, &backup_val);
        write_sample(&legacy, 1, &legacy_val);

        let primary_bytes = fs::read(&canonical).unwrap();
        let backup_bytes = fs::read(&backup).unwrap();
        let legacy_bytes = fs::read(&legacy).unwrap();

        let loaded = load_savefile_cache::<SampleCache>(&canonical, Some(&legacy), 1, "sample");
        assert_eq!(loaded.value, primary_val);
        assert!(loaded.persistence_enabled);
        assert_eq!(loaded.source, CacheSource::Canonical);
        assert_eq!(fs::read(&canonical).unwrap(), primary_bytes);
        assert_eq!(fs::read(&backup).unwrap(), backup_bytes);
        assert_eq!(fs::read(&legacy).unwrap(), legacy_bytes);
    }

    #[test]
    fn corrupt_or_missing_primary_recovers_backup_and_recovered_save_preserves_good_backup() {
        let directory = tempdir().unwrap();
        let canonical = directory.path().join("cache.bin");
        let backup = backup_path(&canonical);
        let backup_val = SampleCache {
            label: "good-backup".into(),
            count: 7,
        };
        write_sample(&backup, 1, &backup_val);
        let backup_bytes = fs::read(&backup).unwrap();

        // Missing primary recovers backup without modifying backup.
        let loaded_missing = load_savefile_cache::<SampleCache>(&canonical, None, 1, "sample");
        assert_eq!(loaded_missing.value, backup_val);
        assert!(loaded_missing.persistence_enabled);
        assert_eq!(loaded_missing.source, CacheSource::Backup);
        assert!(!canonical.exists());
        assert_eq!(fs::read(&backup).unwrap(), backup_bytes);

        // Corrupt / truncated primary recovers backup without overwriting either file on load.
        let truncated_primary = &backup_bytes[..backup_bytes.len() / 2];
        fs::write(&canonical, truncated_primary).unwrap();
        let corrupt_bytes = fs::read(&canonical).unwrap();
        let loaded_corrupt = load_savefile_cache::<SampleCache>(&canonical, None, 1, "sample");
        assert_eq!(loaded_corrupt.value, backup_val);
        assert!(loaded_corrupt.persistence_enabled);
        assert_eq!(loaded_corrupt.source, CacheSource::Backup);
        assert_eq!(fs::read(&canonical).unwrap(), corrupt_bytes);
        assert_eq!(fs::read(&backup).unwrap(), backup_bytes);

        // Saving recovered data heals canonical while preserving the good backup.
        let updated = SampleCache {
            label: "healed".into(),
            count: 8,
        };
        save_savefile_cache(&canonical, &updated, 1).unwrap();
        assert_eq!(fs::read(&backup).unwrap(), backup_bytes);
        let reloaded = load_savefile_cache::<SampleCache>(&canonical, None, 1, "sample");
        assert_eq!(reloaded.value, updated);
        assert_eq!(reloaded.source, CacheSource::Canonical);
    }

    #[test]
    fn failure_before_primary_publish_leaves_usable_primary_and_backup() {
        let directory = tempdir().unwrap();
        let canonical = directory.path().join("cache.bin");
        let backup = backup_path(&canonical);

        let v0 = SampleCache {
            label: "v0".into(),
            count: 0,
        };
        let v1 = SampleCache {
            label: "v1".into(),
            count: 1,
        };
        let v2 = SampleCache {
            label: "v2".into(),
            count: 2,
        };
        save_savefile_cache(&canonical, &v0, 1).unwrap();
        save_savefile_cache(&canonical, &v1, 1).unwrap();
        let v0_bytes = fs::read(&backup).unwrap();
        let v1_bytes = fs::read(&canonical).unwrap();

        // Fail right before persisting backup -> both primary (v1) and backup (v0) stay intact.
        let err = save_savefile_cache_with_hook(&canonical, &v2, 1, |step| match step {
            SaveStep::BeforeBackupPersist => Err(io::Error::other("injected backup failure")),
            SaveStep::BeforePrimaryPersist => Ok(()),
        })
        .unwrap_err();
        assert!(matches!(err, CacheError::Io(_)));
        assert_eq!(fs::read(&canonical).unwrap(), v1_bytes);
        assert_eq!(fs::read(&backup).unwrap(), v0_bytes);

        // Fail right before persisting primary -> primary remains usable (v1) and backup is usable (v1).
        let err = save_savefile_cache_with_hook(&canonical, &v2, 1, |step| match step {
            SaveStep::BeforeBackupPersist => Ok(()),
            SaveStep::BeforePrimaryPersist => Err(io::Error::other("injected primary failure")),
        })
        .unwrap_err();
        assert!(matches!(err, CacheError::Io(_)));
        assert_eq!(fs::read(&canonical).unwrap(), v1_bytes);
        assert_eq!(fs::read(&backup).unwrap(), v1_bytes);

        // Blocked backup target (directory at backup path) also prevents replacing primary.
        let blocked_dir = tempdir().unwrap();
        let blocked_canonical = blocked_dir.path().join("cache.bin");
        write_sample(&blocked_canonical, 1, &v1);
        let original_bytes = fs::read(&blocked_canonical).unwrap();
        fs::create_dir(backup_path(&blocked_canonical)).unwrap();

        assert!(save_savefile_cache(&blocked_canonical, &v2, 1).is_err());
        assert_eq!(fs::read(&blocked_canonical).unwrap(), original_bytes);
    }

    #[test]
    fn malformed_backup_is_ignored_without_renaming_or_deleting() {
        let directory = tempdir().unwrap();
        let canonical = directory.path().join("cache.bin");
        let backup = backup_path(&canonical);

        // Truncated bzip2 stream inside valid savefile header.
        let mut valid_bytes = Vec::new();
        savefile::save_compressed(
            &mut valid_bytes,
            1,
            &SampleCache {
                label: "truncate-me".into(),
                count: 42,
            },
        )
        .unwrap();
        let truncated = &valid_bytes[..valid_bytes.len() / 2];

        fs::write(&canonical, b"not a savefile").unwrap();
        fs::write(&backup, truncated).unwrap();

        let loaded = load_savefile_cache::<SampleCache>(&canonical, None, 1, "sample");
        assert_eq!(loaded.value, SampleCache::default());
        assert!(loaded.persistence_enabled);
        assert_eq!(loaded.source, CacheSource::Default);
        assert_eq!(fs::read(&canonical).unwrap(), b"not a savefile");
        assert_eq!(fs::read(&backup).unwrap(), truncated);

        // Saving after both corrupt replaces canonical and seeds valid backup.
        let fresh = SampleCache {
            label: "fresh".into(),
            count: 99,
        };
        save_savefile_cache(&canonical, &fresh, 1).unwrap();
        assert_eq!(
            load_savefile_cache::<SampleCache>(&canonical, None, 1, "sample").value,
            fresh
        );
        assert_eq!(
            savefile::load_from_mem::<SampleCache>(&fs::read(&backup).unwrap(), 1).unwrap(),
            fresh
        );
    }

    #[test]
    fn migration_never_overwrites_legacy_and_backup_takes_precedence() {
        let directory = tempdir().unwrap();
        let canonical = directory.path().join("cache.bin");
        let backup = backup_path(&canonical);
        let legacy = directory.path().join("legacy.bin");

        let backup_val = SampleCache {
            label: "newer-backup".into(),
            count: 20,
        };
        let legacy_val = SampleCache {
            label: "older-legacy".into(),
            count: 10,
        };
        write_sample(&backup, 1, &backup_val);
        write_sample(&legacy, 1, &legacy_val);
        let backup_bytes = fs::read(&backup).unwrap();
        let legacy_bytes = fs::read(&legacy).unwrap();

        // Missing canonical + valid backup + valid legacy -> backup wins, legacy untouched, canonical not created.
        let loaded = load_savefile_cache::<SampleCache>(&canonical, Some(&legacy), 1, "sample");
        assert_eq!(loaded.value, backup_val);
        assert_eq!(loaded.source, CacheSource::Backup);
        assert!(!canonical.exists());
        assert_eq!(fs::read(&backup).unwrap(), backup_bytes);
        assert_eq!(fs::read(&legacy).unwrap(), legacy_bytes);

        // Missing canonical + missing backup + valid legacy -> legacy loads in-memory without modifying legacy or creating canonical.
        fs::remove_file(&backup).unwrap();
        let loaded_legacy =
            load_savefile_cache::<SampleCache>(&canonical, Some(&legacy), 1, "sample");
        assert_eq!(loaded_legacy.value, legacy_val);
        assert_eq!(loaded_legacy.source, CacheSource::Legacy);
        assert!(loaded_legacy.persistence_enabled);
        assert!(!canonical.exists());
        assert_eq!(fs::read(&legacy).unwrap(), legacy_bytes);

        // Subsequent save writes canonical and seeds backup while legacy remains untouched.
        let updated = SampleCache {
            label: "saved-after-legacy".into(),
            count: 21,
        };
        save_savefile_cache(&canonical, &updated, 1).unwrap();
        assert_eq!(fs::read(&legacy).unwrap(), legacy_bytes);
        assert_eq!(
            load_savefile_cache::<SampleCache>(&canonical, Some(&legacy), 1, "sample").value,
            updated
        );

        // Corrupt canonical + missing backup + valid legacy -> legacy is NOT used when canonical exists.
        fs::remove_file(&backup).unwrap();
        fs::write(&canonical, b"corrupt-primary").unwrap();
        let loaded_corrupt =
            load_savefile_cache::<SampleCache>(&canonical, Some(&legacy), 1, "sample");
        assert_eq!(loaded_corrupt.value, SampleCache::default());
        assert_eq!(loaded_corrupt.source, CacheSource::Default);
        assert_eq!(fs::read(&legacy).unwrap(), legacy_bytes);
    }

    #[test]
    fn future_version_and_incompatible_schema_are_preserved_read_only() {
        let directory = tempdir().unwrap();
        let canonical = directory.path().join("future.bin");
        let future_val = SampleCache {
            label: "future".into(),
            count: 77,
        };
        write_sample(&canonical, 2, &future_val);
        let future_bytes = fs::read(&canonical).unwrap();

        let loaded = load_savefile_cache::<SampleCache>(&canonical, None, 1, "sample");
        assert!(!loaded.persistence_enabled);
        assert_eq!(loaded.value, SampleCache::default());
        assert_eq!(fs::read(&canonical).unwrap(), future_bytes);

        let err = save_savefile_cache(
            &canonical,
            &SampleCache {
                label: "overwrite".into(),
                count: 1,
            },
            1,
        )
        .unwrap_err();
        assert!(matches!(err, CacheError::IncompatiblePrimary(_)));
        assert_eq!(fs::read(&canonical).unwrap(), future_bytes);
        assert!(!backup_path(&canonical).exists());

        // Incompatible schema at same version is also preserved read-only.
        let schema_canonical = directory.path().join("schema.bin");
        let mut other_bytes = Vec::new();
        savefile::save_compressed(
            &mut other_bytes,
            1,
            &DifferentSchemaCache {
                count: 5,
                flag: true,
            },
        )
        .unwrap();
        fs::write(&schema_canonical, &other_bytes).unwrap();

        let loaded_schema =
            load_savefile_cache::<SampleCache>(&schema_canonical, None, 1, "sample");
        assert!(!loaded_schema.persistence_enabled);
        assert_eq!(fs::read(&schema_canonical).unwrap(), other_bytes);
        assert!(matches!(
            save_savefile_cache(&schema_canonical, &SampleCache::default(), 1),
            Err(CacheError::IncompatiblePrimary(_))
        ));
        assert_eq!(fs::read(&schema_canonical).unwrap(), other_bytes);
    }

    #[test]
    fn contended_lock_fails_safely_and_preserves_old_bytes() {
        let directory = tempdir().unwrap();
        let canonical = directory.path().join("cache.bin");
        let initial = SampleCache {
            label: "locked".into(),
            count: 3,
        };
        save_savefile_cache(&canonical, &initial, 1).unwrap();
        let initial_bytes = fs::read(&canonical).unwrap();
        let initial_backup = fs::read(backup_path(&canonical)).unwrap();

        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path(&canonical))
            .unwrap();
        lock_file.try_lock().unwrap();

        let save_err = save_savefile_cache(
            &canonical,
            &SampleCache {
                label: "blocked".into(),
                count: 9,
            },
            1,
        )
        .unwrap_err();
        assert!(matches!(save_err, CacheError::Contended));
        assert_eq!(fs::read(&canonical).unwrap(), initial_bytes);
        assert_eq!(fs::read(backup_path(&canonical)).unwrap(), initial_backup);

        let loaded = load_savefile_cache::<SampleCache>(&canonical, None, 1, "sample");
        assert!(loaded.contended);
        assert!(!loaded.persistence_enabled);
        assert_eq!(loaded.value, initial);
        assert_eq!(loaded.source, CacheSource::Canonical);
        assert_eq!(fs::read(&canonical).unwrap(), initial_bytes);
        assert_eq!(fs::read(backup_path(&canonical)).unwrap(), initial_backup);

        drop(lock_file);

        // Two shared readers can coexist while exclusive saves remain blocked.
        let shared_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path(&canonical))
            .unwrap();
        shared_lock.try_lock_shared().unwrap();

        let shared_loaded = load_savefile_cache::<SampleCache>(&canonical, None, 1, "sample");
        assert!(!shared_loaded.contended);
        assert!(shared_loaded.persistence_enabled);
        assert_eq!(shared_loaded.value, initial);
        assert_eq!(shared_loaded.source, CacheSource::Canonical);

        let blocked_by_shared = save_savefile_cache(
            &canonical,
            &SampleCache {
                label: "blocked-by-shared".into(),
                count: 10,
            },
            1,
        )
        .unwrap_err();
        assert!(matches!(blocked_by_shared, CacheError::Contended));
        assert_eq!(fs::read(&canonical).unwrap(), initial_bytes);

        drop(shared_lock);

        let updated = SampleCache {
            label: "unlocked".into(),
            count: 4,
        };
        save_savefile_cache(&canonical, &updated, 1).unwrap();
        assert_eq!(
            load_savefile_cache::<SampleCache>(&canonical, None, 1, "sample").value,
            updated
        );
    }

    #[test]
    fn trailer_truncation_is_rejected_and_not_rotated_into_backup() {
        let directory = tempdir().unwrap();
        let canonical = directory.path().join("cache.bin");
        let backup = backup_path(&canonical);

        let good_backup = SampleCache {
            label: "last-known-good".into(),
            count: 17,
        };
        write_sample(&backup, 1, &good_backup);
        let good_backup_bytes = fs::read(&backup).unwrap();

        let damaged_source = SampleCache {
            label: "trailer-truncated-primary".into(),
            count: 88,
        };
        let mut full_bytes = Vec::new();
        savefile::save_compressed(&mut full_bytes, 1, &damaged_source).unwrap();

        let mut raw_load_accepted_truncated = false;
        let mut accepted_cut_len = None;
        for cut in 1..=10 {
            let truncated = &full_bytes[..full_bytes.len() - cut];
            if savefile::load_from_mem::<SampleCache>(truncated, 1).is_ok() {
                raw_load_accepted_truncated = true;
                accepted_cut_len.get_or_insert(cut);
            }
            assert!(
                decode_savefile_bytes::<SampleCache>(truncated, 1).is_err(),
                "ExactSavefile should reject compressed stream missing last {cut} trailer byte(s)"
            );
        }
        assert!(
            raw_load_accepted_truncated,
            "expected plain savefile::load_from_mem to accept at least one 1..=10 trailer truncation"
        );

        let cut = accepted_cut_len.unwrap();
        let truncated_primary = &full_bytes[..full_bytes.len() - cut];
        fs::write(&canonical, truncated_primary).unwrap();

        // Load must reject the trailer-truncated primary and recover good_backup.
        let loaded = load_savefile_cache::<SampleCache>(&canonical, None, 1, "sample");
        assert_eq!(loaded.value, good_backup);
        assert_eq!(loaded.source, CacheSource::Backup);
        assert!(loaded.persistence_enabled);

        // Repair save must NOT rotate the trailer-truncated primary into .bak.
        let repaired = SampleCache {
            label: "repaired".into(),
            count: 99,
        };
        save_savefile_cache(&canonical, &repaired, 1).unwrap();
        assert_eq!(fs::read(&backup).unwrap(), good_backup_bytes);
        assert_eq!(
            load_savefile_cache::<SampleCache>(&canonical, None, 1, "sample").value,
            repaired
        );
    }

    #[test]
    fn uncompressed_trailing_payload_bytes_are_rejected() {
        let value = SampleCache {
            label: "exact".into(),
            count: 5,
        };

        let mut uncompressed = savefile::save_to_mem(1, &value).unwrap();
        assert_eq!(
            decode_savefile_bytes::<SampleCache>(&uncompressed, 1).unwrap(),
            value
        );
        uncompressed.push(0xAA);
        assert!(decode_savefile_bytes::<SampleCache>(&uncompressed, 1).is_err());
    }

    #[test]
    fn compression_support_not_compiled_in_classifies_as_incompatible() {
        let issue =
            classify_savefile_error(&savefile::SavefileError::CompressionSupportNotCompiledIn);
        assert!(matches!(issue, DecodeIssue::Incompatible(_)));
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_primary_or_unwritable_dir_falls_back_read_only_and_preserves_bytes() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempdir().unwrap();
        let canonical = directory.path().join("unreadable.bin");
        let initial = SampleCache {
            label: "secret".into(),
            count: 11,
        };
        save_savefile_cache(&canonical, &initial, 1).unwrap();
        let original_bytes = fs::read(&canonical).unwrap();

        fs::set_permissions(&canonical, fs::Permissions::from_mode(0o000)).unwrap();
        let loaded = load_savefile_cache::<SampleCache>(&canonical, None, 1, "sample");
        assert!(!loaded.persistence_enabled);
        assert!(!loaded.contended);

        let save_err = save_savefile_cache(
            &canonical,
            &SampleCache {
                label: "overwrite".into(),
                count: 12,
            },
            1,
        )
        .unwrap_err();
        assert!(matches!(save_err, CacheError::Io(_)));

        fs::set_permissions(&canonical, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(fs::read(&canonical).unwrap(), original_bytes);
    }
}
