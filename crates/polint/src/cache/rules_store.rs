//! The machine-global store for compiled rule-host binaries: one place on a
//! machine for a build already done.
//!
//! A repository keeps its own cache under `.polint/cache`, and that cache is per
//! checkout. Every git worktree of one repository therefore recompiles the same
//! rule host from the same bytes, and a machine with a dozen worktrees pays the
//! same four-to-seven minute cold build a dozen times. The store is where that
//! build is shared.
//!
//! ## What makes sharing legitimate
//!
//! Nothing here decides a fact. Every entry is written under a key that already
//! names the complete input surface of the build that produced it — the
//! compiler and its flags, every manifest and lockfile cargo reads, and the
//! content of every rule source — and every entry records that key INSIDE
//! itself, so an entry can only be offered as the answer to the exact question
//! it answered. Same key, same inputs, same binary.
//!
//! That obligation is the caller's, and
//! [`prepare_reuse_surface`] is where it is discharged: a rule
//! package whose build reads sources the fingerprint cannot name never reaches
//! a local stamp or the store at all. It is compiled locally instead, which is
//! slower and never wrong.
//!
//! A `path` dependency outside the rule package has no lockfile checksum, so its
//! bytes can change without changing the fingerprint. Relative escapes and
//! absolute paths are therefore both local-build-only. Paths that stay inside
//! the package are covered by the package input walk.
//!
//! ## Trust
//!
//! The store is **one user's state on one machine**, at the trust level of
//! `~/.cargo/registry`. polint creates it private to the invoking user (`0700`
//! on Unix) and never shares it between users, over a network, or with a remote.
//! Every restore re-hashes the bytes it copied before anything runs them.
//!
//! Content verification catches corruption — a truncated copy, a half-written
//! file, a bad disk. It cannot make a directory that OTHER users can write into
//! safe, because whoever can rewrite an entry can rewrite the hash beside it.
//! Point [`POLINT_CACHE_STORE_ENV`] at local storage only you can write, exactly
//! as you would a cargo registry — not at a share several machines mount. A rule
//! host is a native executable, and while the fingerprint covers the compiler
//! and its flags, it says nothing about the system libraries the machine that
//! built it linked against.
//!
//! ## Failure is a miss, never an error
//!
//! No read, write, or path resolution here can fail a run. A store that does not
//! exist, cannot be created, is full, or holds a corrupt entry is a *miss*: the
//! caller compiles the host the one way it always could. Deleting the whole
//! directory is always safe.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

/// Overrides where the store lives, or turns sharing off.
///
/// An absolute path names the store directory. `off`, `disabled`, or `none` (any
/// casing) turns sharing off, leaving each checkout with only its own
/// `.polint/cache`. Unset means the platform's user cache directory. Any other
/// value — a relative path, an empty string — is not a location polint can
/// resolve, so sharing is off for that run.
pub(crate) const POLINT_CACHE_STORE_ENV: &str = "POLINT_CACHE_STORE";

/// The schema tag every store entry and build stamp carries, and the first line
/// of every fingerprint. Bumping it retires both at once.
const SCHEMA: &str = "polint-rule-host-store-v1";

/// The directory polint keeps under the platform cache directory.
const CACHE_DIR_NAME: &str = "polint";

/// The store's directory inside polint's cache directory.
const STORE_DIR_NAME: &str = "store";

/// The values of [`POLINT_CACHE_STORE_ENV`] that turn sharing off.
const OFF_VALUES: [&str; 3] = ["off", "disabled", "none"];

/// The longest key the store will build a path from.
///
/// Every key polint writes is a sha256 hex digest, which is 64. The bound exists
/// so that a key is a file name and can never become anything else.
const MAX_KEY_LEN: usize = 128;

/// The file recording which rule host the pinned cargo target directory holds.
pub(crate) const STAMP_FILE_NAME: &str = "polint-store-stamp.json";

/// The digest recorded for a file that is not there.
const ABSENT: &str = "absent";

/// The value recorded for an environment variable that is not set, matching the
/// CI action's build-env digest.
const UNSET: &str = "<unset>";

/// The environment variables that change what the compiler produces from
/// unchanged sources, and the fingerprint line each one is recorded on.
///
/// Cargo reads all of them from the environment polint spawns it in, and none of
/// them leaves a trace in any file the fingerprint hashes.
const CARGO_FLAG_VARIABLES: [(&str, &str); 13] = [
    ("rustflags", "RUSTFLAGS"),
    ("cargo_encoded_rustflags", "CARGO_ENCODED_RUSTFLAGS"),
    ("cargo_build_rustflags", "CARGO_BUILD_RUSTFLAGS"),
    ("cargo_build_target", "CARGO_BUILD_TARGET"),
    ("cargo_incremental", "CARGO_INCREMENTAL"),
    ("cargo_build_incremental", "CARGO_BUILD_INCREMENTAL"),
    ("rustc", "RUSTC"),
    ("cargo_build_rustc", "CARGO_BUILD_RUSTC"),
    ("rustc_bootstrap", "RUSTC_BOOTSTRAP"),
    ("rustc_wrapper", "RUSTC_WRAPPER"),
    ("cargo_build_rustc_wrapper", "CARGO_BUILD_RUSTC_WRAPPER"),
    ("rustc_workspace_wrapper", "RUSTC_WORKSPACE_WRAPPER"),
    (
        "cargo_build_rustc_workspace_wrapper",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    ),
];

/// Domain tag for the local stamp identity digest tying a target stamp to one
/// canonical checkout, rule package, target directory, profile, target triple,
/// toolchain, and binary target selection.
const LOCAL_STAMP_IDENTITY_SCHEMA: &str = "polint-local-stamp-identity-v1";

/// Schema identifier for the stat-validated toolchain probe memo file.
const TOOLCHAIN_MEMO_SCHEMA: &str = "polint-toolchain-memo-v1";

/// File name for the stat-validated toolchain probe memo under a rules target
/// directory.
const TOOLCHAIN_MEMO_FILE_NAME: &str = "polint-toolchain-memo.json";

/// Maximum entries retained in the toolchain probe memo file.
const MAX_TOOLCHAIN_MEMO_ENTRIES: usize = 8;

/// Maximum bytes read from the toolchain probe memo file.
const MAX_TOOLCHAIN_MEMO_BYTES: u64 = 64 * 1024;

/// Maximum symlink hops followed when resolving executables or linked toolchains.
const MAX_SYMLINK_HOPS: usize = 40;

/// The names cargo reads a config from in a `.cargo/` directory: the current one
/// and the extensionless one it kept honoring for projects written before 1.39.
const CARGO_CONFIG_NAMES: [&str; 2] = ["config.toml", "config"];

/// Cargo-provided environment names whose values can identify a checkout.
///
/// `CARGO_MANIFEST_DIR` and `OUT_DIR` are absolute paths supplied to compiled
/// code. `CARGO` and `RUSTC` name the tool executables and can likewise carry
/// paths; their short names include a trailing quote or colon to avoid matching
/// ordinary prose. `CARGO_PKG_*` values are deliberately absent because Cargo
/// derives them from checkout-independent package metadata.
const CHECKOUT_PATH_TOKENS: [&[u8]; 6] = [
    b"CARGO_MANIFEST_DIR",
    b"OUT_DIR",
    b"CARGO\"",
    b"CARGO:",
    b"RUSTC\"",
    b"RUSTC:",
];

/// The top-level cargo config keys that make direct, cross-checkout reuse unsafe.
///
/// `patch`, `replace`, `paths`, and `source` can send a package to bytes no
/// manifest or lockfile records. `env` changes the environment Cargo supplies to
/// the build and the process it runs, while a restored host is executed directly.
/// `include` is here because this never follows one: a config whose full content
/// cannot be established is never one this claims to have proven.
const CARGO_UNSHAREABLE_KEYS: [&str; 6] = ["patch", "replace", "paths", "source", "env", "include"];

/// A machine-global content-addressed store rooted at one directory.
#[derive(Debug, Clone)]
pub(crate) struct RuleHostStore {
    root: PathBuf,
    /// The size the store is brought back within after each publish, or
    /// `None` for no limit.
    budget: Option<u64>,
}

/// An exclusive lease on one checkout's rule-host target directory.
///
/// The lease is held through restore/build and host execution. That prevents two
/// polint processes from validating different binaries and then racing to run
/// whichever one was moved into the shared destination last. Failure to acquire
/// it is a cache miss: the caller uses Cargo's original path instead.
pub(crate) struct TargetLock {
    _file: File,
}

impl TargetLock {
    pub(crate) fn acquire(target_dir: &Path) -> Option<Self> {
        create_dir_all_private(target_dir).ok()?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(target_dir.join("polint-store.lock"))
            .ok()?;
        file.lock().ok()?;
        Some(Self { _file: file })
    }
}

impl RuleHostStore {
    /// The store this environment asks for, or `None` when sharing is off or has
    /// no location.
    ///
    /// This is the one place polint reads [`POLINT_CACHE_STORE_ENV`]. Everything
    /// below it takes the resolved store as an argument, so a library call can
    /// never depend on the ambient environment and a test can never reach the
    /// developer's own store by accident.
    pub(crate) fn from_env() -> Option<Self> {
        let root = resolve_root(
            std::env::var(POLINT_CACHE_STORE_ENV).ok().as_deref(),
            std::env::var("XDG_CACHE_HOME").ok().as_deref(),
            std::env::var("LOCALAPPDATA").ok().as_deref(),
            std::env::var("HOME").ok().as_deref(),
        )?;
        Some(Self {
            root,
            budget: super::rules_budget::store_budget(),
        })
    }

    /// A store rooted at an explicit directory, with no size limit.
    #[cfg(test)]
    pub(crate) fn at(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            budget: None,
        }
    }

    /// The same store, brought back within `budget` bytes after each publish.
    #[cfg(test)]
    pub(crate) fn with_budget(mut self, budget: u64) -> Self {
        self.budget = Some(budget);
        self
    }

    /// Read-only status of the configured machine-global store, or `None` when
    /// sharing is disabled or has no resolvable location.
    pub(crate) fn status_from_env() -> Option<super::SharedStoreStatus> {
        let store = Self::from_env()?;
        Some(status_at(&store.root, store.budget))
    }

    /// The bytes recorded for `key`, or `None` when nothing is recorded.
    fn read(&self, key: &str) -> Option<Vec<u8>> {
        std::fs::read(self.entry_path(key)?).ok()
    }

    /// Record `bytes` for `key`, doing nothing at all if that is not possible.
    fn publish(&self, key: &str, bytes: &[u8]) {
        let Some(path) = self.entry_path(key) else {
            return;
        };
        let _ = write_atomically(&path, bytes);
    }

    /// Delete the entry for `key`, which a caller does when it proved the entry
    /// is not usable.
    fn discard(&self, key: &str) {
        if let Some(path) = self.entry_path(key) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Where the blob whose sha256 hex digest is `hash` lives.
    ///
    /// A blob is named by its own content, so two publishers of different bytes
    /// never write the same file and a published blob is never rewritten in
    /// place.
    fn blob_path(&self, hash: &str) -> Option<PathBuf> {
        Some(self.root.join("blobs").join(shard(hash)?).join(hash))
    }

    /// Copy `source` into the store under its content hash, doing nothing if
    /// that is not possible.
    ///
    /// The caller has already hashed `source` — that hash is what the entry
    /// pointing at this blob records — so the store takes it rather than reading
    /// the file a second time.
    ///
    /// A blob that is already there is left alone: it is named by its own
    /// content, so re-copying it could only produce the same bytes. If it has
    /// since been corrupted, the restore that reads it removes it, and the
    /// publish after the next build writes it again.
    fn publish_blob(&self, hash: &str, source: &Path) -> bool {
        let Some(path) = self.blob_path(hash) else {
            return false;
        };
        if path.is_file() {
            return true;
        }
        let Some(parent) = path.parent() else {
            return false;
        };
        if create_dir_all_private(parent).is_err() {
            return false;
        }
        let Ok(temporary) = tempfile::Builder::new()
            .prefix(".polint-blob-")
            .tempfile_in(parent)
        else {
            return false;
        };
        if std::fs::copy(source, temporary.path()).is_err() {
            return false;
        }
        temporary.persist_noclobber(&path).is_ok() || path.is_file()
    }

    /// The file an entry for `key` is stored in, or `None` when `key` is not a
    /// key this store writes.
    fn entry_path(&self, key: &str) -> Option<PathBuf> {
        Some(
            self.root
                .join("rule-hosts")
                .join(shard(key)?)
                .join(format!("{key}.json")),
        )
    }
}

/// What the store records about one compiled rule host: which blob is the
/// binary, where it belongs under the cargo target directory, and what it must
/// hash to.
///
/// The key is recorded INSIDE the entry as well as in its file name, and the
/// polint version beside it: an entry must be able to prove which question it
/// answers, so that a rewritten or restored store directory cannot present one
/// answer as another. A store holds entries from every polint version that ever
/// wrote to it, and a version that does not match this one is a miss.
#[derive(Debug, Serialize, Deserialize)]
struct StoreEntry {
    schema: String,
    key: String,
    polint_version: String,
    /// The binary's path relative to the rule host's cargo target directory,
    /// such as `release/polint-local-rules`.
    target_relative_path: String,
    sha256: String,
    len: u64,
}

/// The recorded identity of the rule host already in a cargo target directory.
///
/// This is what lets a warm run skip Cargo build/run: the fingerprint names the
/// build's whole input surface, so a stamp that still matches means the binary
/// beside it is the one Cargo would produce. The length and digest are re-read
/// from disk on every check, so a truncated or replaced binary is never run on
/// the strength of a stale record.
///
/// One target directory holds one stamp. A repository with several rule packages
/// pointed at the same target directory therefore keeps the stamp of whichever
/// package built last; the others find a fingerprint that is not theirs, which
/// is a miss like any other and sends them to the store or to cargo.
#[derive(Debug, Serialize, Deserialize)]
struct HostStamp {
    schema: String,
    fingerprint: String,
    #[serde(default)]
    local_identity: String,
    target_relative_path: String,
    sha256: String,
    len: u64,
}

/// The rule host recorded by the stamp in `target_dir`, when it is still the one
/// `fingerprint` and `local_identity` ask for and the bytes on disk still match
/// the recorded length and SHA-256 digest.
///
/// `None` is always "obtain the host some other way", never an error.
pub(crate) fn binary_recorded_by_stamp(
    target_dir: &Path,
    fingerprint: &str,
    local_identity: &str,
) -> Option<PathBuf> {
    if local_identity.is_empty() {
        return None;
    }
    let bytes = std::fs::read(target_dir.join(STAMP_FILE_NAME)).ok()?;
    let stamp = serde_json::from_slice::<HostStamp>(&bytes).ok()?;
    if stamp.schema != SCHEMA
        || stamp.fingerprint != fingerprint
        || stamp.local_identity != local_identity
    {
        return None;
    }
    let binary = target_dir.join(relative_target_path(&stamp.target_relative_path)?);
    let metadata = std::fs::symlink_metadata(&binary).ok()?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return None;
    }
    let (len, sha256) = file_identity(&binary).ok()?;
    (len == stamp.len && sha256 == stamp.sha256).then_some(binary)
}

/// Record that `binary` is the rule host `fingerprint` and `local_identity` name.
///
/// Best effort: a stamp that cannot be written only costs the next run the fast
/// path.
fn write_stamp(target_dir: &Path, fingerprint: &str, local_identity: &str, entry: &StoreEntry) {
    let stamp = HostStamp {
        schema: SCHEMA.to_string(),
        fingerprint: fingerprint.to_string(),
        local_identity: local_identity.to_string(),
        target_relative_path: entry.target_relative_path.clone(),
        sha256: entry.sha256.clone(),
        len: entry.len,
    };
    if let Ok(bytes) = serde_json::to_vec(&stamp) {
        let _ = write_atomically(&target_dir.join(STAMP_FILE_NAME), &bytes);
    }
}

/// Copy the stored rule host for `fingerprint` into `target_dir`, or answer
/// `None`.
///
/// `None` is always "build it here instead", never an error: an absent entry, an
/// entry this polint cannot read, a missing blob, a copy that fails, or bytes
/// that do not hash to what the entry recorded all mean the same thing to the
/// caller. An entry that is *provably* wrong — the wrong schema, the wrong key,
/// the wrong polint version, or a blob that does not match its own record — is
/// deleted on the way out, because it can never become right.
pub(crate) fn restore(
    store: &RuleHostStore,
    target_dir: &Path,
    fingerprint: &str,
    local_identity: &str,
) -> Option<PathBuf> {
    if local_identity.is_empty() {
        return None;
    }
    let bytes = store.read(fingerprint)?;
    let entry = serde_json::from_slice::<StoreEntry>(&bytes)
        .ok()
        .filter(|entry| {
            entry.schema == SCHEMA
                && entry.key == fingerprint
                && entry.polint_version == env!("CARGO_PKG_VERSION")
        });
    let Some(entry) = entry else {
        store.discard(fingerprint);
        return None;
    };
    let Some(relative) = relative_target_path(&entry.target_relative_path) else {
        store.discard(fingerprint);
        return None;
    };
    let Some(blob) = store.blob_path(&entry.sha256) else {
        store.discard(fingerprint);
        return None;
    };

    // The binary is copied to a temporary name beside its destination and
    // verified BEFORE it is moved into place, so a corrupt entry never lands at
    // the path polint is about to execute. Renaming rather than writing over the
    // destination is also what makes replacing a host this machine is currently
    // running safe: on Unix the running process keeps its own inode, and on
    // Windows replacement is atomic when the destination is replaceable; if the
    // OS refuses to replace a running executable, persistence fails as a miss.
    let destination = target_dir.join(relative);
    let parent = destination.parent()?;
    // Hold the target mutation guard across the restore and stamp update so
    // concurrent eviction scans cannot certify clean mid-restore.
    let _mutation = super::rules_budget::begin_rules_target_mutation(target_dir);
    std::fs::create_dir_all(parent).ok()?;
    let temporary = tempfile::Builder::new()
        .prefix(".polint-restore-")
        .tempfile_in(parent)
        .ok()?;
    let restored = std::fs::copy(&blob, temporary.path())
        .ok()
        .and_then(|_| file_identity(temporary.path()).ok())
        .is_some_and(|(len, sha256)| len == entry.len && sha256 == entry.sha256);
    if !restored {
        // The blob did not match the entry that named it, so neither is usable
        // by anyone.
        let _ = std::fs::remove_file(&blob);
        store.discard(fingerprint);
        return None;
    }
    if make_executable(temporary.path()).is_err() || temporary.persist(&destination).is_err() {
        return None;
    }
    write_stamp(target_dir, fingerprint, local_identity, &entry);
    // A restore is a use: it keeps the entry from being the next one evicted.
    if let Some(path) = store.entry_path(fingerprint) {
        super::rules_budget::touch(&path);
    }
    Some(destination)
}

/// Record a freshly built rule host: stamp it for this checkout, and publish it
/// to `store` for every other one.
///
/// Best effort in every half. The blob is written before the entry that names
/// it, so an entry never points at a blob that was never durable. Two publishers
/// of the same fingerprint can produce different bytes — cargo's output is not
/// byte-reproducible across target directories — so the blob is named by its own
/// content and the entry, not the blob, is what they race on. Either entry is
/// complete and correct.
pub(crate) fn record(
    store: Option<&RuleHostStore>,
    target_dir: &Path,
    fingerprint: &str,
    local_identity: &str,
    binary: &Path,
) {
    if local_identity.is_empty() {
        return;
    }
    let Some(relative) = binary
        .strip_prefix(target_dir)
        .ok()
        .and_then(|relative| relative.to_str())
        .map(|relative| relative.replace('\\', "/"))
    else {
        return;
    };
    if relative_target_path(&relative).is_none() {
        return;
    }
    let Ok((len, sha256)) = file_identity(binary) else {
        return;
    };
    let entry = StoreEntry {
        schema: SCHEMA.to_string(),
        key: fingerprint.to_string(),
        polint_version: env!("CARGO_PKG_VERSION").to_string(),
        target_relative_path: relative,
        sha256,
        len,
    };
    write_stamp(target_dir, fingerprint, local_identity, &entry);
    let Some(store) = store else {
        return;
    };
    {
        // Held until the entry names the blob, so no eviction can remove the
        // blob in between; while an eviction runs, this host is not published.
        let publishing = super::rules_budget::store_publish_guard(&store.root);
        if publishing.is_some()
            && store.publish_blob(&entry.sha256, binary)
            && let Ok(bytes) = serde_json::to_vec(&entry)
        {
            store.publish(fingerprint, &bytes);
        }
    }
    if let Some(budget) = store.budget {
        super::rules_budget::evict_store(&store.root, budget);
    }
}

/// `recorded` as a path under a cargo target directory, or `None` when it is not
/// one.
///
/// The value is read from a file another process wrote, so it is validated
/// rather than trusted: a relative path with no `..` and no root is the only
/// shape that stays inside the directory polint pins.
fn relative_target_path(recorded: &str) -> Option<PathBuf> {
    if recorded.is_empty() {
        return None;
    }
    let path = Path::new(recorded);
    path.components()
        .all(|component| matches!(component, Component::Normal(_)))
        .then(|| path.to_path_buf())
}

/// The subdirectory a key or hash is filed under, or `None` when it is not a hex
/// digest.
///
/// Keys are validated here rather than trusted: a key reaches the store from a
/// hash function today, and restricting it to hex is what keeps that true no
/// matter what a future caller passes. It also keeps one directory from
/// collecting every entry a machine ever wrote.
fn shard(key: &str) -> Option<String> {
    if key.len() < 2 || key.len() > MAX_KEY_LEN || !key.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    Some(key.get(..2)?.to_string())
}

/// Publish `bytes` at `path` so a reader sees either the whole file or no file.
///
/// The temporary has a randomized name, so concurrent writers never collide,
/// and persistence happens inside the destination directory so replacement is
/// atomic on every supported platform.
fn write_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(std::io::Error::other(
            "a store entry has no parent directory",
        ));
    };
    create_dir_all_private(parent)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".polint-entry-")
        .tempfile_in(parent)?;
    temporary.write_all(bytes)?;
    temporary.flush()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

/// Create `dir` and its parents, private to the invoking user.
///
/// polint owns the directories it creates under the store root, so it creates
/// them `0700`: the store holds a binary this machine will execute, and a
/// directory another local user can write into is a directory that decides what
/// runs. A directory that already exists keeps whatever mode it has — that one
/// is the user's own to choose.
#[cfg(unix)]
pub(crate) fn create_dir_all_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
pub(crate) fn create_dir_all_private(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// Make a restored rule host runnable.
///
/// A copy carries the blob's mode, and the blob carries the mode of the binary
/// cargo produced, so this is normally already true; it is set anyway because a
/// store whose files arrived some other way — a restored backup, a copy through
/// a tool that dropped the bit — would otherwise produce a host that cannot be
/// executed at all.
#[cfg(unix)]
fn make_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Read-only disk-usage summary of a rule-host store at `root`, without
/// creating directories or taking locks.
///
/// Follows `root` itself when the configured store path is a symlink to a
/// directory, then never follows symbolic links inside the store tree.
pub(crate) fn status_at(root: &Path, budget_bytes: Option<u64>) -> super::SharedStoreStatus {
    let exists = std::fs::metadata(root).is_ok_and(|metadata| metadata.is_dir());
    if !exists {
        return super::SharedStoreStatus {
            root: root.display().to_string(),
            exists: false,
            budget_bytes,
            bytes: 0,
            files: 0,
            entries: 0,
            blobs: 0,
        };
    }

    let resolved = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let (bytes, files) = super::rules_budget::tree_bytes_and_files(&resolved);
    let entries = count_sharded_files(&resolved.join("rule-hosts"), Some("json"));
    let blobs = count_sharded_files(&resolved.join("blobs"), None);
    super::SharedStoreStatus {
        root: root.display().to_string(),
        exists: true,
        budget_bytes,
        bytes,
        files,
        entries,
        blobs,
    }
}

fn count_sharded_files(dir: &Path, extension: Option<&str>) -> u64 {
    if !std::fs::symlink_metadata(dir).is_ok_and(|metadata| metadata.is_dir()) {
        return 0;
    }
    let Ok(shards) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut count = 0_u64;
    for shard in shards.flatten() {
        let shard_path = shard.path();
        if !std::fs::symlink_metadata(&shard_path).is_ok_and(|metadata| metadata.is_dir()) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&shard_path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            if let Some(expected_ext) = extension
                && path.extension().and_then(|ext| ext.to_str()) != Some(expected_ext)
            {
                continue;
            }
            count += 1;
        }
    }
    count
}

/// Where the store lives, given what the environment says — a pure function of
/// its four readings.
///
/// Pure so the whole resolution matrix is testable without touching the process
/// environment, which is also what keeps the tests hermetic and safe to run in
/// parallel.
fn resolve_root(
    override_value: Option<&str>,
    xdg_cache_home: Option<&str>,
    local_app_data: Option<&str>,
    home: Option<&str>,
) -> Option<PathBuf> {
    if let Some(value) = override_value {
        let trimmed = value.trim();
        if OFF_VALUES
            .iter()
            .any(|off| trimmed.eq_ignore_ascii_case(off))
        {
            return None;
        }
        let path = Path::new(trimmed);
        // A relative store would follow the process's working directory, which
        // is not a location: the same command run from two directories would
        // mean two stores. Only an absolute path names one.
        return path.is_absolute().then(|| path.to_path_buf());
    }
    Some(
        platform_cache_dir(xdg_cache_home, local_app_data, home)?
            .join(CACHE_DIR_NAME)
            .join(STORE_DIR_NAME),
    )
}

/// The platform's user cache directory: `%LOCALAPPDATA%`, `~/Library/Caches`, or
/// `$XDG_CACHE_HOME`.
///
/// Each branch is the convention of the platform it names, taken as an idea
/// rather than through a dependency: a handful of `std::env` readings answer it,
/// and a directory layout is not a product fact worth another crate in the tree.
pub(super) fn platform_cache_dir(
    xdg_cache_home: Option<&str>,
    local_app_data: Option<&str>,
    home: Option<&str>,
) -> Option<PathBuf> {
    if cfg!(windows) {
        return absolute(local_app_data);
    }
    if cfg!(target_os = "macos") {
        return Some(absolute(home)?.join("Library").join("Caches"));
    }
    // The XDG base directory specification says a relative $XDG_CACHE_HOME is
    // invalid and must be ignored, which lands on the same `~/.cache` the unset
    // case uses.
    absolute(xdg_cache_home).or_else(|| Some(absolute(home)?.join(".cache")))
}

/// `value` as a path, when it is a non-empty absolute one.
fn absolute(value: Option<&str>) -> Option<PathBuf> {
    let path = Path::new(value?.trim());
    (path.is_absolute()).then(|| path.to_path_buf())
}

/// The compiler and cargo a rule-host build would use, read once and passed in.
///
/// Resolving the compiler beats hashing `rust-toolchain.toml` alone: it also
/// covers a pinned toolchain override and a floating `stable` that moved. Both
/// readings are taken in the repository root, because that is where polint spawns
/// cargo and therefore where rustup resolves a toolchain file.
#[derive(Debug, Clone)]
pub(crate) struct ToolchainIdentity {
    /// The full `rustc -vV` output.
    pub(crate) rustc: String,
    /// The `cargo -V` output.
    pub(crate) cargo: String,
    /// The toolchain override in effect, if any.
    pub(crate) rustup_toolchain: Option<String>,
}

/// Everything about a rule-host build that is not a file: the compiler, the
/// profile, the target platform, and the flags cargo takes from its environment.
///
/// The environment is read once, when this is built, so that everything below it
/// is a function of its arguments — the same discipline [`resolve_root`] follows,
/// and what lets the fingerprint's behavior be tested without a process-wide
/// mutation that other tests would see.
#[derive(Debug, Clone)]
pub(crate) struct BuildEnvironment {
    /// The resolved cargo profile: `release`, `dev`, or a named profile.
    profile: String,
    toolchain: ToolchainIdentity,
    /// The value of each [`CARGO_FLAG_VARIABLES`] entry, in that order.
    cargo_flags: Vec<String>,
    /// Target- and profile-specific Cargo environment overrides, sorted by name.
    cargo_overrides: Vec<(String, String)>,
    /// The `--config` settings polint adds to this build, from
    /// [`LocalRuleHostProfile::cargo_config_settings`].
    profile_settings: Vec<&'static str>,
}

impl BuildEnvironment {
    /// The build environment of this process, for a host compiled under
    /// `profile` by `toolchain`.
    pub(crate) fn new(
        profile: String,
        toolchain: ToolchainIdentity,
        profile_settings: Vec<&'static str>,
    ) -> Option<Self> {
        let mut cargo_flags = Vec::with_capacity(CARGO_FLAG_VARIABLES.len());
        for (_, variable) in CARGO_FLAG_VARIABLES {
            let value = match std::env::var_os(variable) {
                Some(value) => value.into_string().ok()?,
                None => UNSET.to_string(),
            };
            cargo_flags.push(value);
        }
        let mut cargo_overrides = Vec::new();
        for (name, value) in std::env::vars_os() {
            let Some(name) = name.to_str() else {
                continue;
            };
            if (name.starts_with("CARGO_PROFILE_")
                || name.starts_with("CARGO_TARGET_")
                || name.starts_with("CARGO_UNSTABLE_"))
                && name != "CARGO_TARGET_DIR"
            {
                cargo_overrides.push((name.to_string(), value.into_string().ok()?));
            }
        }
        cargo_overrides.sort();
        Some(Self {
            profile,
            toolchain,
            cargo_flags,
            cargo_overrides,
            profile_settings,
        })
    }
}

/// The two digests of a rule-host build's inputs.
///
/// A build is identified by everything it reads, but a build also WRITES one of
/// those inputs: cargo creates or updates the rule package's lockfile as part of
/// compiling it. The complete digest is therefore taken again once the build has
/// finished — that is the identity the host actually has, and the one every
/// later run will compute — while the authored digest, which leaves the
/// lockfiles out, brackets the build: unchanged across it means the sources
/// compiled are the sources being recorded, and a rule edited while cargo was
/// running is never published as if it had been compiled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BuildFingerprint {
    /// Every input, lockfiles included. This is the store key and what a stamp
    /// records.
    pub(crate) complete: String,
    /// Every input a build cannot rewrite for itself.
    pub(crate) authored: String,
}

/// Both digests over one input surface, folded in a single pass.
struct FingerprintDigest {
    complete: Sha256,
    authored: Sha256,
}

impl FingerprintDigest {
    fn new() -> Self {
        let mut digest = Self {
            complete: Sha256::new(),
            authored: Sha256::new(),
        };
        for hasher in [&mut digest.complete, &mut digest.authored] {
            hasher.update(SCHEMA.as_bytes());
            hasher.update(b"\n");
        }
        digest
    }

    /// One `key=value` line, terminated by a newline — the same shape the CI
    /// action's cache-input digests take.
    fn line(&mut self, key: &str, value: &str) {
        Self::write(&mut self.complete, key, value);
        Self::write(&mut self.authored, key, value);
    }

    /// A lockfile: an input to the build that the build may also write.
    fn lockfile_line(&mut self, key: &str, value: &str) {
        Self::write(&mut self.complete, key, value);
    }

    fn write(hasher: &mut Sha256, key: &str, value: &str) {
        hasher.update(key.as_bytes());
        hasher.update(b"=");
        hasher.update(value.as_bytes());
        hasher.update(b"\n");
    }

    fn finish(self) -> BuildFingerprint {
        BuildFingerprint {
            complete: hex(&self.complete.finalize()),
            authored: hex(&self.authored.finalize()),
        }
    }
}

/// Resolved Cargo build tool settings from environment variables and Cargo
/// configuration files, following Cargo's precedence order.
#[derive(Debug, Clone)]
struct ResolvedBuildTools {
    rustc: String,
    rustc_config_base: Option<PathBuf>,
    rustc_wrapper: Option<String>,
    rustc_workspace_wrapper: Option<String>,
    target: Option<String>,
}

/// Package and binary target metadata extracted once from `Cargo.toml`.
#[derive(Debug, Clone)]
pub(crate) struct PackageBinIdentity {
    pub(crate) package_name: String,
    pub(crate) default_run: Option<String>,
    pub(crate) bin_names: String,
}

/// Complete single-pass scan of a rule package's files, manifests, and source
/// reuse checks.
struct PackageScan {
    rule_inputs: Vec<(String, String)>,
    package_cargo_toml_digest: String,
    package_cargo_lock_digest: String,
    nested_lockfiles: Vec<(String, String)>,
    embeds_checkout_paths: bool,
    has_external_build_inputs: bool,
    all_package_manifests_stay_put: bool,
    bin_identity: PackageBinIdentity,
}

/// Pre-validated, self-contained reuse surface for a rule package.
///
/// Constructed ahead of toolchain probing and stamp lookup so ineligible
/// packages (such as those with external `path` dependencies, config redirects,
/// wrappers, extra build inputs, or embedded checkout paths) fail fast without
/// invoking probes or consulting any local stamp.
pub(crate) struct ReuseSurface {
    rule_pkg_dir: PathBuf,
    effective_cargo_home: Option<PathBuf>,
    config_digests: Vec<(PathBuf, Option<String>)>,
    governing_manifests: GoverningManifests,
    ancestor_manifests: Vec<(PathBuf, String)>,
    scan: PackageScan,
    effective_target: Option<String>,
    profile_settings_cache_tables: Vec<toml::Table>,
}

impl ReuseSurface {
    /// Returns the ordered Cargo `--config` profile overrides using the
    /// already-parsed config and manifest tables, avoiding a second parse.
    pub(crate) fn profile_settings(&self, profile: &LocalRuleHostProfile) -> Vec<&'static str> {
        let env_is_set = |name: &str| std::env::var_os(name).is_some();
        match profile {
            LocalRuleHostProfile::Dev => DEV_PROFILE_DEFAULTS
                .iter()
                .filter(|(key, _)| {
                    !env_is_set(&format!("CARGO_PROFILE_DEV_{}", key.to_ascii_uppercase()))
                        && !self
                            .profile_settings_cache_tables
                            .iter()
                            .chain(&self.governing_manifests.tables)
                            .any(|document| dev_profile_sets(document, key))
                })
                .map(|(_, setting)| *setting)
                .collect(),
            LocalRuleHostProfile::Release => {
                if RELEASE_INCREMENTAL_ENV_VARS
                    .iter()
                    .any(|name| env_is_set(name))
                {
                    return Vec::new();
                }
                if self.profile_settings_cache_tables.iter().any(|document| {
                    config_release_incremental_choice(document) != IncrementalChoice::Absent
                }) {
                    return Vec::new();
                }
                if self.governing_manifests.tables.iter().any(|document| {
                    release_profile_incremental_choice(document) != IncrementalChoice::Absent
                }) {
                    return Vec::new();
                }
                RELEASE_PROFILE_DEFAULTS.to_vec()
            }
            LocalRuleHostProfile::Custom(_) => Vec::new(),
        }
    }

    /// Compute the local stamp identity binding this package to one canonical
    /// checkout, rule package directory, target directory, profile, target
    /// triple, toolchain, and binary selection.
    pub(crate) fn local_stamp_identity(
        &self,
        repo_root: &Path,
        target_dir: &Path,
        environment: &BuildEnvironment,
    ) -> Option<String> {
        let canonical_checkout = std::fs::canonicalize(repo_root).ok()?;
        let canonical_pkg = std::fs::canonicalize(&self.rule_pkg_dir).ok()?;
        let canonical_target = std::fs::canonicalize(target_dir).ok()?;
        let mut hasher = Sha256::new();
        let write_line = |hasher: &mut Sha256, key: &str, value: &str| {
            hasher.update(key.as_bytes());
            hasher.update(b"=");
            hasher.update(value.as_bytes());
            hasher.update(b"\n");
        };
        write_line(&mut hasher, "schema", LOCAL_STAMP_IDENTITY_SCHEMA);
        write_line(&mut hasher, "polint", env!("CARGO_PKG_VERSION"));
        write_line(
            &mut hasher,
            "checkout",
            &canonical_checkout.to_string_lossy(),
        );
        write_line(&mut hasher, "rule_pkg", &canonical_pkg.to_string_lossy());
        write_line(
            &mut hasher,
            "target_dir",
            &canonical_target.to_string_lossy(),
        );
        write_line(&mut hasher, "profile", &environment.profile);
        write_line(
            &mut hasher,
            "target",
            self.effective_target.as_deref().unwrap_or("<host>"),
        );
        write_line(&mut hasher, "rustc", &environment.toolchain.rustc);
        write_line(&mut hasher, "cargo", &environment.toolchain.cargo);
        write_line(
            &mut hasher,
            "rustup_toolchain",
            environment
                .toolchain
                .rustup_toolchain
                .as_deref()
                .unwrap_or(UNSET),
        );
        write_line(&mut hasher, "package", &self.scan.bin_identity.package_name);
        write_line(
            &mut hasher,
            "default_run",
            self.scan
                .bin_identity
                .default_run
                .as_deref()
                .unwrap_or("<none>"),
        );
        write_line(&mut hasher, "bins", &self.scan.bin_identity.bin_names);
        Some(hex(&hasher.finalize()))
    }

    /// Build the complete and authored digests over this pre-scanned surface
    /// without walking or re-reading the rule package files.
    pub(crate) fn build_fingerprint(
        &self,
        repo_root: &Path,
        environment: &BuildEnvironment,
    ) -> Option<BuildFingerprint> {
        let mut digest = FingerprintDigest::new();
        digest.line("polint", env!("CARGO_PKG_VERSION"));
        digest.line("profile", &environment.profile);
        digest.line("os", std::env::consts::OS);
        digest.line("arch", std::env::consts::ARCH);
        digest.line("rustc", &environment.toolchain.rustc);
        digest.line("cargo", &environment.toolchain.cargo);
        digest.line(
            "rustup_toolchain",
            environment
                .toolchain
                .rustup_toolchain
                .as_deref()
                .unwrap_or(UNSET),
        );
        for ((key, _), value) in CARGO_FLAG_VARIABLES.iter().zip(&environment.cargo_flags) {
            digest.line(key, value);
        }
        for (name, value) in &environment.cargo_overrides {
            digest.line(&format!("cargo_override_{name}"), value);
        }
        for setting in &environment.profile_settings {
            digest.line("profile_setting", setting);
        }
        digest.line(
            "repo_cargo_toml",
            &optional_file_digest(&repo_root.join("Cargo.toml"))?,
        );
        digest.lockfile_line(
            "repo_cargo_lock",
            &optional_file_digest(&repo_root.join("Cargo.lock"))?,
        );
        for (key, relative) in [
            ("rust_toolchain_toml", "rust-toolchain.toml"),
            ("rust_toolchain", "rust-toolchain"),
        ] {
            digest.line(key, &optional_file_digest(&repo_root.join(relative))?);
        }
        let lookup_config_digest = |path: &Path| -> Option<String> {
            if let Some((_, existing)) = self.config_digests.iter().find(|(p, _)| p == path) {
                return Some(existing.clone().unwrap_or_else(|| ABSENT.to_string()));
            }
            optional_file_digest(path)
        };
        for name in CARGO_CONFIG_NAMES {
            let path = self.rule_pkg_dir.join(".cargo").join(name);
            digest.line(
                &format!("package_cargo_config_{name}"),
                &lookup_config_digest(&path)?,
            );
        }
        for (index, (name, config)) in ancestor_cargo_config_files(repo_root)?.iter().enumerate() {
            digest.line(
                &format!("ancestor_cargo_config_{index:03}_{name}"),
                &lookup_config_digest(config)?,
            );
        }
        for name in CARGO_CONFIG_NAMES {
            let value = match &self.effective_cargo_home {
                Some(home) => lookup_config_digest(&home.join(name))?,
                None => ABSENT.to_string(),
            };
            digest.line(&format!("cargo_home_cargo_config_{name}"), &value);
        }
        for (index, (_, manifest_digest)) in self.ancestor_manifests.iter().enumerate() {
            digest.line(&format!("ancestor_manifest_{index:03}"), manifest_digest);
        }
        for (index, lockfile) in ancestor_files(&self.rule_pkg_dir, "Cargo.lock")?
            .iter()
            .enumerate()
        {
            digest.lockfile_line(
                &format!("ancestor_lockfile_{index:03}"),
                &file_digest(lockfile).ok()?,
            );
        }
        if let Some(workspace_dir) = &self.governing_manifests.explicit_workspace_dir {
            digest.line(
                "explicit_workspace_cargo_toml",
                &file_digest(&workspace_dir.join("Cargo.toml")).ok()?,
            );
            digest.lockfile_line(
                "explicit_workspace_cargo_lock",
                &optional_file_digest(&workspace_dir.join("Cargo.lock"))?,
            );
        }
        digest.line("package", &package_label(repo_root, &self.rule_pkg_dir));
        digest.line("package_cargo_toml", &self.scan.package_cargo_toml_digest);
        digest.lockfile_line("package_cargo_lock", &self.scan.package_cargo_lock_digest);
        digest.line(
            "embeds_checkout_paths",
            if self.scan.embeds_checkout_paths {
                "true"
            } else {
                "false"
            },
        );
        for (relative, source) in &self.scan.rule_inputs {
            digest.line(relative, source);
        }
        for (relative, lock_digest) in &self.scan.nested_lockfiles {
            digest.lockfile_line(&format!("nested_lockfile_{relative}"), lock_digest);
        }
        digest.line("bin", &self.scan.bin_identity.bin_names);

        Some(digest.finish())
    }
}

/// Inspect a rule package once and return its reuse surface only when every
/// effective build input is proven covered by the fingerprint.
///
/// Any external, workspace-inherited, target-specific, patched, nested,
/// absolute, or symlink-escaping dependency, Cargo config redirect or runtime
/// override, compiler or workspace wrapper, extra build input, embedded
/// checkout path, or unreadable/malformed input returns `None`, declining both
/// local stamp reuse and machine-global store sharing.
pub(crate) fn prepare_reuse_surface(rule_pkg_dir: &Path, repo_root: &Path) -> Option<ReuseSurface> {
    prepare_reuse_surface_with(
        rule_pkg_dir,
        repo_root,
        cargo_home_for(repo_root),
        &|name| std::env::var_os(name).and_then(|value| value.into_string().ok()),
        &|| {
            std::env::vars_os().any(|(name, _)| {
                name.to_str().is_some_and(|name| {
                    name.starts_with("CARGO_TARGET_") && name.ends_with("_RUNNER")
                })
            })
        },
    )
}

fn prepare_reuse_surface_with(
    rule_pkg_dir: &Path,
    repo_root: &Path,
    effective_cargo_home: Option<PathBuf>,
    env_lookup: &dyn Fn(&str) -> Option<String>,
    has_target_runner_env: &dyn Fn() -> bool,
) -> Option<ReuseSurface> {
    if has_target_runner_env() {
        return None;
    }
    // Fast pre-check on the root manifest so external path dependencies fail
    // closed immediately without walking sources or probing the toolchain.
    let canonical_pkg = std::fs::canonicalize(rule_pkg_dir).ok()?;
    let root_manifest_path = rule_pkg_dir.join("Cargo.toml");
    let root_manifest_bytes = std::fs::read(&root_manifest_path).ok()?;
    let root_manifest_text = std::str::from_utf8(&root_manifest_bytes).ok()?;
    let root_manifest_value = toml::from_str::<toml::Value>(root_manifest_text).ok()?;
    if !manifest_paths_stay_put_value(&canonical_pkg, rule_pkg_dir, &root_manifest_value, None) {
        return None;
    }

    let config_files = cargo_config_files(rule_pkg_dir, repo_root, effective_cargo_home.clone());
    let mut config_tables = Vec::new();
    let mut config_table_paths = Vec::new();
    let mut config_digests = Vec::with_capacity(config_files.len());
    for path in &config_files {
        match read_config_file_with_digest(path)? {
            Some((table, digest)) => {
                if config_table_prevents_direct_reuse(&table)
                    || config_release_incremental_choice(&table) == IncrementalChoice::Malformed
                    || dev_profile_is_malformed(&table)
                {
                    return None;
                }
                config_tables.push(table);
                config_table_paths.push(path.clone());
                config_digests.push((path.clone(), Some(digest)));
            }
            None => {
                config_digests.push((path.clone(), None));
            }
        }
    }

    let build_tools = resolve_cargo_build_tools(&config_tables, &config_table_paths, env_lookup)?;
    if build_tools.rustc_wrapper.is_some() || build_tools.rustc_workspace_wrapper.is_some() {
        return None;
    }

    let governing_manifests = read_governing_manifests(rule_pkg_dir)?;
    for table in &governing_manifests.tables {
        if release_profile_incremental_choice(table) == IncrementalChoice::Malformed
            || dev_profile_is_malformed(table)
        {
            return None;
        }
    }
    let governing_workspace_deps = governing_workspace_dependencies(&governing_manifests);

    // Re-check workspace-inherited dependencies in root manifest now that the
    // governing workspace table is loaded.
    if !manifest_workspace_deps_are_resolved(&root_manifest_value, governing_workspace_deps) {
        return None;
    }

    let ancestor_manifest_paths = ancestor_files(rule_pkg_dir, "Cargo.toml")?;
    let mut ancestor_manifests = Vec::with_capacity(ancestor_manifest_paths.len());
    for manifest_path in ancestor_manifest_paths {
        let bytes = std::fs::read(&manifest_path).ok()?;
        let digest = sha256_hex(&bytes);
        let text = std::str::from_utf8(&bytes).ok()?;
        let value = toml::from_str::<toml::Value>(text).ok()?;
        let manifest_dir = manifest_path.parent()?;
        if !manifest_paths_stay_put_value(
            &canonical_pkg,
            manifest_dir,
            &value,
            Some(governing_workspace_deps),
        ) {
            return None;
        }
        ancestor_manifests.push((manifest_path, digest));
    }
    if let Some(workspace_dir) = &governing_manifests.explicit_workspace_dir {
        let manifest_path = workspace_dir.join("Cargo.toml");
        if std::fs::symlink_metadata(&manifest_path)
            .ok()
            .is_none_or(|meta| !meta.is_file() || meta.file_type().is_symlink())
        {
            return None;
        }
        let text = std::fs::read_to_string(&manifest_path).ok()?;
        let value = toml::from_str::<toml::Value>(&text).ok()?;
        if !manifest_paths_stay_put_value(
            &canonical_pkg,
            workspace_dir,
            &value,
            Some(governing_workspace_deps),
        ) {
            return None;
        }
    }

    let scan = scan_package_inputs(rule_pkg_dir, &canonical_pkg, governing_workspace_deps)?;
    if !scan.all_package_manifests_stay_put
        || scan.embeds_checkout_paths
        || scan.has_external_build_inputs
    {
        return None;
    }

    Some(ReuseSurface {
        rule_pkg_dir: rule_pkg_dir.to_path_buf(),
        effective_cargo_home,
        config_digests,
        governing_manifests,
        ancestor_manifests,
        scan,
        effective_target: build_tools.target,
        profile_settings_cache_tables: config_tables,
    })
}

/// How the rule package is named in a fingerprint: its path relative to the
/// repository root, or the path as given when it is somewhere else entirely.
fn package_label(repo_root: &Path, rule_pkg_dir: &Path) -> String {
    rule_pkg_dir
        .strip_prefix(repo_root)
        .unwrap_or(rule_pkg_dir)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Walk `rule_pkg_dir` once, simultaneously computing every file digest,
/// validating nested manifests, scanning Rust sources for checkout-path tokens
/// and external build inputs, and extracting binary metadata.
fn scan_package_inputs(
    rule_pkg_dir: &Path,
    canonical_pkg: &Path,
    governing_workspace_deps: Option<&toml::Table>,
) -> Option<PackageScan> {
    let root_manifest_path = rule_pkg_dir.join("Cargo.toml");
    let root_manifest_bytes = std::fs::read(&root_manifest_path).ok()?;
    let root_manifest_text = std::str::from_utf8(&root_manifest_bytes).ok()?;
    let root_manifest_value = toml::from_str::<toml::Value>(root_manifest_text).ok()?;
    let bin_identity = manifest_bin_identity_from_value(&root_manifest_value)?;

    let mut embeds_checkout_paths = false;
    let mut has_external_build_inputs =
        manifest_declares_build_script_or_proc_macro(rule_pkg_dir, &root_manifest_value);
    let mut all_package_manifests_stay_put = true;

    // Preserve the structural fail-closed checks on conventional Cargo source
    // roots (`build.rs` not a regular file, or `src`/`benches`/`examples`/`tests`
    // not directories).
    let default_build_script = rule_pkg_dir.join("build.rs");
    match std::fs::symlink_metadata(&default_build_script) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => embeds_checkout_paths = true,
        Ok(metadata) if !metadata.is_file() || metadata.file_type().is_symlink() => {
            embeds_checkout_paths = true;
        }
        Ok(_) => {}
    }
    for dir_name in ["src", "benches", "examples", "tests"] {
        match std::fs::symlink_metadata(rule_pkg_dir.join(dir_name)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => embeds_checkout_paths = true,
            Ok(metadata) if !metadata.is_dir() || metadata.file_type().is_symlink() => {
                embeds_checkout_paths = true;
            }
            Ok(_) => {}
        }
    }

    let mut rule_inputs = Vec::new();
    let mut nested_lockfiles = Vec::new();
    let mut package_cargo_toml_digest: Option<String> = None;
    let mut package_cargo_lock_digest = ABSENT.to_string();

    let mut pending = vec![rule_pkg_dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).ok()? {
            let entry = entry.ok()?;
            let kind = entry.file_type().ok()?;
            if kind.is_symlink() {
                return None;
            }
            let path = entry.path();
            if kind.is_dir() {
                if dir == rule_pkg_dir && path.file_name().is_some_and(|name| name == "target") {
                    continue;
                }
                pending.push(path);
            } else if kind.is_file() {
                let relative = path
                    .strip_prefix(rule_pkg_dir)
                    .ok()?
                    .to_str()?
                    .replace('\\', "/");
                if path.file_name().is_some_and(|name| name == "Cargo.lock") {
                    let digest = file_digest(&path).ok()?;
                    if relative == "Cargo.lock" {
                        package_cargo_lock_digest = digest;
                    } else {
                        nested_lockfiles.push((relative, digest));
                    }
                    continue;
                }

                let is_manifest = path.file_name().is_some_and(|name| name == "Cargo.toml");
                let is_rust_source = relative.ends_with(".rs");

                if is_manifest || is_rust_source {
                    let bytes = if relative == "Cargo.toml" {
                        root_manifest_bytes.clone()
                    } else {
                        std::fs::read(&path).ok()?
                    };
                    let digest = sha256_hex(&bytes);
                    if relative == "Cargo.toml" {
                        package_cargo_toml_digest = Some(digest.clone());
                        if !manifest_paths_stay_put_value(
                            canonical_pkg,
                            rule_pkg_dir,
                            &root_manifest_value,
                            Some(governing_workspace_deps),
                        ) {
                            all_package_manifests_stay_put = false;
                        }
                    } else if is_manifest {
                        let manifest_dir = path.parent()?;
                        let parsed = std::str::from_utf8(&bytes)
                            .ok()
                            .and_then(|text| toml::from_str::<toml::Value>(text).ok());
                        match parsed {
                            Some(value) => {
                                if !manifest_paths_stay_put_value(
                                    canonical_pkg,
                                    manifest_dir,
                                    &value,
                                    Some(governing_workspace_deps),
                                ) {
                                    all_package_manifests_stay_put = false;
                                }
                                if manifest_declares_build_script_or_proc_macro(
                                    manifest_dir,
                                    &value,
                                ) {
                                    has_external_build_inputs = true;
                                }
                            }
                            None => all_package_manifests_stay_put = false,
                        }
                    }

                    if is_rust_source {
                        if bytes_embed_checkout_paths(&bytes) {
                            embeds_checkout_paths = true;
                        }
                        let file_dir = path.parent()?;
                        if bytes_have_external_build_inputs(&bytes, file_dir, canonical_pkg) {
                            has_external_build_inputs = true;
                        }
                    }
                    rule_inputs.push((relative, digest));
                } else {
                    rule_inputs.push((relative, file_digest(&path).ok()?));
                }
            } else {
                // Sockets, devices, and FIFOs cannot be safely fingerprinted as
                // finite package inputs. Cargo handles the package locally.
                return None;
            }
        }
    }

    rule_inputs.sort();
    nested_lockfiles.sort();

    Some(PackageScan {
        rule_inputs,
        package_cargo_toml_digest: package_cargo_toml_digest?,
        package_cargo_lock_digest,
        nested_lockfiles,
        embeds_checkout_paths,
        has_external_build_inputs,
        all_package_manifests_stay_put,
        bin_identity,
    })
}

/// Whether `manifest` (living in `manifest_dir`) activates a Cargo build script
/// (`build.rs` or explicit `package.build`) or compiles a procedural macro
/// crate (`[lib] proc-macro = true`).
///
/// Both execute arbitrary Rust code at compile time and can read arbitrary
/// files or environment variables outside the fingerprinted package surface, so
/// any crate declaring either declines direct stamp/store reuse.
fn manifest_declares_build_script_or_proc_macro(manifest_dir: &Path, value: &toml::Value) -> bool {
    if let Some(lib) = value.get("lib") {
        let Some(lib_table) = lib.as_table() else {
            return true;
        };
        for key in ["proc-macro", "proc_macro"] {
            if let Some(flag) = lib_table.get(key)
                && flag.as_bool() != Some(false)
            {
                return true;
            }
        }
    }

    if let Some(package) = value.get("package") {
        let Some(pkg_table) = package.as_table() else {
            return true;
        };
        match pkg_table.get("build") {
            Some(toml::Value::Boolean(false)) => return false,
            Some(_) => return true,
            None => {}
        }
    }

    !matches!(
        std::fs::symlink_metadata(manifest_dir.join("build.rs")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

fn bytes_embed_checkout_paths(bytes: &[u8]) -> bool {
    CHECKOUT_PATH_TOKENS.iter().any(|token| {
        bytes
            .windows(token.len())
            .any(|candidate| candidate == *token)
    })
}

/// Conservative heuristic check for Rust source constructs that can pull in
/// files or compile-time environment values outside the fingerprinted package
/// surface.
///
/// Uses a single-pass Rust lexer so comments and string literals do not break
/// token matching, optional whitespace or comments before `!` are handled, any
/// delimiter other than `(...)` on inspected macros fails closed, and
/// `#[cfg_attr(..., path = ...)]` fails closed.
fn bytes_have_external_build_inputs(bytes: &[u8], file_dir: &Path, canonical_pkg: &Path) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return true;
    };
    scan_rust_source_for_external_build_inputs(text, file_dir, canonical_pkg)
}

#[derive(Clone, PartialEq, Eq)]
enum RustScanToken<'a> {
    Ident(&'a str),
    Punct(char),
    /// Plain or raw unescaped string literal (`Some`), or escaped/non-plain
    /// string literal (`None`, failing closed when inspected as a path/env arg).
    StringLit(Option<String>),
    Other,
}

fn tokenize_rust_source(text: &str) -> Option<Vec<RustScanToken<'_>>> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut tokens = Vec::new();

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment.
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment.
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1_usize;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth != 0 {
                return None;
            }
            continue;
        }
        // Raw string / raw byte string / raw C string / raw identifier (`r#ident`).
        if let Some((token, next)) = try_scan_prefixed_string_or_raw_ident(text, i) {
            tokens.push(token);
            i = next;
            continue;
        }
        // Plain string literal `"..."`.
        if b == b'"' {
            let (lit, next) = scan_quoted_string(text, i)?;
            tokens.push(RustScanToken::StringLit(lit));
            i = next;
            continue;
        }
        // Character literal `'a'` / `'\n'` vs lifetime `'a`.
        if b == b'\'' {
            if let Some(next) = try_scan_char_literal(text, i) {
                tokens.push(RustScanToken::Other);
                i = next;
                continue;
            }
            i += 1;
            if i < len && is_ident_start_byte(bytes[i]) {
                while i < len && is_ident_byte(bytes[i]) {
                    i += 1;
                }
            }
            tokens.push(RustScanToken::Other);
            continue;
        }
        // ASCII / UTF-8 identifier.
        if is_ident_start_byte(b) || !b.is_ascii() {
            let start = i;
            let ch = text[i..].chars().next()?;
            i += ch.len_utf8();
            while i < len {
                let next_ch = text[i..].chars().next()?;
                if next_ch.is_ascii_alphanumeric() || next_ch == '_' || !next_ch.is_ascii() {
                    i += next_ch.len_utf8();
                } else {
                    break;
                }
            }
            tokens.push(RustScanToken::Ident(&text[start..i]));
            continue;
        }
        // Punctuation of interest.
        match b {
            b'!' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'#' | b'=' | b',' | b':' => {
                tokens.push(RustScanToken::Punct(char::from(b)));
            }
            _ => tokens.push(RustScanToken::Other),
        }
        i += 1;
    }

    Some(tokens)
}

fn is_ident_start_byte(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn try_scan_prefixed_string_or_raw_ident(
    text: &str,
    start: usize,
) -> Option<(RustScanToken<'_>, usize)> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let b = bytes[start];
    // Byte char literal `b'x'`.
    if b == b'b'
        && start + 1 < len
        && bytes[start + 1] == b'\''
        && let Some(next) = try_scan_char_literal(text, start + 1)
    {
        return Some((RustScanToken::Other, next));
    }
    // Byte / C string `"..."`: `b"..."`, `c"..."`.
    if (b == b'b' || b == b'c') && start + 1 < len && bytes[start + 1] == b'"' {
        let (_, next) = scan_quoted_string(text, start + 1)?;
        return Some((RustScanToken::StringLit(None), next));
    }
    // Raw string `r"..."` / `r#"..."#` or raw byte/C string `br"..."` / `cr"..."`.
    let (raw_pos, is_plain_raw) = if b == b'r' {
        (start, true)
    } else if (b == b'b' || b == b'c') && start + 1 < len && bytes[start + 1] == b'r' {
        (start + 1, false)
    } else {
        return None;
    };
    let mut pos = raw_pos + 1;
    let mut hashes = 0_usize;
    while pos < len && bytes[pos] == b'#' {
        hashes += 1;
        pos += 1;
    }
    if pos < len && bytes[pos] == b'"' {
        let content_start = pos + 1;
        let mut cursor = content_start;
        while cursor < len {
            if bytes[cursor] == b'"' {
                let mut closing = 0_usize;
                while closing < hashes && cursor + 1 + closing < len {
                    if bytes[cursor + 1 + closing] == b'#' {
                        closing += 1;
                    } else {
                        break;
                    }
                }
                if closing == hashes {
                    let value = is_plain_raw.then(|| text[content_start..cursor].to_string());
                    return Some((RustScanToken::StringLit(value), cursor + 1 + hashes));
                }
            }
            cursor += 1;
        }
        // Unterminated raw string: fail closed by leaving rest unparseable.
        return Some((RustScanToken::Other, len));
    }
    // Raw identifier `r#ident`.
    if is_plain_raw && hashes == 1 && pos < len && is_ident_start_byte(bytes[pos]) {
        let ident_start = pos;
        while pos < len && is_ident_byte(bytes[pos]) {
            pos += 1;
        }
        return Some((RustScanToken::Ident(&text[ident_start..pos]), pos));
    }
    None
}

fn scan_quoted_string(text: &str, start: usize) -> Option<(Option<String>, usize)> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = start + 1;
    let mut has_escape = false;
    while i < len {
        match bytes[i] {
            b'\\' => {
                has_escape = true;
                i = i.checked_add(2)?;
            }
            b'"' => {
                let value = (!has_escape).then(|| text[start + 1..i].to_string());
                return Some((value, i + 1));
            }
            _ => i += 1,
        }
    }
    None
}

fn try_scan_char_literal(text: &str, start: usize) -> Option<usize> {
    let rest = text.get(start + 1..)?;
    let mut chars = rest.char_indices();
    let (_, first) = chars.next()?;
    if first == '\'' {
        return None;
    }
    if first == '\\' {
        for (idx, ch) in chars {
            if ch == '\'' {
                return Some(start + 1 + idx + 1);
            }
            if ch == '\n' {
                return None;
            }
        }
        return None;
    }
    let (end_idx, second) = chars.next()?;
    (second == '\'').then_some(start + 1 + end_idx + 1)
}

fn scan_rust_source_for_external_build_inputs(
    text: &str,
    file_dir: &Path,
    canonical_pkg: &Path,
) -> bool {
    let Some(tokens) = tokenize_rust_source(text) else {
        // Malformed comments or unterminated strings fail closed.
        return true;
    };
    let len = tokens.len();
    let mut i = 0;
    while i < len {
        // 1. Attributes: `#[...]` and `#![...]`.
        if tokens[i] == RustScanToken::Punct('#') {
            let mut attr_start = i + 1;
            if attr_start < len && tokens[attr_start] == RustScanToken::Punct('!') {
                attr_start += 1;
            }
            if attr_start < len && tokens[attr_start] == RustScanToken::Punct('[') {
                let Some(attr_end) = find_matching_bracket(&tokens, attr_start) else {
                    return true;
                };
                let inner = &tokens[attr_start + 1..attr_end];
                if attribute_has_external_build_input(inner, file_dir, canonical_pkg) {
                    return true;
                }
                i = attr_end + 1;
                continue;
            }
        }

        // 2. Macro invocations: `<ident> ! <delim>...`.
        if let RustScanToken::Ident(name) = tokens[i]
            && i + 1 < len
            && tokens[i + 1] == RustScanToken::Punct('!')
        {
            match name {
                "include" | "include_str" | "include_bytes" => {
                    // Fail closed on ANY delimiter other than `(...)` (rejects
                    // `[...]`, `{...}`, or missing delimiter) and any argument
                    // other than a single plain/raw string literal staying in
                    // the package.
                    if i + 4 >= len || tokens[i + 2] != RustScanToken::Punct('(') {
                        return true;
                    }
                    let RustScanToken::StringLit(Some(literal)) = &tokens[i + 3] else {
                        return true;
                    };
                    if tokens[i + 4] != RustScanToken::Punct(')') {
                        return true;
                    }
                    if !relative_path_stays_in_package(file_dir, literal, canonical_pkg) {
                        return true;
                    }
                    i += 5;
                    continue;
                }
                "env" | "option_env" => {
                    // Fail closed on ANY delimiter other than `(...)` (rejects
                    // `[...]`, `{...}`), any non-literal variable name, or any
                    // variable outside `CARGO_PKG_*`.
                    if i + 4 >= len || tokens[i + 2] != RustScanToken::Punct('(') {
                        return true;
                    }
                    let RustScanToken::StringLit(Some(var_name)) = &tokens[i + 3] else {
                        return true;
                    };
                    if !var_name.starts_with("CARGO_PKG_") {
                        return true;
                    }
                    // Accept `env!("CARGO_PKG_*")`, `env!("CARGO_PKG_*",)`,
                    // `env!("CARGO_PKG_*", "msg")`, `env!("CARGO_PKG_*", "msg",)`.
                    let next = match tokens.get(i + 4) {
                        Some(RustScanToken::Punct(')')) => i + 5,
                        Some(RustScanToken::Punct(',')) => match tokens.get(i + 5) {
                            Some(RustScanToken::Punct(')')) => i + 6,
                            Some(RustScanToken::StringLit(_)) => match tokens.get(i + 6) {
                                Some(RustScanToken::Punct(')')) => i + 7,
                                Some(RustScanToken::Punct(','))
                                    if tokens.get(i + 7) == Some(&RustScanToken::Punct(')')) =>
                                {
                                    i + 8
                                }
                                _ => return true,
                            },
                            _ => return true,
                        },
                        _ => return true,
                    };
                    i = next;
                    continue;
                }
                _ => {}
            }
        }
        i += 1;
    }
    false
}

fn find_matching_bracket(tokens: &[RustScanToken<'_>], open_index: usize) -> Option<usize> {
    let mut depth = 0_usize;
    for (idx, token) in tokens.iter().enumerate().skip(open_index) {
        match token {
            RustScanToken::Punct('[') => depth += 1,
            RustScanToken::Punct(']') => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn attribute_has_external_build_input(
    inner: &[RustScanToken<'_>],
    file_dir: &Path,
    canonical_pkg: &Path,
) -> bool {
    let Some(first) = inner.first() else {
        return false;
    };
    // Any `#[cfg_attr(..., path = ...)]` (including nested `cfg_attr`) fails
    // closed because the conditional module path is not evaluated statically.
    let is_cfg_attr = matches!(first, RustScanToken::Ident("cfg_attr"))
        || inner
            .iter()
            .take_while(|tok| !matches!(tok, RustScanToken::Punct('(')))
            .any(|tok| matches!(tok, RustScanToken::Ident("cfg_attr")));
    if is_cfg_attr {
        return inner
            .iter()
            .any(|tok| matches!(tok, RustScanToken::Ident("path")));
    }

    if matches!(first, RustScanToken::Ident("path")) {
        if inner.len() != 3 || inner[1] != RustScanToken::Punct('=') {
            return true;
        }
        let RustScanToken::StringLit(Some(literal)) = &inner[2] else {
            return true;
        };
        return !relative_path_stays_in_package(file_dir, literal, canonical_pkg);
    }

    false
}

fn relative_path_stays_in_package(base_dir: &Path, literal: &str, canonical_pkg: &Path) -> bool {
    if literal.is_empty() || literal.contains('\\') {
        return false;
    }
    let path = Path::new(literal);
    if path.is_absolute() {
        return false;
    }
    let resolved = resolved_lexically(base_dir, path);
    let Ok(canonical_resolved) = std::fs::canonicalize(resolved) else {
        return false;
    };
    canonical_resolved.starts_with(canonical_pkg)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex(&hasher.finalize())
}

/// Existing `.cargo/config*` files from `repo_root` through every ancestor.
///
/// Only existing files are included so two checkouts at different directory
/// depths with no ancestor Cargo configs produce the same fingerprint, while an
/// unreadable or non-regular entry fails closed.
fn ancestor_cargo_config_files(repo_root: &Path) -> Option<Vec<(&'static str, PathBuf)>> {
    let mut files = Vec::new();
    for ancestor in repo_root.ancestors() {
        let dot_cargo = ancestor.join(".cargo");
        for name in CARGO_CONFIG_NAMES {
            let path = dot_cargo.join(name);
            match std::fs::metadata(&path) {
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) => {}
                Err(_) => return None,
                Ok(metadata) if metadata.is_file() => files.push((name, path)),
                Ok(_) => return None,
            }
        }
    }
    Some(files)
}

/// Existing Cargo files from the package directory through every ancestor.
///
/// Cargo may attach a package to a workspace above the repository root, and
/// workspace manifests and lockfiles affect dependency resolution and profiles.
fn ancestor_files(start: &Path, name: &str) -> Option<Vec<PathBuf>> {
    let mut files = Vec::new();
    for path in start.ancestors().map(|ancestor| ancestor.join(name)) {
        match std::fs::metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
            Ok(metadata) if metadata.is_file() => files.push(path),
            Ok(_) => return None,
        }
    }
    Some(files)
}

/// Extract the package name, optional `default-run`, and sorted comma-joined
/// binary names from an already-parsed manifest TOML value.
fn manifest_bin_identity_from_value(value: &toml::Value) -> Option<PackageBinIdentity> {
    let package = value.get("package")?;
    let package_name = package.get("name")?.as_str()?.to_string();
    let default_run = match package.get("default-run") {
        None => None,
        Some(v) => Some(v.as_str()?.to_string()),
    };
    let mut names = value
        .get("bin")
        .and_then(toml::Value::as_array)
        .map(|bins| {
            bins.iter()
                .filter_map(|bin| bin.get("name")?.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if names.is_empty() {
        names = vec![package_name.clone()];
    }
    names.sort();
    Some(PackageBinIdentity {
        package_name,
        default_run,
        bin_names: names.join(","),
    })
}

/// The digest of a file that may legitimately not exist.
///
/// A file that is not there is recorded as absent, which is a value like any
/// other. A file that IS there and cannot be read answers `None`, because
/// recording it as absent would give a surface polint could not read the same
/// name as one that does not have it.
fn optional_file_digest(path: &Path) -> Option<String> {
    match file_digest(path) {
        Ok(digest) => Some(digest),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(ABSENT.to_string()),
        Err(_) => None,
    }
}

/// The sha256 of a file's bytes.
fn file_digest(path: &Path) -> std::io::Result<String> {
    Ok(file_identity(path)?.1)
}

/// A file's length and the sha256 of its bytes, read in one streaming pass so a
/// rule host of any size costs one buffer rather than its own size in memory.
fn file_identity(path: &Path) -> std::io::Result<(u64, String)> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "fingerprinted input is not a regular file",
        ));
    }
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut len = 0_u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        len += read as u64;
        hasher.update(&buffer[..read]);
    }
    Ok((len, hex(&hasher.finalize())))
}

/// Lowercase hex, the form every key, digest, and blob name in the store takes.
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// Whether a fingerprint over this rule package names the same bytes read from
/// any checkout on this machine.
///
/// The fingerprint hashes the package's manifests, lockfiles, and sources, which
/// is the whole of what the build compiles as long as every dependency comes
/// from a registry or a git revision: the lockfile pins those and cargo verifies
/// them by checksum. Three constructs break that.
///
/// A path dependency does it from inside a manifest: an absolute path names
/// sources outside the fingerprint, while a relative `../helpers` names a
/// different directory in every checkout. A relative path that stays inside the
/// package is hashed by content like every other input.
///
/// A cargo config does it from outside the tree altogether: dependency source
/// redirects send a build to bytes no manifest and no lockfile records. Config
/// `[env]` and target runners also change how Cargo executes the built host, so a
/// direct restored-host execution cannot reproduce their behavior.
///
/// Rust sources and build scripts can also embed the checkout-specific paths
/// Cargo exposes as compile-time environment values. A conservative byte-token
/// scan makes any package that mentions those values local-only.
///
/// Anything unreadable or unparseable answers `false`: a surface that cannot be
/// proven is never shared. A false yes costs a local build; a false no shares the
/// wrong binary.
/// [`prepare_reuse_surface`] with cargo's home directory given
/// rather than read, so the answer is a function of its arguments.
#[cfg(test)]
fn shareable_with_cargo_home(
    rule_pkg_dir: &Path,
    repo_root: &Path,
    cargo_home: Option<PathBuf>,
) -> bool {
    prepare_reuse_surface_with(rule_pkg_dir, repo_root, cargo_home, &|_| None, &|| false).is_some()
}

fn governing_workspace_dependencies(manifests: &GoverningManifests) -> Option<&toml::Table> {
    manifests.tables.iter().find_map(|table| {
        table
            .get("workspace")
            .and_then(toml::Value::as_table)
            .and_then(|ws| ws.get("dependencies"))
            .and_then(toml::Value::as_table)
    })
}

/// Whether every `path`, `package.workspace`, `package.build`, `package.readme`,
/// and `package.license-file` declared by one manifest stays inside
/// `canonical_pkg`, with no `package.links` override and all workspace-inherited
/// dependencies resolved against `governing_workspace_deps` (when checked).
fn manifest_paths_stay_put_value(
    canonical_pkg: &Path,
    manifest_dir: &Path,
    value: &toml::Value,
    check_workspace_deps: Option<Option<&toml::Table>>,
) -> bool {
    let mut declared = Vec::new();
    if !collect_declared_paths(value, &mut declared) {
        return false;
    }
    if let Some(package) = value.get("package") {
        let Some(pkg_table) = package.as_table() else {
            return false;
        };
        if pkg_table.contains_key("links") {
            return false;
        }
        if let Some(workspace) = pkg_table.get("workspace") {
            let Some(text) = workspace.as_str().filter(|text| !text.is_empty()) else {
                return false;
            };
            if Path::new(text).is_absolute() {
                return false;
            }
            // The root package's relative `package.workspace` is validated and
            // fingerprinted explicitly by `read_governing_manifests` +
            // `prepare_reuse_surface`; any nested manifest's `package.workspace`
            // must stay inside the package.
            let is_root_manifest = std::fs::canonicalize(manifest_dir)
                .ok()
                .is_some_and(|dir| dir == canonical_pkg);
            if !is_root_manifest {
                declared.push(text.to_string());
            }
        }
        if let Some(build) = pkg_table.get("build") {
            match build {
                toml::Value::Boolean(_) => {}
                toml::Value::String(text) if !text.is_empty() => declared.push(text.clone()),
                _ => return false,
            }
        }
        if let Some(readme) = pkg_table.get("readme") {
            match readme {
                toml::Value::Boolean(_) => {}
                toml::Value::String(text) if !text.is_empty() => declared.push(text.clone()),
                _ => return false,
            }
        }
        if let Some(license_file) = pkg_table.get("license-file") {
            let Some(text) = license_file.as_str().filter(|text| !text.is_empty()) else {
                return false;
            };
            declared.push(text.to_string());
        }
    }
    if let Some(governing_workspace_deps) = check_workspace_deps
        && !manifest_workspace_deps_are_resolved(value, governing_workspace_deps)
    {
        return false;
    }
    declared.iter().all(|path| {
        let path = Path::new(path);
        if path.is_absolute() {
            // Cargo's lockfile carries no checksum for a path dependency. Even
            // though the path names one machine-local directory, its contents
            // can change while this package's fingerprint stays unchanged.
            return false;
        }
        let resolved = resolved_lexically(manifest_dir, path);
        let Ok(resolved) = std::fs::canonicalize(resolved) else {
            return false;
        };
        resolved.starts_with(canonical_pkg)
    })
}

fn manifest_workspace_deps_are_resolved(
    value: &toml::Value,
    governing_workspace_deps: Option<&toml::Table>,
) -> bool {
    let mut inherited = Vec::new();
    collect_workspace_inherited_deps(value, &mut inherited);
    if inherited.is_empty() {
        return true;
    }
    let Some(ws_deps) = governing_workspace_deps else {
        return false;
    };
    inherited.iter().all(|dep| ws_deps.contains_key(dep))
}

fn collect_workspace_inherited_deps(value: &toml::Value, out: &mut Vec<String>) {
    let Some(root) = value.as_table() else {
        return;
    };
    for table_name in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(deps) = root.get(table_name).and_then(toml::Value::as_table) {
            collect_workspace_deps_from_table(deps, out);
        }
    }
    if let Some(targets) = root.get("target").and_then(toml::Value::as_table) {
        for target_cfg in targets.values() {
            if let Some(target_table) = target_cfg.as_table() {
                for table_name in ["dependencies", "dev-dependencies", "build-dependencies"] {
                    if let Some(deps) = target_table.get(table_name).and_then(toml::Value::as_table)
                    {
                        collect_workspace_deps_from_table(deps, out);
                    }
                }
            }
        }
    }
}

fn collect_workspace_deps_from_table(deps: &toml::Table, out: &mut Vec<String>) {
    for (dep_name, spec) in deps {
        if spec
            .as_table()
            .and_then(|table| table.get("workspace"))
            .and_then(toml::Value::as_bool)
            == Some(true)
        {
            out.push(dep_name.clone());
        }
    }
}

/// Every string filed under a `path` key anywhere in a manifest.
///
/// Returns `false` if any `path` key holds a non-string value so malformed
/// declarations fail closed.
fn collect_declared_paths(value: &toml::Value, out: &mut Vec<String>) -> bool {
    match value {
        toml::Value::Table(table) => {
            for (key, nested) in table {
                if key == "path" {
                    let Some(text) = nested.as_str() else {
                        return false;
                    };
                    out.push(text.to_string());
                }
                if !collect_declared_paths(nested, out) {
                    return false;
                }
            }
            true
        }
        toml::Value::Array(items) => items.iter().all(|item| collect_declared_paths(item, out)),
        _ => true,
    }
}

/// `path` joined to `base` and reduced without touching the filesystem.
///
/// Lexical reduction happens before canonicalization so `..` is resolved from
/// the manifest directory. The caller then canonicalizes the result to catch a
/// symlink that leaves the package.
fn resolved_lexically(base: &Path, path: &Path) -> PathBuf {
    let mut out = base.to_path_buf();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Read and parse one optional Cargo config file, returning its parsed table
/// and SHA-256 content digest. Returns `Some(None)` if absent, `None` if an
/// existing file cannot be read, is not a regular file, or fails to parse.
fn read_config_file_with_digest(path: &Path) -> Option<Option<(toml::Table, String)>> {
    match std::fs::metadata(path) {
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Some(None);
        }
        Err(_) => return None,
        Ok(metadata) if !metadata.is_file() => return None,
        Ok(_) => {}
    }
    let bytes = std::fs::read(path).ok()?;
    let digest = sha256_hex(&bytes);
    let text = std::str::from_utf8(&bytes).ok()?;
    let table = text.parse::<toml::Table>().ok()?;
    Some(Some((table, digest)))
}

fn config_table_prevents_direct_reuse(config: &toml::Table) -> bool {
    CARGO_UNSHAREABLE_KEYS
        .iter()
        .any(|key| config.contains_key(*key))
        || config
            .get("target")
            .and_then(toml::Value::as_table)
            .is_some_and(|targets| {
                targets
                    .values()
                    .any(|target| target.get("runner").is_some())
            })
}

fn resolve_cargo_build_tools(
    config_tables: &[toml::Table],
    config_paths: &[PathBuf],
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> Option<ResolvedBuildTools> {
    let mut config_rustc: Option<(String, PathBuf)> = None;
    let mut config_rustc_wrapper: Option<String> = None;
    let mut config_rustc_workspace_wrapper: Option<String> = None;
    let mut config_target: Option<String> = None;

    for (table, path) in config_tables.iter().zip(config_paths) {
        let Some(build) = table.get("build") else {
            continue;
        };
        let build_table = build.as_table()?;
        if let Some(value) = build_table.get("rustc") {
            let text = value.as_str()?;
            if config_rustc.is_none() {
                let config_base = config_root_dir(path);
                config_rustc = Some((text.to_string(), config_base));
            }
        }
        if let Some(value) = build_table.get("rustc-wrapper") {
            let text = value.as_str()?;
            if config_rustc_wrapper.is_none() {
                config_rustc_wrapper = Some(text.to_string());
            }
        }
        if let Some(value) = build_table.get("rustc-workspace-wrapper") {
            let text = value.as_str()?;
            if config_rustc_workspace_wrapper.is_none() {
                config_rustc_workspace_wrapper = Some(text.to_string());
            }
        }
        if let Some(value) = build_table.get("target") {
            let parsed = match value {
                toml::Value::String(text) => text.clone(),
                toml::Value::Array(items) if items.len() == 1 => items[0].as_str()?.to_string(),
                _ => return None,
            };
            if config_target.is_none() {
                config_target = Some(parsed);
            }
        }
    }

    let rustc_wrapper = if let Some(value) = env_lookup("RUSTC_WRAPPER") {
        (!value.is_empty()).then_some(value)
    } else if let Some(value) = env_lookup("CARGO_BUILD_RUSTC_WRAPPER") {
        (!value.is_empty()).then_some(value)
    } else {
        config_rustc_wrapper.filter(|value| !value.is_empty())
    };

    let rustc_workspace_wrapper = if let Some(value) = env_lookup("RUSTC_WORKSPACE_WRAPPER") {
        (!value.is_empty()).then_some(value)
    } else if let Some(value) = env_lookup("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER") {
        (!value.is_empty()).then_some(value)
    } else {
        config_rustc_workspace_wrapper.filter(|value| !value.is_empty())
    };

    let (rustc, rustc_config_base) =
        if let Some(value) = env_lookup("RUSTC").filter(|v| !v.is_empty()) {
            (value, None)
        } else if let Some(value) = env_lookup("CARGO_BUILD_RUSTC").filter(|v| !v.is_empty()) {
            (value, None)
        } else if let Some((value, base)) = config_rustc.filter(|(v, _)| !v.is_empty()) {
            (value, Some(base))
        } else {
            ("rustc".to_string(), None)
        };

    let target = if let Some(value) = env_lookup("CARGO_BUILD_TARGET").filter(|v| !v.is_empty()) {
        Some(value)
    } else {
        config_target.filter(|value| !value.is_empty())
    };

    Some(ResolvedBuildTools {
        rustc,
        rustc_config_base,
        rustc_wrapper,
        rustc_workspace_wrapper,
        target,
    })
}

fn config_root_dir(config_path: &Path) -> PathBuf {
    let Some(parent) = config_path.parent() else {
        return PathBuf::new();
    };
    if parent.file_name().is_some_and(|name| name == ".cargo")
        && let Some(grandparent) = parent.parent()
    {
        return grandparent.to_path_buf();
    }
    parent.to_path_buf()
}

fn cargo_config_files_in_dirs(
    config_dirs: impl IntoIterator<Item = PathBuf>,
    cargo_home: Option<PathBuf>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for dir in config_dirs.into_iter().chain(cargo_home) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs.into_iter()
        .flat_map(|dir| CARGO_CONFIG_NAMES.map(|name| dir.join(name)))
        .collect()
}

/// Every cargo config file that can apply to a rule-host build.
///
/// polint spawns cargo with the repository root as its working directory, and
/// cargo merges the `.cargo/` config of that directory with those of every
/// ancestor and with `$CARGO_HOME`'s. The rule package's own is considered
/// conservatively as well. Both file names are taken at every location because
/// cargo still honors the extensionless one it used before 1.39. Nothing here
/// requires a file to exist; a name that is not there is read as absent.
fn cargo_config_files(
    rule_pkg_dir: &Path,
    repo_root: &Path,
    cargo_home: Option<PathBuf>,
) -> Vec<PathBuf> {
    cargo_config_files_in_dirs(
        std::iter::once(rule_pkg_dir)
            .chain(repo_root.ancestors())
            .map(|dir| dir.join(".cargo")),
        cargo_home,
    )
}

/// Every cargo config file that can apply to a newly scaffolded standalone rule
/// pack in `rules_dir` under `repo_root`, whether built from `repo_root` or
/// directly from `rules_dir`.
fn scaffold_cargo_config_files(
    rules_dir: &Path,
    repo_root: &Path,
    cargo_home: Option<PathBuf>,
) -> Vec<PathBuf> {
    cargo_config_files_in_dirs(
        rules_dir
            .ancestors()
            .chain(repo_root.ancestors())
            .map(|dir| dir.join(".cargo")),
        cargo_home,
    )
}

/// Environment variable selecting the Cargo profile used to compile repo-local
/// rule hosts.
const POLINT_RULES_PROFILE_ENV: &str = "POLINT_RULES_PROFILE";

/// Resolved Cargo profile for compiling and running repo-local rule hosts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LocalRuleHostProfile {
    Dev,
    Release,
    Custom(String),
}

impl LocalRuleHostProfile {
    pub(crate) fn from_env() -> Self {
        Self::from_env_value(std::env::var(POLINT_RULES_PROFILE_ENV).ok())
    }

    /// The profile's cargo name, as it appears in a build fingerprint.
    pub(crate) fn name(&self) -> String {
        match self {
            Self::Dev => "dev".to_string(),
            Self::Release => "release".to_string(),
            Self::Custom(profile) => profile.clone(),
        }
    }

    /// The directory cargo puts this profile's output in, under the target
    /// directory. Every profile uses its own name except `dev`, whose output
    /// cargo has always written to `debug`.
    pub(crate) fn target_subdirectory(&self) -> String {
        match self {
            Self::Dev => "debug".to_string(),
            other => other.name(),
        }
    }

    pub(crate) fn from_env_value(value: Option<String>) -> Self {
        let Some(value) = value else {
            return Self::Release;
        };
        let trimmed = value.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "" | "dev" | "debug" => Self::Dev,
            "release" => Self::Release,
            _ => Self::Custom(trimmed.to_string()),
        }
    }

    /// The ordered Cargo `--config` overrides polint adds for this profile when
    /// spawning Cargo in `cargo_cwd` to build `manifest`.
    pub(crate) fn cargo_config_settings(
        &self,
        cargo_cwd: &Path,
        manifest: &Path,
    ) -> Vec<&'static str> {
        let Some(rule_pkg_dir) = manifest.parent() else {
            return Vec::new();
        };
        profile_settings_with(
            self,
            rule_pkg_dir,
            cargo_cwd,
            cargo_home_for(cargo_cwd),
            |name| std::env::var_os(name).is_some(),
        )
    }

    /// Apply this profile's `--config` defaults and Cargo profile flags
    /// (`--release` or `--profile <name>`) to a Cargo command spawned in
    /// `cargo_cwd` for `manifest`.
    pub(crate) fn apply_to_cargo_command(
        &self,
        command: &mut std::process::Command,
        cargo_cwd: &Path,
        manifest: &Path,
    ) {
        for setting in self.cargo_config_settings(cargo_cwd, manifest) {
            command.args(["--config", setting]);
        }
        match self {
            Self::Dev => {}
            Self::Release => {
                command.arg("--release");
            }
            Self::Custom(profile) => {
                command.args(["--profile", profile]);
            }
        }
    }
}

/// The cargo `--config` settings polint adds to a `dev` rule-host or extension
/// build, each paired with the profile key it sets.
///
/// Cargo's stock `dev` profile compiles polint and every dependency with full
/// debug info and keeps incremental state for dependencies, which together make
/// one host and its target directory several times larger than the code they
/// hold. The local package keeps line tables, so a panic backtrace still names
/// the file and line; dependencies keep their symbol names without debug info
/// and compile without incremental state, which only pays off for code that is
/// edited between builds.
const DEV_PROFILE_DEFAULTS: [(&str, &str); 3] = [
    ("debug", r#"profile.dev.debug="line-tables-only""#),
    ("debug", r#"profile.dev.package."*".debug=0"#),
    (
        "incremental",
        r#"profile.dev.package."*".incremental=false"#,
    ),
];

/// The cargo `--config` settings polint adds as a pair to a `release` rule-host
/// build when no environment variable, Cargo config, or governing manifest
/// already chooses release incremental behavior.
///
/// Enabling incremental compilation for the local rule package while keeping
/// `"*"` dependencies non-incremental speeds up repeated edits to rule code
/// without rebuilding third-party crates compiled under plain `--release` or
/// retaining incremental state for dependencies. Cargo's `"*"` wildcard
/// excludes workspace members, so in a multi-member workspace all workspace
/// crates inherit `profile.release.incremental=true`.
const RELEASE_PROFILE_DEFAULTS: [&str; 2] = [
    r#"profile.release.incremental=true"#,
    r#"profile.release.package."*".incremental=false"#,
];

/// Environment variables that express an explicit Cargo incremental choice for
/// release builds.
const RELEASE_INCREMENTAL_ENV_VARS: [&str; 4] = [
    "CARGO_INCREMENTAL",
    "CARGO_BUILD_INCREMENTAL",
    "CARGO_PROFILE_RELEASE_INCREMENTAL",
    "CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_INCREMENTAL",
];

/// Profile-specific environment variables that suppress emitting
/// `[profile.release]` incremental tables into newly scaffolded manifests.
///
/// Global build overrides (`CARGO_INCREMENTAL`, `CARGO_BUILD_INCREMENTAL`)
/// always take precedence over manifest profile tables at build time, so a
/// transient shell or CI setting should not strip the default tables from a
/// committed scaffolded pack.
const SCAFFOLD_RELEASE_INCREMENTAL_ENV_VARS: [&str; 2] = [
    "CARGO_PROFILE_RELEASE_INCREMENTAL",
    "CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_INCREMENTAL",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IncrementalChoice {
    Absent,
    Chosen,
    Malformed,
}

struct GoverningManifests {
    tables: Vec<toml::Table>,
    explicit_workspace_dir: Option<PathBuf>,
}

/// The [`DEV_PROFILE_DEFAULTS`] a `dev` build of the package in `rule_pkg_dir`,
/// spawned in `repo_root`, should pass to cargo as `--config`.
///
/// A default is left out whenever its key is already chosen by the user: in a
/// `CARGO_PROFILE_DEV_*` variable, in any cargo config file cargo would merge, or
/// in a manifest that governs this package's workspace. A file that exists but
/// cannot be read, cannot be parsed, or includes another config leaves every
/// default out, because its choices are unknown.
pub(crate) fn dev_profile_settings(rule_pkg_dir: &Path, repo_root: &Path) -> Vec<&'static str> {
    dev_profile_settings_with(rule_pkg_dir, repo_root, cargo_home_for(repo_root), |name| {
        std::env::var_os(name).is_some()
    })
}

#[cfg(test)]
pub(crate) fn dev_profile_settings_with_env(
    rule_pkg_dir: &Path,
    repo_root: &Path,
    cargo_home: Option<PathBuf>,
    env_is_set: impl Fn(&str) -> bool,
) -> Vec<&'static str> {
    dev_profile_settings_with(rule_pkg_dir, repo_root, cargo_home, env_is_set)
}

/// Whether newly scaffolded standalone rule-pack manifests should include the
/// release incremental profile tables.
///
/// Returns `false` when a release profile environment variable or any
/// applicable Cargo config (under the pack, repository, ancestors, or Cargo
/// home) already makes an incremental choice for release builds or cannot be
/// read/parsed cleanly, so scaffolding never overrides an existing
/// configuration choice. Transient global overrides (`CARGO_INCREMENTAL`,
/// `CARGO_BUILD_INCREMENTAL`) still take precedence at build time and do not
/// suppress scaffolding. Outer workspace `Cargo.toml` manifests are ignored
/// because newly generated packs declare their own `[workspace]`.
pub(crate) fn should_scaffold_release_profile_defaults(rules_dir: &Path, repo_root: &Path) -> bool {
    should_scaffold_release_profile_defaults_with(
        rules_dir,
        repo_root,
        cargo_home_for(repo_root),
        |name| std::env::var_os(name).is_some(),
    )
}

fn should_scaffold_release_profile_defaults_with(
    rules_dir: &Path,
    repo_root: &Path,
    cargo_home: Option<PathBuf>,
    env_is_set: impl Fn(&str) -> bool,
) -> bool {
    if SCAFFOLD_RELEASE_INCREMENTAL_ENV_VARS
        .iter()
        .any(|name| env_is_set(name))
    {
        return false;
    }
    let config_files = scaffold_cargo_config_files(rules_dir, repo_root, cargo_home);
    let Some(config_tables) = read_cargo_config_tables(&config_files) else {
        return false;
    };
    config_tables
        .iter()
        .all(|document| config_release_incremental_choice(document) == IncrementalChoice::Absent)
}

fn profile_settings_with(
    profile: &LocalRuleHostProfile,
    rule_pkg_dir: &Path,
    cargo_cwd: &Path,
    cargo_home: Option<PathBuf>,
    env_is_set: impl Fn(&str) -> bool,
) -> Vec<&'static str> {
    match profile {
        LocalRuleHostProfile::Dev => {
            dev_profile_settings_with(rule_pkg_dir, cargo_cwd, cargo_home, env_is_set)
        }
        LocalRuleHostProfile::Release => {
            release_profile_settings_with(rule_pkg_dir, cargo_cwd, cargo_home, env_is_set)
        }
        LocalRuleHostProfile::Custom(_) => Vec::new(),
    }
}

fn dev_profile_settings_with(
    rule_pkg_dir: &Path,
    repo_root: &Path,
    cargo_home: Option<PathBuf>,
    env_is_set: impl Fn(&str) -> bool,
) -> Vec<&'static str> {
    let config_files = cargo_config_files(rule_pkg_dir, repo_root, cargo_home);
    let Some(config_tables) = read_cargo_config_tables(&config_files) else {
        return Vec::new();
    };
    if config_tables.iter().any(|document| {
        config_release_incremental_choice(document) == IncrementalChoice::Malformed
            || dev_profile_is_malformed(document)
    }) {
        return Vec::new();
    }
    let Some(manifests) = read_governing_manifests(rule_pkg_dir) else {
        return Vec::new();
    };
    if manifests.tables.iter().any(|document| {
        release_profile_incremental_choice(document) == IncrementalChoice::Malformed
            || dev_profile_is_malformed(document)
    }) {
        return Vec::new();
    }
    let mut documents = config_tables;
    documents.extend(manifests.tables);
    DEV_PROFILE_DEFAULTS
        .iter()
        .filter(|(key, _)| {
            !env_is_set(&format!("CARGO_PROFILE_DEV_{}", key.to_ascii_uppercase()))
                && !documents
                    .iter()
                    .any(|document| dev_profile_sets(document, key))
        })
        .map(|(_, setting)| *setting)
        .collect()
}

fn release_profile_settings_with(
    rule_pkg_dir: &Path,
    repo_root: &Path,
    cargo_home: Option<PathBuf>,
    env_is_set: impl Fn(&str) -> bool,
) -> Vec<&'static str> {
    if RELEASE_INCREMENTAL_ENV_VARS
        .iter()
        .any(|name| env_is_set(name))
    {
        return Vec::new();
    }
    let config_files = cargo_config_files(rule_pkg_dir, repo_root, cargo_home);
    let Some(config_tables) = read_cargo_config_tables(&config_files) else {
        return Vec::new();
    };
    if config_tables
        .iter()
        .any(|document| config_release_incremental_choice(document) != IncrementalChoice::Absent)
    {
        return Vec::new();
    }
    let Some(manifests) = read_governing_manifests(rule_pkg_dir) else {
        return Vec::new();
    };
    if manifests
        .tables
        .iter()
        .any(|document| release_profile_incremental_choice(document) != IncrementalChoice::Absent)
    {
        return Vec::new();
    }
    RELEASE_PROFILE_DEFAULTS.to_vec()
}

/// Read and parse every Cargo config file in `files`.
///
/// Returns `None` if any existing file cannot be read, cannot be parsed as a
/// TOML table, or declares `include` (whose referenced config files are not
/// followed here).
fn read_cargo_config_tables(files: &[PathBuf]) -> Option<Vec<toml::Table>> {
    let mut documents = Vec::new();
    for file in files {
        let document = read_optional_toml_table(file)?;
        if let Some(document) = document {
            if document.contains_key("include") {
                return None;
            }
            documents.push(document);
        }
    }
    Some(documents)
}

/// Read the package manifest at `rule_pkg_dir` and its governing workspace
/// manifest, stopping at the nearest `[workspace]` or explicit
/// `package.workspace` root.
///
/// Returns `None` if an applicable manifest cannot be read or parsed, if
/// `package.workspace` is malformed or points to a missing/non-workspace
/// manifest, or if a manifest declares both `[workspace]` and
/// `package.workspace`.
fn read_governing_manifests(rule_pkg_dir: &Path) -> Option<GoverningManifests> {
    let mut tables = Vec::new();
    let mut explicit_workspace_dir = None;

    // Cargo resolves a package's workspace upward only until it reaches the
    // nearest `[workspace]` (or an explicit `package.workspace` root). Stopping
    // there ensures a standalone rule/extension package or nested workspace does
    // not inherit profile settings from an unrelated outer workspace manifest.
    for dir in rule_pkg_dir.ancestors() {
        let manifest = dir.join("Cargo.toml");
        let document = read_optional_toml_table(&manifest)?;
        let Some(document) = document else {
            continue;
        };
        let is_workspace = match document.get("workspace") {
            None => false,
            Some(value) if value.is_table() => true,
            Some(_) => return None,
        };
        let explicit_workspace = if dir == rule_pkg_dir {
            match document.get("package").and_then(|pkg| pkg.get("workspace")) {
                None => None,
                Some(value) => match value.as_str() {
                    Some(path) if !path.is_empty() => Some(path.to_string()),
                    _ => return None,
                },
            }
        } else {
            None
        };
        if is_workspace && explicit_workspace.is_some() {
            return None;
        }
        tables.push(document);
        if let Some(workspace_rel) = explicit_workspace {
            let workspace_dir = resolved_lexically(dir, Path::new(&workspace_rel));
            let workspace_manifest = workspace_dir.join("Cargo.toml");
            let workspace_doc = read_optional_toml_table(&workspace_manifest)??;
            if !workspace_doc
                .get("workspace")
                .is_some_and(toml::Value::is_table)
            {
                return None;
            }
            tables.push(workspace_doc);
            explicit_workspace_dir = Some(workspace_dir);
            break;
        }
        if is_workspace {
            break;
        }
    }

    Some(GoverningManifests {
        tables,
        explicit_workspace_dir,
    })
}

/// Read and parse a TOML file that may legitimately be absent.
///
/// Returns `Some(Some(table))` on success, `Some(None)` when the path does not
/// exist, and `None` when an existing file cannot be read or parsed.
fn read_optional_toml_table(path: &Path) -> Option<Option<toml::Table>> {
    match std::fs::read_to_string(path) {
        Ok(text) => text.parse::<toml::Table>().ok().map(Some),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Some(None)
        }
        Err(_) => None,
    }
}

/// Whether one Cargo config file chooses an incremental setting in `[build]` or
/// `[profile.release]`, or has malformed structure in those tables.
fn config_release_incremental_choice(document: &toml::Table) -> IncrementalChoice {
    if let Some(build) = document.get("build") {
        let Some(build_table) = build.as_table() else {
            return IncrementalChoice::Malformed;
        };
        if build_table.contains_key("incremental") {
            return IncrementalChoice::Chosen;
        }
    }
    release_profile_incremental_choice(document)
}

/// Whether one Cargo config or manifest chooses an incremental setting under
/// `[profile.release]` (for the profile itself, `"*"` wildcard, any specific
/// package override, or `build-override`), or has malformed table structure.
fn release_profile_incremental_choice(document: &toml::Table) -> IncrementalChoice {
    let Some(profile) = document.get("profile") else {
        return IncrementalChoice::Absent;
    };
    let Some(profile_table) = profile.as_table() else {
        return IncrementalChoice::Malformed;
    };
    let Some(release) = profile_table.get("release") else {
        return IncrementalChoice::Absent;
    };
    let Some(release_table) = release.as_table() else {
        return IncrementalChoice::Malformed;
    };
    if release_table.contains_key("incremental") {
        return IncrementalChoice::Chosen;
    }
    if let Some(packages) = release_table.get("package") {
        let Some(packages_table) = packages.as_table() else {
            return IncrementalChoice::Malformed;
        };
        for package in packages_table.values() {
            let Some(package_table) = package.as_table() else {
                return IncrementalChoice::Malformed;
            };
            if package_table.contains_key("incremental") {
                return IncrementalChoice::Chosen;
            }
        }
    }
    if let Some(build_override) = release_table.get("build-override") {
        let Some(build_override_table) = build_override.as_table() else {
            return IncrementalChoice::Malformed;
        };
        if build_override_table.contains_key("incremental") {
            return IncrementalChoice::Chosen;
        }
    }
    IncrementalChoice::Absent
}

fn dev_profile_is_malformed(document: &toml::Table) -> bool {
    let Some(profile) = document.get("profile") else {
        return false;
    };
    let Some(profile_table) = profile.as_table() else {
        return true;
    };
    let Some(dev) = profile_table.get("dev") else {
        return false;
    };
    let Some(dev_table) = dev.as_table() else {
        return true;
    };
    if let Some(packages) = dev_table.get("package") {
        let Some(packages_table) = packages.as_table() else {
            return true;
        };
        if packages_table.values().any(|package| !package.is_table()) {
            return true;
        }
    }
    false
}

/// Whether one manifest or cargo config chooses `key` for the `dev` profile, for
/// every package or for the `"*"` dependency override.
fn dev_profile_sets(document: &toml::Table, key: &str) -> bool {
    let Some(dev) = document
        .get("profile")
        .and_then(|profile| profile.get("dev"))
    else {
        return false;
    };
    dev.get(key).is_some()
        || dev
            .get("package")
            .and_then(|packages| packages.get("*"))
            .and_then(|all| all.get(key))
            .is_some()
}

/// Where cargo keeps its user-wide config: `$CARGO_HOME`, else `~/.cargo`,
/// resolved the way cargo itself resolves it. `None` when the environment names
/// neither, which is no location to read.
fn cargo_home() -> Option<PathBuf> {
    if let Some(home) = env_path("CARGO_HOME") {
        return Some(home);
    }
    #[cfg(windows)]
    let home = env_path("USERPROFILE").or_else(|| env_path("HOME"));
    #[cfg(not(windows))]
    let home = env_path("HOME").or_else(|| env_path("USERPROFILE"));
    home.map(|home| home.join(".cargo"))
}

/// Resolve a Cargo home path against `cwd` when it is relative, matching how
/// Cargo resolves `$CARGO_HOME` when spawned with `cwd`.
fn resolve_cargo_home_for(home: Option<PathBuf>, cwd: &Path) -> Option<PathBuf> {
    home.map(|home| {
        if home.is_relative() {
            cwd.join(home)
        } else {
            home
        }
    })
}

/// [`cargo_home`] resolved against `cwd` when `$CARGO_HOME` is relative,
/// matching how Cargo resolves it when spawned with `cwd`.
fn cargo_home_for(cwd: &Path) -> Option<PathBuf> {
    resolve_cargo_home_for(cargo_home(), cwd)
}

/// One environment variable read as a directory, treating an empty value as the
/// absence it means.
fn env_path(variable: &str) -> Option<PathBuf> {
    std::env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Whether one cargo config changes inputs or execution behavior that direct
/// reuse cannot reproduce.
///
/// A file that is not there redirects nothing — nor does a location where cargo
/// could not keep one, such as a `.cargo` that is a file rather than a directory.
/// Whether a cargo config or variable that applies to this build sets the
/// runtime environment (`[env]`) or a runner (`target.<..>.runner`), or
/// includes another config that may.
///
/// Only `cargo run` applies those to the process it starts, so a host such a
/// config shapes is started through cargo rather than executed directly. A
/// config file that exists and cannot be read or parsed counts as shaping it.
pub(crate) fn cargo_config_shapes_runtime(rule_pkg_dir: &Path, repo_root: &Path) -> bool {
    std::env::vars_os().any(|(name, _)| {
        name.to_str()
            .is_some_and(|name| name.starts_with("CARGO_TARGET_") && name.ends_with("_RUNNER"))
    }) || cargo_config_files(rule_pkg_dir, repo_root, cargo_home_for(repo_root))
        .iter()
        .any(|path| cargo_config_sets_runtime(path))
}

fn cargo_config_sets_runtime(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
        Ok(metadata) if !metadata.is_file() => return true,
        Ok(_) => {}
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return true;
    };
    let Ok(config) = toml::from_str::<toml::Value>(&text) else {
        return true;
    };
    // An included file may set either; its content is not followed here.
    config.get("env").is_some()
        || config.get("include").is_some()
        || config
            .get("target")
            .and_then(toml::Value::as_table)
            .is_some_and(|targets| {
                targets
                    .values()
                    .any(|target| target.get("runner").is_some())
            })
}

// ---------------------------------------------------------------------------
// Stat-validated toolchain probe memo (`rustc -vV` + `cargo -V`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolchainMemoOutcome {
    Hit,
    MissProbed,
    Bypassed(&'static str),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ToolchainMemoStore {
    schema: String,
    polint_version: String,
    entries: Vec<ToolchainMemoEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ToolchainMemoEntry {
    key_digest: String,
    state_digest: String,
    rustc: String,
    cargo: String,
    rustup_toolchain: Option<String>,
}

/// Complete environment snapshot controlling how `rustc` and `cargo` resolve
/// when invoked from `invocation_cwd`.
#[derive(Debug, Clone)]
struct ToolchainResolutionEnv {
    invocation_cwd: PathBuf,
    rule_pkg_dir: Option<PathBuf>,
    polint_cargo: Option<String>,
    cargo_env: Option<String>,
    rustc_env: Option<String>,
    cargo_build_rustc: Option<String>,
    rustc_wrapper: Option<String>,
    cargo_build_rustc_wrapper: Option<String>,
    rustc_workspace_wrapper: Option<String>,
    cargo_build_rustc_workspace_wrapper: Option<String>,
    path_env: Option<String>,
    pathext_env: Option<String>,
    polint_rules_toolchain: Option<String>,
    rustup_toolchain: Option<String>,
    rustup_home: Option<String>,
    cargo_home: Option<String>,
    home: Option<String>,
    userprofile: Option<String>,
    unmodeled_rustup_override: bool,
    non_utf8_input: bool,
}

impl ToolchainResolutionEnv {
    fn from_process(invocation_cwd: &Path, rule_pkg_dir: Option<&Path>) -> Self {
        let mut non_utf8_input = false;
        let mut read_var = |name: &str| -> Option<String> {
            match std::env::var_os(name) {
                None => None,
                Some(value) => match value.into_string() {
                    Ok(text) => Some(text),
                    Err(_) => {
                        non_utf8_input = true;
                        None
                    }
                },
            }
        };
        let polint_cargo = read_var("POLINT_CARGO");
        let cargo_env = read_var("CARGO");
        let rustc_env = read_var("RUSTC");
        let cargo_build_rustc = read_var("CARGO_BUILD_RUSTC");
        let rustc_wrapper = read_var("RUSTC_WRAPPER");
        let cargo_build_rustc_wrapper = read_var("CARGO_BUILD_RUSTC_WRAPPER");
        let rustc_workspace_wrapper = read_var("RUSTC_WORKSPACE_WRAPPER");
        let cargo_build_rustc_workspace_wrapper = read_var("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER");
        let path_env = read_var("PATH");
        let pathext_env = read_var("PATHEXT");
        let polint_rules_toolchain = read_var("POLINT_RULES_TOOLCHAIN");
        let rustup_toolchain = read_var("RUSTUP_TOOLCHAIN");
        let rustup_home = read_var("RUSTUP_HOME");
        let cargo_home = read_var("CARGO_HOME");
        let home = read_var("HOME");
        let userprofile = read_var("USERPROFILE");

        let unmodeled_rustup_override = std::env::vars_os().any(|(name, value)| {
            let Some(name) = name.to_str() else {
                return false;
            };
            name.starts_with("RUSTUP_")
                && !value.is_empty()
                && !matches!(
                    name,
                    "RUSTUP_HOME"
                        | "RUSTUP_TOOLCHAIN"
                        | "RUSTUP_TOOLCHAIN_SOURCE"
                        | "RUSTUP_RECURSION_COUNT"
                        | "RUSTUP_TERM_COLOR"
                        | "RUSTUP_MAX_RETRIES"
                        | "RUSTUP_IO_THREADS"
                        | "RUSTUP_CONCURRENT_DOWNLOADS"
                        | "RUSTUP_UNPACK_RAM"
                        | "RUSTUP_PERMIT_COPY_RENAME"
                )
        });

        Self {
            invocation_cwd: invocation_cwd.to_path_buf(),
            rule_pkg_dir: rule_pkg_dir.map(Path::to_path_buf),
            polint_cargo,
            cargo_env,
            rustc_env,
            cargo_build_rustc,
            rustc_wrapper,
            cargo_build_rustc_wrapper,
            rustc_workspace_wrapper,
            cargo_build_rustc_workspace_wrapper,
            path_env,
            pathext_env,
            polint_rules_toolchain,
            rustup_toolchain,
            rustup_home,
            cargo_home,
            home,
            userprofile,
            unmodeled_rustup_override,
            non_utf8_input,
        }
    }

    fn effective_cargo(&self) -> &str {
        self.polint_cargo
            .as_deref()
            .filter(|value| !value.is_empty())
            .or_else(|| self.cargo_env.as_deref().filter(|value| !value.is_empty()))
            .unwrap_or("cargo")
    }

    fn effective_rustup_toolchain(&self) -> Option<&str> {
        self.polint_rules_toolchain
            .as_deref()
            .filter(|value| !value.is_empty())
            .or_else(|| {
                self.rustup_toolchain
                    .as_deref()
                    .filter(|value| !value.is_empty())
            })
    }

    fn resolved_home(&self) -> Option<PathBuf> {
        #[cfg(windows)]
        let raw = self
            .userprofile
            .as_deref()
            .filter(|value| !value.is_empty());
        #[cfg(not(windows))]
        let raw = self.home.as_deref().filter(|value| !value.is_empty());
        raw.map(PathBuf::from)
    }

    fn resolved_cargo_home(&self, canonical_cwd: &Path) -> Option<PathBuf> {
        let base = self
            .cargo_home
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.resolved_home().map(|home| home.join(".cargo")))?;
        Some(if base.is_relative() {
            canonical_cwd.join(base)
        } else {
            base
        })
    }

    fn resolved_rustup_home(&self, canonical_cwd: &Path) -> Option<PathBuf> {
        let base = self
            .rustup_home
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.resolved_home().map(|home| home.join(".rustup")))?;
        Some(if base.is_relative() {
            canonical_cwd.join(base)
        } else {
            base
        })
    }

    fn env_lookup(&self, name: &str) -> Option<String> {
        match name {
            "RUSTC" => self.rustc_env.clone(),
            "CARGO_BUILD_RUSTC" => self.cargo_build_rustc.clone(),
            "RUSTC_WRAPPER" => self.rustc_wrapper.clone(),
            "CARGO_BUILD_RUSTC_WRAPPER" => self.cargo_build_rustc_wrapper.clone(),
            "RUSTC_WORKSPACE_WRAPPER" => self.rustc_workspace_wrapper.clone(),
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER" => {
                self.cargo_build_rustc_workspace_wrapper.clone()
            }
            _ => None,
        }
    }
}

/// Resolve the active `rustc -vV` and `cargo -V` identity for a rule-host build
/// in `invocation_cwd`, using a stat-validated memo stored under `memo_dir`
/// whenever the entire toolchain resolution chain can be independently proved
/// stable.
pub(crate) fn resolve_toolchain(
    invocation_cwd: &Path,
    rule_pkg_dir: Option<&Path>,
    memo_dir: &Path,
) -> Option<ToolchainIdentity> {
    let env = ToolchainResolutionEnv::from_process(invocation_cwd, rule_pkg_dir);
    let memo_path = memo_dir.join(TOOLCHAIN_MEMO_FILE_NAME);
    let (identity, outcome) =
        resolve_toolchain_with_probe(&env, &memo_path, |rustc, cargo, tc| {
            probe_toolchain_processes(invocation_cwd, rustc, cargo, tc)
        })?;
    match outcome {
        ToolchainMemoOutcome::Hit => {
            tracing::debug!(
                target: "polint::rules",
                status = "hit",
                "rule-host toolchain memo hit"
            );
        }
        ToolchainMemoOutcome::MissProbed => {
            tracing::debug!(
                target: "polint::rules",
                status = "miss",
                "rule-host toolchain probed and memoized"
            );
        }
        ToolchainMemoOutcome::Bypassed(reason) => {
            tracing::debug!(
                target: "polint::rules",
                status = "bypass",
                reason = reason,
                "rule-host toolchain memo bypassed"
            );
        }
    }
    Some(identity)
}

fn probe_toolchain_processes(
    invocation_cwd: &Path,
    rustc_program: &str,
    cargo_program: &str,
    rustup_toolchain: Option<&str>,
) -> Option<ToolchainIdentity> {
    let start = |program: &str, argument: &str| {
        let mut command = std::process::Command::new(program);
        command
            .current_dir(invocation_cwd)
            .arg(argument)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        if let Some(toolchain) = rustup_toolchain {
            command.env("RUSTUP_TOOLCHAIN", toolchain);
        }
        command.spawn().ok()
    };
    let rustc = start(rustc_program, "-vV")?;
    let cargo = start(cargo_program, "-V")?;
    let rustc = rustc.wait_with_output().ok()?;
    let cargo = cargo.wait_with_output().ok()?;
    if !rustc.status.success() || !cargo.status.success() {
        return None;
    }
    Some(ToolchainIdentity {
        rustc: String::from_utf8(rustc.stdout).ok()?,
        cargo: String::from_utf8(cargo.stdout).ok()?,
        rustup_toolchain: rustup_toolchain.map(str::to_string),
    })
}

fn resolve_toolchain_with_probe<F>(
    env: &ToolchainResolutionEnv,
    memo_path: &Path,
    probe: F,
) -> Option<(ToolchainIdentity, ToolchainMemoOutcome)>
where
    F: FnOnce(&str, &str, Option<&str>) -> Option<ToolchainIdentity>,
{
    let fallback_rustc = env
        .rustc_env
        .as_deref()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            env.cargo_build_rustc
                .as_deref()
                .filter(|value| !value.is_empty())
        })
        .unwrap_or("rustc")
        .to_string();
    let fallback_cargo = env.effective_cargo().to_string();
    let effective_tc = env.effective_rustup_toolchain().map(str::to_string);

    match evaluate_toolchain_memo_validation(env) {
        Err((reason, resolved_rustc)) => {
            let config_rustc = resolved_rustc.or_else(|| fallback_rustc_from_cargo_configs(env));
            let rustc = config_rustc.as_deref().unwrap_or(&fallback_rustc);
            let identity = probe(rustc, &fallback_cargo, effective_tc.as_deref())?;
            Some((identity, ToolchainMemoOutcome::Bypassed(reason)))
        }
        Ok(validation) => {
            if let Some(cached) =
                lookup_toolchain_memo(memo_path, &validation.key_digest, &validation.state_digest)
            {
                return Some((cached, ToolchainMemoOutcome::Hit));
            }
            let identity = probe(
                &validation.rustc_program,
                &validation.cargo_program,
                effective_tc.as_deref(),
            )?;
            // Re-validate after probing so a concurrent update or auto-install
            // during the probe never stores a mismatched state digest.
            if let Ok(after) = evaluate_toolchain_memo_validation(env)
                && after.key_digest == validation.key_digest
                && after.state_digest == validation.state_digest
            {
                record_toolchain_memo(memo_path, &after.key_digest, &after.state_digest, &identity);
            }
            Some((identity, ToolchainMemoOutcome::MissProbed))
        }
    }
}

struct ToolchainMemoValidation {
    key_digest: String,
    state_digest: String,
    rustc_program: String,
    cargo_program: String,
}

fn evaluate_toolchain_memo_validation(
    env: &ToolchainResolutionEnv,
) -> Result<ToolchainMemoValidation, (&'static str, Option<String>)> {
    if env.non_utf8_input {
        return Err(("non_utf8_env", None));
    }
    if env.unmodeled_rustup_override {
        return Err(("unmodeled_rustup_env", None));
    }
    let canonical_cwd =
        std::fs::canonicalize(&env.invocation_cwd).map_err(|_| ("canonical_cwd", None))?;
    let effective_cargo_home = env.resolved_cargo_home(&canonical_cwd);
    let effective_rustup_home = env.resolved_rustup_home(&canonical_cwd);

    // Load Cargo configs applicable to this invocation and validate no
    // unreadable/malformed/include configs or compiler/workspace wrappers.
    let config_files = match &env.rule_pkg_dir {
        Some(pkg_dir) => cargo_config_files(pkg_dir, &canonical_cwd, effective_cargo_home.clone()),
        None => cargo_config_files_in_dirs(
            canonical_cwd.ancestors().map(|dir| dir.join(".cargo")),
            effective_cargo_home.clone(),
        ),
    };
    let mut config_tables = Vec::new();
    let mut config_table_paths = Vec::new();
    let mut config_observations = Vec::with_capacity(config_files.len());
    for path in &config_files {
        let Some(entry) = read_config_file_with_digest(path) else {
            return Err(("cargo_config_unreadable", None));
        };
        match entry {
            Some((table, digest)) => {
                if table.contains_key("include") {
                    return Err(("cargo_config_include", None));
                }
                let stat = stat_regular_file(path).ok_or(("cargo_config_stat", None))?;
                config_tables.push(table);
                config_table_paths.push(path.clone());
                config_observations.push((path.clone(), Some((stat, digest))));
            }
            None => config_observations.push((path.clone(), None)),
        }
    }

    let build_tools = resolve_cargo_build_tools(&config_tables, &config_table_paths, &|name| {
        env.env_lookup(name)
    })
    .ok_or(("cargo_build_tools_malformed", None))?;
    let resolved_rustc_fallback = {
        let candidate = build_tools.rustc.as_str();
        if has_path_separator(candidate) && Path::new(candidate).is_relative() {
            build_tools
                .rustc_config_base
                .as_deref()
                .unwrap_or(&canonical_cwd)
                .join(candidate)
                .to_string_lossy()
                .into_owned()
        } else {
            candidate.to_string()
        }
    };
    let fail = |reason: &'static str| (reason, Some(resolved_rustc_fallback.clone()));
    if build_tools.rustc_wrapper.is_some() || build_tools.rustc_workspace_wrapper.is_some() {
        return Err(fail("compiler_wrapper"));
    }

    let cargo_program = env.effective_cargo().to_string();
    let rustc_program = build_tools.rustc.clone();

    #[cfg(windows)]
    if windows_bare_program_lookup_ambiguous(&cargo_program, &canonical_cwd)
        || windows_bare_program_lookup_ambiguous(&rustc_program, &canonical_cwd)
    {
        return Err(fail("windows_search_path_ambiguous"));
    }

    let located_cargo = locate_executable(
        &cargo_program,
        &canonical_cwd,
        None,
        env.path_env.as_deref(),
        env.pathext_env.as_deref(),
    )
    .ok_or_else(|| fail("cargo_not_located"))?;
    let located_rustc = locate_executable(
        &rustc_program,
        &canonical_cwd,
        build_tools.rustc_config_base.as_deref(),
        env.path_env.as_deref(),
        env.pathext_env.as_deref(),
    )
    .ok_or_else(|| fail("rustc_not_located"))?;

    let cargo_chain = inspect_executable_chain(&located_cargo).map_err(&fail)?;
    let rustc_chain = inspect_executable_chain(&located_rustc).map_err(&fail)?;

    let canonical_cargo_home = effective_cargo_home
        .as_ref()
        .and_then(|path| std::fs::canonicalize(path).ok());
    let canonical_rustup_home = effective_rustup_home
        .as_ref()
        .and_then(|path| std::fs::canonicalize(path).ok());

    let cargo_is_proxy = is_rustup_proxy(
        &located_cargo,
        &cargo_chain,
        canonical_cargo_home.as_deref(),
        canonical_rustup_home.as_deref(),
    );
    let rustc_is_proxy = is_rustup_proxy(
        &located_rustc,
        &rustc_chain,
        canonical_cargo_home.as_deref(),
        canonical_rustup_home.as_deref(),
    );

    let mut key = Sha256::new();
    hash_kv(&mut key, "schema", TOOLCHAIN_MEMO_SCHEMA);
    hash_kv(&mut key, "polint", env!("CARGO_PKG_VERSION"));
    hash_kv(&mut key, "cwd", &canonical_cwd.to_string_lossy());
    hash_kv(&mut key, "cargo_program", &cargo_program);
    hash_kv(&mut key, "rustc_program", &rustc_program);
    hash_opt_kv(&mut key, "polint_cargo", env.polint_cargo.as_deref());
    hash_opt_kv(&mut key, "cargo_env", env.cargo_env.as_deref());
    hash_opt_kv(&mut key, "rustc_env", env.rustc_env.as_deref());
    hash_opt_kv(
        &mut key,
        "cargo_build_rustc",
        env.cargo_build_rustc.as_deref(),
    );
    hash_opt_kv(&mut key, "path", env.path_env.as_deref());
    hash_opt_kv(&mut key, "pathext", env.pathext_env.as_deref());
    hash_opt_kv(
        &mut key,
        "effective_rustup_toolchain",
        env.effective_rustup_toolchain(),
    );
    hash_opt_kv(&mut key, "rustup_home", env.rustup_home.as_deref());
    hash_opt_kv(&mut key, "cargo_home", env.cargo_home.as_deref());
    hash_opt_kv(&mut key, "home", env.home.as_deref());
    hash_opt_kv(&mut key, "userprofile", env.userprofile.as_deref());

    let mut state = Sha256::new();
    hash_kv(&mut state, "schema", TOOLCHAIN_MEMO_SCHEMA);
    for (path, observed) in &config_observations {
        hash_kv(&mut state, "cargo_config_path", &path.to_string_lossy());
        match observed {
            Some((stat, digest)) => {
                hash_kv(&mut state, "cargo_config_stat", &stat.encode());
                hash_kv(&mut state, "cargo_config_sha256", digest);
            }
            None => hash_kv(&mut state, "cargo_config_state", ABSENT),
        }
    }

    hash_executable_chain(&mut state, "cargo", &located_cargo, &cargo_chain);
    hash_executable_chain(&mut state, "rustc", &located_rustc, &rustc_chain);

    if cargo_is_proxy || rustc_is_proxy {
        let rustup_home = effective_rustup_home
            .as_deref()
            .ok_or_else(|| fail("rustup_home_unresolved"))?;
        validate_rustup_proxy_resolution(
            &canonical_cwd,
            rustup_home,
            env.effective_rustup_toolchain(),
            cargo_is_proxy,
            rustc_is_proxy,
            &mut state,
        )
        .map_err(&fail)?;
    }

    // Even when a binary is invoked directly (for example Cargo setting `CARGO`
    // to `<rustup_home>/toolchains/<tc>/bin/cargo`), fold its owning toolchain
    // manifests and update hash when it resides under `rustup_home/toolchains`.
    if let Some(rustup_home) = canonical_rustup_home.as_deref() {
        for (label, chain) in [
            ("cargo_direct_tc", &cargo_chain),
            ("rustc_direct_tc", &rustc_chain),
        ] {
            if let Some((tc_name, tc_dir)) =
                toolchain_dir_from_binary(&chain.canonical_path, rustup_home)
            {
                fold_toolchain_manifests_and_update_hash(
                    &mut state,
                    label,
                    rustup_home,
                    Some(&tc_name),
                    &tc_dir,
                )
                .map_err(&fail)?;
            }
        }
    }

    Ok(ToolchainMemoValidation {
        key_digest: hex(&key.finalize()),
        state_digest: hex(&state.finalize()),
        rustc_program: located_rustc.to_string_lossy().into_owned(),
        cargo_program: located_cargo.to_string_lossy().into_owned(),
    })
}

fn validate_rustup_proxy_resolution(
    canonical_cwd: &Path,
    rustup_home: &Path,
    env_toolchain: Option<&str>,
    cargo_is_proxy: bool,
    rustc_is_proxy: bool,
    state: &mut Sha256,
) -> Result<(), &'static str> {
    let canonical_rustup_home =
        std::fs::canonicalize(rustup_home).map_err(|_| "rustup_home_missing")?;
    hash_kv(
        state,
        "rustup_home_canonical",
        &canonical_rustup_home.to_string_lossy(),
    );

    // 1. Track rustup settings.toml presence, stat, and content digest.
    let settings_path = canonical_rustup_home.join("settings.toml");
    let settings_table = match read_optional_file_stat_and_bytes(&settings_path)? {
        Some((stat, bytes)) => {
            hash_kv(state, "rustup_settings_stat", &stat.encode());
            hash_kv(state, "rustup_settings_sha256", &sha256_hex(&bytes));
            let text = std::str::from_utf8(&bytes).map_err(|_| "rustup_settings_utf8")?;
            let table = text
                .parse::<toml::Table>()
                .map_err(|_| "rustup_settings_parse")?;
            Some(table)
        }
        None => {
            hash_kv(state, "rustup_settings", ABSENT);
            None
        }
    };

    // 2. Parse directory overrides from settings.toml so we can resolve
    //    overrides and `rust-toolchain*` files in one upward directory walk.
    let overrides = match &settings_table {
        Some(table) => parse_rustup_overrides(table)?,
        None => Vec::new(),
    };

    // 3. Single upward walk from `canonical_cwd` to filesystem root: at each
    //    directory level, rustup checks directory overrides first, then
    //    `rust-toolchain.toml` / `rust-toolchain` at that same level (closest
    //    directory wins). Always probe every ancestor's toolchain-file presence
    //    so adding a closer file invalidates the memo state.
    let mut dir_selector: Option<RustupToolchainSelector> = None;
    for ancestor in canonical_cwd.ancestors() {
        let toml_path = ancestor.join("rust-toolchain.toml");
        let plain_path = ancestor.join("rust-toolchain");
        let toml_exists = path_exists_checked(&toml_path)?;
        let plain_exists = path_exists_checked(&plain_path)?;
        hash_kv(
            state,
            "ancestor_toolchain_probe",
            &format!(
                "{}|toml={}|plain={}",
                ancestor.to_string_lossy(),
                u8::from(toml_exists),
                u8::from(plain_exists),
            ),
        );
        if toml_exists && plain_exists {
            return Err("ambiguous_rust_toolchain_files");
        }
        if dir_selector.is_none() {
            if let Some((_, tc)) = overrides.iter().find(|(path, _)| path == ancestor) {
                hash_kv(state, "rustup_override_dir", &ancestor.to_string_lossy());
                hash_kv(state, "rustup_override_tc", tc);
                dir_selector = Some(if has_path_separator(tc) {
                    RustupToolchainSelector::Path(PathBuf::from(tc))
                } else {
                    RustupToolchainSelector::Channel(tc.clone())
                });
            } else if toml_exists || plain_exists {
                let chosen = if toml_exists { &toml_path } else { &plain_path };
                let (stat, bytes) = read_optional_file_stat_and_bytes(chosen)?
                    .ok_or("rust_toolchain_file_disappeared")?;
                hash_kv(state, "rust_toolchain_file", &chosen.to_string_lossy());
                hash_kv(state, "rust_toolchain_file_stat", &stat.encode());
                hash_kv(state, "rust_toolchain_file_sha256", &sha256_hex(&bytes));
                let text = std::str::from_utf8(&bytes).map_err(|_| "rust_toolchain_file_utf8")?;
                dir_selector = Some(parse_rust_toolchain_file(
                    text,
                    chosen.parent().unwrap_or(ancestor),
                    toml_exists,
                )?);
            }
        }
    }

    let default_toolchain = settings_table
        .as_ref()
        .and_then(|table| table.get("default_toolchain"))
        .map(|value| {
            value
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .ok_or("rustup_default_toolchain_malformed")
        })
        .transpose()?;
    let default_host_triple = settings_table
        .as_ref()
        .and_then(|table| table.get("default_host_triple"))
        .map(|value| {
            value
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .ok_or("rustup_default_host_malformed")
        })
        .transpose()?;

    // Rustup precedence: env > closest directory (override then rust-toolchain*) > default.
    let selector = if let Some(tc) = env_toolchain {
        if has_path_separator(tc) {
            RustupToolchainSelector::Path(resolve_against_cwd(canonical_cwd, Path::new(tc)))
        } else {
            RustupToolchainSelector::Channel(tc.to_string())
        }
    } else if let Some(tc) = dir_selector {
        tc
    } else if let Some(tc) = default_toolchain {
        if has_path_separator(&tc) {
            RustupToolchainSelector::Path(PathBuf::from(tc))
        } else {
            RustupToolchainSelector::Channel(tc)
        }
    } else {
        return Err("no_rustup_toolchain_selected");
    };

    let (resolved_name, raw_tc_dir) = match selector {
        RustupToolchainSelector::Path(path) => {
            hash_kv(state, "rustup_selector_path", &path.to_string_lossy());
            (None, path)
        }
        RustupToolchainSelector::Channel(channel) => {
            hash_kv(state, "rustup_selector_channel", &channel);
            let toolchains_dir = canonical_rustup_home.join("toolchains");
            let exact = toolchains_dir.join(&channel);
            if path_exists_checked(&exact)? {
                (Some(channel), exact)
            } else if let Some(host) = default_host_triple.as_deref() {
                let candidate_name = format!("{channel}-{host}");
                let candidate = toolchains_dir.join(&candidate_name);
                if path_exists_checked(&candidate)? {
                    (Some(candidate_name), candidate)
                } else {
                    return Err("rustup_toolchain_not_installed");
                }
            } else {
                let prefix = format!("{channel}-");
                let mut matches = Vec::new();
                let entries =
                    std::fs::read_dir(&toolchains_dir).map_err(|_| "rustup_toolchains_read")?;
                for entry in entries {
                    let entry = entry.map_err(|_| "rustup_toolchains_entry")?;
                    let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                        continue;
                    };
                    if name.starts_with(&prefix) {
                        matches.push(name);
                    }
                }
                matches.sort();
                hash_kv(state, "rustup_channel_matches", &matches.join(","));
                if matches.len() != 1 {
                    return Err("rustup_toolchain_ambiguous_or_missing");
                }
                let matched = matches.remove(0);
                let dir = toolchains_dir.join(&matched);
                (Some(matched), dir)
            }
        }
    };

    // Track symlink chain to toolchain dir (handles linked toolchains!).
    let canonical_tc_dir = inspect_dir_chain(&raw_tc_dir, state)?;
    fold_toolchain_manifests_and_update_hash(
        state,
        "rustup_selected_tc",
        &canonical_rustup_home,
        resolved_name.as_deref(),
        &canonical_tc_dir,
    )?;

    // Validate the REAL executables behind the rustup proxies!
    let exe_suffix = std::env::consts::EXE_SUFFIX;
    if rustc_is_proxy {
        let real_rustc = canonical_tc_dir
            .join("bin")
            .join(format!("rustc{exe_suffix}"));
        let real_chain = inspect_executable_chain(&real_rustc)?;
        hash_executable_chain(state, "real_rustc", &real_rustc, &real_chain);
    }
    if cargo_is_proxy {
        let real_cargo = canonical_tc_dir
            .join("bin")
            .join(format!("cargo{exe_suffix}"));
        let real_chain = inspect_executable_chain(&real_cargo)?;
        hash_executable_chain(state, "real_cargo", &real_cargo, &real_chain);
    }

    Ok(())
}

enum RustupToolchainSelector {
    Channel(String),
    Path(PathBuf),
}

fn parse_rust_toolchain_file(
    text: &str,
    base_dir: &Path,
    require_toml: bool,
) -> Result<RustupToolchainSelector, &'static str> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("rust_toolchain_empty");
    }
    if require_toml || trimmed.starts_with('[') || trimmed.contains('=') {
        let table = trimmed
            .parse::<toml::Table>()
            .map_err(|_| "rust_toolchain_toml_parse")?;
        let tc = table
            .get("toolchain")
            .and_then(toml::Value::as_table)
            .ok_or("rust_toolchain_missing_table")?;
        let channel = tc.get("channel");
        let path = tc.get("path");
        match (channel, path) {
            (Some(ch), None) => {
                let value = ch
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("rust_toolchain_bad_channel")?;
                Ok(RustupToolchainSelector::Channel(value.to_string()))
            }
            (None, Some(p)) => {
                let value = p
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("rust_toolchain_bad_path")?;
                Ok(RustupToolchainSelector::Path(resolve_against_cwd(
                    base_dir,
                    Path::new(value),
                )))
            }
            _ => Err("rust_toolchain_invalid_selector"),
        }
    } else {
        if trimmed.lines().count() != 1 {
            return Err("rust_toolchain_multiline");
        }
        Ok(RustupToolchainSelector::Channel(trimmed.to_string()))
    }
}

fn parse_rustup_overrides(settings: &toml::Table) -> Result<Vec<(PathBuf, String)>, &'static str> {
    let Some(overrides_val) = settings.get("overrides") else {
        return Ok(Vec::new());
    };
    let overrides = overrides_val
        .as_table()
        .ok_or("rustup_overrides_not_table")?;
    let mut normalized = Vec::with_capacity(overrides.len());
    for (raw_path, value) in overrides {
        let tc = value
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("rustup_override_malformed")?;
        let path = PathBuf::from(raw_path);
        let canonical = std::fs::canonicalize(&path).unwrap_or(path);
        normalized.push((canonical, tc.to_string()));
    }
    Ok(normalized)
}

/// Best-effort Cargo config `[build].rustc` lookup used when toolchain memo
/// validation bypasses before reading Cargo configs (for example due to an
/// unmodeled `RUSTUP_*` env var).
fn fallback_rustc_from_cargo_configs(env: &ToolchainResolutionEnv) -> Option<String> {
    if env
        .rustc_env
        .as_deref()
        .is_some_and(|value| !value.is_empty())
        || env
            .cargo_build_rustc
            .as_deref()
            .is_some_and(|value| !value.is_empty())
    {
        return None;
    }
    let canonical_cwd = std::fs::canonicalize(&env.invocation_cwd).ok()?;
    let effective_cargo_home = env.resolved_cargo_home(&canonical_cwd);
    let config_files = match &env.rule_pkg_dir {
        Some(pkg_dir) => cargo_config_files(pkg_dir, &canonical_cwd, effective_cargo_home),
        None => cargo_config_files_in_dirs(
            canonical_cwd.ancestors().map(|dir| dir.join(".cargo")),
            effective_cargo_home,
        ),
    };
    let mut tables = Vec::new();
    let mut paths = Vec::new();
    for path in &config_files {
        if let Some(Some((table, _))) = read_config_file_with_digest(path) {
            if table.contains_key("include") {
                return None;
            }
            tables.push(table);
            paths.push(path.clone());
        }
    }
    let tools = resolve_cargo_build_tools(&tables, &paths, &|name| env.env_lookup(name))?;
    let candidate = tools.rustc.as_str();
    if candidate == "rustc" {
        return None;
    }
    if has_path_separator(candidate) && Path::new(candidate).is_relative() {
        Some(
            tools
                .rustc_config_base
                .as_deref()
                .unwrap_or(&canonical_cwd)
                .join(candidate)
                .to_string_lossy()
                .into_owned(),
        )
    } else {
        Some(candidate.to_string())
    }
}

/// On Windows, `std::process::Command::new("cargo")` resolves bare executable
/// names using `CreateProcessW` / `SearchPathW`, which checks the current
/// executable's directory, Windows system directories, and potentially the
/// current working directory before `PATH`. Bypass the memo whenever a bare
/// program name could be shadowed in any of those directories.
#[cfg(windows)]
fn windows_bare_program_lookup_ambiguous(program: &str, canonical_cwd: &Path) -> bool {
    if program.is_empty() || has_path_separator(program) {
        return false;
    }
    let mut search_dirs = vec![canonical_cwd.to_path_buf()];
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        search_dirs.push(parent.to_path_buf());
    }
    if let Some(sys_root) = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("WINDIR")) {
        let root = PathBuf::from(sys_root);
        search_dirs.push(root.join("System32"));
        search_dirs.push(root);
    }
    for dir in search_dirs {
        for suffix in ["", ".exe", ".com", ".bat", ".cmd"] {
            if dir.join(format!("{program}{suffix}")).is_file() {
                return true;
            }
        }
    }
    false
}

fn fold_toolchain_manifests_and_update_hash(
    state: &mut Sha256,
    label: &str,
    canonical_rustup_home: &Path,
    resolved_name: Option<&str>,
    canonical_tc_dir: &Path,
) -> Result<(), &'static str> {
    if let Some(name) = resolved_name {
        let update_hash_path = canonical_rustup_home.join("update-hashes").join(name);
        fold_optional_file(state, &format!("{label}_update_hash"), &update_hash_path)?;
    }
    let rustlib = canonical_tc_dir.join("lib").join("rustlib");
    for file_name in [
        "multirust-config.toml",
        "components",
        "rust-installer-version",
        "manifest-rustc",
        "manifest-cargo",
    ] {
        fold_optional_file(
            state,
            &format!("{label}_manifest_{file_name}"),
            &rustlib.join(file_name),
        )?;
    }
    Ok(())
}

fn fold_optional_file(state: &mut Sha256, key: &str, path: &Path) -> Result<(), &'static str> {
    match read_optional_file_stat_and_bytes(path)? {
        Some((stat, bytes)) => {
            hash_kv(state, &format!("{key}_stat"), &stat.encode());
            hash_kv(state, &format!("{key}_sha256"), &sha256_hex(&bytes));
        }
        None => hash_kv(state, key, ABSENT),
    }
    Ok(())
}

fn toolchain_dir_from_binary(
    canonical_binary: &Path,
    canonical_rustup_home: &Path,
) -> Option<(String, PathBuf)> {
    let toolchains = canonical_rustup_home.join("toolchains");
    let relative = canonical_binary.strip_prefix(&toolchains).ok()?;
    let mut components = relative.components();
    let tc_name = components.next()?.as_os_str().to_str()?.to_string();
    let tc_dir = toolchains.join(&tc_name);
    tc_dir.is_dir().then_some((tc_name, tc_dir))
}

fn inspect_dir_chain(path: &Path, state: &mut Sha256) -> Result<PathBuf, &'static str> {
    let mut current = path.to_path_buf();
    for hop in 0..=MAX_SYMLINK_HOPS {
        let meta = std::fs::symlink_metadata(&current).map_err(|_| "toolchain_dir_stat")?;
        let hop_stat = FileStatIdentity::from_lstat(&meta, &current)?;
        hash_kv(
            state,
            &format!("tc_dir_hop_{hop}_path"),
            &current.to_string_lossy(),
        );
        hash_kv(state, &format!("tc_dir_hop_{hop}_stat"), &hop_stat.encode());
        if meta.file_type().is_symlink() {
            if hop == MAX_SYMLINK_HOPS {
                return Err("toolchain_dir_symlink_loop");
            }
            let target = std::fs::read_link(&current).map_err(|_| "toolchain_dir_readlink")?;
            hash_kv(
                state,
                &format!("tc_dir_hop_{hop}_target"),
                &target.to_string_lossy(),
            );
            current = if target.is_absolute() {
                target
            } else {
                current.parent().unwrap_or(Path::new("")).join(target)
            };
        } else if meta.is_dir() {
            let canonical = std::fs::canonicalize(&current).map_err(|_| "toolchain_dir_canon")?;
            hash_kv(state, "tc_dir_canonical", &canonical.to_string_lossy());
            return Ok(canonical);
        } else {
            return Err("toolchain_dir_not_dir");
        }
    }
    Err("toolchain_dir_symlink_loop")
}

struct ExecutableChain {
    hops: Vec<(PathBuf, String, Option<PathBuf>)>,
    canonical_path: PathBuf,
    final_stat: FileStatIdentity,
}

fn inspect_executable_chain(located: &Path) -> Result<ExecutableChain, &'static str> {
    let mut current = located.to_path_buf();
    let mut hops = Vec::new();
    for hop in 0..=MAX_SYMLINK_HOPS {
        let meta = std::fs::symlink_metadata(&current).map_err(|_| "exec_stat")?;
        if meta.file_type().is_symlink() {
            if hop == MAX_SYMLINK_HOPS {
                return Err("exec_symlink_loop");
            }
            let hop_stat = FileStatIdentity::from_lstat(&meta, &current)?;
            let target = std::fs::read_link(&current).map_err(|_| "exec_readlink")?;
            hops.push((current.clone(), hop_stat.encode(), Some(target.clone())));
            current = if target.is_absolute() {
                target
            } else {
                current.parent().unwrap_or(Path::new("")).join(target)
            };
        } else if meta.is_file() {
            let canonical = std::fs::canonicalize(&current).map_err(|_| "exec_canonicalize")?;
            if executable_is_script(&canonical)? {
                return Err("script_executable");
            }
            let final_stat = FileStatIdentity::from_regular_file(&meta, &canonical)?;
            hops.push((current, final_stat.encode(), None));
            return Ok(ExecutableChain {
                hops,
                canonical_path: canonical,
                final_stat,
            });
        } else {
            return Err("exec_not_file");
        }
    }
    Err("exec_symlink_loop")
}

fn executable_is_script(path: &Path) -> Result<bool, &'static str> {
    #[cfg(windows)]
    {
        if let Some(ext) = path.extension().and_then(|ext| ext.to_str())
            && matches!(ext.to_ascii_lowercase().as_str(), "bat" | "cmd" | "ps1")
        {
            return Ok(true);
        }
    }
    let mut file = std::fs::File::open(path).map_err(|_| "exec_open")?;
    let mut header = [0_u8; 2];
    let read = file.read(&mut header).map_err(|_| "exec_read_header")?;
    if read >= 2 && header == *b"#!" {
        return Ok(true);
    }
    #[cfg(windows)]
    {
        if read < 2 || header != *b"MZ" {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_rustup_proxy(
    located: &Path,
    chain: &ExecutableChain,
    canonical_cargo_home: Option<&Path>,
    canonical_rustup_home: Option<&Path>,
) -> bool {
    if let Some(rustup_home) = canonical_rustup_home
        && chain
            .canonical_path
            .starts_with(rustup_home.join("toolchains"))
    {
        return false;
    }
    if chain
        .canonical_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("rustup"))
    {
        return true;
    }
    if let Some(cargo_home) = canonical_cargo_home {
        let cargo_bin = cargo_home.join("bin");
        if chain.canonical_path.starts_with(&cargo_bin) {
            return true;
        }
        if let Some(parent) = located.parent()
            && std::fs::canonicalize(parent).ok().as_deref() == Some(cargo_bin.as_path())
        {
            return true;
        }
    }
    let rustup_name = format!("rustup{}", std::env::consts::EXE_SUFFIX);
    for candidate_dir in [chain.canonical_path.parent(), located.parent()]
        .into_iter()
        .flatten()
    {
        let sibling = candidate_dir.join(&rustup_name);
        if let Ok(meta) = std::fs::metadata(&sibling)
            && meta.is_file()
            && let Ok(sibling_stat) = FileStatIdentity::from_regular_file(&meta, &sibling)
            && (sibling_stat.same_inode(&chain.final_stat)
                || sibling_stat.len == chain.final_stat.len)
        {
            return true;
        }
    }
    false
}

fn locate_executable(
    program: &str,
    canonical_cwd: &Path,
    config_base: Option<&Path>,
    path_env: Option<&str>,
    pathext_env: Option<&str>,
) -> Option<PathBuf> {
    if program.is_empty() {
        return None;
    }
    if has_path_separator(program) {
        let path = Path::new(program);
        let candidate = if path.is_absolute() {
            path.to_path_buf()
        } else {
            config_base.unwrap_or(canonical_cwd).join(path)
        };
        return is_executable_file(&candidate).then_some(candidate);
    }
    let path_env = path_env?;
    #[cfg(windows)]
    let extensions: Vec<String> = {
        let raw = pathext_env.unwrap_or(".COM;.EXE;.BAT;.CMD");
        raw.split(';')
            .map(str::trim)
            .filter(|ext| !ext.is_empty())
            .map(str::to_string)
            .collect()
    };
    #[cfg(not(windows))]
    let _ = pathext_env;

    for dir in std::env::split_paths(path_env) {
        let base_dir = if dir.as_os_str().is_empty() {
            canonical_cwd.to_path_buf()
        } else if dir.is_relative() {
            canonical_cwd.join(dir)
        } else {
            dir
        };
        let direct = base_dir.join(program);
        if is_executable_file(&direct) {
            return Some(direct);
        }
        #[cfg(windows)]
        {
            if Path::new(program).extension().is_none() {
                for ext in &extensions {
                    let with_ext = base_dir.join(format!("{program}{ext}"));
                    if is_executable_file(&with_ext) {
                        return Some(with_ext);
                    }
                }
            }
        }
    }
    None
}

fn has_path_separator(value: &str) -> bool {
    value.contains('/') || (cfg!(windows) && value.contains('\\'))
}

fn resolve_against_cwd(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        resolved_lexically(base, path)
    }
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStatIdentity {
    dev_or_vol: u64,
    ino_or_id: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
    ctime_sec: i64,
    ctime_nsec: u32,
    mode: u32,
}

impl FileStatIdentity {
    fn from_regular_file(meta: &std::fs::Metadata, path: &Path) -> Result<Self, &'static str> {
        Self::from_metadata(meta, path, true)
    }

    fn from_lstat(meta: &std::fs::Metadata, path: &Path) -> Result<Self, &'static str> {
        Self::from_metadata(meta, path, false)
    }

    #[cfg(unix)]
    fn from_metadata(
        meta: &std::fs::Metadata,
        _path: &Path,
        _open_for_id: bool,
    ) -> Result<Self, &'static str> {
        use std::os::unix::fs::MetadataExt;
        let dev = meta.dev();
        let ino = meta.ino();
        if dev == 0 && ino == 0 {
            return Err("unix_file_id_zero");
        }
        let mtime_nsec = u32::try_from(meta.mtime_nsec()).map_err(|_| "unix_mtime_nsec")?;
        let ctime_nsec = u32::try_from(meta.ctime_nsec()).map_err(|_| "unix_ctime_nsec")?;
        Ok(Self {
            dev_or_vol: dev,
            ino_or_id: ino,
            len: meta.len(),
            mtime_sec: meta.mtime(),
            mtime_nsec,
            ctime_sec: meta.ctime(),
            ctime_nsec,
            mode: meta.mode(),
        })
    }

    #[cfg(windows)]
    fn from_metadata(
        meta: &std::fs::Metadata,
        path: &Path,
        open_for_id: bool,
    ) -> Result<Self, &'static str> {
        let modified = meta.modified().map_err(|_| "win_mtime")?;
        let (mtime_sec, mtime_nsec) = system_time_parts(modified);
        let (dev_or_vol, ino_or_id) = if open_for_id {
            let file = std::fs::File::open(path).map_err(|_| "win_open_id")?;
            super::rules_budget::windows_file_id(&file).ok_or("win_file_id")?
        } else {
            (0, 0)
        };
        Ok(Self {
            dev_or_vol,
            ino_or_id,
            len: meta.len(),
            mtime_sec,
            mtime_nsec,
            ctime_sec: 0,
            ctime_nsec: 0,
            mode: 0,
        })
    }

    #[cfg(not(any(unix, windows)))]
    fn from_metadata(
        _meta: &std::fs::Metadata,
        _path: &Path,
        _open_for_id: bool,
    ) -> Result<Self, &'static str> {
        Err("unsupported_platform_stat")
    }

    fn same_inode(&self, other: &Self) -> bool {
        (self.dev_or_vol != 0 || self.ino_or_id != 0)
            && self.dev_or_vol == other.dev_or_vol
            && self.ino_or_id == other.ino_or_id
    }

    fn encode(&self) -> String {
        format!(
            "{}:{}:{}:{}.{}:{}.{}:{:o}",
            self.dev_or_vol,
            self.ino_or_id,
            self.len,
            self.mtime_sec,
            self.mtime_nsec,
            self.ctime_sec,
            self.ctime_nsec,
            self.mode
        )
    }
}

#[cfg(windows)]
fn system_time_parts(time: std::time::SystemTime) -> (i64, u32) {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => (duration.as_secs() as i64, duration.subsec_nanos()),
        Err(error) => {
            let duration = error.duration();
            (-(duration.as_secs() as i64), duration.subsec_nanos())
        }
    }
}

fn stat_regular_file(path: &Path) -> Option<FileStatIdentity> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    FileStatIdentity::from_regular_file(&meta, path).ok()
}

fn path_exists_checked(path: &Path) -> Result<bool, &'static str> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(_) => Err("path_probe_io_error"),
    }
}

fn read_optional_file_stat_and_bytes(
    path: &Path,
) -> Result<Option<(FileStatIdentity, Vec<u8>)>, &'static str> {
    match std::fs::metadata(path) {
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(_) => Err("optional_file_stat"),
        Ok(meta) => {
            if !meta.is_file() {
                return Err("optional_file_not_regular");
            }
            let stat = FileStatIdentity::from_regular_file(&meta, path)?;
            let bytes = std::fs::read(path).map_err(|_| "optional_file_read")?;
            Ok(Some((stat, bytes)))
        }
    }
}

fn hash_executable_chain(
    hasher: &mut Sha256,
    label: &str,
    located: &Path,
    chain: &ExecutableChain,
) {
    hash_kv(
        hasher,
        &format!("{label}_located"),
        &located.to_string_lossy(),
    );
    hash_kv(
        hasher,
        &format!("{label}_canonical"),
        &chain.canonical_path.to_string_lossy(),
    );
    hash_kv(
        hasher,
        &format!("{label}_final_stat"),
        &chain.final_stat.encode(),
    );
    for (index, (hop_path, hop_stat, link_target)) in chain.hops.iter().enumerate() {
        hash_kv(
            hasher,
            &format!("{label}_hop_{index}_path"),
            &hop_path.to_string_lossy(),
        );
        hash_kv(hasher, &format!("{label}_hop_{index}_stat"), hop_stat);
        if let Some(target) = link_target {
            hash_kv(
                hasher,
                &format!("{label}_hop_{index}_target"),
                &target.to_string_lossy(),
            );
        }
    }
}

fn hash_kv(hasher: &mut Sha256, key: &str, value: &str) {
    hasher.update(key.as_bytes());
    hasher.update(b"=");
    hasher.update(value.as_bytes());
    hasher.update(b"\n");
}

fn hash_opt_kv(hasher: &mut Sha256, key: &str, value: Option<&str>) {
    hash_kv(hasher, key, value.unwrap_or(UNSET));
}

fn read_toolchain_memo_store(path: &Path) -> Option<ToolchainMemoStore> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > MAX_TOOLCHAIN_MEMO_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let store = serde_json::from_slice::<ToolchainMemoStore>(&bytes).ok()?;
    (store.schema == TOOLCHAIN_MEMO_SCHEMA && store.polint_version == env!("CARGO_PKG_VERSION"))
        .then_some(store)
}

fn lookup_toolchain_memo(
    path: &Path,
    key_digest: &str,
    state_digest: &str,
) -> Option<ToolchainIdentity> {
    let store = read_toolchain_memo_store(path)?;
    store
        .entries
        .into_iter()
        .find(|entry| entry.key_digest == key_digest && entry.state_digest == state_digest)
        .map(|entry| ToolchainIdentity {
            rustc: entry.rustc,
            cargo: entry.cargo,
            rustup_toolchain: entry.rustup_toolchain,
        })
}

fn record_toolchain_memo(
    path: &Path,
    key_digest: &str,
    state_digest: &str,
    identity: &ToolchainIdentity,
) {
    let mut store = read_toolchain_memo_store(path).unwrap_or_else(|| ToolchainMemoStore {
        schema: TOOLCHAIN_MEMO_SCHEMA.to_string(),
        polint_version: env!("CARGO_PKG_VERSION").to_string(),
        entries: Vec::new(),
    });
    store.entries.retain(|entry| entry.key_digest != key_digest);
    store.entries.insert(
        0,
        ToolchainMemoEntry {
            key_digest: key_digest.to_string(),
            state_digest: state_digest.to_string(),
            rustc: identity.rustc.clone(),
            cargo: identity.cargo.clone(),
            rustup_toolchain: identity.rustup_toolchain.clone(),
        },
    );
    store.entries.truncate(MAX_TOOLCHAIN_MEMO_ENTRIES);
    if let Ok(bytes) = serde_json::to_vec(&store) {
        let _ = write_atomically(path, &bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(&format!("polint-rules-store-{label}-"))
            .tempdir()
            .expect("create a temporary directory")
    }

    fn write(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent directory");
        }
        std::fs::write(path, contents).expect("write fixture file");
    }

    fn release_environment() -> BuildEnvironment {
        BuildEnvironment {
            profile: "release".to_string(),
            toolchain: ToolchainIdentity {
                rustc: "rustc 1.95.0 (abcdef 2026-01-01)".to_string(),
                cargo: "cargo 1.95.0 (abcdef 2026-01-01)".to_string(),
                rustup_toolchain: None,
            },
            cargo_flags: CARGO_FLAG_VARIABLES
                .iter()
                .map(|_| UNSET.to_string())
                .collect(),
            cargo_overrides: Vec::new(),
            profile_settings: Vec::new(),
        }
    }

    /// The same environment with one compiler flag variable set.
    fn environment_with(key: &str, value: &str) -> BuildEnvironment {
        let index = CARGO_FLAG_VARIABLES
            .iter()
            .position(|(name, _)| *name == key)
            .expect("a fingerprint line this module records");
        let mut environment = release_environment();
        environment.cargo_flags[index] = value.to_string();
        environment
    }

    /// Every shareability question in this module is asked with cargo's home
    /// given rather than read, so a config in the developer's own `~/.cargo`
    /// cannot decide a test.
    fn shareable(rule_pkg_dir: &Path, repo_root: &Path) -> bool {
        shareable_with_cargo_home(rule_pkg_dir, repo_root, None)
    }

    /// Compute a build fingerprint through the production `ReuseSurface` path
    /// without consulting the host user's `~/.cargo`.
    fn build_fingerprint(
        repo_root: &Path,
        rule_pkg_dir: &Path,
        environment: &BuildEnvironment,
    ) -> Option<BuildFingerprint> {
        build_fingerprint_with_cargo_home(repo_root, rule_pkg_dir, None, environment)
    }

    fn build_fingerprint_with_cargo_home(
        repo_root: &Path,
        rule_pkg_dir: &Path,
        cargo_home: Option<PathBuf>,
        environment: &BuildEnvironment,
    ) -> Option<BuildFingerprint> {
        prepare_reuse_surface_with(rule_pkg_dir, repo_root, cargo_home, &|_| None, &|| false)?
            .build_fingerprint(repo_root, environment)
    }

    /// A repository with one rule package that depends only on a registry crate.
    fn rule_package(root: &Path) -> PathBuf {
        let package = root.join(".polint/rules");
        write(
            &package.join("Cargo.toml"),
            "[package]\nname = \"polint-local-rules\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [dependencies]\npolint = \"0.3.1\"\n\n[workspace]\n",
        );
        write(&package.join("src/main.rs"), "fn main() {}\n");
        package
    }

    #[test]
    fn an_absolute_override_names_the_store_and_off_turns_sharing_off() {
        let absolute_override = std::env::temp_dir().join("polint-store-shared");
        let override_value = absolute_override.to_string_lossy();
        assert_eq!(
            resolve_root(Some(override_value.as_ref()), None, None, Some("/home/u")),
            Some(absolute_override)
        );
        for off in ["off", "OFF", "  Disabled ", "none", "None"] {
            assert_eq!(
                resolve_root(Some(off), None, None, Some("/home/u")),
                None,
                "{off} must turn sharing off"
            );
        }
    }

    #[test]
    fn a_value_that_is_not_a_location_turns_sharing_off_rather_than_guessing() {
        for value in ["", "   ", "relative/store", "./store", "~/store"] {
            assert_eq!(
                resolve_root(Some(value), None, None, Some("/home/u")),
                None,
                "{value:?} is not an absolute path and must not resolve to a store"
            );
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn the_default_follows_the_xdg_base_directory_specification() {
        assert_eq!(
            resolve_root(None, Some("/x/cache"), None, Some("/home/u")),
            Some(PathBuf::from("/x/cache/polint/store"))
        );
        assert_eq!(
            resolve_root(None, None, None, Some("/home/u")),
            Some(PathBuf::from("/home/u/.cache/polint/store"))
        );
        // A relative XDG_CACHE_HOME is invalid per the specification and is ignored.
        assert_eq!(
            resolve_root(None, Some("relative"), None, Some("/home/u")),
            Some(PathBuf::from("/home/u/.cache/polint/store"))
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_default_is_the_user_caches_directory() {
        assert_eq!(
            resolve_root(None, Some("/x/cache"), None, Some("/home/u")),
            Some(PathBuf::from("/home/u/Library/Caches/polint/store"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_default_is_the_local_application_data_directory() {
        assert_eq!(
            resolve_root(None, None, Some(r"C:\Users\u\AppData\Local"), None),
            Some(PathBuf::from(r"C:\Users\u\AppData\Local\polint\store"))
        );
    }

    #[test]
    fn an_environment_with_no_home_shares_nothing_instead_of_failing() {
        assert_eq!(resolve_root(None, None, None, None), None);
    }

    #[test]
    fn a_key_that_is_not_a_hex_digest_is_not_a_key() {
        assert_eq!(shard("../../etc"), None);
        assert_eq!(shard("a/b"), None);
        assert_eq!(shard(""), None);
        assert_eq!(shard("a"), None);
        assert_eq!(shard(&"a".repeat(129)), None);
        assert_eq!(shard("deadbeef"), Some("de".to_string()));
        assert_eq!(shard("DEADBEEF"), Some("DE".to_string()));
    }

    #[test]
    fn a_recorded_binary_path_may_not_leave_the_target_directory() {
        for escape in [
            "",
            "..",
            "../outside",
            "release/../../outside",
            "/etc/passwd",
        ] {
            assert_eq!(
                relative_target_path(escape),
                None,
                "{escape:?} must not resolve under the target directory"
            );
        }
        assert_eq!(
            relative_target_path("release/polint-local-rules"),
            Some(PathBuf::from("release/polint-local-rules"))
        );
    }

    #[test]
    fn a_fingerprint_is_stable_and_changes_with_every_input_it_names() {
        let temp = temp_dir("fingerprint");
        let root = temp.path();
        let package = rule_package(root);
        let environment = release_environment();

        let baseline = build_fingerprint(root, &package, &environment).expect("a fingerprint");
        assert_eq!(
            build_fingerprint(root, &package, &environment),
            Some(baseline.clone()),
            "the same inputs must produce the same key"
        );
        assert_eq!(baseline.complete.len(), 64, "a key is a sha256 hex digest");
        assert_ne!(
            baseline.complete, baseline.authored,
            "the two digests cover different input sets"
        );

        // A lockfile is an input a build may write for itself, so it moves the
        // key a later run computes without moving the bracket that says the
        // sources compiled were the sources recorded.
        write(&package.join("Cargo.lock"), "version = 4\n");
        let locked = build_fingerprint(root, &package, &environment).expect("a fingerprint");
        assert_ne!(
            baseline.complete, locked.complete,
            "a lockfile is part of the identity a build has"
        );
        assert_eq!(
            baseline.authored, locked.authored,
            "a lockfile cargo wrote is not a change to the authored sources"
        );
        std::fs::remove_file(package.join("Cargo.lock")).expect("remove the lockfile");

        write(&package.join("src/main.rs"), "fn main() { }\n");
        let changed_source =
            build_fingerprint(root, &package, &environment).expect("a fingerprint");
        assert_ne!(
            baseline, changed_source,
            "a changed rule source is a new key"
        );

        write(
            &package.join("Cargo.toml"),
            "[package]\nname = \"polint-local-rules\"\nversion = \"0.0.1\"\nedition = \"2024\"\n\n\
             [dependencies]\npolint = \"0.3.1\"\n\n[workspace]\n",
        );
        let changed_manifest =
            build_fingerprint(root, &package, &environment).expect("a fingerprint");
        assert_ne!(
            changed_source, changed_manifest,
            "a changed manifest is a new key"
        );

        let mut dev = release_environment();
        dev.profile = "dev".to_string();
        assert_ne!(
            build_fingerprint(root, &package, &dev),
            Some(changed_manifest.clone()),
            "a different cargo profile is a new key"
        );

        let mut other_compiler = release_environment();
        other_compiler.toolchain.rustc = "rustc 1.96.0 (fedcba 2026-02-02)".to_string();
        assert_ne!(
            build_fingerprint(root, &package, &other_compiler),
            Some(changed_manifest.clone()),
            "a different compiler is a new key"
        );

        // RUSTFLAGS changes what the compiler produces from unchanged sources,
        // so it has to change the key.
        let with_flags = build_fingerprint(
            root,
            &package,
            &environment_with("rustflags", "-C target-cpu=native"),
        );
        assert_ne!(
            with_flags,
            Some(changed_manifest),
            "RUSTFLAGS is part of the key"
        );

        let with_rustc = build_fingerprint(
            root,
            &package,
            &environment_with("rustc", "/opt/custom/bin/rustc"),
        );
        assert_ne!(
            with_rustc,
            build_fingerprint(root, &package, &environment),
            "RUSTC selects the compiler Cargo actually executes"
        );

        let mut with_profile_override = environment.clone();
        with_profile_override
            .cargo_overrides
            .push(("CARGO_PROFILE_RELEASE_LTO".to_string(), "thin".to_string()));
        assert_ne!(
            build_fingerprint(root, &package, &with_profile_override),
            build_fingerprint(root, &package, &environment),
            "Cargo profile environment overrides change the built artifact"
        );

        let mut with_profile_settings = environment.clone();
        with_profile_settings.profile_settings = DEV_PROFILE_DEFAULTS
            .iter()
            .map(|(_, setting)| *setting)
            .collect();
        assert_ne!(
            build_fingerprint(root, &package, &with_profile_settings),
            build_fingerprint(root, &package, &environment),
            "the profile settings polint adds change the built artifact"
        );

        assert_ne!(
            build_fingerprint(root, &package, &environment_with("cargo_incremental", "0")),
            build_fingerprint(root, &package, &environment),
            "CARGO_INCREMENTAL participates in the build fingerprint"
        );
    }

    fn settings_in(rule_pkg_dir: &Path, repo_root: &Path, env: &[&str]) -> Vec<&'static str> {
        dev_profile_settings_with(rule_pkg_dir, repo_root, None, |name| env.contains(&name))
    }

    #[test]
    fn a_dev_build_gets_every_size_default_nothing_else_chose() {
        let temp = temp_dir("profile-defaults");
        let root = temp.path();
        let package = rule_package(root);
        assert_eq!(
            settings_in(&package, root, &[]),
            vec![
                r#"profile.dev.debug="line-tables-only""#,
                r#"profile.dev.package."*".debug=0"#,
                r#"profile.dev.package."*".incremental=false"#,
            ]
        );
    }

    #[test]
    fn a_dev_profile_key_the_user_chose_is_never_overridden() {
        let temp = temp_dir("profile-user");
        let root = temp.path();
        let package = rule_package(root);
        let incremental_only = vec![r#"profile.dev.package."*".incremental=false"#];
        let debug_only = vec![
            r#"profile.dev.debug="line-tables-only""#,
            r#"profile.dev.package."*".debug=0"#,
        ];

        assert_eq!(
            settings_in(&package, root, &["CARGO_PROFILE_DEV_DEBUG"]),
            incremental_only,
            "an environment override is the user's choice"
        );
        assert_eq!(
            settings_in(&package, root, &["CARGO_PROFILE_DEV_INCREMENTAL"]),
            debug_only
        );

        write(
            &root.join(".cargo/config.toml"),
            "[profile.dev]\ndebug = 2\n",
        );
        assert_eq!(
            settings_in(&package, root, &[]),
            incremental_only,
            "a cargo config the build merges is the user's choice"
        );
        write(
            &root.join(".cargo/config.toml"),
            "[profile.dev]\nincremental = true\n",
        );
        assert_eq!(
            settings_in(&package, root, &[]),
            debug_only,
            "a cargo config incremental choice suppresses the incremental default"
        );
        std::fs::remove_file(root.join(".cargo/config.toml")).expect("remove the config");

        let manifest = std::fs::read_to_string(package.join("Cargo.toml")).expect("manifest");
        write(
            &package.join("Cargo.toml"),
            &format!("{manifest}\n[profile.dev]\nincremental = true\n"),
        );
        assert_eq!(
            settings_in(&package, root, &[]),
            debug_only,
            "a manifest's [profile.dev] incremental setting suppresses the incremental default"
        );
        write(
            &package.join("Cargo.toml"),
            &format!("{manifest}\n[profile.dev.package.\"*\"]\nincremental = true\n"),
        );
        assert_eq!(
            settings_in(&package, root, &[]),
            debug_only,
            "a workspace manifest's profile is the user's choice"
        );

        write(&root.join(".cargo/config"), "[profile.dev\n");
        assert!(
            settings_in(&package, root, &[]).is_empty(),
            "a config whose choices cannot be read leaves every default out"
        );
    }

    #[test]
    fn a_standalone_workspace_package_ignores_parent_manifest_profiles() {
        let temp = temp_dir("standalone-workspace");
        let root = temp.path();
        write(
            &root.join("Cargo.toml"),
            "[workspace]\nmembers = []\n\n[profile.dev]\ndebug = 2\nincremental = true\n",
        );
        let standalone = rule_package(root);
        assert_eq!(
            settings_in(&standalone, root, &[]),
            vec![
                r#"profile.dev.debug="line-tables-only""#,
                r#"profile.dev.package."*".debug=0"#,
                r#"profile.dev.package."*".incremental=false"#,
            ],
            "a standalone [workspace] package does not inherit an outer workspace's [profile.dev]"
        );

        let member = root.join("member/.polint/rules");
        write(
            &member.join("Cargo.toml"),
            "[package]\nname = \"member-rules\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        );
        write(&member.join("src/main.rs"), "fn main() {}\n");
        assert!(
            settings_in(&member, root, &[]).is_empty(),
            "a package without its own [workspace] inherits the parent workspace's [profile.dev]"
        );
    }

    #[test]
    fn every_package_build_input_is_part_of_the_key() {
        let temp = temp_dir("sources");
        let root = temp.path();
        let package = rule_package(root);
        let environment = release_environment();

        let baseline = build_fingerprint(root, &package, &environment).expect("a fingerprint");
        write(&package.join("src/rules/extra.rs"), "// a new rule\n");
        let nested = build_fingerprint(root, &package, &environment).expect("a fingerprint");
        assert_ne!(
            baseline, nested,
            "a rule source added in a subdirectory is a new key"
        );

        // A build script runs arbitrary Rust code at compile time, so its
        // presence declines direct stamp/store reuse.
        write(&package.join("build.rs"), "fn main() {}\n");
        assert_eq!(
            build_fingerprint(root, &package, &environment),
            None,
            "an active build script declines direct reuse"
        );
        std::fs::remove_file(package.join("build.rs")).expect("remove build.rs");

        // Cargo's own output under the package is not a source.
        write(&package.join("target/debug/build/stale.rs"), "// output\n");
        assert_eq!(
            build_fingerprint(root, &package, &environment),
            Some(nested.clone()),
            "a package-local cargo target directory is output, not input"
        );

        write(
            &package.join("assets/policy.json"),
            "{\"mode\":\"strict\"}\n",
        );
        let with_asset = build_fingerprint(root, &package, &environment).expect("a fingerprint");
        assert_ne!(
            nested, with_asset,
            "non-Rust files can be consumed by include_bytes! or include_str!"
        );

        std::fs::write(package.join("assets/raw.bin"), [0_u8, 0xff, 0x7f])
            .expect("write non-UTF-8 input bytes");
        let with_raw_bytes =
            build_fingerprint(root, &package, &environment).expect("a fingerprint");
        assert_ne!(
            with_asset, with_raw_bytes,
            "input contents are hashed as bytes rather than decoded as text"
        );
    }

    #[test]
    fn cargo_configs_are_part_of_the_key_and_cargo_home_path_is_not() {
        let temp = temp_dir("cargo-config-fingerprint");
        let root = temp.path().join("repo");
        let package = rule_package(&root);
        let environment = release_environment();
        let home = Some(temp.path().join("cargo-home"));

        let baseline =
            build_fingerprint_with_cargo_home(&root, &package, home.clone(), &environment)
                .expect("a fingerprint");
        write(
            &temp.path().join(".cargo/config.toml"),
            "[build]\nrustflags = [\"-C\", \"target-cpu=native\"]\n",
        );
        let ancestor =
            build_fingerprint_with_cargo_home(&root, &package, home.clone(), &environment)
                .expect("a fingerprint");
        assert_ne!(
            baseline, ancestor,
            "a config above the repository changes Cargo's build"
        );

        // A cargo home is read for its configuration, and both names cargo still
        // honors there are read, so build flags configured under either one
        // move the key rather than hiding behind a path that no longer does.
        for (index, name) in CARGO_CONFIG_NAMES.iter().enumerate() {
            let before =
                build_fingerprint_with_cargo_home(&root, &package, home.clone(), &environment)
                    .expect("a fingerprint");
            write(
                &temp.path().join("cargo-home").join(name),
                &format!("[build]\njobs = {}\n", index + 2),
            );
            assert_ne!(
                before,
                build_fingerprint_with_cargo_home(&root, &package, home.clone(), &environment)
                    .expect("a fingerprint"),
                "a Cargo home config named {name} is part of the build identity"
            );
        }

        // The location carries nothing the contents do not: two cargo homes that
        // hold no configuration at all are the same build from both paths.
        let from_one = build_fingerprint_with_cargo_home(
            &root,
            &package,
            Some(temp.path().join("empty-cargo-home")),
            &environment,
        )
        .expect("a fingerprint");
        assert_eq!(
            build_fingerprint_with_cargo_home(
                &root,
                &package,
                Some(temp.path().join("another-empty-cargo-home")),
                &environment,
            ),
            Some(from_one),
            "an empty Cargo home is the same input wherever it sits"
        );
    }

    /// Two containers mount their cargo home at different paths and configure it
    /// identically; the compiled rule host is the same, so the key must be too.
    #[test]
    fn two_cargo_homes_with_the_same_configuration_share_one_key() {
        let temp = temp_dir("cargo-home-path");
        let root = temp.path().join("repo");
        let package = rule_package(&root);
        let configuration = "[target.x86_64-unknown-linux-gnu]\nlinker = \"clang\"\n";

        let environment = release_environment();
        let mut fingerprints = Vec::new();
        for home in ["home-a", "deeply/nested/home-b"] {
            let home = temp.path().join(home);
            for name in CARGO_CONFIG_NAMES {
                write(&home.join(name), configuration);
            }
            fingerprints.push(
                build_fingerprint_with_cargo_home(&root, &package, Some(home), &environment)
                    .expect("a fingerprint"),
            );
        }

        assert_eq!(
            fingerprints[0], fingerprints[1],
            "identical cargo configuration is one key from every cargo home path"
        );
    }

    #[test]
    fn a_package_that_is_not_there_has_no_key() {
        let temp = temp_dir("missing");
        assert_eq!(
            build_fingerprint(
                temp.path(),
                &temp.path().join("nowhere"),
                &release_environment()
            ),
            None
        );
    }

    #[test]
    fn a_rule_package_without_checkout_path_tokens_is_shareable() {
        let temp = temp_dir("shareable");
        let root = temp.path();
        let package = rule_package(root);
        assert!(shareable(&package, root));
    }

    #[test]
    fn a_rule_source_that_embeds_cargo_manifest_dir_is_not_shareable() {
        let temp = temp_dir("manifest-dir-token");
        let root = temp.path();
        let package = rule_package(root);
        write(
            &package.join("src/main.rs"),
            "fn main() { println!(\"{}\", env!(\"CARGO_MANIFEST_DIR\")); }\n",
        );
        assert!(!shareable(&package, root));
    }

    #[test]
    fn an_out_dir_token_in_a_doc_comment_is_conservatively_not_shareable() {
        let temp = temp_dir("doc-comment-token");
        let root = temp.path();
        let package = rule_package(root);
        write(
            &package.join("src/main.rs"),
            "/// This inert documentation mentions OUT_DIR.\nfn main() {}\n",
        );
        assert!(
            !shareable(&package, root),
            "byte-token matching accepts false positives so it never wrong-shares"
        );
    }

    #[test]
    fn a_build_script_that_embeds_out_dir_is_not_shareable() {
        let temp = temp_dir("build-script-token");
        let root = temp.path();
        let package = rule_package(root);
        write(
            &package.join("build.rs"),
            "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\nfn main() {}\n",
        );
        assert!(!shareable(&package, root));
    }

    #[test]
    fn cargo_and_rustc_environment_names_are_not_shareable_but_cargo_pkg_is() {
        for (variable, expression) in [
            ("CARGO", "env!(\"CARGO\")"),
            ("RUSTC", "std::env::var(\"RUSTC\")"),
        ] {
            let temp = temp_dir("tool-path-token");
            let root = temp.path();
            let package = rule_package(root);
            write(
                &package.join("src/main.rs"),
                &format!("fn main() {{ let _ = {expression}; }}\n"),
            );
            assert!(
                !shareable(&package, root),
                "the {variable} executable path must stay checkout-local"
            );
        }

        let temp = temp_dir("cargo-pkg-token");
        let root = temp.path();
        let package = rule_package(root);
        write(
            &package.join("src/main.rs"),
            "fn main() { let _ = env!(\"CARGO_PKG_VERSION\"); }\n",
        );
        assert!(
            shareable(&package, root),
            "Cargo package metadata is checkout-independent"
        );
    }

    #[test]
    fn a_relative_path_dependency_that_leaves_the_package_is_not_shareable() {
        let temp = temp_dir("escaping");
        let root = temp.path();
        let package = rule_package(root);
        write(
            &package.join("Cargo.toml"),
            "[package]\nname = \"polint-local-rules\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [dependencies]\nhelpers = { path = \"../../helpers\" }\n\n[workspace]\n",
        );
        assert!(!shareable(&package, root));
    }

    #[test]
    fn a_workspace_path_dependency_outside_the_rule_package_is_not_shareable() {
        let temp = temp_dir("workspace-escape");
        let root = temp.path();
        let package = rule_package(root);
        write(
            &root.join("Cargo.toml"),
            "[workspace]\nmembers = [\".polint/rules\", \"helpers\"]\n\n\
             [workspace.dependencies]\nhelpers = { path = \"helpers\" }\n",
        );
        write(
            &root.join("helpers/Cargo.toml"),
            "[package]\nname = \"helpers\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        );
        assert!(!shareable(&package, root));
    }

    #[cfg(unix)]
    #[test]
    fn a_path_dependency_symlinked_outside_the_package_is_not_shareable() {
        use std::os::unix::fs::symlink;

        let temp = temp_dir("symlink-escape");
        let root = temp.path();
        let package = rule_package(root);
        let external = root.join("external-helper");
        write(
            &external.join("Cargo.toml"),
            "[package]\nname = \"helpers\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        );
        symlink(&external, package.join("helpers")).expect("create dependency symlink");
        write(
            &package.join("Cargo.toml"),
            "[package]\nname = \"polint-local-rules\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [dependencies]\nhelpers = { path = \"helpers\" }\n\n[workspace]\n",
        );
        assert!(!shareable(&package, root));
        assert_eq!(
            build_fingerprint(root, &package, &release_environment()),
            None,
            "a symlinked source tree cannot produce a complete fingerprint"
        );
    }

    #[test]
    fn an_absolute_path_dependency_is_not_shareable_without_a_content_digest() {
        let temp = temp_dir("absolute");
        let root = temp.path();
        let package = rule_package(root);
        let elsewhere = root.join("elsewhere").to_string_lossy().replace('\\', "/");
        write(
            &package.join("Cargo.toml"),
            &format!(
                "[package]\nname = \"polint-local-rules\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\npolint = {{ path = \"{elsewhere}\" }}\n\n[workspace]\n"
            ),
        );
        assert!(!shareable(&package, root));
    }

    #[test]
    fn a_path_dependency_inside_the_package_is_shareable() {
        let temp = temp_dir("inside");
        let root = temp.path();
        let package = rule_package(root);
        write(
            &package.join("Cargo.toml"),
            "[package]\nname = \"polint-local-rules\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [dependencies]\nhelpers = { path = \"helpers\" }\n\n[workspace]\n",
        );
        write(
            &package.join("helpers/Cargo.toml"),
            "[package]\nname = \"helpers\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        );
        assert!(shareable(&package, root));

        // A manifest nested inside the package is read too, so a pointer that
        // leaves from there is caught as well.
        write(
            &package.join("helpers/Cargo.toml"),
            "[package]\nname = \"helpers\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [dependencies]\nfurther = { path = \"../../../elsewhere\" }\n",
        );
        assert!(!shareable(&package, root));
    }

    #[test]
    fn a_cargo_config_with_unreproducible_build_or_run_semantics_is_not_shareable() {
        for setting in [
            "[patch.crates-io]\npolint = { path = \"/tmp/polint\" }\n",
            "[replace]\n\"polint:0.3.1\" = { path = \"/tmp/polint\" }\n",
            "paths = [\"/tmp/polint\"]\n",
            "[source.crates-io]\nreplace-with = \"vendored\"\n",
            "[env]\nPOLINT_TEST_MODE = \"store-sensitive\"\n",
            "[target.x86_64-unknown-linux-gnu]\nrunner = \"host-wrapper\"\n",
            "include = \"other.toml\"\n",
        ] {
            let temp = temp_dir("redirect");
            let root = temp.path();
            let package = rule_package(root);
            write(&root.join(".cargo/config.toml"), setting);
            assert!(
                !shareable(&package, root),
                "a config declaring {setting:?} must not be shared"
            );
        }
    }

    #[test]
    fn a_cargo_config_or_workspace_manifest_that_is_not_a_file_is_not_shareable() {
        let config_temp = temp_dir("config-directory");
        let config_root = config_temp.path();
        let config_package = rule_package(config_root);
        std::fs::create_dir_all(config_root.join(".cargo/config.toml"))
            .expect("create non-file config");
        assert!(!shareable(&config_package, config_root));

        let manifest_temp = temp_dir("manifest-directory");
        let manifest_root = manifest_temp.path();
        let manifest_package = rule_package(manifest_root);
        std::fs::create_dir_all(manifest_root.join("Cargo.toml"))
            .expect("create non-file workspace manifest");
        assert!(!shareable(&manifest_package, manifest_root));
        assert_eq!(
            build_fingerprint(manifest_root, &manifest_package, &release_environment()),
            None
        );
    }

    #[test]
    fn a_cargo_config_that_cannot_be_parsed_is_not_shareable() {
        let temp = temp_dir("unparseable");
        let root = temp.path();
        let package = rule_package(root);
        write(&root.join(".cargo/config"), "this is not = = toml\n");
        assert!(!shareable(&package, root));
    }

    #[cfg(unix)]
    #[test]
    fn a_cargo_config_that_cannot_be_read_is_not_shareable() {
        use std::os::unix::fs::PermissionsExt;

        let temp = temp_dir("unreadable");
        let root = temp.path();
        let package = rule_package(root);
        let config = root.join(".cargo/config.toml");
        write(&config, "[build]\njobs = 1\n");
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o000))
            .expect("drop read permission");
        // A process with the privilege to read the file regardless of its mode
        // has nothing to answer here; ask the question only where it applies.
        let denied = std::fs::read_to_string(&config).is_err();
        let answer = shareable(&package, root);
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644))
            .expect("restore read permission");
        if denied {
            assert!(!answer, "a config this run could not read is not proven");
        }
    }

    #[test]
    fn a_cargo_config_without_a_redirect_is_shareable() {
        let temp = temp_dir("plain-config");
        let root = temp.path();
        let package = rule_package(root);
        write(&root.join(".cargo/config.toml"), "[build]\njobs = 2\n");
        assert!(shareable(&package, root));
    }

    #[test]
    fn a_published_host_is_restored_into_a_fresh_target_directory() {
        let temp = temp_dir("roundtrip");
        let store = RuleHostStore::at(temp.path().join("store"));
        let built = temp.path().join("built");
        let binary = built.join("release/polint-local-rules");
        write(&binary, "the compiled rule host\n");

        const LOCAL_ID: &str = "checkout-a";
        record(Some(&store), &built, &"ab".repeat(32), LOCAL_ID, &binary);
        assert!(
            binary_recorded_by_stamp(&built, &"ab".repeat(32), LOCAL_ID).is_some(),
            "the build that published is stamped for its own checkout"
        );

        let restored_into = temp.path().join("restored");
        let restored = restore(&store, &restored_into, &"ab".repeat(32), "checkout-b")
            .expect("the stored host is restored");
        assert_eq!(restored, restored_into.join("release/polint-local-rules"));
        assert_eq!(
            std::fs::read_to_string(&restored).expect("read the restored host"),
            "the compiled rule host\n"
        );
        assert_eq!(
            binary_recorded_by_stamp(&restored_into, &"ab".repeat(32), "checkout-b").as_deref(),
            Some(restored.as_path()),
            "a restore stamps the checkout it restored into"
        );
        assert_eq!(
            binary_recorded_by_stamp(&restored_into, &"ab".repeat(32), LOCAL_ID),
            None,
            "a local stamp bound to checkout-b must not match checkout-a"
        );
    }

    #[test]
    fn a_publish_over_budget_evicts_the_host_restored_least_recently() {
        let temp = temp_dir("budget");
        // Room for two of the three hosts below.
        let store = RuleHostStore::at(temp.path().join("store")).with_budget(3000);
        let publish = |key: &str, byte: u8| {
            let built = temp.path().join(key);
            let binary = built.join("release/polint-local-rules");
            std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
            std::fs::write(&binary, vec![byte; 1000]).unwrap();
            record(Some(&store), &built, &key.repeat(32), "local", &binary);
        };
        let age = |key: &str, seconds_ago: u64| {
            let path = store.entry_path(&key.repeat(32)).unwrap();
            let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_modified(
                std::time::SystemTime::now() - std::time::Duration::from_secs(seconds_ago),
            )
            .unwrap();
        };
        publish("aa", 1);
        age("aa", 300);
        publish("bb", 2);
        age("bb", 200);
        // Restoring the older host is what makes the other one least recent.
        restore(
            &store,
            &temp.path().join("other"),
            &"aa".repeat(32),
            "local",
        )
        .expect("restore aa");

        publish("cc", 3);

        let into = temp.path().join("later");
        assert!(restore(&store, &into, &"aa".repeat(32), "local").is_some());
        assert!(restore(&store, &into, &"cc".repeat(32), "local").is_some());
        assert!(
            restore(&store, &into, &"bb".repeat(32), "local").is_none(),
            "the least recently used host is gone"
        );
    }

    #[test]
    fn a_host_built_while_the_store_is_being_evicted_is_not_published() {
        let temp = temp_dir("evicting");
        let store = RuleHostStore::at(temp.path().join("store"));
        std::fs::create_dir_all(&store.root).unwrap();
        let eviction = std::fs::File::create(
            store
                .root
                .join(super::super::rules_budget::STORE_EVICTION_LOCK),
        )
        .unwrap();
        eviction.lock().unwrap();
        let built = temp.path().join("built");
        let binary = built.join("release/polint-local-rules");
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, b"host").unwrap();

        record(Some(&store), &built, &"dd".repeat(32), "local", &binary);

        let into = temp.path().join("later");
        assert!(
            restore(&store, &into, &"dd".repeat(32), "local").is_none(),
            "an eviction could remove the blob before its entry names it"
        );
        drop(eviction);
        record(Some(&store), &built, &"dd".repeat(32), "local", &binary);
        assert!(restore(&store, &into, &"dd".repeat(32), "local").is_some());
    }

    #[test]
    fn restore_and_stamp_atomically_replace_an_existing_host() {
        let temp = temp_dir("replace-existing");
        let store = RuleHostStore::at(temp.path().join("store"));
        let first_target = temp.path().join("first");
        let first_binary = first_target.join("release/polint-local-rules");
        write(&first_binary, "first compiled host\n");
        record(
            Some(&store),
            &first_target,
            &"ab".repeat(32),
            "local",
            &first_binary,
        );

        let destination = temp.path().join("destination");
        restore(&store, &destination, &"ab".repeat(32), "local").expect("restore first host");

        let second_target = temp.path().join("second");
        let second_binary = second_target.join("release/polint-local-rules");
        write(&second_binary, "second compiled host\n");
        record(
            Some(&store),
            &second_target,
            &"cd".repeat(32),
            "local",
            &second_binary,
        );
        let restored = restore(&store, &destination, &"cd".repeat(32), "local")
            .expect("replace existing host");

        assert_eq!(
            std::fs::read_to_string(restored).expect("read replacement"),
            "second compiled host\n"
        );
        assert!(
            binary_recorded_by_stamp(&destination, &"cd".repeat(32), "local").is_some(),
            "the replacement stamp must supersede the old fingerprint"
        );
    }

    #[test]
    fn an_entry_for_another_question_is_never_offered_as_the_answer() {
        let temp = temp_dir("wrong-key");
        let store = RuleHostStore::at(temp.path().join("store"));
        let built = temp.path().join("built");
        let binary = built.join("release/polint-local-rules");
        write(&binary, "the compiled rule host\n");
        record(Some(&store), &built, &"ab".repeat(32), "local", &binary);

        // The same bytes, filed under a key that is not the one recorded inside.
        let recorded = store.read(&"ab".repeat(32)).expect("the published entry");
        store.publish(&"cd".repeat(32), &recorded);
        assert_eq!(
            restore(
                &store,
                &temp.path().join("restored"),
                &"cd".repeat(32),
                "local"
            ),
            None
        );
        assert_eq!(
            store.read(&"cd".repeat(32)),
            None,
            "an entry that cannot prove which question it answers is deleted"
        );
    }

    #[test]
    fn a_corrupt_blob_is_discarded_rather_than_executed() {
        let temp = temp_dir("corrupt");
        let store = RuleHostStore::at(temp.path().join("store"));
        let built = temp.path().join("built");
        let binary = built.join("release/polint-local-rules");
        write(&binary, "the compiled rule host\n");
        record(Some(&store), &built, &"ab".repeat(32), "local", &binary);

        let entry: StoreEntry =
            serde_json::from_slice(&store.read(&"ab".repeat(32)).expect("the published entry"))
                .expect("a readable entry");
        let blob = store.blob_path(&entry.sha256).expect("a blob path");
        std::fs::write(&blob, "something else entirely\n").expect("corrupt the blob");

        let restored_into = temp.path().join("restored");
        assert_eq!(
            restore(&store, &restored_into, &"ab".repeat(32), "local"),
            None
        );
        assert!(!blob.exists(), "a blob that is not its own name is removed");
        assert_eq!(
            store.read(&"ab".repeat(32)),
            None,
            "the entry that named it is removed with it"
        );
        assert!(
            !restored_into.join("release/polint-local-rules").exists(),
            "no unverified bytes are ever moved into place"
        );
    }

    #[test]
    fn a_stamp_stops_matching_when_the_binary_beside_it_changes() {
        let temp = temp_dir("stamp");
        let built = temp.path().join("built");
        let binary = built.join("release/polint-local-rules");
        write(&binary, "the compiled rule host\n");
        record(None, &built, &"ab".repeat(32), "local", &binary);

        assert!(binary_recorded_by_stamp(&built, &"ab".repeat(32), "local").is_some());
        assert_eq!(
            binary_recorded_by_stamp(&built, &"cd".repeat(32), "local"),
            None,
            "a stamp answers only the fingerprint it recorded"
        );
        assert_eq!(
            binary_recorded_by_stamp(&built, &"ab".repeat(32), "other-checkout"),
            None,
            "a stamp answers only the local identity it recorded"
        );

        write(&binary, "a different rule host\n");
        assert_eq!(
            binary_recorded_by_stamp(&built, &"ab".repeat(32), "local"),
            None,
            "a replaced binary is not the one the stamp recorded"
        );

        std::fs::remove_file(&binary).expect("remove the host");
        assert_eq!(
            binary_recorded_by_stamp(&built, &"ab".repeat(32), "local"),
            None
        );
    }

    #[test]
    fn identical_repos_at_different_directory_depths_share_one_key() {
        let temp = temp_dir("checkout-depth");
        let shallow_root = temp.path().join("a/repo");
        let deep_root = temp.path().join("a/b/c/d/e/repo");
        let shallow_pkg = rule_package(&shallow_root);
        let deep_pkg = rule_package(&deep_root);
        let environment = release_environment();

        let shallow_fp =
            build_fingerprint(&shallow_root, &shallow_pkg, &environment).expect("shallow fp");
        let deep_fp = build_fingerprint(&deep_root, &deep_pkg, &environment).expect("deep fp");
        assert_eq!(
            shallow_fp, deep_fp,
            "absent ancestor .cargo/config* files must not depend on directory depth"
        );

        write(
            &temp.path().join("a/b/.cargo/config.toml"),
            "[build]\nrustflags = [\"-C\", \"target-cpu=native\"]\n",
        );
        let deep_with_config =
            build_fingerprint(&deep_root, &deep_pkg, &environment).expect("deep fp with config");
        assert_ne!(
            deep_fp, deep_with_config,
            "an existing ancestor .cargo/config.toml must still change the fingerprint"
        );
    }

    /// Configs that only `cargo run` applies to the process it starts: an
    /// `[env]` table, a runner, an include that may hold either, and a file
    /// whose content cannot be read.
    #[test]
    fn configs_that_shape_the_host_process_are_recognised() {
        let temp = temp_dir("runtime-config");
        let config = temp.path().join("config.toml");
        let shapes = |text: &str| {
            write(&config, text);
            cargo_config_sets_runtime(&config)
        };
        assert!(shapes("[env]\nKEY = \"value\"\n"));
        assert!(shapes("include = [\"env.toml\"]\n"));
        assert!(shapes("[target.'cfg(unix)']\nrunner = \"wrapper\"\n"));
        assert!(shapes("not toml ["));
        assert!(!shapes("[build]\njobs = 2\n"));
        assert!(!cargo_config_sets_runtime(&temp.path().join("absent.toml")));
    }

    #[test]
    fn publishing_never_fails_a_run_even_when_the_store_cannot_be_written() {
        let temp = temp_dir("unwritable");
        // A file where the store root must be a directory: every path under it is
        // unwritable.
        let root = temp.path().join("root");
        std::fs::write(&root, b"not a directory").expect("write the blocking file");
        let store = RuleHostStore::at(&root);
        let built = temp.path().join("built");
        let binary = built.join("release/polint-local-rules");
        write(&binary, "the compiled rule host\n");

        record(Some(&store), &built, &"ab".repeat(32), "local", &binary);
        assert_eq!(
            restore(
                &store,
                &temp.path().join("restored"),
                &"ab".repeat(32),
                "local"
            ),
            None
        );
        assert!(
            binary_recorded_by_stamp(&built, &"ab".repeat(32), "local").is_some(),
            "a store that cannot be written still leaves this checkout stamped"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_directories_polint_creates_are_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;

        let temp = temp_dir("private");
        let store = RuleHostStore::at(temp.path().join("store"));
        store.publish(&"ab".repeat(32), b"recorded");
        let mode = std::fs::metadata(temp.path().join("store"))
            .expect("the store root exists")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "the store root must be user-private");
    }

    fn release_settings_in(
        rule_pkg_dir: &Path,
        repo_root: &Path,
        cargo_home: Option<PathBuf>,
        env: &[&str],
    ) -> Vec<&'static str> {
        release_profile_settings_with(rule_pkg_dir, repo_root, cargo_home, |name| {
            env.contains(&name)
        })
    }

    #[test]
    fn a_release_build_gets_incremental_defaults_when_nothing_else_chose() {
        let temp = temp_dir("release-defaults");
        let root = temp.path();
        let package = rule_package(root);
        assert_eq!(
            release_settings_in(&package, root, None, &[]),
            vec![
                r#"profile.release.incremental=true"#,
                r#"profile.release.package."*".incremental=false"#,
            ]
        );
        assert!(
            profile_settings_with(
                &LocalRuleHostProfile::Custom("fast".to_string()),
                &package,
                root,
                None,
                |_| false,
            )
            .is_empty(),
            "custom profiles do not receive dev or release profile defaults"
        );
    }

    #[test]
    fn release_profile_defaults_respect_env_overrides_and_allow_unrelated_keys() {
        let temp = temp_dir("release-env");
        let root = temp.path();
        let package = rule_package(root);

        for env_var in [
            "CARGO_INCREMENTAL",
            "CARGO_BUILD_INCREMENTAL",
            "CARGO_PROFILE_RELEASE_INCREMENTAL",
            "CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_INCREMENTAL",
        ] {
            assert!(
                release_settings_in(&package, root, None, &[env_var]).is_empty(),
                "{env_var} must suppress release incremental defaults"
            );
        }

        for unrelated in [
            "CARGO_PROFILE_RELEASE_LTO",
            "CARGO_PROFILE_RELEASE_DEBUG",
            "CARGO_PROFILE_RELEASE_OPT_LEVEL",
            "CARGO_PROFILE_DEV_INCREMENTAL",
        ] {
            assert_eq!(
                release_settings_in(&package, root, None, &[unrelated]),
                RELEASE_PROFILE_DEFAULTS.to_vec(),
                "{unrelated} is unrelated and must still allow release incremental defaults"
            );
        }
    }

    #[test]
    fn release_profile_defaults_respect_cargo_configs_at_every_level() {
        for choice in [
            "[build]\nincremental = false\n",
            "[build]\nincremental = true\n",
            "build.incremental = false\n",
            "[profile.release]\nincremental = false\n",
            "[profile.release]\nincremental = true\n",
            "[profile.release.package.\"*\"]\nincremental = false\n",
            "[profile.release.package.\"*\"]\nincremental = true\n",
            "[profile.release.package.polint]\nincremental = false\n",
            "[profile.release.package.\"polint:0.6.2\"]\nincremental = true\n",
            "[profile.release.build-override]\nincremental = false\n",
        ] {
            for location in ["package", "repo", "parent", "home"] {
                let temp = temp_dir("release-config-choice");
                let parent = temp.path().join("parent");
                let root = parent.join("repo");
                let home = temp.path().join("cargo-home");
                let package = rule_package(&root);
                let config_path = match location {
                    "package" => package.join(".cargo/config.toml"),
                    "repo" => root.join(".cargo/config.toml"),
                    "parent" => parent.join(".cargo/config"),
                    "home" => home.join("config.toml"),
                    _ => unreachable!(),
                };
                write(&config_path, choice);
                assert!(
                    release_settings_in(&package, &root, Some(home), &[]).is_empty(),
                    "config at {location} with choice must suppress release defaults: {choice}"
                );
            }
        }

        // Empty configs and unrelated profile fields still allow injecting the pair.
        for benign in [
            "",
            "# comment only\n",
            "[build]\njobs = 4\n",
            "[profile.release]\n",
            "[profile.release]\ndebug = 1\nlto = \"thin\"\nopt-level = 2\ndebug-assertions = true\n",
            "[profile.release.package.\"*\"]\nopt-level = 3\n",
            "[profile.release.package.polint]\nopt-level = 2\n",
            "[profile.dev]\nincremental = false\n",
        ] {
            let temp = temp_dir("release-config-benign");
            let root = temp.path().join("repo");
            let home = temp.path().join("cargo-home");
            let package = rule_package(&root);
            write(&root.join(".cargo/config.toml"), benign);
            write(&home.join("config.toml"), benign);
            assert_eq!(
                release_settings_in(&package, &root, Some(home), &[]),
                RELEASE_PROFILE_DEFAULTS.to_vec(),
                "unrelated or empty config must allow release defaults: {benign}"
            );
        }

        // Conflicting explicit choices across layers leave Cargo authoritative.
        let temp = temp_dir("release-config-conflict");
        let root = temp.path().join("repo");
        let home = temp.path().join("cargo-home");
        let package = rule_package(&root);
        write(&home.join("config.toml"), "[build]\nincremental = true\n");
        write(
            &root.join(".cargo/config.toml"),
            "[profile.release]\nincremental = false\n",
        );
        assert!(
            release_settings_in(&package, &root, Some(home), &[]).is_empty(),
            "conflicting incremental choices across config layers must suppress injection"
        );
    }

    #[test]
    fn release_profile_defaults_respect_workspace_boundaries_and_explicit_workspace() {
        // Standalone [workspace] pack ignores an unrelated outer workspace.
        let temp = temp_dir("release-standalone-outer");
        let root = temp.path();
        write(
            &root.join("Cargo.toml"),
            "[workspace]\nmembers = []\n\n[profile.release]\nincremental = false\n",
        );
        let standalone = rule_package(root);
        assert_eq!(
            release_settings_in(&standalone, root, None, &[]),
            RELEASE_PROFILE_DEFAULTS.to_vec(),
            "a standalone [workspace] pack ignores an unrelated outer workspace manifest"
        );

        // A member inside a nested workspace stops at its governing workspace and
        // ignores a higher unrelated outer workspace.
        let nested_ws = root.join("subws");
        write(
            &nested_ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"rules\", \"helper\"]\n\n[profile.release]\nlto = \"thin\"\n",
        );
        let rules = nested_ws.join("rules");
        write(
            &rules.join("Cargo.toml"),
            "[package]\nname = \"ws-rules\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        write(&rules.join("src/main.rs"), "fn main() {}\n");
        let helper = nested_ws.join("helper");
        write(
            &helper.join("Cargo.toml"),
            "[package]\nname = \"ws-helper\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        write(&helper.join("src/lib.rs"), "pub fn help() {}\n");
        assert_eq!(
            release_settings_in(&rules, &nested_ws, None, &[]),
            RELEASE_PROFILE_DEFAULTS.to_vec(),
            "governing workspace with only unrelated [profile.release] keys allows defaults"
        );

        // Specific package override in the governing workspace suppresses the pair.
        write(
            &nested_ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"rules\", \"helper\"]\n\n\
             [profile.release.package.ws-helper]\nincremental = false\n",
        );
        assert!(
            release_settings_in(&rules, &nested_ws, None, &[]).is_empty(),
            "a specific package incremental override in the governing workspace suppresses defaults"
        );

        // Explicit package.workspace honors that workspace and ignores an unrelated outer workspace.
        let explicit_ws = root.join("explicit-ws");
        write(
            &explicit_ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"../explicit-pack\"]\n\n[profile.release]\ndebug = 1\n",
        );
        let explicit_pack = root.join("explicit-pack");
        write(
            &explicit_pack.join("Cargo.toml"),
            "[package]\nname = \"explicit-rules\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
             workspace = \"../explicit-ws\"\n",
        );
        write(&explicit_pack.join("src/main.rs"), "fn main() {}\n");
        assert_eq!(
            release_settings_in(&explicit_pack, root, None, &[]),
            RELEASE_PROFILE_DEFAULTS.to_vec(),
            "explicit package.workspace ignores outer workspace incremental settings"
        );
        let env = release_environment();
        let fp_before = build_fingerprint(root, &explicit_pack, &env)
            .expect("valid explicit workspace produces a fingerprint");

        write(
            &explicit_ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"../explicit-pack\"]\n\n\
             [profile.release]\nincremental = false\n",
        );
        assert!(
            release_settings_in(&explicit_pack, root, None, &[]).is_empty(),
            "explicit package.workspace incremental choice suppresses release defaults"
        );
        let fp_after = build_fingerprint(root, &explicit_pack, &env)
            .expect("updated explicit workspace produces a fingerprint");
        assert_ne!(
            fp_before, fp_after,
            "changes to an explicit package.workspace manifest must invalidate the fingerprint"
        );

        // Missing explicit workspace fails closed for both settings and fingerprint.
        std::fs::remove_file(explicit_ws.join("Cargo.toml")).expect("remove explicit workspace");
        assert!(
            release_settings_in(&explicit_pack, root, None, &[]).is_empty(),
            "missing explicit workspace suppresses defaults"
        );
        assert_eq!(
            build_fingerprint(root, &explicit_pack, &env),
            None,
            "missing explicit workspace refuses to produce a fingerprint"
        );
    }

    #[test]
    fn malformed_included_and_unreadable_configs_suppress_defaults_and_fingerprints() {
        for bad_config in [
            "[profile.release\n",
            "include = [\"extra.toml\"]\n",
            "include = [{ path = \"extra.toml\", optional = true }]\n",
            "build = \"not-a-table\"\n",
            "profile = 123\n",
            "[profile]\nrelease = false\n",
            "[profile.release]\npackage = \"not-a-table\"\n",
            "[profile.release.package]\npolint = false\n",
        ] {
            let temp = temp_dir("release-bad-config");
            let root = temp.path().join("repo");
            let package = rule_package(&root);
            write(
                &root.join(".cargo/extra.toml"),
                "[build]\nincremental = false\n",
            );
            write(&root.join(".cargo/config.toml"), bad_config);
            assert!(
                release_settings_in(&package, &root, None, &[]).is_empty(),
                "bad or included config must suppress release defaults: {bad_config}"
            );
            assert!(
                dev_profile_settings_with(&package, &root, None, |_| false).is_empty(),
                "bad or included config must suppress dev defaults: {bad_config}"
            );
            assert_eq!(
                build_fingerprint(&root, &package, &release_environment()),
                None,
                "bad or included config must refuse to produce a fingerprint: {bad_config}"
            );
        }

        // Malformed governing manifest suppresses defaults and refuses a fingerprint.
        let temp = temp_dir("release-bad-manifest");
        let root = temp.path();
        let package = rule_package(root);
        write(
            &package.join("Cargo.toml"),
            "[package]\nname = \"polint-local-rules\"\nversion = \"0.1.0\"\n\
             workspace = 42\n",
        );
        assert!(release_settings_in(&package, root, None, &[]).is_empty());
        assert_eq!(
            build_fingerprint(root, &package, &release_environment()),
            None
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let temp = temp_dir("release-unreadable-config");
            let root = temp.path().join("repo");
            let package = rule_package(&root);
            let config = root.join(".cargo/config.toml");
            write(&config, "[build]\njobs = 2\n");
            std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o000))
                .expect("drop read permission");
            let denied = std::fs::read_to_string(&config).is_err();
            let settings = release_settings_in(&package, &root, None, &[]);
            let fp = build_fingerprint(&root, &package, &release_environment());
            std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644))
                .expect("restore read permission");
            if denied {
                assert!(
                    settings.is_empty(),
                    "unreadable config must suppress release defaults"
                );
                assert_eq!(
                    fp, None,
                    "unreadable config must refuse to produce a fingerprint"
                );
            }
        }
    }

    #[test]
    fn fingerprint_includes_cargo_build_incremental_and_release_defaults() {
        let temp = temp_dir("fingerprint-build-inc");
        let root = temp.path();
        let package = rule_package(root);
        let baseline_env = release_environment();
        let baseline = build_fingerprint(root, &package, &baseline_env).expect("baseline fp");

        let with_build_inc = build_fingerprint(
            root,
            &package,
            &environment_with("cargo_build_incremental", "false"),
        )
        .expect("fp with CARGO_BUILD_INCREMENTAL");
        assert_ne!(
            baseline, with_build_inc,
            "CARGO_BUILD_INCREMENTAL must participate in the build fingerprint"
        );

        let mut with_release_defaults = baseline_env.clone();
        with_release_defaults.profile_settings = RELEASE_PROFILE_DEFAULTS.to_vec();
        let defaults_fp =
            build_fingerprint(root, &package, &with_release_defaults).expect("defaults fp");
        assert_ne!(
            baseline, defaults_fp,
            "injected release profile settings must participate in the build fingerprint"
        );

        let mut with_profile_release_inc = baseline_env;
        with_profile_release_inc.cargo_overrides.push((
            "CARGO_PROFILE_RELEASE_INCREMENTAL".to_string(),
            "false".to_string(),
        ));
        let override_fp =
            build_fingerprint(root, &package, &with_profile_release_inc).expect("override fp");
        assert_ne!(
            baseline, override_fp,
            "CARGO_PROFILE_RELEASE_INCREMENTAL must participate in the build fingerprint"
        );
    }

    #[test]
    fn scaffold_release_profile_defaults_honors_configs_and_env() {
        let temp = temp_dir("scaffold-defaults");
        let parent = temp.path().join("parent");
        let root = parent.join("repo");
        let rules_dir = root.join(".polint/rules");
        let home = temp.path().join("cargo-home");
        std::fs::create_dir_all(&root).expect("create repo root");

        // An outer workspace Cargo.toml does not block standalone scaffold defaults.
        write(
            &root.join("Cargo.toml"),
            "[workspace]\nmembers = []\n\n[profile.release]\nincremental = false\n",
        );
        assert!(should_scaffold_release_profile_defaults_with(
            &rules_dir,
            &root,
            Some(home.clone()),
            |_| false,
        ));

        // Global build env vars override Cargo.toml at build time and must not
        // strip release profile defaults from committed scaffolded manifests.
        for global_env in ["CARGO_INCREMENTAL", "CARGO_BUILD_INCREMENTAL"] {
            assert!(
                should_scaffold_release_profile_defaults_with(
                    &rules_dir,
                    &root,
                    Some(home.clone()),
                    |name| name == global_env,
                ),
                "{global_env} must not suppress scaffolding release profile tables"
            );
        }

        for profile_env in [
            "CARGO_PROFILE_RELEASE_INCREMENTAL",
            "CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_INCREMENTAL",
        ] {
            assert!(
                !should_scaffold_release_profile_defaults_with(
                    &rules_dir,
                    &root,
                    Some(home.clone()),
                    |name| name == profile_env,
                ),
                "{profile_env} must suppress scaffolding release profile tables"
            );
        }

        // Unrelated release config still allows scaffolding the pair.
        write(
            &root.join(".cargo/config.toml"),
            "[profile.release]\nlto = \"thin\"\n",
        );
        assert!(should_scaffold_release_profile_defaults_with(
            &rules_dir,
            &root,
            Some(home.clone()),
            |_| false,
        ));

        // Conflicting, included, or malformed configs suppress scaffolding the pair.
        write(
            &root.join(".cargo/extra.toml"),
            "[build]\nincremental = false\n",
        );
        for blocking in [
            "[build]\nincremental = false\n",
            "[profile.release]\nincremental = false\n",
            "[profile.release.package.\"*\"]\nincremental = true\n",
            "include = [\"extra.toml\"]\n",
            "[profile.release\n",
        ] {
            write(&root.join(".cargo/config.toml"), blocking);
            assert!(
                !should_scaffold_release_profile_defaults_with(
                    &rules_dir,
                    &root,
                    Some(home.clone()),
                    |_| false,
                ),
                "blocking config must suppress scaffolding release profile tables: {blocking}"
            );
        }
        std::fs::remove_file(root.join(".cargo/config.toml")).expect("remove repo config");

        // Parent or Cargo home config also suppresses scaffolding the pair.
        write(&home.join("config.toml"), "[build]\nincremental = false\n");
        assert!(!should_scaffold_release_profile_defaults_with(
            &rules_dir,
            &root,
            Some(home.clone()),
            |_| false,
        ));
        std::fs::remove_file(home.join("config.toml")).expect("remove home config");

        write(
            &parent.join(".cargo/config"),
            "[profile.release]\nincremental = false\n",
        );
        assert!(!should_scaffold_release_profile_defaults_with(
            &rules_dir,
            &root,
            Some(home),
            |_| false,
        ));
    }

    #[test]
    fn reuse_coverage_rejects_target_patched_workspace_extra_inputs_and_wrappers() {
        // Target-specific external path dependency.
        {
            let temp = temp_dir("target-path");
            let root = temp.path();
            let package = rule_package(root);
            write(
                &package.join("Cargo.toml"),
                "[package]\nname = \"polint-local-rules\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [target.'cfg(unix)'.dependencies]\nhelper = { path = \"../../helper\" }\n\n[workspace]\n",
            );
            assert!(!shareable(&package, root));
        }

        // Patched external path dependency in manifest.
        {
            let temp = temp_dir("patch-path");
            let root = temp.path();
            let package = rule_package(root);
            write(
                &package.join("Cargo.toml"),
                "[package]\nname = \"polint-local-rules\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\npolint = \"0.6.2\"\n\n\
                 [patch.crates-io]\npolint = { path = \"../../polint\" }\n\n[workspace]\n",
            );
            assert!(!shareable(&package, root));
        }

        // Unresolved workspace-inherited dependency.
        {
            let temp = temp_dir("ws-unresolved");
            let root = temp.path();
            let package = rule_package(root);
            write(
                &root.join("Cargo.toml"),
                "[workspace]\nmembers = [\".polint/rules\"]\n",
            );
            write(
                &package.join("Cargo.toml"),
                "[package]\nname = \"polint-local-rules\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nmissing = { workspace = true }\n",
            );
            assert!(!shareable(&package, root));
        }

        // Extra build inputs: escaping `package.build`, `package.links`,
        // `build.rs` rerun directive, escaping `include_str!`, escaping
        // `#[path = ...]`, and non-`CARGO_PKG_*` compile-time `env!`.
        {
            let temp = temp_dir("extra-build-inputs");
            let root = temp.path();
            let package = rule_package(root);
            write(&root.join("outside.txt"), "secret\n");
            write(&root.join("outside.rs"), "pub fn f() {}\n");
            write(&package.join("assets/inside.txt"), "ok\n");

            // In-package relative include_str! stays eligible.
            write(
                &package.join("src/main.rs"),
                "const DATA: &str = include_str!(\"../assets/inside.txt\");\nfn main() { let _ = DATA; }\n",
            );
            assert!(
                shareable(&package, root),
                "in-package include_str! is covered by package walk"
            );

            // Escaping include_str! is declined.
            write(
                &package.join("src/main.rs"),
                "const DATA: &str = include_str!(\"../../../outside.txt\");\nfn main() { let _ = DATA; }\n",
            );
            assert!(!shareable(&package, root));

            // Escaping #[path = "..."] is declined.
            write(
                &package.join("src/main.rs"),
                "#[path = \"../../../outside.rs\"]\nmod ext;\nfn main() {}\n",
            );
            assert!(!shareable(&package, root));

            // Non-CARGO_PKG compile-time env! is declined.
            write(
                &package.join("src/main.rs"),
                "const TAG: &str = env!(\"CUSTOM_BUILD_TAG\");\nfn main() { let _ = TAG; }\n",
            );
            assert!(!shareable(&package, root));

            // Reset src/main.rs and test build.rs with rerun-if-changed.
            write(&package.join("src/main.rs"), "fn main() {}\n");
            write(
                &package.join("build.rs"),
                "fn main() { println!(\"cargo:rerun-if-changed=../../outside.txt\"); }\n",
            );
            assert!(!shareable(&package, root));
            std::fs::remove_file(package.join("build.rs")).unwrap();
            assert!(shareable(&package, root));

            // package.links is declined.
            write(
                &package.join("Cargo.toml"),
                "[package]\nname = \"polint-local-rules\"\nversion = \"0.1.0\"\nedition = \"2024\"\nlinks = \"native\"\n\n[workspace]\n",
            );
            assert!(!shareable(&package, root));

            // Escaping package.build is declined.
            write(
                &package.join("Cargo.toml"),
                "[package]\nname = \"polint-local-rules\"\nversion = \"0.1.0\"\nedition = \"2024\"\nbuild = \"../../outside.rs\"\n\n[workspace]\n",
            );
            assert!(!shareable(&package, root));
        }

        // Compiler and workspace wrappers via env or Cargo config decline reuse,
        // while an explicit empty env `RUSTC_WRAPPER=""` overrides a config wrapper.
        {
            let temp = temp_dir("wrappers");
            let root = temp.path();
            let package = rule_package(root);

            for var in [
                "RUSTC_WRAPPER",
                "CARGO_BUILD_RUSTC_WRAPPER",
                "RUSTC_WORKSPACE_WRAPPER",
                "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
            ] {
                let surface = prepare_reuse_surface_with(
                    &package,
                    root,
                    None,
                    &|name| (name == var).then(|| "wrapper-bin".to_string()),
                    &|| false,
                );
                assert!(
                    surface.is_none(),
                    "non-empty {var} must decline direct reuse"
                );
            }

            write(
                &root.join(".cargo/config.toml"),
                "[build]\nrustc-wrapper = \"sccache\"\n",
            );
            assert!(
                prepare_reuse_surface_with(&package, root, None, &|_| None, &|| false).is_none(),
                "config rustc-wrapper must decline direct reuse"
            );
            assert!(
                prepare_reuse_surface_with(
                    &package,
                    root,
                    None,
                    &|name| (name == "RUSTC_WRAPPER").then(String::new),
                    &|| false,
                )
                .is_some(),
                "explicit empty RUSTC_WRAPPER overrides config wrapper"
            );
        }
    }

    #[test]
    fn local_stamp_identity_separates_checkouts_targets_profiles_and_bins() {
        let temp = temp_dir("local-stamp-id");
        let root_a = temp.path().join("checkout-a");
        let root_b = temp.path().join("checkout-b");
        let pkg_a = rule_package(&root_a);
        let pkg_b = rule_package(&root_b);
        let target_a = temp.path().join("target-a");
        let target_b = temp.path().join("target-b");
        std::fs::create_dir_all(&target_a).unwrap();
        std::fs::create_dir_all(&target_b).unwrap();

        let surf_a = prepare_reuse_surface_with(&pkg_a, &root_a, None, &|_| None, &|| false)
            .expect("surface a");
        let surf_b = prepare_reuse_surface_with(&pkg_b, &root_b, None, &|_| None, &|| false)
            .expect("surface b");
        let env_rel = release_environment();
        let mut env_dev = release_environment();
        env_dev.profile = "dev".to_string();

        let id_a = surf_a
            .local_stamp_identity(&root_a, &target_a, &env_rel)
            .expect("id a");
        let id_b_same_target = surf_b
            .local_stamp_identity(&root_b, &target_a, &env_rel)
            .expect("id b");
        let id_a_other_target = surf_a
            .local_stamp_identity(&root_a, &target_b, &env_rel)
            .expect("id a target b");
        let id_a_dev = surf_a
            .local_stamp_identity(&root_a, &target_a, &env_dev)
            .expect("id a dev");

        assert_ne!(
            id_a, id_b_same_target,
            "different canonical checkouts must not share a local stamp identity"
        );
        assert_ne!(
            id_a, id_a_other_target,
            "different target directories must not share a local stamp identity"
        );
        assert_ne!(
            id_a, id_a_dev,
            "different profiles must not share a local stamp identity"
        );

        // Store fingerprints remain identical across identical checkouts.
        assert_eq!(
            surf_a.build_fingerprint(&root_a, &env_rel),
            surf_b.build_fingerprint(&root_b, &env_rel),
        );
    }

    #[cfg(unix)]
    fn write_dummy_binary(path: &Path, payload: &[u8]) {
        use std::os::unix::fs::PermissionsExt;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut bytes = b"\x7fELF\x02\x01\x01\x00".to_vec();
        bytes.extend_from_slice(payload);
        std::fs::write(path, bytes).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    fn base_rustup_memo_fixture(root: &Path) -> (ToolchainResolutionEnv, PathBuf, PathBuf) {
        let cwd = root.join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let cargo_home = root.join("cargo-home");
        let rustup_home = root.join("rustup-home");

        // Rustup proxies inside CARGO_HOME/bin (hard-linked to rustup).
        let proxy_rustup = cargo_home.join("bin/rustup");
        write_dummy_binary(&proxy_rustup, b"rustup-proxy-v1");
        std::fs::hard_link(&proxy_rustup, cargo_home.join("bin/rustc")).unwrap();
        std::fs::hard_link(&proxy_rustup, cargo_home.join("bin/cargo")).unwrap();

        // Installed toolchain `stable-test-host` and `nightly-test-host`.
        for (tc, tag) in [
            ("stable-test-host", b"stable-v1".as_slice()),
            ("nightly-test-host", b"nightly-v1".as_slice()),
        ] {
            let tc_dir = rustup_home.join("toolchains").join(tc);
            write_dummy_binary(&tc_dir.join("bin/rustc"), tag);
            write_dummy_binary(&tc_dir.join("bin/cargo"), tag);
            write(
                &tc_dir.join("lib/rustlib/multirust-config.toml"),
                &format!("config_version = \"1\"\n# {tc}\n"),
            );
            write(&rustup_home.join("update-hashes").join(tc), "hash-v1\n");
        }
        write(
            &rustup_home.join("settings.toml"),
            "version = \"12\"\ndefault_toolchain = \"stable-test-host\"\ndefault_host_triple = \"test-host\"\n",
        );

        let env = ToolchainResolutionEnv {
            invocation_cwd: cwd,
            rule_pkg_dir: None,
            polint_cargo: None,
            cargo_env: None,
            rustc_env: None,
            cargo_build_rustc: None,
            rustc_wrapper: None,
            cargo_build_rustc_wrapper: None,
            rustc_workspace_wrapper: None,
            cargo_build_rustc_workspace_wrapper: None,
            path_env: Some(cargo_home.join("bin").to_string_lossy().into_owned()),
            pathext_env: None,
            polint_rules_toolchain: None,
            rustup_toolchain: None,
            rustup_home: Some(rustup_home.to_string_lossy().into_owned()),
            cargo_home: Some(cargo_home.to_string_lossy().into_owned()),
            home: Some(root.to_string_lossy().into_owned()),
            userprofile: None,
            unmodeled_rustup_override: false,
            non_utf8_input: false,
        };
        (env, rustup_home, cargo_home)
    }

    #[cfg(unix)]
    #[test]
    fn toolchain_memo_hits_when_stable_and_invalidates_on_every_resolution_change() {
        use std::os::unix::fs::symlink;

        let temp = temp_dir("toolchain-memo");
        let root = temp.path();
        let (mut env, rustup_home, cargo_home) = base_rustup_memo_fixture(root);
        let memo_path = root.join("memo").join(TOOLCHAIN_MEMO_FILE_NAME);
        let probe_count = std::cell::Cell::new(0_u32);

        let resolve_once = |env: &ToolchainResolutionEnv, tag: &str| -> ToolchainMemoOutcome {
            let mut ran_probe = false;
            let (id, outcome) = resolve_toolchain_with_probe(env, &memo_path, |_, _, tc| {
                ran_probe = true;
                Some(ToolchainIdentity {
                    rustc: format!("rustc {tag}"),
                    cargo: format!("cargo {tag}"),
                    rustup_toolchain: tc.map(str::to_string),
                })
            })
            .expect("toolchain resolution");
            if ran_probe {
                probe_count.set(probe_count.get() + 1);
                assert_eq!(id.rustc, format!("rustc {tag}"));
            }
            outcome
        };

        // 1. Cold miss probes once and records memo; immediate second call hits with zero probes.
        assert_eq!(resolve_once(&env, "v1"), ToolchainMemoOutcome::MissProbed);
        assert_eq!(probe_count.get(), 1);
        assert_eq!(resolve_once(&env, "stale"), ToolchainMemoOutcome::Hit);
        assert_eq!(probe_count.get(), 1);

        // 2. Invocation cwd change invalidates memo.
        let other_cwd = root.join("other-repo");
        std::fs::create_dir_all(&other_cwd).unwrap();
        let mut cwd_env = env.clone();
        cwd_env.invocation_cwd = other_cwd;
        assert_eq!(
            resolve_once(&cwd_env, "other-cwd"),
            ToolchainMemoOutcome::MissProbed
        );
        assert_eq!(probe_count.get(), 2);
        // Original cwd entry is still cached in bounded memo.
        assert_eq!(resolve_once(&env, "stale"), ToolchainMemoOutcome::Hit);

        // 3. PATH change (and shadowing binary dropped earlier in PATH) invalidates memo.
        let shadow_dir = root.join("shadow-bin");
        std::fs::create_dir_all(&shadow_dir).unwrap();
        let mut path_env = env.clone();
        path_env.path_env = Some(format!(
            "{}:{}",
            shadow_dir.display(),
            cargo_home.join("bin").display()
        ));
        assert_eq!(
            resolve_once(&path_env, "path-1"),
            ToolchainMemoOutcome::MissProbed
        );
        assert_eq!(resolve_once(&path_env, "stale"), ToolchainMemoOutcome::Hit);
        write_dummy_binary(&shadow_dir.join("rustc"), b"shadow-rustc");
        assert_eq!(
            resolve_once(&path_env, "path-shadowed"),
            ToolchainMemoOutcome::MissProbed
        );
        assert_eq!(resolve_once(&path_env, "stale"), ToolchainMemoOutcome::Hit);

        // 4. rustup settings.toml change invalidates memo.
        write(
            &rustup_home.join("settings.toml"),
            "version = \"12\"\ndefault_toolchain = \"nightly-test-host\"\ndefault_host_triple = \"test-host\"\n",
        );
        assert_eq!(
            resolve_once(&env, "settings-nightly"),
            ToolchainMemoOutcome::MissProbed
        );
        assert_eq!(resolve_once(&env, "stale"), ToolchainMemoOutcome::Hit);

        // 5. Override file addition, edit, and removal invalidate memo independently.
        let tc_file = env.invocation_cwd.join("rust-toolchain.toml");
        write(&tc_file, "[toolchain]\nchannel = \"stable\"\n");
        assert_eq!(
            resolve_once(&env, "override-add"),
            ToolchainMemoOutcome::MissProbed
        );
        assert_eq!(resolve_once(&env, "stale"), ToolchainMemoOutcome::Hit);
        write(&tc_file, "[toolchain]\nchannel = \"nightly\"\n");
        assert_eq!(
            resolve_once(&env, "override-edit"),
            ToolchainMemoOutcome::MissProbed
        );
        std::fs::remove_file(&tc_file).unwrap();
        assert_eq!(
            resolve_once(&env, "override-remove"),
            ToolchainMemoOutcome::MissProbed
        );
        assert_eq!(resolve_once(&env, "stale"), ToolchainMemoOutcome::Hit);

        // 6. Floating update behind an unchanged proxy invalidates memo (real
        //    executable modified in place, update-hash edited, manifest edited).
        let real_rustc = rustup_home.join("toolchains/nightly-test-host/bin/rustc");
        write_dummy_binary(&real_rustc, b"nightly-v2-updated-in-place");
        assert_eq!(
            resolve_once(&env, "floating-bin-update"),
            ToolchainMemoOutcome::MissProbed
        );
        assert_eq!(resolve_once(&env, "stale"), ToolchainMemoOutcome::Hit);

        write(
            &rustup_home.join("update-hashes/nightly-test-host"),
            "hash-v2\n",
        );
        assert_eq!(
            resolve_once(&env, "floating-hash-update"),
            ToolchainMemoOutcome::MissProbed
        );
        assert_eq!(resolve_once(&env, "stale"), ToolchainMemoOutcome::Hit);

        write(
            &rustup_home.join("toolchains/nightly-test-host/lib/rustlib/multirust-config.toml"),
            "config_version = \"1\"\n# updated\n",
        );
        assert_eq!(
            resolve_once(&env, "floating-manifest-update"),
            ToolchainMemoOutcome::MissProbed
        );
        assert_eq!(resolve_once(&env, "stale"), ToolchainMemoOutcome::Hit);

        // 7. Linked toolchain symlink re-pointing invalidates memo.
        let linked_a = root.join("linked-a");
        let linked_b = root.join("linked-b");
        write_dummy_binary(&linked_a.join("bin/rustc"), b"linked-a");
        write_dummy_binary(&linked_a.join("bin/cargo"), b"linked-a");
        write_dummy_binary(&linked_b.join("bin/rustc"), b"linked-b");
        write_dummy_binary(&linked_b.join("bin/cargo"), b"linked-b");
        let link_slot = rustup_home.join("toolchains/custom-link");
        symlink(&linked_a, &link_slot).unwrap();
        env.polint_rules_toolchain = Some("custom-link".to_string());
        assert_eq!(
            resolve_once(&env, "linked-a"),
            ToolchainMemoOutcome::MissProbed
        );
        assert_eq!(resolve_once(&env, "stale"), ToolchainMemoOutcome::Hit);
        std::fs::remove_file(&link_slot).unwrap();
        symlink(&linked_b, &link_slot).unwrap();
        assert_eq!(
            resolve_once(&env, "linked-b"),
            ToolchainMemoOutcome::MissProbed
        );
        assert_eq!(resolve_once(&env, "stale"), ToolchainMemoOutcome::Hit);

        // 8. Same-name binary replacement (direct binary, new inode/bytes) invalidates memo.
        let direct_bin_dir = root.join("direct-bin");
        let direct_rustc = direct_bin_dir.join("rustc");
        let direct_cargo = direct_bin_dir.join("cargo");
        write_dummy_binary(&direct_rustc, b"direct-v1");
        write_dummy_binary(&direct_cargo, b"direct-cargo-v1");
        let mut direct_env = env;
        direct_env.rustc_env = Some(direct_rustc.to_string_lossy().into_owned());
        direct_env.polint_cargo = Some(direct_cargo.to_string_lossy().into_owned());
        assert_eq!(
            resolve_once(&direct_env, "direct-v1"),
            ToolchainMemoOutcome::MissProbed
        );
        assert_eq!(
            resolve_once(&direct_env, "stale"),
            ToolchainMemoOutcome::Hit
        );
        let replacement = direct_bin_dir.join("rustc.new");
        write_dummy_binary(&replacement, b"direct-v2-replaced");
        std::fs::rename(&replacement, &direct_rustc).unwrap();
        assert_eq!(
            resolve_once(&direct_env, "direct-v2"),
            ToolchainMemoOutcome::MissProbed
        );
        assert_eq!(
            resolve_once(&direct_env, "stale"),
            ToolchainMemoOutcome::Hit
        );

        // 9. Corrupt memo falls back to probes and atomically heals itself.
        std::fs::write(&memo_path, b"{corrupt json").unwrap();
        assert_eq!(
            resolve_once(&direct_env, "healed"),
            ToolchainMemoOutcome::MissProbed
        );
        assert_eq!(
            resolve_once(&direct_env, "stale"),
            ToolchainMemoOutcome::Hit
        );

        // 10. Unprovable wrapper/script selections bypass memo and run probes directly.
        let script_cargo = root.join("wrapper-cargo.sh");
        write(&script_cargo, "#!/bin/sh\necho cargo 1.0.0\n");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script_cargo, std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let mut script_env = direct_env.clone();
        script_env.polint_cargo = Some(script_cargo.to_string_lossy().into_owned());
        assert_eq!(
            resolve_once(&script_env, "script"),
            ToolchainMemoOutcome::Bypassed("script_executable")
        );

        let mut wrapper_env = direct_env;
        wrapper_env.rustc_wrapper = Some("sccache".to_string());
        assert_eq!(
            resolve_once(&wrapper_env, "wrapper"),
            ToolchainMemoOutcome::Bypassed("compiler_wrapper")
        );
    }

    #[test]
    fn reuse_gate_rejects_build_scripts_proc_macros_delimiters_whitespace_and_cfg_attr_path() {
        // 1. Default `build.rs` and custom `package.build` on root or nested crate decline reuse.
        {
            let temp = temp_dir("gate-build-script");
            let root = temp.path();
            let package = rule_package(root);
            write(&package.join("build.rs"), "fn main() {}\n");
            assert!(
                !shareable(&package, root),
                "root build.rs must decline reuse"
            );

            // Explicit `package.build = false` disables Cargo's build.rs discovery.
            write(
                &package.join("Cargo.toml"),
                "[package]\nname = \"polint-local-rules\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
                 build = false\n\n[dependencies]\npolint = \"0.3.1\"\n\n[workspace]\n",
            );
            assert!(
                shareable(&package, root),
                "build = false with unused build.rs remains self-contained"
            );

            // Explicit custom build script declines reuse.
            write(
                &package.join("Cargo.toml"),
                "[package]\nname = \"polint-local-rules\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
                 build = \"gen.rs\"\n\n[dependencies]\npolint = \"0.3.1\"\n\n[workspace]\n",
            );
            write(&package.join("gen.rs"), "fn main() {}\n");
            assert!(
                !shareable(&package, root),
                "custom package.build must decline reuse"
            );
        }

        // 2. Nested crate with `build.rs` or `[lib] proc-macro = true` declines reuse.
        for nested_manifest in [
            "[package]\nname = \"sub\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\nproc-macro = true\n",
            "[package]\nname = \"sub\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\nproc_macro = true\n",
            "[package]\nname = \"sub\"\nversion = \"0.1.0\"\nedition = \"2024\"\nbuild = \"custom.rs\"\n",
        ] {
            let temp = temp_dir("gate-nested-proc-macro");
            let root = temp.path();
            let package = rule_package(root);
            write(
                &package.join("Cargo.toml"),
                "[package]\nname = \"polint-local-rules\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nsub = { path = \"sub\" }\n\n[workspace]\n",
            );
            write(&package.join("sub/Cargo.toml"), nested_manifest);
            write(&package.join("sub/src/lib.rs"), "pub fn x() {}\n");
            assert!(
                !shareable(&package, root),
                "nested proc-macro or custom build manifest must decline reuse: {nested_manifest}"
            );
        }
        {
            let temp = temp_dir("gate-nested-build-rs");
            let root = temp.path();
            let package = rule_package(root);
            write(
                &package.join("Cargo.toml"),
                "[package]\nname = \"polint-local-rules\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nsub = { path = \"sub\" }\n\n[workspace]\n",
            );
            write(
                &package.join("sub/Cargo.toml"),
                "[package]\nname = \"sub\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            );
            write(&package.join("sub/src/lib.rs"), "pub fn x() {}\n");
            write(&package.join("sub/build.rs"), "fn main() {}\n");
            assert!(
                !shareable(&package, root),
                "nested crate build.rs must decline reuse"
            );
        }

        // 3–6. Whitespace/comments before `!`, non-paren delimiters (`[...]` / `{...}`),
        //      non-literal macro args, `env!{...}` / `option_env![...]`, and
        //      `#[cfg_attr(..., path = ...)]` all decline reuse.
        for bad_source in [
            "const S: &str = include_str ! (\"../../../outside.txt\");\nfn main() {}\n",
            "const S: &str = include_str /* comment */ ! (\"../../../outside.txt\");\nfn main() {}\n",
            "const S: &str = include_str![\"local.txt\"];\nfn main() {}\n",
            "const S: &str = include_str!{\"local.txt\"};\nfn main() {}\n",
            "const B: &[u8] = include_bytes![\"local.txt\"];\nfn main() {}\n",
            "include!{\"local.rs\"}\nfn main() {}\n",
            "const S: &str = include_str!(concat!(\"local\", \".txt\"));\nfn main() {}\n",
            "const V: &str = env!{\"CARGO_PKG_VERSION\"};\nfn main() {}\n",
            "const V: &str = env ! [\"CARGO_PKG_VERSION\"];\nfn main() {}\n",
            "const V: Option<&str> = option_env!{\"CARGO_PKG_VERSION\"};\nfn main() {}\n",
            "const V: Option<&str> = option_env ! (\"OUTSIDE_SECRET\");\nfn main() {}\n",
            "#[cfg_attr(unix, path = \"local.rs\")] mod m;\nfn main() {}\n",
            "#[cfg_attr(all(), path = \"../../../outside.rs\")] mod m;\nfn main() {}\n",
            "#[cfg_attr(unix, cfg_attr(target_arch = \"aarch64\", path = \"local.rs\"))] mod m;\nfn main() {}\n",
        ] {
            let temp = temp_dir("gate-rust-syntax");
            let root = temp.path();
            let package = rule_package(root);
            write(&package.join("src/local.txt"), "hello\n");
            write(&package.join("src/local.rs"), "pub fn ok() {}\n");
            write(&package.join("src/main.rs"), bad_source);
            assert!(
                !shareable(&package, root),
                "unresolved macro/attribute form must decline reuse: {bad_source}"
            );
        }

        // Positive sanity checks: in-package plain/raw `include_str!(...)`,
        // `env!("CARGO_PKG_VERSION", "err")`, in-package `#[path = "local.rs"]`,
        // and commented/quoted macro names stay eligible.
        let temp = temp_dir("gate-rust-safe");
        let root = temp.path();
        let package = rule_package(root);
        write(&package.join("src/local.txt"), "hello\n");
        write(&package.join("src/local.rs"), "pub fn ok() {}\n");
        write(
            &package.join("src/main.rs"),
            "// include_str!(\"../../../outside.txt\")\n\
             /* env!{\"SECRET\"} */\n\
             #[path = \"local.rs\"] mod m;\n\
             const A: &str = include_str!(\"local.txt\");\n\
             const B: &str = include_str!(r\"local.txt\");\n\
             const V: &str = env!(\"CARGO_PKG_VERSION\", \"missing version\");\n\
             const LIT: &str = \"include_str!{\\\"../x\\\"} env!{\\\"SECRET\\\"}\";\n\
             fn main() { let _ = (A, B, V, LIT); }\n",
        );
        assert!(
            shareable(&package, root),
            "in-package literal includes, CARGO_PKG_* env!, comments, and string literals stay eligible"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rustup_precedence_prefers_closer_cwd_toolchain_file_over_ancestor_override() {
        let temp = temp_dir("rustup-precedence");
        let root = temp.path();
        let (mut env, rustup_home, _) = base_rustup_memo_fixture(root);
        let memo_path = root.join("memo").join(TOOLCHAIN_MEMO_FILE_NAME);

        // Parent directory has a rustup directory override -> `nightly-test-host`.
        // Closer child directory has `rust-toolchain.toml` -> `stable-test-host`.
        let parent_dir = root.join("workspace");
        let child_dir = parent_dir.join("child-app");
        std::fs::create_dir_all(&child_dir).unwrap();
        let canonical_parent = std::fs::canonicalize(&parent_dir).unwrap();
        write(
            &rustup_home.join("settings.toml"),
            &format!(
                "version = \"12\"\ndefault_toolchain = \"stable-test-host\"\n\
                 default_host_triple = \"test-host\"\n\n\
                 [overrides]\n\"{}\" = \"nightly-test-host\"\n",
                canonical_parent.to_string_lossy()
            ),
        );
        write(
            &child_dir.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"stable-test-host\"\n",
        );

        env.invocation_cwd = child_dir.clone();
        let resolve_tag = |tag: &str| {
            resolve_toolchain_with_probe(&env, &memo_path, |_, _, tc| {
                Some(ToolchainIdentity {
                    rustc: format!("rustc {tag}"),
                    cargo: format!("cargo {tag}"),
                    rustup_toolchain: tc.map(str::to_string),
                })
            })
            .expect("resolve")
            .1
        };

        assert_eq!(resolve_tag("v1"), ToolchainMemoOutcome::MissProbed);
        assert_eq!(resolve_tag("stale"), ToolchainMemoOutcome::Hit);

        // Mutating the `stable-test-host` binary MUST invalidate the memo,
        // proving `child-app/rust-toolchain.toml` won over `workspace` override!
        write_dummy_binary(
            &rustup_home.join("toolchains/stable-test-host/bin/rustc"),
            b"stable-v2-updated",
        );
        assert_eq!(
            resolve_tag("v2"),
            ToolchainMemoOutcome::MissProbed,
            "closer cwd rust-toolchain.toml must beat ancestor settings.toml override"
        );
        assert_eq!(resolve_tag("stale"), ToolchainMemoOutcome::Hit);

        // Removing the closer `rust-toolchain.toml` falls back to the ancestor
        // override (`nightly-test-host`) and invalidates the memo.
        std::fs::remove_file(child_dir.join("rust-toolchain.toml")).unwrap();
        assert_eq!(resolve_tag("v3"), ToolchainMemoOutcome::MissProbed);
        assert_eq!(resolve_tag("stale"), ToolchainMemoOutcome::Hit);

        // Now mutating `nightly-test-host` invalidates the memo.
        write_dummy_binary(
            &rustup_home.join("toolchains/nightly-test-host/bin/rustc"),
            b"nightly-v2-updated",
        );
        assert_eq!(resolve_tag("v4"), ToolchainMemoOutcome::MissProbed);

        // When BOTH a directory override and a `rust-toolchain.toml` exist at
        // the SAME directory, the override wins.
        let canonical_child = std::fs::canonicalize(&child_dir).unwrap();
        write(
            &rustup_home.join("settings.toml"),
            &format!(
                "version = \"12\"\ndefault_toolchain = \"stable-test-host\"\n\
                 default_host_triple = \"test-host\"\n\n\
                 [overrides]\n\"{}\" = \"nightly-test-host\"\n",
                canonical_child.to_string_lossy()
            ),
        );
        write(
            &child_dir.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"stable-test-host\"\n",
        );
        assert_eq!(resolve_tag("v5"), ToolchainMemoOutcome::MissProbed);
        assert_eq!(resolve_tag("stale"), ToolchainMemoOutcome::Hit);
        write_dummy_binary(
            &rustup_home.join("toolchains/nightly-test-host/bin/rustc"),
            b"nightly-v3-same-dir-override",
        );
        assert_eq!(
            resolve_tag("v6"),
            ToolchainMemoOutcome::MissProbed,
            "same-directory override must win over same-directory rust-toolchain.toml"
        );
    }

    #[test]
    fn resolved_home_is_platform_strict_and_early_bypass_honors_config_build_rustc() {
        let temp = temp_dir("home-and-early-bypass");
        let root = temp.path();
        let cwd = root.join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let custom_rustc = root.join("custom/rustc");
        write(
            &cwd.join(".cargo/config.toml"),
            &format!(
                "[build]\nrustc = \"{}\"\n",
                custom_rustc.to_string_lossy().replace('\\', "/")
            ),
        );

        let env = ToolchainResolutionEnv {
            invocation_cwd: cwd,
            rule_pkg_dir: None,
            polint_cargo: None,
            cargo_env: None,
            rustc_env: None,
            cargo_build_rustc: None,
            rustc_wrapper: None,
            cargo_build_rustc_wrapper: None,
            rustc_workspace_wrapper: None,
            cargo_build_rustc_workspace_wrapper: None,
            path_env: None,
            pathext_env: None,
            polint_rules_toolchain: None,
            rustup_toolchain: None,
            rustup_home: None,
            cargo_home: None,
            #[cfg(windows)]
            home: Some("C:\\wrong-unix-home".to_string()),
            #[cfg(not(windows))]
            home: None,
            #[cfg(windows)]
            userprofile: None,
            #[cfg(not(windows))]
            userprofile: Some("/wrong-windows-profile".to_string()),
            unmodeled_rustup_override: true,
            non_utf8_input: false,
        };

        assert_eq!(
            env.resolved_home(),
            None,
            "resolved_home must fail closed when the platform primary home variable is unset"
        );

        let memo_path = root.join("memo").join(TOOLCHAIN_MEMO_FILE_NAME);
        let mut probed_rustc = None;
        let (_, outcome) = resolve_toolchain_with_probe(&env, &memo_path, |rustc, _, _| {
            probed_rustc = Some(rustc.to_string());
            Some(ToolchainIdentity {
                rustc: "rustc custom".to_string(),
                cargo: "cargo 1.95".to_string(),
                rustup_toolchain: None,
            })
        })
        .expect("bypass probe");
        assert_eq!(
            outcome,
            ToolchainMemoOutcome::Bypassed("unmodeled_rustup_env")
        );
        assert_eq!(
            probed_rustc.as_deref(),
            Some(custom_rustc.to_string_lossy().replace('\\', "/").as_str()),
            "early memo bypass must still honor Cargo config [build].rustc"
        );
    }
}
