//! Byte-oriented storage interface and verified local filesystem backend for
//! stored package graphs.
//!
//! Keys are fixed 32-byte canonical digests ([`GraphKey`]); no package-controlled
//! path ever enters this interface. Consumers verify framing, digest, embedded
//! identity, and graph structure on every read independently of the backend.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use crate::analysis_neutral::package_graph::{
    GraphKey, PLPG_HEADER_LEN, PLPG_MAX_COMPRESSED_BYTES,
};
use crate::repo_fs::VerifiedDir;
use crate::subprocess::embedded_cache::{verify_private_container_dir, verify_private_dir};

use super::Cache;

/// Maximum serialized object size accepted for storage or read-back.
const MAX_OBJECT_BYTES: u64 = PLPG_MAX_COMPRESSED_BYTES + PLPG_HEADER_LEN as u64;

/// Backend-neutral byte store for compressed, self-verifying package graphs.
///
/// The local filesystem store implements this today; a served store can sit
/// behind the same interface without changing analysis or verification logic.
pub(crate) trait PackageGraphStore: Send + Sync {
    /// Returns the raw `PLPG` object bytes for `key`, or `Ok(None)` on miss.
    fn get(&self, key: &GraphKey) -> io::Result<Option<Vec<u8>>>;

    /// Atomically publishes raw `PLPG` object bytes under `key`.
    fn put(&self, key: &GraphKey, bytes: &[u8]) -> io::Result<()>;
}

/// Verified local directory store holding one `<64-hex>.plpg` object per key.
#[derive(Debug)]
pub(crate) struct LocalPackageGraphStore {
    root: PathBuf,
    private_platform_dir: bool,
    dir: OnceLock<Result<VerifiedDir, String>>,
}

impl LocalPackageGraphStore {
    /// Opens a local store rooted at `root` after rejecting unsafe or
    /// `node_modules`-resident locations. Does not create `root` until the
    /// first write.
    pub(crate) fn open_verified(root: PathBuf, private_platform_dir: bool) -> Option<Self> {
        if !is_safe_store_path(&root) {
            return None;
        }
        if private_platform_dir {
            verify_platform_store_ancestors(&root)?;
        } else if root.exists() && VerifiedDir::open_existing(&root, None).is_err() {
            return None;
        }
        let dir = OnceLock::new();
        if let Ok(Some(existing)) = VerifiedDir::open_existing(&root, None) {
            let _ = dir.set(Ok(existing));
        }
        Some(Self {
            root,
            private_platform_dir,
            dir,
        })
    }

    /// Resolves the package-graph store location from the outer [`Cache`]
    /// policy.
    ///
    /// - Disabled cache: returns `None` (zero store I/O).
    /// - Explicit `POLINT_CACHE_DIR` or explicit test cache directory: uses
    ///   `<cache-base>/package-graphs/v1`.
    /// - Default repository cache: uses the private per-user platform cache
    ///   `<platform-cache-dir>/polint/package-graphs/v1` so graphs are shared
    ///   across apps on the same machine.
    ///
    /// Returns `None` without silently falling back to another directory if
    /// the resolved location is unsafe, overlaps the workspace (for the
    /// platform dir), or lies under `node_modules`.
    pub(crate) fn resolve_for_cache(cache: &Cache, workspace_root: &Path) -> Option<Self> {
        if !cache.is_enabled() {
            return None;
        }
        if let Some(override_dir) = cache.package_graphs_override_dir() {
            return Self::open_verified(override_dir, false);
        }
        let raw_base = super::rules_store::platform_cache_dir(
            std::env::var("XDG_CACHE_HOME").ok().as_deref(),
            std::env::var("LOCALAPPDATA").ok().as_deref(),
            std::env::var("HOME").ok().as_deref(),
        )?;
        let base = canonicalize_base(&raw_base)?;
        let root = base.join("polint").join("package-graphs").join("v1");
        if let Ok(canonical_ws) = workspace_root.canonicalize()
            && (root.starts_with(&canonical_ws) || canonical_ws.starts_with(&root))
        {
            return None;
        }
        Self::open_verified(root, true)
    }

    fn ensure_writable_dir(&self) -> io::Result<&VerifiedDir> {
        let result = self.dir.get_or_init(|| {
            if self.private_platform_dir {
                create_private_platform_store_dirs(&self.root)
                    .map_err(|e| format!("failed to prepare private store dir: {e}"))?;
            }
            VerifiedDir::create_and_open(&self.root, None).map_err(|e| e.to_string())
        });
        result
            .as_ref()
            .map_err(|msg| io::Error::new(io::ErrorKind::PermissionDenied, msg.clone()))
    }
}

impl PackageGraphStore for LocalPackageGraphStore {
    fn get(&self, key: &GraphKey) -> io::Result<Option<Vec<u8>>> {
        let verified_dir = match self.dir.get() {
            Some(Ok(dir)) => dir,
            Some(Err(msg)) => {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, msg.clone()));
            }
            None => match VerifiedDir::open_existing(&self.root, None) {
                Ok(Some(existing)) => {
                    let _ = self.dir.set(Ok(existing));
                    match self.dir.get() {
                        Some(Ok(dir)) => dir,
                        _ => return Ok(None),
                    }
                }
                Ok(None) => return Ok(None),
                Err(error) => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        error.to_string(),
                    ));
                }
            },
        };
        let file_name = object_file_name(key);
        #[cfg(not(unix))]
        {
            for attempt in 0..8u64 {
                match verified_dir.read_file_with_limit(&file_name, MAX_OBJECT_BYTES) {
                    Ok(result) => return Ok(result),
                    Err(
                        crate::repo_fs::RepoFileReadError::Read
                        | crate::repo_fs::RepoFileReadError::Metadata,
                    ) if attempt < 7 => {
                        std::thread::sleep(std::time::Duration::from_millis(attempt + 1));
                    }
                    Err(error) => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            error.to_string(),
                        ));
                    }
                }
            }
            unreachable!("loop always returns on final attempt");
        }
        #[cfg(unix)]
        {
            verified_dir
                .read_file_with_limit(&file_name, MAX_OBJECT_BYTES)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
        }
    }

    fn put(&self, key: &GraphKey, bytes: &[u8]) -> io::Result<()> {
        if (bytes.len() as u64) > MAX_OBJECT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "package graph object {} bytes exceeds limit {MAX_OBJECT_BYTES}",
                    bytes.len()
                ),
            ));
        }
        let verified_dir = self.ensure_writable_dir()?;
        let file_name = object_file_name(key);
        match verified_dir.write_file_atomic(&file_name, bytes) {
            Ok(()) => Ok(()),
            Err(crate::repo_fs::RepoFileReadError::Persist) => {
                // Content-addressed objects are deterministic for a given key.
                // On platforms where atomic replace can contend with concurrent
                // readers or sibling writers publishing the exact same bytes,
                // verify whether the identical complete object is already on
                // disk before treating contention as a write failure.
                if let Ok(Some(existing)) =
                    verified_dir.read_file_with_limit(&file_name, MAX_OBJECT_BYTES)
                    && existing.as_slice() == bytes
                {
                    return Ok(());
                }
                for attempt in 1..=8u64 {
                    std::thread::sleep(std::time::Duration::from_millis(attempt));
                    match verified_dir.write_file_atomic(&file_name, bytes) {
                        Ok(()) => return Ok(()),
                        Err(crate::repo_fs::RepoFileReadError::Persist) => {
                            if let Ok(Some(existing)) =
                                verified_dir.read_file_with_limit(&file_name, MAX_OBJECT_BYTES)
                                && existing.as_slice() == bytes
                            {
                                return Ok(());
                            }
                        }
                        Err(other) => return Err(io::Error::other(other.to_string())),
                    }
                }
                Err(io::Error::other(
                    crate::repo_fs::RepoFileReadError::Persist.to_string(),
                ))
            }
            Err(other) => Err(io::Error::other(other.to_string())),
        }
    }
}

pub(crate) fn object_file_name(key: &GraphKey) -> String {
    format!("{}.plpg", key.to_hex())
}

fn is_safe_store_path(path: &Path) -> bool {
    if path.as_os_str().is_empty() {
        return false;
    }
    for component in path.components() {
        match component {
            Component::ParentDir => return false,
            Component::Normal(name) if name == "node_modules" => return false,
            _ => {}
        }
    }
    true
}

fn canonicalize_base(base: &Path) -> Option<PathBuf> {
    if !base.is_absolute()
        || base
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return None;
    }
    let mut suffix = Vec::new();
    let mut current = base;
    loop {
        match fs::symlink_metadata(current) {
            Ok(_) => {
                let mut resolved = current.canonicalize().ok()?;
                if !resolved.is_dir() {
                    return None;
                }
                for part in suffix.into_iter().rev() {
                    resolved.push(part);
                }
                return Some(resolved);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                suffix.push(current.file_name()?.to_os_string());
                current = current.parent()?;
            }
            Err(_) => return None,
        }
    }
}

fn verify_optional_dir(path: &Path, strict_private: bool) -> Option<()> {
    match fs::symlink_metadata(path) {
        Ok(_) if strict_private => verify_private_dir(path).ok(),
        Ok(_) => verify_private_container_dir(path).ok(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(()),
        Err(_) => None,
    }
}

fn verify_platform_store_ancestors(v1_dir: &Path) -> Option<()> {
    let pg_dir = v1_dir.parent()?;
    let polint_dir = pg_dir.parent()?;
    verify_optional_dir(polint_dir, false)?;
    verify_optional_dir(pg_dir, true)?;
    verify_optional_dir(v1_dir, true)?;
    Some(())
}

fn create_private_platform_store_dirs(v1_dir: &Path) -> io::Result<()> {
    let pg_dir = v1_dir
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent dir"))?;
    let polint_dir = pg_dir
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing polint dir"))?;
    if let Some(base) = polint_dir.parent() {
        fs::create_dir_all(base)?;
    }
    create_dir_if_missing(polint_dir, false)?;
    create_dir_if_missing(pg_dir, true)?;
    create_dir_if_missing(v1_dir, true)?;
    verify_platform_store_ancestors(v1_dir).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "platform package-graphs store failed privacy verification",
        )
    })
}

fn create_dir_if_missing(path: &Path, private: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        let mut builder = fs::DirBuilder::new();
        if private {
            builder.mode(0o700);
        }
        match builder.create(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = private;
        match fs::create_dir(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn cold_miss_does_not_create_dir_and_put_get_round_trip() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store_root = temp.path().join("package-graphs/v1");
        let sentinel = temp.path().join("outside-sentinel.txt");
        fs::write(&sentinel, b"keep-me").expect("write sentinel");

        let store =
            LocalPackageGraphStore::open_verified(store_root.clone(), false).expect("store opens");
        let key = GraphKey([0x12; 32]);
        assert_eq!(store.get(&key).expect("cold get"), None);
        assert!(
            !store_root.exists(),
            "cold miss must not create the store directory"
        );

        let payload = b"PLPG-test-bytes".to_vec();
        store.put(&key, &payload).expect("put");
        assert!(store_root.exists());
        assert_eq!(store.get(&key).expect("warm get"), Some(payload));
        assert_eq!(fs::read(&sentinel).expect("sentinel"), b"keep-me");
    }

    #[test]
    fn rejects_node_modules_and_traversal_paths() {
        let temp = tempfile::tempdir().expect("tempdir");
        assert!(
            LocalPackageGraphStore::open_verified(
                temp.path().join("node_modules/pkg/cache"),
                false
            )
            .is_none()
        );
        assert!(
            LocalPackageGraphStore::open_verified(temp.path().join("../escape"), false).is_none()
        );
    }

    #[test]
    fn disabled_cache_returns_none_with_zero_io() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cache = Cache::new(temp.path().join("never-created"), false);
        assert!(LocalPackageGraphStore::resolve_for_cache(&cache, temp.path()).is_none());
        assert!(!temp.path().join("never-created").exists());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_dir_symlink_leaf_and_nonregular_child() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("tempdir");
        let real_dir = temp.path().join("real");
        fs::create_dir_all(&real_dir).unwrap();
        let sym_dir = temp.path().join("sym-store");
        symlink(&real_dir, &sym_dir).unwrap();
        assert!(
            LocalPackageGraphStore::open_verified(sym_dir, false).is_none(),
            "symlink store dir must be rejected"
        );

        let store_dir = temp.path().join("store");
        let store = LocalPackageGraphStore::open_verified(store_dir.clone(), false).unwrap();
        let key = GraphKey([0x34; 32]);
        store.put(&key, b"valid").unwrap();

        // Replace leaf with symlink to outside file.
        let outside = temp.path().join("secret.txt");
        fs::write(&outside, b"secret").unwrap();
        let leaf = store_dir.join(object_file_name(&key));
        fs::remove_file(&leaf).unwrap();
        symlink(&outside, &leaf).unwrap();
        assert!(
            store.get(&key).is_err(),
            "symlink leaf inside store must be refused"
        );

        // Replace leaf with directory (nonregular child).
        fs::remove_file(&leaf).unwrap();
        fs::create_dir(&leaf).unwrap();
        assert!(
            store.get(&key).is_err(),
            "directory child matching object name must be refused"
        );
    }

    #[test]
    fn concurrent_readers_and_writers_see_complete_objects() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(
            LocalPackageGraphStore::open_verified(temp.path().join("concurrent/v1"), false)
                .unwrap(),
        );
        let key = GraphKey([0x56; 32]);
        let payload = vec![0xAB; 64 * 1024];
        store.put(&key, &payload).unwrap();

        std::thread::scope(|scope| {
            for _ in 0..4 {
                let s = Arc::clone(&store);
                let p = payload.clone();
                scope.spawn(move || {
                    for _ in 0..20 {
                        s.put(&key, &p).unwrap();
                    }
                });
            }
            for _ in 0..4 {
                let s = Arc::clone(&store);
                let p = payload.clone();
                scope.spawn(move || {
                    for _ in 0..20 {
                        assert_eq!(s.get(&key).unwrap().as_deref(), Some(p.as_slice()));
                    }
                });
            }
        });
    }

    #[test]
    fn concurrent_repair_replaces_corrupt_object_atomically() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(
            LocalPackageGraphStore::open_verified(temp.path().join("repair/v1"), false).unwrap(),
        );
        let key = GraphKey([0x78; 32]);
        let corrupt = vec![0x11; 16 * 1024];
        let repaired = vec![0x22; 32 * 1024];
        store.put(&key, &corrupt).unwrap();

        std::thread::scope(|scope| {
            for _ in 0..4 {
                let s = Arc::clone(&store);
                let p = repaired.clone();
                scope.spawn(move || {
                    for _ in 0..10 {
                        s.put(&key, &p).unwrap();
                    }
                });
            }
            for _ in 0..4 {
                let s = Arc::clone(&store);
                let old = corrupt.clone();
                let new = repaired.clone();
                scope.spawn(move || {
                    for _ in 0..10 {
                        let observed = s.get(&key).unwrap().expect("object present");
                        assert!(
                            observed == old || observed == new,
                            "reader must observe only complete old or new generation"
                        );
                    }
                });
            }
        });
        assert_eq!(
            store.get(&key).unwrap().as_deref(),
            Some(repaired.as_slice())
        );
    }
}
