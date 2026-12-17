//! Family-namespaced, bounded on-disk cache for raw sidecar NDJSON responses.
//!
//! Each language sidecar writes finalized responses into its own subdirectory
//! under the sidecar cache root (`sidecar/go/<digest>.ndjson`,
//! `sidecar/ts/<digest>.ndjson`) and retains at most [`MAX_ENTRIES_PER_FAMILY`]
//! finalized entries independently of every other family.
//!
//! Safety and concurrency invariants:
//! - Callers must decode and validate a sidecar response before publishing it;
//!   failed, timed-out, or undecodable runs never publish an entry and never
//!   evict existing valid entries.
//! - Publication stages bytes in a unique `.part` temporary file inside the
//!   family directory and atomically renames it into place under an exclusive
//!   per-family lock, then evicts the oldest recognized finalized entries beyond
//!   [`MAX_ENTRIES_PER_FAMILY`].
//! - Reads take a shared per-family lock while loading the entry bytes and drop
//!   the lock before running the caller's decoder. Unreadable, concurrent-race,
//!   or corrupt entries degrade to safe cache misses, and a corrupt entry is
//!   removed only if its on-disk identity still matches what failed to decode.
//! - Unknown files, dotfiles, temporary `.part` files, symlinks, and
//!   subdirectories are never counted toward the retention limit and never
//!   evicted.
//! - All directory traversal and file operations guard against symlink escapes
//!   via [`crate::repo_fs::VerifiedDir`]. On Unix, cache reads, lock opens,
//!   finalized `statat`/`renameat` publication, recency touches, and `unlinkat`
//!   eviction operate relative to pinned directory file descriptors, while
//!   staged `.part` creation and directory enumeration run on the verified
//!   family directory path after re-checking its `(dev, ino)` identity against
//!   the pinned descriptor. On non-Unix platforms, operations verify symlink
//!   metadata on the family directory and target paths and publish via
//!   `NamedTempFile::persist`.

#[cfg(unix)]
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;

use crate::repo_fs::{self, VerifiedDir};

/// Maximum number of finalized sidecar cache entries retained per language family.
const MAX_ENTRIES_PER_FAMILY: usize = 2;

/// Maximum size of a single cached sidecar NDJSON file (enforced on both publish
/// and read so an unreadable entry never occupies a retention slot or evicts a
/// valid entry).
const MAX_SIDECAR_CACHE_BYTES: u64 = 1024 * 1_048_576;

const LOCK_FILE_NAME: &str = ".lock";
const TEMP_FILE_PREFIX: &str = ".polint-sidecar-tmp-";
const TEMP_FILE_SUFFIX: &str = ".part";
const ENTRY_SUFFIX: &str = ".ndjson";

/// Namespace separating each language sidecar's cached wire outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SidecarOutputFamily {
    GoSemantic,
    TsTypes,
}

impl SidecarOutputFamily {
    pub(crate) const ALL: &'static [Self] = &[Self::GoSemantic, Self::TsTypes];

    pub(crate) fn dir_name(self) -> &'static str {
        match self {
            Self::GoSemantic => "go",
            Self::TsTypes => "ts",
        }
    }

    pub(crate) fn family_dir(self, cache_dir: &Path) -> PathBuf {
        cache_dir.join(self.dir_name())
    }
}

/// A temporary file holding an in-progress sidecar response before validation
/// and atomic publication.
///
/// Dropping this handle without calling [`publish_staged_output`] automatically
/// unlinks the temporary file and leaves existing cache entries untouched.
pub(crate) struct StagedSidecarOutput {
    file: tempfile::NamedTempFile,
    target: Option<StagedTarget>,
}

struct StagedTarget {
    family: SidecarOutputFamily,
    family_dir: VerifiedDir,
    family_dir_path: PathBuf,
    #[cfg(unix)]
    dir_fd: fs::File,
}

impl StagedSidecarOutput {
    /// Opens an independent writable handle to the staged file for a child
    /// process's stdout.
    pub(crate) fn reopen_writer(&self) -> std::io::Result<fs::File> {
        self.file.reopen()
    }

    /// Reads the entire staged output from byte 0 through the open handle.
    pub(crate) fn read_all(&mut self) -> std::io::Result<Vec<u8>> {
        let file = self.file.as_file_mut();
        file.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let file = self.file.as_file_mut();
        file.write_all(bytes)?;
        file.flush()
    }
}

/// Reads and decodes a cached sidecar entry for `family` and `cache_key`.
///
/// Returns `None` on any cache miss, invalid key, symlink rejection, concurrent
/// removal, or decode failure. When decoding fails on a regular cached file,
/// the corrupt entry is removed if its on-disk identity is unchanged.
pub(crate) fn read_cached<T, E>(
    cache_dir: &Path,
    family: SidecarOutputFamily,
    cache_key: &str,
    decode: impl FnOnce(&[u8]) -> Result<T, E>,
) -> Option<T> {
    if !is_valid_entry_key(cache_key) {
        tracing::debug!(
            target: "polint::kernel::stage",
            family = family.dir_name(),
            "sidecar cache read skipped: invalid entry key"
        );
        return None;
    }
    let root_dir = match VerifiedDir::open_existing(cache_dir, None) {
        Ok(Some(dir)) => dir,
        Ok(None) => return None,
        Err(error) => {
            tracing::debug!(
                target: "polint::kernel::stage",
                family = family.dir_name(),
                reason = error.stable_reason(),
                "sidecar cache read degraded to miss: root directory unavailable or untrusted"
            );
            return None;
        }
    };
    let family_dir = match root_dir.open_child_dir(family.dir_name()) {
        Ok(Some(dir)) => dir,
        Ok(None) => return None,
        Err(error) => {
            tracing::debug!(
                target: "polint::kernel::stage",
                family = family.dir_name(),
                reason = error.stable_reason(),
                "sidecar cache read degraded to miss: family directory unavailable or untrusted"
            );
            return None;
        }
    };
    let family_dir_path = family.family_dir(cache_dir);
    if !same_verified_dir(&family_dir, &family_dir_path) {
        tracing::debug!(
            target: "polint::kernel::stage",
            family = family.dir_name(),
            "sidecar cache read degraded to miss: family directory identity changed"
        );
        return None;
    }

    let entry_name = entry_file_name(cache_key);
    let entry_path = family_dir_path.join(&entry_name);
    // Avoid creating `.lock` in an empty or untouched directory on a plain miss.
    match fs::symlink_metadata(&entry_path) {
        Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_file() => {}
        Ok(_) => {
            tracing::debug!(
                target: "polint::kernel::stage",
                family = family.dir_name(),
                "sidecar cache read degraded to miss: entry is not a regular file"
            );
            return None;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::debug!(
                target: "polint::kernel::stage",
                family = family.dir_name(),
                %error,
                "sidecar cache read degraded to miss: entry metadata failed"
            );
            return None;
        }
    }

    let lock = match family_dir.open_private_append_file(LOCK_FILE_NAME) {
        Ok(lock) => lock,
        Err(error) => {
            tracing::debug!(
                target: "polint::kernel::stage",
                family = family.dir_name(),
                reason = error.stable_reason(),
                "sidecar cache read degraded to miss: lock file open failed"
            );
            return None;
        }
    };
    if let Err(error) = lock.lock_shared() {
        tracing::debug!(
            target: "polint::kernel::stage",
            family = family.dir_name(),
            %error,
            "sidecar cache read degraded to miss: shared lock failed"
        );
        return None;
    }
    if !same_verified_dir(&family_dir, &family_dir_path) {
        tracing::debug!(
            target: "polint::kernel::stage",
            family = family.dir_name(),
            "sidecar cache read degraded to miss: family directory changed under lock"
        );
        return None;
    }
    let entry_identity = read_regular_file_identity(&entry_path)?;
    let bytes = match family_dir.read_file_with_limit(&entry_name, MAX_SIDECAR_CACHE_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return None,
        Err(error) => {
            tracing::debug!(
                target: "polint::kernel::stage",
                family = family.dir_name(),
                reason = error.stable_reason(),
                "sidecar cache read degraded to miss: entry read failed"
            );
            return None;
        }
    };
    drop(lock);

    match decode(&bytes) {
        Ok(decoded) => {
            touch_entry_as_recent(&family_dir, &family_dir_path, &entry_name, &entry_identity);
            Some(decoded)
        }
        Err(_) => {
            remove_corrupt_entry(&family_dir, &family_dir_path, &entry_name, &entry_identity);
            None
        }
    }
}

/// Allocates a temporary file to capture a sidecar's stdout directly on disk.
///
/// When `cache_dir` and the family subdirectory pass symlink verification and
/// are writable, the file is created inside the family directory so publication
/// is a zero-copy atomic rename on the same filesystem. Otherwise, this falls
/// back to a private system temporary file and skips cache publication so the
/// analysis run still succeeds.
pub(crate) fn prepare_staged_output(
    cache_dir: &Path,
    family: SidecarOutputFamily,
) -> std::io::Result<StagedSidecarOutput> {
    if let Ok(staged) = prepare_staged_output_in_cache(cache_dir, family) {
        return Ok(staged);
    }
    tracing::debug!(
        target: "polint::kernel::stage",
        family = family.dir_name(),
        "sidecar cache staging degraded to system temp file: cache directory unwritable or untrusted"
    );
    let file = tempfile::Builder::new()
        .prefix(TEMP_FILE_PREFIX)
        .suffix(TEMP_FILE_SUFFIX)
        .tempfile()?;
    Ok(StagedSidecarOutput { file, target: None })
}

/// Atomically publishes an already-validated response payload for `family` and
/// `cache_key`, then evicts the oldest recognized entries beyond
/// [`MAX_ENTRIES_PER_FAMILY`].
///
/// Cache publication is best-effort: oversized payloads, filesystem errors, or
/// untrusted symlink targets are skipped so they never fail a valid analysis
/// run or evict valid entries.
pub(crate) fn publish_bytes(
    cache_dir: &Path,
    family: SidecarOutputFamily,
    cache_key: &str,
    bytes: &[u8],
) {
    publish_bytes_with_limit(cache_dir, family, cache_key, bytes, MAX_SIDECAR_CACHE_BYTES);
}

fn publish_bytes_with_limit(
    cache_dir: &Path,
    family: SidecarOutputFamily,
    cache_key: &str,
    bytes: &[u8],
    max_bytes: u64,
) -> bool {
    if !is_valid_entry_key(cache_key) {
        tracing::debug!(
            target: "polint::kernel::stage",
            family = family.dir_name(),
            "sidecar cache publish skipped: invalid entry key"
        );
        return false;
    }
    if bytes.len() as u64 > max_bytes {
        tracing::debug!(
            target: "polint::kernel::stage",
            family = family.dir_name(),
            bytes = bytes.len() as u64,
            max_bytes,
            "sidecar cache publish skipped: output exceeds cache size limit"
        );
        return false;
    }
    let Ok(mut staged) = prepare_staged_output_in_cache(cache_dir, family) else {
        tracing::debug!(
            target: "polint::kernel::stage",
            family = family.dir_name(),
            "sidecar cache publish skipped: cache directory unwritable or untrusted"
        );
        return false;
    };
    if let Err(error) = staged.write_all(bytes) {
        tracing::debug!(
            target: "polint::kernel::stage",
            family = family.dir_name(),
            %error,
            "sidecar cache publish skipped: failed to write staged file"
        );
        return false;
    }
    publish_staged_output_with_limit(cache_key, staged, max_bytes)
}

/// Atomically publishes an already-validated [`StagedSidecarOutput`] under
/// `cache_key` and enforces [`MAX_ENTRIES_PER_FAMILY`] for that family.
///
/// On any failure (or when the staged output exceeds [`MAX_SIDECAR_CACHE_BYTES`]),
/// the temporary file is automatically unlinked when dropped and existing cache
/// entries are left untouched.
pub(crate) fn publish_staged_output(cache_key: &str, staged: StagedSidecarOutput) {
    let _ = publish_staged_output_with_limit(cache_key, staged, MAX_SIDECAR_CACHE_BYTES);
}

fn publish_staged_output_with_limit(
    cache_key: &str,
    staged: StagedSidecarOutput,
    max_bytes: u64,
) -> bool {
    if !is_valid_entry_key(cache_key) {
        tracing::debug!(
            target: "polint::kernel::stage",
            "sidecar cache publish skipped: invalid entry key"
        );
        return false;
    }
    let Some(target) = staged.target else {
        return false;
    };
    let family_name = target.family.dir_name();

    match staged.file.as_file().metadata() {
        Ok(metadata) if metadata.len() <= max_bytes => {}
        Ok(metadata) => {
            tracing::debug!(
                target: "polint::kernel::stage",
                family = family_name,
                bytes = metadata.len(),
                max_bytes,
                "sidecar cache publish skipped: staged output exceeds cache size limit"
            );
            return false;
        }
        Err(error) => {
            tracing::debug!(
                target: "polint::kernel::stage",
                family = family_name,
                %error,
                "sidecar cache publish skipped: staged metadata unavailable"
            );
            return false;
        }
    }

    let lock = match target.family_dir.open_private_append_file(LOCK_FILE_NAME) {
        Ok(lock) => lock,
        Err(error) => {
            tracing::debug!(
                target: "polint::kernel::stage",
                family = family_name,
                reason = error.stable_reason(),
                "sidecar cache publish skipped: lock file open failed"
            );
            return false;
        }
    };
    if let Err(error) = lock.lock() {
        tracing::debug!(
            target: "polint::kernel::stage",
            family = family_name,
            %error,
            "sidecar cache publish skipped: exclusive lock failed"
        );
        return false;
    }
    if !verify_staged_target(&target) {
        tracing::debug!(
            target: "polint::kernel::stage",
            family = family_name,
            "sidecar cache publish skipped: family directory changed or became untrusted"
        );
        return false;
    }

    let entry_name = entry_file_name(cache_key);
    let mut other_entries = collect_recognized_entries(&target.family_dir_path, Some(&entry_name));
    let max_other_mtime = other_entries.iter().map(|entry| entry.modified).max();

    // Ensure the freshly published entry has a strictly newer modification time
    // than every existing recognized entry in this family, even across rapid
    // publications within one filesystem timestamp tick.
    ensure_file_newer_than(staged.file.as_file(), max_other_mtime);

    if !persist_staged_file(&target, &entry_name, staged.file) {
        tracing::debug!(
            target: "polint::kernel::stage",
            family = family_name,
            "sidecar cache publish skipped: atomic persist failed or destination untrusted"
        );
        return false;
    }

    let retain_others = MAX_ENTRIES_PER_FAMILY.saturating_sub(1);
    if other_entries.len() > retain_others {
        other_entries.sort_by(|left, right| {
            left.modified
                .cmp(&right.modified)
                .then_with(|| left.name.cmp(&right.name))
        });
        let evict_count = other_entries.len() - retain_others;
        for victim in &other_entries[..evict_count] {
            let _ = target.family_dir.remove_file_checked(&victim.name);
        }
    }

    true
}

fn prepare_staged_output_in_cache(
    cache_dir: &Path,
    family: SidecarOutputFamily,
) -> Result<StagedSidecarOutput, ()> {
    let family_dir_path = family.family_dir(cache_dir);
    repo_fs::create_dir_all_no_symlink(&family_dir_path).map_err(|_| ())?;
    let root_dir = VerifiedDir::open_existing(cache_dir, None)
        .map_err(|_| ())?
        .ok_or(())?;
    let family_dir = root_dir
        .open_child_dir(family.dir_name())
        .map_err(|_| ())?
        .ok_or(())?;
    if !same_verified_dir(&family_dir, &family_dir_path) {
        return Err(());
    }
    #[cfg(unix)]
    let dir_fd = open_verified_dir_fd(&family_dir, &family_dir_path).ok_or(())?;

    let file = tempfile::Builder::new()
        .prefix(TEMP_FILE_PREFIX)
        .suffix(TEMP_FILE_SUFFIX)
        .tempfile_in(&family_dir_path)
        .map_err(|_| ())?;

    Ok(StagedSidecarOutput {
        file,
        target: Some(StagedTarget {
            family,
            family_dir,
            family_dir_path,
            #[cfg(unix)]
            dir_fd,
        }),
    })
}

#[cfg(unix)]
fn open_verified_dir_fd(verified_dir: &VerifiedDir, dir_path: &Path) -> Option<fs::File> {
    use rustix::fs::{Mode, OFlags};

    let fd = rustix::fs::open(
        dir_path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let file = fs::File::from(fd);
    let expected = verified_dir.metadata().ok()?;
    let actual = file.metadata().ok()?;
    if expected.dev() == actual.dev() && expected.ino() == actual.ino() {
        Some(file)
    } else {
        None
    }
}

fn verify_staged_target(target: &StagedTarget) -> bool {
    if !same_verified_dir(&target.family_dir, &target.family_dir_path) {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(expected) = target.family_dir.metadata() else {
            return false;
        };
        let Ok(actual) = target.dir_fd.metadata() else {
            return false;
        };
        expected.dev() == actual.dev() && expected.ino() == actual.ino()
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(unix)]
fn persist_staged_file(
    target: &StagedTarget,
    entry_name: &str,
    staged_file: tempfile::NamedTempFile,
) -> bool {
    use rustix::fs::{AtFlags, FileType, statat};

    match statat(&target.dir_fd, entry_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {}
        Err(error) if error == rustix::io::Errno::NOENT => {}
        _ => return false,
    }

    let Some(temp_name) = staged_file.path().file_name().map(OsStr::to_os_string) else {
        return false;
    };
    if rustix::fs::renameat(&target.dir_fd, &temp_name, &target.dir_fd, entry_name).is_err() {
        return false;
    }
    // The temp path was atomically renamed to `entry_name`; disarm unlink on drop.
    let _ = staged_file.keep();
    true
}

#[cfg(not(unix))]
fn persist_staged_file(
    target: &StagedTarget,
    entry_name: &str,
    staged_file: tempfile::NamedTempFile,
) -> bool {
    let final_path = target.family_dir_path.join(entry_name);
    match fs::symlink_metadata(&final_path) {
        Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_file() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => return false,
    }
    staged_file.persist(&final_path).is_ok()
}

fn touch_entry_as_recent(
    family_dir: &VerifiedDir,
    family_dir_path: &Path,
    entry_name: &str,
    expected_identity: &FileIdentity,
) {
    let Ok(lock) = family_dir.open_private_append_file(LOCK_FILE_NAME) else {
        return;
    };
    // Avoid adding lock contention on concurrent read hits; uncontended hits
    // update recency so retention keeps recently reused entries.
    if lock.try_lock().is_err() {
        return;
    }
    if !same_verified_dir(family_dir, family_dir_path) {
        return;
    }
    let entry_path = family_dir_path.join(entry_name);
    let Ok(entry_meta) = fs::symlink_metadata(&entry_path) else {
        return;
    };
    if entry_meta.file_type().is_symlink()
        || !entry_meta.is_file()
        || file_identity_from_metadata(&entry_meta) != *expected_identity
    {
        return;
    }

    let other_entries = collect_recognized_entries(family_dir_path, Some(entry_name));
    let Some(max_other_mtime) = other_entries.iter().map(|entry| entry.modified).max() else {
        return;
    };
    if entry_meta
        .modified()
        .ok()
        .is_some_and(|current| current > max_other_mtime)
    {
        return;
    }

    let Some(file) = open_entry_for_mtime_update(family_dir, family_dir_path, entry_name) else {
        return;
    };
    let Ok(open_meta) = file.metadata() else {
        return;
    };
    if !open_meta.is_file() || file_identity_from_metadata(&open_meta) != *expected_identity {
        return;
    }
    ensure_file_newer_than(&file, Some(max_other_mtime));
}

#[cfg(unix)]
fn open_entry_for_mtime_update(
    family_dir: &VerifiedDir,
    family_dir_path: &Path,
    entry_name: &str,
) -> Option<fs::File> {
    use rustix::fs::{Mode, OFlags};

    let dir_fd = open_verified_dir_fd(family_dir, family_dir_path)?;
    let fd = rustix::fs::openat(
        &dir_fd,
        entry_name,
        OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    Some(fs::File::from(fd))
}

#[cfg(not(unix))]
fn open_entry_for_mtime_update(
    _family_dir: &VerifiedDir,
    family_dir_path: &Path,
    entry_name: &str,
) -> Option<fs::File> {
    let entry_path = family_dir_path.join(entry_name);
    let metadata = fs::symlink_metadata(&entry_path).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return None;
    }
    fs::OpenOptions::new().write(true).open(&entry_path).ok()
}

fn remove_corrupt_entry(
    family_dir: &VerifiedDir,
    family_dir_path: &Path,
    entry_name: &str,
    expected_identity: &FileIdentity,
) {
    let Ok(lock) = family_dir.open_private_append_file(LOCK_FILE_NAME) else {
        return;
    };
    if lock.lock().is_err() {
        return;
    }
    if !same_verified_dir(family_dir, family_dir_path) {
        return;
    }
    let entry_path = family_dir_path.join(entry_name);
    if read_regular_file_identity(&entry_path).as_ref() == Some(expected_identity) {
        let _ = family_dir.remove_file_checked(entry_name);
    }
}

fn ensure_file_newer_than(file: &fs::File, max_other: Option<SystemTime>) {
    let now = SystemTime::now();
    let desired = match max_other {
        Some(max) if now <= max => max.checked_add(Duration::from_millis(1)).unwrap_or(now),
        _ => now,
    };
    let _ = file.set_modified(desired);
    if let Some(max) = max_other
        && file
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .is_some_and(|actual| actual <= max)
        && let Some(coarse) = max.checked_add(Duration::from_secs(1))
    {
        let _ = file.set_modified(coarse);
    }
}

struct RecognizedEntry {
    name: String,
    modified: SystemTime,
}

fn collect_recognized_entries(
    family_dir_path: &Path,
    exclude_name: Option<&str>,
) -> Vec<RecognizedEntry> {
    let Ok(entries) = fs::read_dir(family_dir_path) else {
        return Vec::new();
    };
    let mut recognized = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if exclude_name == Some(name) || !is_recognized_entry_name(name) {
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            continue;
        }
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        recognized.push(RecognizedEntry {
            name: name.to_string(),
            modified,
        });
    }
    recognized
}

fn entry_file_name(cache_key: &str) -> String {
    format!("{cache_key}{ENTRY_SUFFIX}")
}

fn is_valid_entry_key(key: &str) -> bool {
    (16..=64).contains(&key.len())
        && key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn is_recognized_entry_name(name: &str) -> bool {
    name.strip_suffix(ENTRY_SUFFIX)
        .is_some_and(is_valid_entry_key)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(windows)]
    creation_time: u64,
    #[cfg(not(unix))]
    len: u64,
    #[cfg(not(unix))]
    modified: Option<SystemTime>,
}

fn file_identity_from_metadata(metadata: &fs::Metadata) -> FileIdentity {
    FileIdentity {
        #[cfg(unix)]
        device: metadata.dev(),
        #[cfg(unix)]
        inode: metadata.ino(),
        #[cfg(windows)]
        creation_time: metadata.creation_time(),
        #[cfg(not(unix))]
        len: metadata.len(),
        #[cfg(not(unix))]
        modified: metadata.modified().ok(),
    }
}

fn read_regular_file_identity(path: &Path) -> Option<FileIdentity> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return None;
    }
    Some(file_identity_from_metadata(&metadata))
}

fn same_verified_dir(verified_dir: &VerifiedDir, dir_path: &Path) -> bool {
    if repo_fs::ensure_no_symlink_ancestors(dir_path).is_err() {
        return false;
    }
    let Ok(path_meta) = fs::symlink_metadata(dir_path) else {
        return false;
    };
    if path_meta.file_type().is_symlink() || !path_meta.is_dir() {
        return false;
    }
    let Ok(dir_meta) = verified_dir.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        dir_meta.dev() == path_meta.dev() && dir_meta.ino() == path_meta.ino()
    }
    #[cfg(windows)]
    {
        dir_meta.creation_time() == path_meta.creation_time()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = dir_meta;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::{Arc, Barrier};

    fn hex_key(index: u64) -> String {
        format!("{index:016x}")
    }

    fn finalized_entries(cache_dir: &Path, family: SidecarOutputFamily) -> BTreeSet<String> {
        let dir = family.family_dir(cache_dir);
        let Ok(entries) = fs::read_dir(dir) else {
            return BTreeSet::new();
        };
        entries
            .flatten()
            .filter(|entry| {
                fs::symlink_metadata(entry.path())
                    .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file())
            })
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| is_recognized_entry_name(name))
            .collect()
    }

    fn temp_files(cache_dir: &Path, family: SidecarOutputFamily) -> Vec<String> {
        let dir = family.family_dir(cache_dir);
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with(TEMP_FILE_PREFIX) || name.ends_with(TEMP_FILE_SUFFIX))
            .collect()
    }

    fn decode_payload(bytes: &[u8]) -> Result<String, &'static str> {
        let text = std::str::from_utf8(bytes).map_err(|_| "utf8")?;
        if text.starts_with("valid:") && text.ends_with('\n') {
            Ok(text.to_string())
        } else {
            Err("invalid payload")
        }
    }

    #[test]
    fn family_namespaces_stay_independent_and_do_not_evict_each_other() {
        let temp = tempfile::tempdir().expect("tempdir");
        let ts_a = hex_key(1);
        let ts_b = hex_key(2);
        publish_bytes(
            temp.path(),
            SidecarOutputFamily::TsTypes,
            &ts_a,
            b"valid:ts-a\n",
        );
        publish_bytes(
            temp.path(),
            SidecarOutputFamily::TsTypes,
            &ts_b,
            b"valid:ts-b\n",
        );

        // Publish more than MAX_ENTRIES_PER_FAMILY Go entries, including overlapping
        // digest strings, and verify TS entries remain intact.
        for index in 1..=5 {
            let key = hex_key(index);
            let payload = format!("valid:go-{index}\n");
            publish_bytes(
                temp.path(),
                SidecarOutputFamily::GoSemantic,
                &key,
                payload.as_bytes(),
            );
        }

        let go_entries = finalized_entries(temp.path(), SidecarOutputFamily::GoSemantic);
        let ts_entries = finalized_entries(temp.path(), SidecarOutputFamily::TsTypes);
        assert_eq!(go_entries.len(), MAX_ENTRIES_PER_FAMILY);
        assert_eq!(
            go_entries,
            BTreeSet::from([entry_file_name(&hex_key(4)), entry_file_name(&hex_key(5))])
        );
        assert_eq!(
            ts_entries,
            BTreeSet::from([entry_file_name(&ts_a), entry_file_name(&ts_b)])
        );
        assert_eq!(
            read_cached(
                temp.path(),
                SidecarOutputFamily::TsTypes,
                &ts_a,
                decode_payload
            )
            .as_deref(),
            Some("valid:ts-a\n")
        );
        assert_eq!(
            read_cached(
                temp.path(),
                SidecarOutputFamily::TsTypes,
                &ts_b,
                decode_payload
            )
            .as_deref(),
            Some("valid:ts-b\n")
        );
    }

    #[test]
    fn retains_two_most_recent_entries_per_family_across_many_keys() {
        let temp = tempfile::tempdir().expect("tempdir");
        // Use keys whose lexical order is the reverse of publication order so
        // retention must follow recency rather than filename sorting.
        let keys = [
            "fffffffffffffff1",
            "eeeeeeeeeeeeeee2",
            "ddddddddddddddd3",
            "0000000000000004",
        ];

        for (index, key) in keys.iter().enumerate() {
            let payload = format!("valid:entry-{index}\n");
            publish_bytes(
                temp.path(),
                SidecarOutputFamily::GoSemantic,
                key,
                payload.as_bytes(),
            );
            assert!(
                finalized_entries(temp.path(), SidecarOutputFamily::GoSemantic).len()
                    <= MAX_ENTRIES_PER_FAMILY
            );
        }

        let remaining = finalized_entries(temp.path(), SidecarOutputFamily::GoSemantic);
        assert_eq!(
            remaining,
            BTreeSet::from([entry_file_name(keys[2]), entry_file_name(keys[3])])
        );
        assert!(
            read_cached(
                temp.path(),
                SidecarOutputFamily::GoSemantic,
                keys[0],
                decode_payload
            )
            .is_none()
        );
        assert!(
            read_cached(
                temp.path(),
                SidecarOutputFamily::GoSemantic,
                keys[1],
                decode_payload
            )
            .is_none()
        );
        assert_eq!(
            read_cached(
                temp.path(),
                SidecarOutputFamily::GoSemantic,
                keys[2],
                decode_payload
            )
            .as_deref(),
            Some("valid:entry-2\n")
        );
        assert_eq!(
            read_cached(
                temp.path(),
                SidecarOutputFamily::GoSemantic,
                keys[3],
                decode_payload
            )
            .as_deref(),
            Some("valid:entry-3\n")
        );
    }

    #[test]
    fn cache_hit_refreshes_recency_so_reused_entry_survives_next_publish() {
        let temp = tempfile::tempdir().expect("tempdir");
        let first = hex_key(10);
        let second = hex_key(20);
        let third = hex_key(30);

        publish_bytes(
            temp.path(),
            SidecarOutputFamily::TsTypes,
            &first,
            b"valid:first\n",
        );
        publish_bytes(
            temp.path(),
            SidecarOutputFamily::TsTypes,
            &second,
            b"valid:second\n",
        );

        assert_eq!(
            read_cached(
                temp.path(),
                SidecarOutputFamily::TsTypes,
                &first,
                decode_payload
            )
            .as_deref(),
            Some("valid:first\n")
        );

        publish_bytes(
            temp.path(),
            SidecarOutputFamily::TsTypes,
            &third,
            b"valid:third\n",
        );

        let remaining = finalized_entries(temp.path(), SidecarOutputFamily::TsTypes);
        assert_eq!(
            remaining,
            BTreeSet::from([entry_file_name(&first), entry_file_name(&third)])
        );
    }

    #[test]
    fn staged_output_dropped_without_publish_unlinks_temp_file_and_keeps_valid_entries() {
        let temp = tempfile::tempdir().expect("tempdir");
        let first = hex_key(1);
        let second = hex_key(2);
        publish_bytes(
            temp.path(),
            SidecarOutputFamily::GoSemantic,
            &first,
            b"valid:1\n",
        );
        publish_bytes(
            temp.path(),
            SidecarOutputFamily::GoSemantic,
            &second,
            b"valid:2\n",
        );

        {
            let staged = prepare_staged_output(temp.path(), SidecarOutputFamily::GoSemantic)
                .expect("prepare staged");
            let mut writer = staged.reopen_writer().expect("reopen writer");
            writer.write_all(b"truncated-output").expect("write staged");
            // Dropped without calling `publish_staged_output` (simulating a
            // failed invocation or decode failure).
        }

        assert!(temp_files(temp.path(), SidecarOutputFamily::GoSemantic).is_empty());
        assert_eq!(
            finalized_entries(temp.path(), SidecarOutputFamily::GoSemantic),
            BTreeSet::from([entry_file_name(&first), entry_file_name(&second)])
        );
    }

    #[test]
    fn unknown_temporary_and_legacy_files_are_never_counted_or_evicted() {
        let temp = tempfile::tempdir().expect("tempdir");
        let legacy_root_file = temp.path().join(format!("{}.ndjson", hex_key(99)));
        fs::write(&legacy_root_file, b"legacy unprefixed entry").expect("write legacy");

        let go_dir = SidecarOutputFamily::GoSemantic.family_dir(temp.path());
        fs::create_dir_all(&go_dir).expect("create go dir");
        let unknown_txt = go_dir.join("notes.txt");
        let unknown_ndjson = go_dir.join("custom-file.ndjson");
        let abandoned_part = go_dir.join(format!("{TEMP_FILE_PREFIX}abandoned{TEMP_FILE_SUFFIX}"));
        let extra_dir = go_dir.join(entry_file_name(&hex_key(88)));
        fs::write(&unknown_txt, b"keep txt").expect("write txt");
        fs::write(&unknown_ndjson, b"keep custom ndjson").expect("write custom ndjson");
        fs::write(&abandoned_part, b"keep temp").expect("write temp");
        fs::create_dir_all(&extra_dir).expect("create nested dir");

        for index in 1..=4 {
            publish_bytes(
                temp.path(),
                SidecarOutputFamily::GoSemantic,
                &hex_key(index),
                format!("valid:{index}\n").as_bytes(),
            );
        }

        assert_eq!(
            finalized_entries(temp.path(), SidecarOutputFamily::GoSemantic),
            BTreeSet::from([entry_file_name(&hex_key(3)), entry_file_name(&hex_key(4))])
        );
        assert_eq!(
            fs::read(&legacy_root_file).expect("legacy intact"),
            b"legacy unprefixed entry"
        );
        assert_eq!(fs::read(&unknown_txt).expect("txt intact"), b"keep txt");
        assert_eq!(
            fs::read(&unknown_ndjson).expect("custom ndjson intact"),
            b"keep custom ndjson"
        );
        assert_eq!(
            fs::read(&abandoned_part).expect("temp intact"),
            b"keep temp"
        );
        assert!(extra_dir.is_dir());
    }

    #[test]
    fn corrupt_cached_entry_is_treated_as_miss_and_cleaned_up() {
        let temp = tempfile::tempdir().expect("tempdir");
        let key = hex_key(7);
        let go_dir = SidecarOutputFamily::GoSemantic.family_dir(temp.path());
        fs::create_dir_all(&go_dir).expect("create go dir");
        let corrupt_path = go_dir.join(entry_file_name(&key));
        fs::write(&corrupt_path, b"corrupt truncated").expect("seed corrupt");

        assert!(
            read_cached(
                temp.path(),
                SidecarOutputFamily::GoSemantic,
                &key,
                decode_payload
            )
            .is_none()
        );
        assert!(!corrupt_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_cache_dir_and_entries_are_refused_without_touching_targets() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("tempdir");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).expect("create outside");
        let target_file = outside.join("secret.ndjson");
        fs::write(&target_file, b"valid:outside\n").expect("write target");

        let linked_root = temp.path().join("linked-cache");
        symlink(&outside, &linked_root).expect("symlink root");
        let key = hex_key(42);
        publish_bytes(
            &linked_root,
            SidecarOutputFamily::TsTypes,
            &key,
            b"valid:should-not-write\n",
        );
        assert!(!outside.join("ts").exists());

        // Symlinked entry inside a legitimate family directory is neither read
        // nor overwritten, and its target stays intact.
        let real_cache = temp.path().join("real-cache");
        let ts_dir = SidecarOutputFamily::TsTypes.family_dir(&real_cache);
        fs::create_dir_all(&ts_dir).expect("create ts dir");
        let linked_entry = ts_dir.join(entry_file_name(&key));
        symlink(&target_file, &linked_entry).expect("symlink entry");

        assert!(
            read_cached(
                &real_cache,
                SidecarOutputFamily::TsTypes,
                &key,
                decode_payload
            )
            .is_none()
        );
        publish_bytes(
            &real_cache,
            SidecarOutputFamily::TsTypes,
            &key,
            b"valid:overwrite-attempt\n",
        );
        assert_eq!(
            fs::read(&target_file).expect("outside target untouched"),
            b"valid:outside\n"
        );
    }

    #[test]
    fn concurrent_readers_and_writers_remain_consistent_and_bounded() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cache_dir = Arc::new(temp.path().to_path_buf());
        let keys: Arc<Vec<String>> = Arc::new((1..=6).map(hex_key).collect());
        let thread_count = 12;
        let barrier = Arc::new(Barrier::new(thread_count));

        let mut handles = Vec::with_capacity(thread_count);
        for worker in 0..thread_count {
            let cache_dir = Arc::clone(&cache_dir);
            let keys = Arc::clone(&keys);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for round in 0..24 {
                    let key = &keys[(worker + round) % keys.len()];
                    if worker % 2 == 0 {
                        let payload = format!("valid:key={key}:round={round}\n");
                        if round % 2 == 0 {
                            publish_bytes(
                                &cache_dir,
                                SidecarOutputFamily::TsTypes,
                                key,
                                payload.as_bytes(),
                            );
                        } else {
                            let mut staged =
                                prepare_staged_output(&cache_dir, SidecarOutputFamily::TsTypes)
                                    .expect("stage concurrent");
                            staged.write_all(payload.as_bytes()).expect("write staged");
                            publish_staged_output(key, staged);
                        }
                    } else if let Some(decoded) = read_cached(
                        &cache_dir,
                        SidecarOutputFamily::TsTypes,
                        key,
                        decode_payload,
                    ) {
                        assert!(
                            decoded.starts_with(&format!("valid:key={key}:")),
                            "reader observed mismatched or torn payload for {key}: {decoded}"
                        );
                    }
                }
            }));
        }

        for handle in handles {
            handle.join().expect("concurrent worker succeeded");
        }

        let remaining = finalized_entries(&cache_dir, SidecarOutputFamily::TsTypes);
        assert!(
            remaining.len() <= MAX_ENTRIES_PER_FAMILY,
            "expected at most {MAX_ENTRIES_PER_FAMILY} finalized entries, found {}",
            remaining.len()
        );
        assert!(
            !remaining.is_empty(),
            "expected published entries to remain after concurrent writes"
        );
        assert!(
            temp_files(&cache_dir, SidecarOutputFamily::TsTypes).is_empty(),
            "no temporary files should remain after concurrent writers finish"
        );
        for name in remaining {
            let key = name.strip_suffix(ENTRY_SUFFIX).expect("ndjson suffix");
            let decoded = read_cached(
                &cache_dir,
                SidecarOutputFamily::TsTypes,
                key,
                decode_payload,
            );
            assert!(
                decoded.is_some(),
                "every remaining entry must decode cleanly: {name}"
            );
        }
    }

    #[test]
    fn oversized_output_is_not_published_and_does_not_evict_valid_entries() {
        let temp = tempfile::tempdir().expect("tempdir");
        let first = hex_key(1);
        let second = hex_key(2);
        let oversized = hex_key(3);
        let limit = 32;

        assert!(publish_bytes_with_limit(
            temp.path(),
            SidecarOutputFamily::TsTypes,
            &first,
            b"valid:1\n",
            limit,
        ));
        assert!(publish_bytes_with_limit(
            temp.path(),
            SidecarOutputFamily::TsTypes,
            &second,
            b"valid:2\n",
            limit,
        ));

        let too_large = format!("valid:{}\n", "x".repeat(limit as usize));
        assert!(!publish_bytes_with_limit(
            temp.path(),
            SidecarOutputFamily::TsTypes,
            &oversized,
            too_large.as_bytes(),
            limit,
        ));

        let mut staged = prepare_staged_output(temp.path(), SidecarOutputFamily::TsTypes)
            .expect("stage oversized");
        staged
            .write_all(too_large.as_bytes())
            .expect("write oversized staged");
        assert!(!publish_staged_output_with_limit(&oversized, staged, limit));

        assert_eq!(
            finalized_entries(temp.path(), SidecarOutputFamily::TsTypes),
            BTreeSet::from([entry_file_name(&first), entry_file_name(&second)])
        );
        assert!(temp_files(temp.path(), SidecarOutputFamily::TsTypes).is_empty());
    }

    #[test]
    fn bounded_retention_caps_retained_bytes_across_repeated_edits() {
        let temp = tempfile::tempdir().expect("tempdir");
        let entry_bytes = 64 * 1024;
        let prefix = "valid:";
        let payload = format!("{prefix}{}\n", "a".repeat(entry_bytes - prefix.len() - 1));
        assert_eq!(payload.len(), entry_bytes);

        let edits = 10u64;
        for index in 1..=edits {
            publish_bytes(
                temp.path(),
                SidecarOutputFamily::GoSemantic,
                &hex_key(index),
                payload.as_bytes(),
            );
        }

        let go_dir = SidecarOutputFamily::GoSemantic.family_dir(temp.path());
        let retained_bytes: u64 = finalized_entries(temp.path(), SidecarOutputFamily::GoSemantic)
            .into_iter()
            .map(|name| fs::metadata(go_dir.join(name)).expect("entry meta").len())
            .sum();
        assert_eq!(
            retained_bytes,
            (MAX_ENTRIES_PER_FAMILY * entry_bytes) as u64
        );
    }
}
