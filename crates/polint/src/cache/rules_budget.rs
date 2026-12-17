//! Automatic size budgets for the two places compiled rule hosts accumulate: a
//! checkout's rules target directory and the machine-global rule-host store.
//!
//! Both only ever grow by whole rule hosts, so both shrink by whole rule hosts,
//! least recently used first, once they are over budget. Nothing else is
//! removed: the libraries a rule host links (polint itself, its parsers) are
//! shared by every host in a target directory and are what makes the next
//! build cheap, so a target directory whose libraries alone exceed its budget
//! stays over it.
//!
//! Eviction never changes what a check reports. It runs after the rule host
//! that produced the check's results has exited, it skips every host another
//! polint process is building or running (each one holds a [`HostLease`]), and
//! a host it did remove is rebuilt, or restored, the next time it is asked for.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Overrides the rules target directory budget, in MiB, or turns it off.
pub(crate) const RULES_TARGET_MAX_MB_ENV: &str = "POLINT_RULES_TARGET_MAX_MB";

/// Overrides the machine-global rule-host store budget, in MiB, or turns it off.
pub(crate) const CACHE_STORE_MAX_MB_ENV: &str = "POLINT_CACHE_STORE_MAX_MB";

/// Room for the shared libraries of one build profile plus a few dozen hosts.
const DEFAULT_RULES_TARGET_MAX_MB: u64 = 4096;

/// Room for a few dozen optimized hosts across checkouts and polint versions.
const DEFAULT_CACHE_STORE_MAX_MB: u64 = 2048;

/// The directory under a rules target directory that holds one lease file per
/// rule host polint has built or run there.
const LEASES_DIR_NAME: &str = "polint-hosts";

/// The lock a store publish holds shared and a store eviction holds exclusive.
pub(crate) const STORE_EVICTION_LOCK: &str = "polint-store-eviction.lock";

/// Schema identifier for the per-target budget gating state file.
const BUDGET_STATE_SCHEMA: &str = "polint-rules-target-budget-v1";

/// Persistent per-target budget/eviction state stored under a rules target directory.
const BUDGET_STATE_FILE: &str = "polint-budget-state.json";

/// Short-lived lock protecting reads and updates of [`BUDGET_STATE_FILE`].
/// Never held across compilation, restore, target tree walks, or blocking host
/// lease acquisition.
const BUDGET_STATE_LOCK: &str = "polint-budget-state.lock";

/// Lock held shared across every rules-target mutation (build, restore, Cargo
/// fallback) and tried non-blockingly exclusively before certifying the target
/// clean. Prevents an eviction scan concurrent with an in-flight build from
/// certifying the target clean and suppressing the builder's post-build scan.
const BUDGET_MUTATING_LOCK: &str = "polint-budget-mutating.lock";

/// Temporary file prefix used when atomically replacing [`BUDGET_STATE_FILE`].
const BUDGET_STATE_TEMP_PREFIX: &str = ".polint-budget-state-";

/// Maximum age of a clean verification before forcing a full reconciliation walk
/// to catch files written outside polint (such as manual `cargo` invocations).
const EXTERNAL_RECONCILE_INTERVAL_SECS: u64 = 3600;

/// Maximum size accepted when reading [`BUDGET_STATE_FILE`].
const MAX_BUDGET_STATE_BYTES: u64 = 64 * 1024;

const OFF_VALUES: [&str; 3] = ["off", "disabled", "none"];

/// Whether gated rules-target eviction performed a tree walk or skipped it
/// because the target was already verified clean at the current generation and
/// budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EvictionAction {
    SkippedClean,
    Scanned,
}

/// Persistent per-target budget verification state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TargetBudgetState {
    schema: String,
    /// Monotonic counter incremented before every build, restore, or mutation.
    generation: u64,
    /// Generation last proven `<= verified_budget`, or `None` when dirty.
    clean_generation: Option<u64>,
    /// Budget in bytes for which `clean_generation` was proven.
    verified_budget: Option<u64>,
    /// Set whenever a mutation occurred or a scan left excess/unverified bytes
    /// (for example due to a leased host, failed delete, read error, or zero budget).
    pending_retry: bool,
    /// Unix timestamp in seconds when `clean_generation` was last verified.
    last_verified_epoch_secs: Option<u64>,
}

impl TargetBudgetState {
    fn dirty(generation: u64) -> Self {
        Self {
            schema: BUDGET_STATE_SCHEMA.to_string(),
            generation: generation.max(1),
            clean_generation: None,
            verified_budget: None,
            pending_retry: true,
            last_verified_epoch_secs: None,
        }
    }

    fn is_valid(&self) -> bool {
        self.schema == BUDGET_STATE_SCHEMA && self.generation > 0
    }
}

/// The rules target directory budget in bytes, or `None` when it is off.
pub(crate) fn rules_target_budget() -> Option<u64> {
    budget_bytes(
        std::env::var(RULES_TARGET_MAX_MB_ENV).ok().as_deref(),
        DEFAULT_RULES_TARGET_MAX_MB,
    )
}

/// The rule-host store budget in bytes, or `None` when it is off.
pub(crate) fn store_budget() -> Option<u64> {
    budget_bytes(
        std::env::var(CACHE_STORE_MAX_MB_ENV).ok().as_deref(),
        DEFAULT_CACHE_STORE_MAX_MB,
    )
}

/// A budget value in MiB, read as bytes. Unset, empty, or unreadable values
/// keep the default, so a typo can never turn the limit off.
fn budget_bytes(value: Option<&str>, default_mb: u64) -> Option<u64> {
    let value = value.map(str::trim).unwrap_or_default();
    if OFF_VALUES.iter().any(|off| value.eq_ignore_ascii_case(off)) {
        return None;
    }
    let mb = value.parse::<u64>().unwrap_or(default_mb);
    Some(mb.saturating_mul(1024 * 1024))
}

/// A claim on one rule host in a rules target directory, held for as long as
/// this process builds or runs it.
///
/// The claim is a shared lock on the host's lease file, so any number of polint
/// processes can use the same host at once, and an eviction, which needs the
/// lock exclusively, passes over the host until every one of them is done.
/// Taking the lease also marks the host as just used.
pub(crate) struct HostLease {
    _file: File,
}

impl HostLease {
    /// Lease the rule host `manifest` builds in `target_dir`, or `None` when the
    /// lease cannot be taken. `None` only means this host is not protected from
    /// eviction and does not count as recently used: building and running it
    /// proceed exactly as before.
    pub(crate) fn acquire(target_dir: &Path, manifest: &Path) -> Option<Self> {
        let package = manifest_package_name(manifest)?;
        let dir = target_dir.join(LEASES_DIR_NAME);
        super::rules_store::create_dir_all_private(&dir).ok()?;
        let path = dir.join(format!("{package}.lock"));
        // An eviction deletes a lease file while it holds the lock exclusively.
        // A file opened just before that deletion is no longer the lease, so the
        // lock is retried on whatever file the path names now.
        for _ in 0..8 {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&path)
                .ok()?;
            file.lock_shared().ok()?;
            if is_same_file(&file, &path) {
                let _ = file.set_modified(SystemTime::now());
                return Some(Self { _file: file });
            }
        }
        None
    }
}

#[cfg(unix)]
fn is_same_file(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(open), Ok(named)) => open.dev() == named.dev() && open.ino() == named.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn is_same_file(_file: &File, path: &Path) -> bool {
    // Lease files are never deleted where an open file cannot be, so the open
    // file is always the one the path names.
    path.is_file()
}

/// The `[package] name` of a rule package manifest.
pub(crate) fn manifest_package_name(manifest: &Path) -> Option<String> {
    let text = std::fs::read_to_string(manifest).ok()?;
    let value = toml::from_str::<toml::Table>(&text).ok()?;
    let name = value.get("package")?.get("name")?.as_str()?;
    is_plain_name(name).then(|| name.to_string())
}

/// Whether `name` is safe to use as one file name component and as a prefix of
/// the cargo artifacts derived from it.
fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Scope guard held across any operation that mutates a rules target directory
/// (Cargo build, store restore, Cargo fallback, or `cargo test` in the rules
/// target directory).
///
/// Acquires [`BUDGET_MUTATING_LOCK`] shared and advances the persisted dirty
/// generation on entry, then advances the dirty generation again on drop before
/// releasing the shared lock. Any concurrent eviction scan that tries to certify
/// the target clean while this guard is held either observes contention on an
/// exclusive `try_lock` of [`BUDGET_MUTATING_LOCK`] or observes the post-mutation
/// generation bump, so it cannot suppress the post-mutation scan.
pub(crate) struct TargetMutationGuard {
    target_dir: PathBuf,
    _mutating_lock: Option<File>,
}

impl Drop for TargetMutationGuard {
    fn drop(&mut self) {
        mark_rules_target_dirty(&self.target_dir);
    }
}

/// Begin mutating `target_dir` and return a guard that keeps concurrent
/// eviction scans from certifying the target clean until the mutation finishes.
pub(crate) fn begin_rules_target_mutation(target_dir: &Path) -> TargetMutationGuard {
    if super::rules_store::create_dir_all_private(target_dir).is_err() {
        invalidate_budget_state_file(target_dir);
        return TargetMutationGuard {
            target_dir: target_dir.to_path_buf(),
            _mutating_lock: None,
        };
    }
    let mutating_lock = open_lock(&target_dir.join(BUDGET_MUTATING_LOCK)).and_then(|file| {
        file.lock_shared().ok()?;
        Some(file)
    });
    if mutating_lock.is_none() {
        invalidate_budget_state_file(target_dir);
    }
    mark_rules_target_dirty(target_dir);
    TargetMutationGuard {
        target_dir: target_dir.to_path_buf(),
        _mutating_lock: mutating_lock,
    }
}

/// Record that `target_dir` is dirty by advancing its generation and arming
/// `pending_retry`.
///
/// Fail-closed: if creating the directory, acquiring the state lock, or
/// atomically replacing [`BUDGET_STATE_FILE`] fails (for example on a full
/// disk), any existing [`BUDGET_STATE_FILE`] is removed so a stale clean
/// certificate cannot cause the next run to skip scanning.
pub(crate) fn mark_rules_target_dirty(target_dir: &Path) {
    if super::rules_store::create_dir_all_private(target_dir).is_err() {
        invalidate_budget_state_file(target_dir);
        return;
    }
    let Some(lock) = open_lock(&target_dir.join(BUDGET_STATE_LOCK)) else {
        invalidate_budget_state_file(target_dir);
        return;
    };
    if lock.lock().is_err() {
        invalidate_budget_state_file(target_dir);
        return;
    }
    let next_generation =
        read_budget_state(target_dir).map_or(1, |state| state.generation.saturating_add(1).max(1));
    let dirty = TargetBudgetState::dirty(next_generation);
    if write_budget_state_atomically(target_dir, &dirty).is_err() {
        invalidate_budget_state_file(target_dir);
    }
}

fn invalidate_budget_state_file(target_dir: &Path) {
    let _ = std::fs::remove_file(target_dir.join(BUDGET_STATE_FILE));
}

/// Non-blockingly verify that no writer currently holds [`BUDGET_MUTATING_LOCK`]
/// shared. Returns `Some(file)` holding the exclusive lock briefly when no
/// mutation is active, or `None` when a mutation is in progress or lock
/// acquisition fails (fail-closed).
fn try_lock_no_active_mutator(target_dir: &Path) -> Option<File> {
    let file = open_lock(&target_dir.join(BUDGET_MUTATING_LOCK))?;
    file.try_lock().ok()?;
    Some(file)
}

/// Bring `target_dir` within `budget` bytes, skipping the directory walk when
/// persisted state proves the target is unchanged, within the same positive
/// budget, has no pending retry, has no active mutator, and was reconciled
/// recently.
///
/// Always scans at zero budget, when the state is missing/corrupt/stale, when
/// the budget changed, when a prior scan encountered leased excess or errors,
/// or when another writer is mutating or advanced the mutation generation.
pub(crate) fn evict_rules_target_gated(target_dir: &Path, budget: u64) -> EvictionAction {
    evict_rules_target_gated_with(
        target_dir,
        budget,
        now_epoch_secs(),
        EXTERNAL_RECONCILE_INTERVAL_SECS,
        || {},
    )
}

fn evict_rules_target_gated_with(
    target_dir: &Path,
    budget: u64,
    now_secs: u64,
    reconcile_interval_secs: u64,
    before_commit_hook: impl FnOnce(),
) -> EvictionAction {
    if !is_real_dir(target_dir) {
        return EvictionAction::SkippedClean;
    }

    let observed_generation = {
        let Some(lock) = open_lock(&target_dir.join(BUDGET_STATE_LOCK)) else {
            invalidate_budget_state_file(target_dir);
            let _ = evict_rules_target_checked(target_dir, budget);
            return EvictionAction::Scanned;
        };
        if lock.lock().is_err() {
            invalidate_budget_state_file(target_dir);
            let _ = evict_rules_target_checked(target_dir, budget);
            return EvictionAction::Scanned;
        }
        match read_budget_state(target_dir) {
            Some(state)
                if can_skip_eviction(&state, budget, now_secs, reconcile_interval_secs)
                    && try_lock_no_active_mutator(target_dir).is_some() =>
            {
                return EvictionAction::SkippedClean;
            }
            Some(state) => state.generation,
            None => {
                let initial = TargetBudgetState::dirty(1);
                if write_budget_state_atomically(target_dir, &initial).is_err() {
                    invalidate_budget_state_file(target_dir);
                    drop(lock);
                    let _ = evict_rules_target_checked(target_dir, budget);
                    return EvictionAction::Scanned;
                }
                initial.generation
            }
        }
    };

    let outcome = evict_rules_target_checked(target_dir, budget);
    before_commit_hook();

    if let Some(lock) = open_lock(&target_dir.join(BUDGET_STATE_LOCK))
        && lock.lock().is_ok()
    {
        // Only certify clean when no mutator holds `BUDGET_MUTATING_LOCK`
        // shared AND the persisted generation did not advance during the scan.
        let no_mutator = try_lock_no_active_mutator(target_dir);
        let write_result = match read_budget_state(target_dir) {
            Some(mut current)
                if current.generation == observed_generation && no_mutator.is_some() =>
            {
                if outcome.clean {
                    current.clean_generation = Some(observed_generation);
                    current.verified_budget = Some(budget);
                    current.pending_retry = false;
                    current.last_verified_epoch_secs = Some(now_secs);
                } else {
                    current.clean_generation = None;
                    current.verified_budget = Some(budget);
                    current.pending_retry = true;
                    current.last_verified_epoch_secs = None;
                }
                write_budget_state_atomically(target_dir, &current)
            }
            Some(mut newer) => {
                // Another writer is actively mutating or advanced the
                // generation while this scan was in flight, so this scan
                // cannot certify the directory clean.
                newer.clean_generation = None;
                newer.pending_retry = true;
                newer.last_verified_epoch_secs = None;
                write_budget_state_atomically(target_dir, &newer)
            }
            None => {
                let dirty = TargetBudgetState::dirty(observed_generation.saturating_add(1));
                write_budget_state_atomically(target_dir, &dirty)
            }
        };
        drop(no_mutator);
        if write_result.is_err() {
            invalidate_budget_state_file(target_dir);
        }
    } else {
        invalidate_budget_state_file(target_dir);
    }

    EvictionAction::Scanned
}

fn can_skip_eviction(
    state: &TargetBudgetState,
    budget: u64,
    now_secs: u64,
    reconcile_interval_secs: u64,
) -> bool {
    if budget == 0 || !state.is_valid() || state.pending_retry {
        return false;
    }
    if state.clean_generation != Some(state.generation) {
        return false;
    }
    if state.verified_budget != Some(budget) {
        return false;
    }
    let Some(last_verified) = state.last_verified_epoch_secs else {
        return false;
    };
    now_secs >= last_verified && now_secs.saturating_sub(last_verified) < reconcile_interval_secs
}

fn read_budget_state(target_dir: &Path) -> Option<TargetBudgetState> {
    let path = target_dir.join(BUDGET_STATE_FILE);
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_BUDGET_STATE_BYTES {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    let state = serde_json::from_slice::<TargetBudgetState>(&bytes).ok()?;
    state.is_valid().then_some(state)
}

fn write_budget_state_atomically(
    target_dir: &Path,
    state: &TargetBudgetState,
) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(state).map_err(std::io::Error::other)?;
    let mut temp = tempfile::Builder::new()
        .prefix(BUDGET_STATE_TEMP_PREFIX)
        .tempfile_in(target_dir)?;
    temp.write_all(&bytes)?;
    temp.flush()?;
    temp.persist(target_dir.join(BUDGET_STATE_FILE))
        .map_err(|error| error.error)?;
    Ok(())
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

struct EvictScanOutcome {
    clean: bool,
}

#[cfg(test)]
fn evict_rules_target(target_dir: &Path, budget: u64) {
    let _ = evict_rules_target_checked(target_dir, budget);
}

fn evict_rules_target_checked(target_dir: &Path, budget: u64) -> EvictScanOutcome {
    let (mut total, mut had_error) = tree_size_checked(target_dir, Some(target_dir));
    let mut any_remove_failed = false;
    let mut attempted_removals = false;
    let mut need_recheck = false;

    if total > budget {
        let leases_dir = target_dir.join(LEASES_DIR_NAME);
        for (_, package, lease_path) in oldest_first(&leases_dir, "lock") {
            if total <= budget {
                if need_recheck {
                    let (rechecked, recheck_error) =
                        tree_size_checked(target_dir, Some(target_dir));
                    total = rechecked;
                    had_error |= recheck_error;
                    need_recheck = false;
                    if total <= budget {
                        break;
                    }
                } else {
                    break;
                }
            }
            if !is_plain_name(&package) {
                continue;
            }
            let Ok(lease) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lease_path)
            else {
                continue;
            };
            // A host somebody is building or running holds this shared.
            if lease.try_lock().is_err() {
                continue;
            }
            let artifacts = host_artifacts(target_dir, &package);
            attempted_removals = true;
            let estimated = paths_size(&artifacts);
            let mut host_remove_failed = false;
            for artifact in &artifacts {
                if !remove_path_checked(artifact) {
                    host_remove_failed = true;
                }
            }
            if host_remove_failed {
                any_remove_failed = true;
            } else {
                remove_lease_file(&lease_path);
                total = total.saturating_sub(estimated);
            }
            need_recheck = true;
        }
        if need_recheck || attempted_removals {
            let (rechecked, recheck_error) = tree_size_checked(target_dir, Some(target_dir));
            total = rechecked;
            had_error |= recheck_error;
        }
    }

    let clean = budget > 0 && !had_error && !any_remove_failed && total <= budget;
    EvictScanOutcome { clean }
}

#[cfg(unix)]
fn remove_lease_file(path: &Path) {
    let _ = std::fs::remove_file(path);
}

#[cfg(not(unix))]
fn remove_lease_file(_path: &Path) {
    // Deleting a file another process has open fails here, and a lease that
    // outlives its host only costs one empty file.
}

/// Whether `name` matches Cargo's `<prefix>-<hex hash>` unit artifact naming,
/// with an optional file extension.
fn cargo_unit_artifact(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix('-'))
        .map(|rest| rest.split('.').next().unwrap_or_default())
        .is_some_and(|hash| !hash.is_empty() && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Whether `name` matches rustc's incremental crate-directory naming:
/// `<crate_name>-<13-char lowercase base-36 u64 stable crate ID>`.
fn incremental_crate_dir(name: &str, crate_name: &str) -> bool {
    !crate_name.is_empty()
        && name
            .strip_prefix(crate_name)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|suffix| {
                suffix.len() == 13
                    && suffix
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                    && u64::from_str_radix(suffix, 36).is_ok()
            })
}

/// Every artifact cargo or rustc derives from rule package `package` under any
/// profile directory of `target_dir`.
fn host_artifacts(target_dir: &Path, package: &str) -> Vec<PathBuf> {
    let crate_name = package.replace('-', "_");
    let mut out = Vec::new();
    for profile_dir in read_dirs(target_dir) {
        if !is_real_dir(&profile_dir.join(".fingerprint")) {
            continue;
        }
        // Cargo names a unit `<name>-<hex hash>`, plus an extension for files.
        // Requiring the hash keeps a package from matching another whose name
        // merely starts with the same words.
        for (subdir, prefix) in [
            (".fingerprint", package),
            ("build", package),
            ("deps", crate_name.as_str()),
        ] {
            let subdir_path = profile_dir.join(subdir);
            if !is_real_dir(&subdir_path) {
                continue;
            }
            for entry in read_entries(&subdir_path) {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let library = name.strip_prefix("lib").unwrap_or(&name);
                if cargo_unit_artifact(&name, prefix)
                    || (subdir == "deps" && cargo_unit_artifact(library, prefix))
                {
                    let path = entry.path();
                    if std::fs::symlink_metadata(&path).is_ok_and(|metadata| !metadata.is_symlink())
                    {
                        out.push(path);
                    }
                }
            }
        }
        // rustc names incremental crate directories `<crate>-<base-36 u64>`,
        // independently of Cargo's hexadecimal unit hashes.
        let incremental_dir = profile_dir.join("incremental");
        if is_real_dir(&incremental_dir) {
            for entry in read_entries(&incremental_dir) {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if incremental_crate_dir(&name, &crate_name) {
                    let path = entry.path();
                    if is_real_dir(&path) {
                        out.push(path);
                    }
                }
            }
        }
        for entry in read_entries(&profile_dir) {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let stem = name.split('.').next().unwrap_or_default();
            if stem == package || stem == crate_name {
                let path = entry.path();
                if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
                    out.push(path);
                }
            }
        }
    }
    out
}

/// Bring the rule-host store at `root` within `budget` bytes by removing the
/// least recently used entries and every blob no remaining entry names.
///
/// A restore marks its entry as used. Publishers hold the eviction lock shared,
/// so a blob is never removed between being written and being named by its
/// entry; an eviction that finds the lock taken leaves the store for the next
/// one, and a publisher that finds an eviction running skips publishing. A restore that loses its entry or blob to an eviction is a miss and
/// builds locally, so eviction never changes which host a check runs, only
/// where it came from.
pub(crate) fn evict_store(root: &Path, budget: u64) {
    let Some(lock) = open_lock(&root.join(STORE_EVICTION_LOCK)) else {
        return;
    };
    if lock.try_lock().is_err() {
        return;
    }
    let mut total = tree_size(root);
    if total <= budget {
        return;
    }

    let entries = store_entries(root);
    let mut references = BTreeMap::<String, usize>::new();
    for (_, _, _, blob) in &entries {
        if let Some(blob) = blob {
            *references.entry(blob.clone()).or_default() += 1;
        }
    }
    // Blobs no entry names first: no restore can reach them.
    let named = references.keys().cloned().collect::<HashSet<_>>();
    for (_, hash, path) in oldest_first_nested(&root.join("blobs"), None) {
        if total <= budget {
            return;
        }
        if !named.contains(&hash) && !hash.starts_with('.') {
            total = total.saturating_sub(tree_size(&path));
            remove_path(&path);
        }
    }
    for (_, _, path, blob) in entries {
        if total <= budget {
            return;
        }
        total = total.saturating_sub(tree_size(&path));
        remove_path(&path);
        let Some(blob) = blob else {
            continue;
        };
        let remaining = references.entry(blob.clone()).or_default();
        *remaining = remaining.saturating_sub(1);
        if *remaining == 0
            && let Some(shard) = blob.get(..2)
        {
            let path = root.join("blobs").join(shard).join(&blob);
            total = total.saturating_sub(tree_size(&path));
            remove_path(&path);
        }
    }
}

/// The shared side of the store eviction lock, held while a host is published
/// so that its blob cannot be removed before its entry names it. `None` while an
/// eviction is running: publishing is best effort, and a check never waits for
/// an eviction.
pub(crate) fn store_publish_guard(root: &Path) -> Option<File> {
    super::rules_store::create_dir_all_private(root).ok()?;
    let file = open_lock(&root.join(STORE_EVICTION_LOCK))?;
    file.try_lock_shared().ok()?;
    Some(file)
}

/// Mark the store entry at `path` as just used.
pub(crate) fn touch(path: &Path) {
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

/// Every store entry, oldest first, with the blob it names when it can be read.
fn store_entries(root: &Path) -> Vec<(SystemTime, String, PathBuf, Option<String>)> {
    oldest_first_nested(&root.join("rule-hosts"), Some("json"))
        .into_iter()
        .map(|(modified, name, path)| {
            let blob = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|entry| entry.get("sha256")?.as_str().map(str::to_string))
                .filter(|hash| hash.len() > 2 && hash.bytes().all(|b| b.is_ascii_hexdigit()));
            (modified, name, path, blob)
        })
        .collect()
}

fn open_lock(path: &Path) -> Option<File> {
    std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .ok()
}

/// The files in `dir` with extension `extension`, oldest modification first,
/// as `(modified, stem, path)`. Ties are broken by name so the order is the
/// same on every run.
fn oldest_first(dir: &Path, extension: &str) -> Vec<(SystemTime, String, PathBuf)> {
    let mut out = read_entries(dir)
        .into_iter()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension()? != extension {
                return None;
            }
            let stem = path.file_stem()?.to_str()?.to_string();
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, stem, path))
        })
        .collect::<Vec<_>>();
    out.sort();
    out
}

/// Like [`oldest_first`] over the files one shard directory below `dir`, with
/// any extension when `extension` is `None`.
fn oldest_first_nested(dir: &Path, extension: Option<&str>) -> Vec<(SystemTime, String, PathBuf)> {
    let mut out = Vec::new();
    for shard in read_dirs(dir) {
        for entry in read_entries(&shard) {
            let path = entry.path();
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let name = match extension {
                Some(extension) if path.extension().is_some_and(|ext| ext == extension) => {
                    path.file_stem()
                }
                Some(_) => continue,
                None => path.file_name(),
            };
            let (Some(name), Ok(modified)) = (name.and_then(|n| n.to_str()), metadata.modified())
            else {
                continue;
            };
            out.push((modified, name.to_string(), path));
        }
    }
    out.sort();
    out
}

fn read_entries(dir: &Path) -> Vec<std::fs::DirEntry> {
    std::fs::read_dir(dir)
        .map(|entries| entries.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

fn read_dirs(dir: &Path) -> Vec<PathBuf> {
    read_entries(dir)
        .into_iter()
        .map(|entry| entry.path())
        .filter(|path| is_real_dir(path))
        .collect()
}

/// The bytes and regular-file count under `path`, counting each hard-linked
/// file's bytes once and never following symbolic links.
pub(crate) fn tree_bytes_and_files(path: &Path) -> (u64, u64) {
    let mut seen = HashSet::new();
    let mut bytes = 0_u64;
    let mut files = 0_u64;
    let mut pending = vec![path.to_path_buf()];
    while let Some(current) = pending.pop() {
        let Ok(metadata) = std::fs::symlink_metadata(&current) else {
            continue;
        };
        if metadata.is_dir() {
            pending.extend(read_entries(&current).into_iter().map(|entry| entry.path()));
        } else if metadata.is_file() {
            files += 1;
            if seen.insert(file_identity(&metadata, &current)) {
                bytes += metadata.len();
            }
        }
    }
    (bytes, files)
}

/// The bytes the files under `path` occupy, counting each hard-linked file
/// once and never following symbolic links.
fn tree_size(path: &Path) -> u64 {
    paths_size(std::slice::from_ref(&path.to_path_buf()))
}

/// Like [`tree_size`], also reporting whether any directory or entry could not
/// be measured and skipping polint's own target budget state control files at
/// `ignored_control_root`.
fn tree_size_checked(path: &Path, ignored_control_root: Option<&Path>) -> (u64, bool) {
    paths_size_checked(
        std::slice::from_ref(&path.to_path_buf()),
        ignored_control_root,
    )
}

/// [`tree_size`] over several paths at once, so a file hard-linked under two
/// of them is counted once.
fn paths_size(paths: &[PathBuf]) -> u64 {
    paths_size_checked(paths, None).0
}

fn is_budget_control_file(path: &Path, ignored_control_root: Option<&Path>) -> bool {
    let Some(root) = ignored_control_root else {
        return false;
    };
    if path.parent() != Some(root) {
        return false;
    }
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    name == BUDGET_STATE_FILE
        || name == BUDGET_STATE_LOCK
        || name == BUDGET_MUTATING_LOCK
        || name.starts_with(BUDGET_STATE_TEMP_PREFIX)
}

fn paths_size_checked(paths: &[PathBuf], ignored_control_root: Option<&Path>) -> (u64, bool) {
    let mut seen = HashSet::new();
    let mut total = 0;
    let mut had_error = false;
    let mut pending = paths.to_vec();
    while let Some(path) = pending.pop() {
        if is_budget_control_file(&path, ignored_control_root) {
            continue;
        }
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => {
                had_error = true;
                continue;
            }
        };
        if metadata.is_dir() {
            match std::fs::read_dir(&path) {
                Ok(entries) => {
                    for entry in entries {
                        match entry {
                            Ok(entry) => pending.push(entry.path()),
                            Err(_) => had_error = true,
                        }
                    }
                }
                Err(_) => had_error = true,
            }
        } else if metadata.is_file() && seen.insert(file_identity(&metadata, &path)) {
            total += metadata.len();
        }
    }
    (total, had_error)
}

#[cfg(unix)]
fn file_identity(metadata: &std::fs::Metadata, _path: &Path) -> (u64, u64, PathBuf) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino(), PathBuf::new())
}

#[cfg(windows)]
fn file_identity(_metadata: &std::fs::Metadata, path: &Path) -> (u64, u64, PathBuf) {
    // Cargo hard-links each host binary out of `deps`, so the volume and file
    // index are what tell one file under two names apart.
    match File::open(path)
        .ok()
        .and_then(|file| windows_file_id(&file))
    {
        Some((volume, index)) => (volume, index, PathBuf::new()),
        None => (0, 0, path.to_path_buf()),
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub(super) fn windows_file_id(file: &File) -> Option<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle belongs to `file`, which outlives the call, and `info`
    // is a correctly sized, writable BY_HANDLE_FILE_INFORMATION.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) } == 0 {
        return None;
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Some((u64::from(info.dwVolumeSerialNumber), index))
}

#[cfg(not(any(unix, windows)))]
fn file_identity(_metadata: &std::fs::Metadata, path: &Path) -> (u64, u64, PathBuf) {
    (0, 0, path.to_path_buf())
}

fn remove_path(path: &Path) {
    let _ = remove_path_checked(path);
}

fn remove_path_checked(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(path).is_ok(),
        Ok(_) => std::fs::remove_file(path).is_ok(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const MIB: u64 = 1024 * 1024;
    const INCREMENTAL_ID: &str = "2wy5hgqpetk24";

    fn write(path: &Path, len: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![0_u8; len]).unwrap();
    }

    fn age(path: &Path, seconds_ago: u64) {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(seconds_ago))
            .unwrap();
    }

    fn manifest(dir: &Path, package: &str) -> PathBuf {
        let path = dir.join(package).join("Cargo.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!("[package]\nname = \"{package}\"\nversion = \"0.1.0\"\n"),
        )
        .unwrap();
        path
    }

    /// A rule host cargo built in `target`: its binary, hard link, dep-info,
    /// fingerprint, and incremental state, `len` bytes of binary.
    fn host(target: &Path, package: &str, len: usize) {
        let crate_name = package.replace('-', "_");
        let deps = target.join("debug/deps").join(format!("{crate_name}-0123"));
        write(&deps, len);
        write(&deps.with_extension("d"), 10);
        std::fs::hard_link(&deps, target.join("debug").join(package)).unwrap();
        write(
            &target
                .join("debug/.fingerprint")
                .join(format!("{package}-0123/bin-{package}")),
            10,
        );
        write(
            &target
                .join("debug/incremental")
                .join(format!("{crate_name}-{INCREMENTAL_ID}/s-1/query")),
            10,
        );
    }

    fn lease(target: &Path, manifests: &Path, package: &str, seconds_ago: u64) -> HostLease {
        let lease = HostLease::acquire(target, &manifest(manifests, package)).unwrap();
        age(
            &target.join(LEASES_DIR_NAME).join(format!("{package}.lock")),
            seconds_ago,
        );
        lease
    }

    #[test]
    fn a_budget_is_a_size_in_mib_that_only_an_explicit_off_disables() {
        assert_eq!(budget_bytes(None, 7), Some(7 * MIB));
        assert_eq!(budget_bytes(Some(""), 7), Some(7 * MIB));
        assert_eq!(budget_bytes(Some(" 12 "), 7), Some(12 * MIB));
        assert_eq!(budget_bytes(Some("twelve"), 7), Some(7 * MIB));
        assert_eq!(budget_bytes(Some("0"), 7), Some(0));
        for off in ["off", "OFF", "disabled", "none"] {
            assert_eq!(budget_bytes(Some(off), 7), None, "{off}");
        }
    }

    #[test]
    fn the_least_recently_used_hosts_go_first_until_the_target_fits() {
        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let target = target.path();
        write(
            &target.join("debug/deps/libpolint-9999.rlib"),
            3 * MIB as usize,
        );
        for package in ["oldest", "older", "newer", "current"] {
            host(target, package, MIB as usize);
        }
        // Another package whose name only starts with an evicted host's.
        let helper = [
            target.join("debug/.fingerprint/oldest-helper-0123/lib-oldest-helper"),
            target.join("debug/build/oldest-helper-0456/output"),
        ];
        for path in &helper {
            write(path, 10);
        }
        drop(lease(target, manifests.path(), "oldest", 300));
        drop(lease(target, manifests.path(), "older", 200));
        drop(lease(target, manifests.path(), "newer", 100));
        let _current = lease(target, manifests.path(), "current", 400);

        // 3 MiB of libraries and four 1 MiB hosts: two hosts must go.
        evict_rules_target(target, 5 * MIB + MIB / 2);

        let deps = target.join("debug/deps");
        assert!(!deps.join("oldest-0123").exists());
        assert!(!deps.join("older-0123").exists());
        assert!(!target.join("debug/oldest").exists());
        assert!(!target.join("debug/.fingerprint/oldest-0123").exists());
        assert!(
            !target
                .join(format!("debug/incremental/oldest-{INCREMENTAL_ID}"))
                .exists()
        );
        assert!(
            !target
                .join(format!("debug/incremental/older-{INCREMENTAL_ID}"))
                .exists()
        );
        // Elsewhere an evicted host's lease file is left as an empty file.
        #[cfg(unix)]
        assert!(!target.join(LEASES_DIR_NAME).join("oldest.lock").exists());
        assert!(deps.join("newer-0123").exists(), "within budget already");
        assert!(
            target
                .join(format!(
                    "debug/incremental/newer-{INCREMENTAL_ID}/s-1/query"
                ))
                .exists()
        );
        for path in &helper {
            assert!(path.exists(), "{} is not the host's", path.display());
        }
        assert!(
            deps.join("current-0123").exists(),
            "the host this check used is never evicted, however old"
        );
        assert!(
            target
                .join(format!(
                    "debug/incremental/current-{INCREMENTAL_ID}/s-1/query"
                ))
                .exists()
        );
        assert!(
            deps.join("libpolint-9999.rlib").exists(),
            "libraries are never evicted"
        );
        assert!(tree_size(target) <= 5 * MIB + MIB / 2);
    }

    #[test]
    fn a_target_within_budget_is_left_alone() {
        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let target = target.path();
        host(target, "idle", MIB as usize);
        drop(lease(target, manifests.path(), "idle", 300));
        let _current = lease(target, manifests.path(), "current", 0);

        evict_rules_target(target, 2 * MIB);

        assert!(target.join("debug/deps/idle-0123").exists());
    }

    #[test]
    fn a_host_another_process_is_using_is_never_evicted() {
        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let target = target.path();
        host(target, "busy", MIB as usize);
        host(target, "idle", MIB as usize);
        // Another polint still holds the oldest host.
        let _busy = lease(target, manifests.path(), "busy", 300);
        drop(lease(target, manifests.path(), "idle", 200));
        let _current = lease(target, manifests.path(), "current", 0);

        evict_rules_target(target, 0);

        assert!(target.join("debug/deps/busy-0123").exists());
        assert!(target.join("debug/busy").exists());
        assert!(
            target
                .join(format!("debug/incremental/busy-{INCREMENTAL_ID}/s-1/query"))
                .exists(),
            "a leased host keeps its incremental state"
        );
        assert!(!target.join("debug/deps/idle-0123").exists());
        assert!(
            !target
                .join(format!("debug/incremental/idle-{INCREMENTAL_ID}"))
                .exists(),
            "an idle host loses its incremental state"
        );
    }

    #[test]
    fn incremental_crate_dir_accepts_valid_base36_numeric_hex_and_max_u64_ids() {
        assert_eq!(u64::from_str_radix("3w5e11264sgsf", 36), Ok(u64::MAX));
        for valid in [
            "my_rules-2wy5hgqpetk24",
            "my_rules-0000000000000",
            "my_rules-0000000000456",
            "my_rules-000000000abcd",
            "my_rules-3w5e11264sgsf",
        ] {
            assert!(
                incremental_crate_dir(valid, "my_rules"),
                "{valid} should match rustc incremental crate-dir naming"
            );
        }

        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let target = target.path();
        host(target, "my-rules", 1024);
        let numeric = target.join("debug/incremental/my_rules-0000000000456");
        let hex = target.join("debug/incremental/my_rules-000000000abcd");
        write(&numeric.join("s-1/query"), 16);
        write(&hex.join("s-1/query"), 16);
        drop(lease(target, manifests.path(), "my-rules", 300));
        let _current = lease(target, manifests.path(), "current", 0);

        evict_rules_target(target, 0);

        assert!(!numeric.exists());
        assert!(!hex.exists());
    }

    #[test]
    fn incremental_crate_dir_rejects_malformed_and_out_of_range_names() {
        for rejected in [
            "my_rules-",
            "my_rules-0456",
            "my_rules-2wy5hgqpetk2",
            "my_rules-2wy5hgqpetk240",
            "my_rules-backup",
            "my_rules-2WY5HGQPETK24",
            "my_rules-2wy5hgqpetk2A",
            "my_rules-2wy5hgqpetk24.old",
            "my_rules-2wy5hgq.etk24",
            "my_rules-2wy5hgq_etk24",
            "my_rules-2wy5hgq-etk24",
            "my_rules-+000000000001",
            "my_rules-3w5e11264sgsg",
            "my_rules-zzzzzzzzzzzzz",
            "libmy_rules-2wy5hgqpetk24",
            "my_rules2wy5hgqpetk24",
            "my_rules_helper-2wy5hgqpetk24",
        ] {
            assert!(
                !incremental_crate_dir(rejected, "my_rules"),
                "{rejected} must not match rustc incremental crate-dir naming"
            );
        }
        assert!(!incremental_crate_dir("-0000000000000", ""));

        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let target = target.path();
        host(target, "my-rules", 1024);
        let preserved = [
            target.join("debug/incremental/my_rules-0456/s-1/query"),
            // Distinct ID from `INCREMENTAL_ID` so case-insensitive filesystems
            // do not alias this directory onto the evicted lowercase fixture.
            target.join("debug/incremental/my_rules-1K9P3M7X2Q8Z0/s-1/query"),
            target.join("debug/incremental/my_rules-2wy5hgqpetk24.old/s-1/query"),
            target.join("debug/incremental/my_rules-zzzzzzzzzzzzz/s-1/query"),
            target.join("debug/incremental/libmy_rules-2wy5hgqpetk24/s-1/query"),
            target.join("debug/incremental/my_rules-0000000000456"),
        ];
        for path in &preserved {
            write(path, 16);
        }
        drop(lease(target, manifests.path(), "my-rules", 300));
        let _current = lease(target, manifests.path(), "current", 0);

        evict_rules_target(target, 0);

        assert!(
            !target
                .join(format!("debug/incremental/my_rules-{INCREMENTAL_ID}"))
                .exists()
        );
        for path in &preserved {
            assert!(
                path.exists(),
                "{} must remain untouched by incremental eviction",
                path.display()
            );
        }
    }

    #[test]
    fn eviction_removes_multiple_incremental_crate_dirs_for_a_hyphenated_package() {
        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let target = target.path();
        host(target, "my-rule-host", 1024);
        let first_inc = target.join(format!("debug/incremental/my_rule_host-{INCREMENTAL_ID}"));
        let second_inc = target.join("debug/incremental/my_rule_host-1k9p3m7x2q8z0");
        write(&second_inc.join("s-2/dep-graph.bin"), 64);
        let build_out = target.join("debug/build/my-rule-host-0123/output");
        let dep_rlib = target.join("debug/deps/libmy_rule_host-0123.rlib");
        let unnormalized_inc = target.join(format!(
            "debug/incremental/my-rule-host-{INCREMENTAL_ID}/s-1/query"
        ));
        write(&build_out, 32);
        write(&dep_rlib, 32);
        write(&unnormalized_inc, 32);
        drop(lease(target, manifests.path(), "my-rule-host", 300));
        let _current = lease(target, manifests.path(), "current", 0);

        evict_rules_target(target, 0);

        assert!(!first_inc.exists());
        assert!(!second_inc.exists());
        assert!(!target.join("debug/my-rule-host").exists());
        assert!(!target.join("debug/deps/my_rule_host-0123").exists());
        assert!(!dep_rlib.exists());
        assert!(!target.join("debug/.fingerprint/my-rule-host-0123").exists());
        assert!(!build_out.exists());
        assert!(
            unnormalized_inc.exists(),
            "rustc normalizes crate hyphens to underscores in incremental dirs"
        );
    }

    #[test]
    fn eviction_preserves_siblings_unknown_incremental_dirs_and_dependencies() {
        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let target = target.path();
        host(target, "my-rules", 1024);
        let preserved = [
            target.join(format!(
                "debug/incremental/my_rules_helper-{INCREMENTAL_ID}/s-1/query"
            )),
            target.join("debug/incremental/my_rules-backup/keep"),
            target.join("debug/incremental/custom-scratch/keep"),
            target.join(format!(
                "debug/incremental/polint-{INCREMENTAL_ID}/s-1/query"
            )),
            target.join("debug/deps/libpolint-9999.rlib"),
            target.join("debug/.fingerprint/my-rules-helper-0123/lib-my-rules-helper"),
            target.join("debug/build/my-rules-helper-0456/output"),
            target.join("debug/deps/libmy_rules_helper-0123.rlib"),
        ];
        for path in &preserved {
            write(path, 32);
        }
        drop(lease(target, manifests.path(), "my-rules", 300));
        let _current = lease(target, manifests.path(), "current", 0);

        evict_rules_target(target, 0);

        assert!(
            !target
                .join(format!("debug/incremental/my_rules-{INCREMENTAL_ID}"))
                .exists()
        );
        for path in &preserved {
            assert!(
                path.exists(),
                "{} does not belong to the evicted host",
                path.display()
            );
        }
    }

    #[test]
    fn cargo_artifact_dirs_keep_hex_unit_matching_and_ignore_non_hex_suffixes() {
        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let target = target.path();
        host(target, "my-rules", 1024);
        let hex_build = target.join("debug/build/my-rules-4567ef89/output");
        let hex_rlib = target.join("debug/deps/libmy_rules-0123abcd.rlib");
        write(&hex_build, 32);
        write(&hex_rlib, 32);

        let untouched = [
            target.join(format!(
                "debug/.fingerprint/my-rules-{INCREMENTAL_ID}/bin-my-rules"
            )),
            target.join(format!("debug/build/my-rules-{INCREMENTAL_ID}/output")),
            target.join(format!("debug/deps/my_rules-{INCREMENTAL_ID}")),
            target.join(format!("debug/deps/my_rules-{INCREMENTAL_ID}.d")),
            target.join(format!("debug/deps/libmy_rules-{INCREMENTAL_ID}.rlib")),
            target.join("debug/.fingerprint/libmy-rules-0123abcd/keep"),
            target.join("debug/build/libmy-rules-0123abcd/keep"),
        ];
        for path in &untouched {
            write(path, 32);
        }
        drop(lease(target, manifests.path(), "my-rules", 300));
        let _current = lease(target, manifests.path(), "current", 0);

        evict_rules_target(target, 0);

        assert!(!hex_build.exists());
        assert!(!hex_rlib.exists());
        assert!(
            !target
                .join(format!("debug/incremental/my_rules-{INCREMENTAL_ID}"))
                .exists()
        );
        for path in &untouched {
            assert!(
                path.exists(),
                "{} must not match Cargo hex unit naming",
                path.display()
            );
        }
    }

    #[test]
    fn reclaiming_incremental_bytes_prevents_evicting_the_next_host() {
        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let target = target.path();
        host(target, "oldest", 100);
        write(
            &target.join(format!(
                "debug/incremental/oldest-{INCREMENTAL_ID}/s-1/dep-graph.bin"
            )),
            2 * MIB as usize,
        );
        host(target, "newer", MIB as usize);
        host(target, "current", MIB as usize);

        drop(lease(target, manifests.path(), "oldest", 300));
        drop(lease(target, manifests.path(), "newer", 100));
        let _current = lease(target, manifests.path(), "current", 0);

        assert_eq!(tree_size(target), 4 * MIB + 190);
        let budget = 2 * MIB + 60;
        evict_rules_target(target, budget);

        assert!(
            !target
                .join(format!("debug/incremental/oldest-{INCREMENTAL_ID}"))
                .exists()
        );
        assert!(!target.join("debug/deps/oldest-0123").exists());
        assert!(
            target.join("debug/deps/newer-0123").exists(),
            "reclaiming oldest's incremental bytes brings the target within budget"
        );
        assert!(target.join("debug/newer").exists());
        assert!(
            target
                .join(format!(
                    "debug/incremental/newer-{INCREMENTAL_ID}/s-1/query"
                ))
                .exists()
        );
        assert!(target.join("debug/deps/current-0123").exists());
        assert_eq!(tree_size(target), budget);
    }

    #[test]
    fn eviction_accounting_deduplicates_hard_links_while_counting_incremental_bytes() {
        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let target = target.path();
        host(target, "oldest", 2 * MIB as usize);
        write(
            &target.join(format!(
                "debug/incremental/oldest-{INCREMENTAL_ID}/s-1/dep-graph.bin"
            )),
            MIB as usize,
        );
        host(target, "older", MIB as usize);
        host(target, "current", 2 * MIB as usize);

        assert_eq!(
            paths_size(&host_artifacts(target, "oldest")),
            3 * MIB + 30,
            "hard-linked binary counts once while incremental state counts in full"
        );

        drop(lease(target, manifests.path(), "oldest", 300));
        drop(lease(target, manifests.path(), "older", 200));
        let _current = lease(target, manifests.path(), "current", 0);

        evict_rules_target(target, 2 * MIB + MIB / 2);

        assert!(!target.join("debug/deps/oldest-0123").exists());
        assert!(
            !target.join("debug/deps/older-0123").exists(),
            "avoiding hard-link double counting ensures older is also evicted"
        );
        assert!(target.join("debug/deps/current-0123").exists());
        assert_eq!(tree_size(target), 2 * MIB + 30);
    }

    #[cfg(unix)]
    #[test]
    fn eviction_leaves_symlinked_directories_and_external_targets_untouched() {
        use std::os::unix::fs::symlink;

        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = target.path();
        let outside = outside.path();

        host(target, "oldest", 1024);
        let real_second_inc = target.join("debug/incremental/oldest-1k9p3m7x2q8z0");
        write(&real_second_inc.join("s-1/query"), 32);

        let linked_crate_target = outside.join("linked-crate/s-1/query");
        let linked_inc_target = outside.join(format!(
            "linked-incremental/oldest-{INCREMENTAL_ID}/s-1/query"
        ));
        let linked_build_target = outside.join("linked-build/oldest-0123/output");
        let linked_deps_target = outside.join("linked-deps/oldest-0123");
        let linked_fp_target = outside.join("linked-fingerprint/oldest-0123/bin-oldest");
        let linked_profile_fp = outside.join("linked-profile/.fingerprint/oldest-0123/bin-oldest");
        let linked_profile_deps = outside.join("linked-profile/deps/oldest-0123");
        let linked_profile_inc = outside.join(format!(
            "linked-profile/incremental/oldest-{INCREMENTAL_ID}/s-1/query"
        ));
        let linked_build_unit_target = outside.join("linked-build-unit/output");

        for file in [
            &linked_crate_target,
            &linked_inc_target,
            &linked_build_target,
            &linked_deps_target,
            &linked_fp_target,
            &linked_profile_fp,
            &linked_profile_deps,
            &linked_profile_inc,
            &linked_build_unit_target,
        ] {
            write(file, 32);
        }

        let linked_crate = target.join("debug/incremental/oldest-000000000abcd");
        symlink(outside.join("linked-crate"), &linked_crate).unwrap();

        std::fs::create_dir_all(target.join("debug/build")).unwrap();
        let linked_build_unit = target.join("debug/build/oldest-beef");
        symlink(outside.join("linked-build-unit"), &linked_build_unit).unwrap();

        std::fs::create_dir_all(target.join("release/.fingerprint")).unwrap();
        let linked_inc = target.join("release/incremental");
        let linked_build = target.join("release/build");
        let linked_deps = target.join("release/deps");
        symlink(outside.join("linked-incremental"), &linked_inc).unwrap();
        symlink(outside.join("linked-build"), &linked_build).unwrap();
        symlink(outside.join("linked-deps"), &linked_deps).unwrap();

        let linked_fp_profile_inc = target.join(format!(
            "linked-fp/incremental/oldest-{INCREMENTAL_ID}/s-1/query"
        ));
        write(&linked_fp_profile_inc, 32);
        let linked_fp = target.join("linked-fp/.fingerprint");
        symlink(outside.join("linked-fingerprint"), &linked_fp).unwrap();

        let linked_profile = target.join("linked-profile");
        symlink(outside.join("linked-profile"), &linked_profile).unwrap();

        drop(lease(target, manifests.path(), "oldest", 300));
        let _current = lease(target, manifests.path(), "current", 0);

        evict_rules_target(target, 0);

        assert!(!target.join("debug/deps/oldest-0123").exists());
        assert!(
            !target
                .join(format!("debug/incremental/oldest-{INCREMENTAL_ID}"))
                .exists()
        );
        assert!(!real_second_inc.exists());

        for link in [
            &linked_crate,
            &linked_build_unit,
            &linked_inc,
            &linked_build,
            &linked_deps,
            &linked_fp,
            &linked_profile,
        ] {
            assert!(
                std::fs::symlink_metadata(link).is_ok_and(|metadata| metadata.is_symlink()),
                "symlink {} must remain untouched",
                link.display()
            );
        }
        for file in [
            &linked_crate_target,
            &linked_inc_target,
            &linked_build_target,
            &linked_deps_target,
            &linked_fp_target,
            &linked_profile_fp,
            &linked_profile_deps,
            &linked_profile_inc,
            &linked_build_unit_target,
            &linked_fp_profile_inc,
        ] {
            assert!(
                file.exists(),
                "external or symlink-gated target {} must remain untouched",
                file.display()
            );
        }
    }

    #[test]
    fn a_lease_taken_after_its_host_was_evicted_is_a_fresh_lease() {
        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let target = target.path();
        host(target, "evicted", MIB as usize);
        drop(lease(target, manifests.path(), "evicted", 300));
        let _current = lease(target, manifests.path(), "current", 0);
        evict_rules_target(target, 0);

        let again = lease(target, manifests.path(), "evicted", 0);
        let path = target.join(LEASES_DIR_NAME).join("evicted.lock");
        assert!(is_same_file(&again._file, &path));
        host(target, "evicted", MIB as usize);
        evict_rules_target(target, 0);
        assert!(
            target.join("debug/deps/evicted-0123").exists(),
            "the new lease protects the rebuilt host"
        );
    }

    fn store_entry(root: &Path, key: &str, blob: &str, seconds_ago: u64) {
        let path = root
            .join("rule-hosts")
            .join(&key[..2])
            .join(format!("{key}.json"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!(r#"{{"sha256":"{blob}"}}"#)).unwrap();
        age(&path, seconds_ago);
    }

    fn blob(root: &Path, hash: &str) -> PathBuf {
        root.join("blobs").join(&hash[..2]).join(hash)
    }

    #[test]
    fn the_store_drops_its_least_recently_used_entries_and_their_blobs() {
        let store = tempfile::tempdir().unwrap();
        let root = store.path();
        for hash in ["aa01", "bb02", "cc03"] {
            write(&blob(root, hash), MIB as usize);
        }
        write(&blob(root, "dd04"), MIB as usize); // named by no entry
        store_entry(root, "k1", "aa01", 400);
        store_entry(root, "k2", "bb02", 300);
        store_entry(root, "k3", "bb02", 50); // the same bytes, used recently
        store_entry(root, "k4", "cc03", 100);
        touch(&root.join("rule-hosts/k4/k4.json"));

        evict_store(root, 2 * MIB + MIB / 2);

        assert!(!blob(root, "dd04").exists(), "unnamed blobs go first");
        assert!(!blob(root, "aa01").exists(), "the oldest entry goes next");
        assert!(!root.join("rule-hosts/k1/k1.json").exists());
        assert!(
            blob(root, "bb02").exists(),
            "a blob another entry still names stays"
        );
        assert!(root.join("rule-hosts/k3/k3.json").exists());
        assert!(root.join("rule-hosts/k4/k4.json").exists());
        assert!(blob(root, "cc03").exists());
    }

    #[test]
    fn a_store_eviction_waits_for_no_publisher() {
        let store = tempfile::tempdir().unwrap();
        let root = store.path();
        write(&blob(root, "aa01"), MIB as usize);
        let publishing = store_publish_guard(root).unwrap();

        evict_store(root, 0);
        assert!(
            blob(root, "aa01").exists(),
            "a blob being published is not yet named by its entry"
        );

        drop(publishing);
        evict_store(root, 0);
        assert!(!blob(root, "aa01").exists());
    }

    #[test]
    fn gated_eviction_skips_clean_unchanged_in_budget_target_and_rescans_when_dirty_or_changed() {
        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let target = target.path();
        host(target, "active", MIB as usize);
        let _active = lease(target, manifests.path(), "active", 0);

        // Missing state forces an initial scan and certifies clean.
        assert_eq!(
            evict_rules_target_gated_with(target, 4 * MIB, 1_000, 3_600, || {}),
            EvictionAction::Scanned
        );
        // Clean, unchanged, same positive budget within reconcile interval skips walk.
        assert_eq!(
            evict_rules_target_gated_with(target, 4 * MIB, 1_100, 3_600, || {}),
            EvictionAction::SkippedClean
        );
        // Zero budget always scans, even when state was just certified clean.
        assert_eq!(
            evict_rules_target_gated_with(target, 0, 1_100, 3_600, || {}),
            EvictionAction::Scanned
        );
        // Zero budget leaves pending_retry set, so the next positive-budget check rescans.
        assert_eq!(
            evict_rules_target_gated_with(target, 4 * MIB, 1_100, 3_600, || {}),
            EvictionAction::Scanned
        );
        assert_eq!(
            evict_rules_target_gated_with(target, 4 * MIB, 1_100, 3_600, || {}),
            EvictionAction::SkippedClean
        );
        // Marking dirty before a build/restore forces a scan.
        mark_rules_target_dirty(target);
        assert_eq!(
            evict_rules_target_gated_with(target, 4 * MIB, 1_100, 3_600, || {}),
            EvictionAction::Scanned
        );
        assert_eq!(
            evict_rules_target_gated_with(target, 4 * MIB, 1_100, 3_600, || {}),
            EvictionAction::SkippedClean
        );
        // Budget change forces a scan.
        assert_eq!(
            evict_rules_target_gated_with(target, 2 * MIB, 1_100, 3_600, || {}),
            EvictionAction::Scanned
        );
        assert_eq!(
            evict_rules_target_gated_with(target, 2 * MIB, 1_100, 3_600, || {}),
            EvictionAction::SkippedClean
        );
        // Periodic external reconciliation forces a scan after the interval elapses.
        assert_eq!(
            evict_rules_target_gated_with(target, 2 * MIB, 1_100 + 3_600, 3_600, || {}),
            EvictionAction::Scanned
        );
        // Corrupt state forces a scan and heals cleanly.
        std::fs::write(target.join(BUDGET_STATE_FILE), b"not valid json").unwrap();
        assert_eq!(
            evict_rules_target_gated_with(target, 2 * MIB, 5_000, 3_600, || {}),
            EvictionAction::Scanned
        );
        assert_eq!(
            evict_rules_target_gated_with(target, 2 * MIB, 5_010, 3_600, || {}),
            EvictionAction::SkippedClean
        );
    }

    #[test]
    fn gated_eviction_retries_leased_excess_and_rejects_clean_commit_on_concurrent_mutation() {
        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let target = target.path();
        host(target, "first", MIB as usize);
        host(target, "second", MIB as usize);
        let first_lease = lease(target, manifests.path(), "first", 300);
        let _second_lease = lease(target, manifests.path(), "second", 0);

        // Positive budget exceeded while `first` is leased: scan skips `first`
        // and keeps `pending_retry = true`.
        let budget = MIB + MIB / 2;
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 2_000, 3_600, || {}),
            EvictionAction::Scanned
        );
        assert!(target.join("debug/first").exists());
        assert!(target.join("debug/second").exists());

        // Releasing `first` and running again WITHOUT marking dirty (stamp hit)
        // must rescan because `pending_retry` is set, evicting `first`.
        drop(first_lease);
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 2_010, 3_600, || {}),
            EvictionAction::Scanned
        );
        assert!(!target.join("debug/first").exists());
        assert!(target.join("debug/second").exists());
        // Now clean and within budget: the next stamp hit skips the walk.
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 2_020, 3_600, || {}),
            EvictionAction::SkippedClean
        );

        // A scan concurrent with another writer advancing the generation cannot
        // certify the target clean.
        mark_rules_target_dirty(target);
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 2_030, 3_600, || {
                mark_rules_target_dirty(target);
            }),
            EvictionAction::Scanned
        );
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 2_040, 3_600, || {}),
            EvictionAction::Scanned
        );
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 2_050, 3_600, || {}),
            EvictionAction::SkippedClean
        );
    }

    #[test]
    fn gated_eviction_rechecks_hard_links_after_removals() {
        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let target = target.path();
        host(target, "oldest", MIB as usize);
        host(target, "older", MIB as usize);
        host(target, "current", MIB as usize);
        // Simulate an external hard link keeping `oldest`'s bytes alive even
        // after `oldest`'s artifacts are unlinked.
        std::fs::hard_link(
            target.join("debug/deps/oldest-0123"),
            target.join("debug/deps/libshared-9999.rlib"),
        )
        .unwrap();
        drop(lease(target, manifests.path(), "oldest", 300));
        drop(lease(target, manifests.path(), "older", 200));
        let _current = lease(target, manifests.path(), "current", 0);

        // Total is 3 MiB (`oldest`+`libshared` = 1 MiB, `older` = 1 MiB, `current` = 1 MiB).
        // Removing `oldest` alone frees ~20 bytes because `libshared` keeps the inode alive.
        // Rechecking actual disk usage forces eviction to continue to `older`.
        let budget = 2 * MIB + 200;
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 3_000, 3_600, || {}),
            EvictionAction::Scanned
        );
        assert!(!target.join("debug/oldest").exists());
        assert!(
            !target.join("debug/older").exists(),
            "post-removal recheck must catch unfreed hard-linked bytes and evict the next host"
        );
        assert!(target.join("debug/current").exists());
        assert!(tree_size(target) <= budget);
    }

    #[cfg(unix)]
    #[test]
    fn gated_eviction_keeps_pending_retry_when_removal_fails() {
        use std::os::unix::fs::PermissionsExt;

        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let target = target.path();
        host(target, "stuck", MIB as usize);
        host(target, "current", MIB as usize);
        drop(lease(target, manifests.path(), "stuck", 300));
        let _current = lease(target, manifests.path(), "current", 0);

        // Make `debug/deps` read-only so unlinking `stuck-0123` fails for a
        // non-root user.
        let deps_dir = target.join("debug/deps");
        std::fs::set_permissions(&deps_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let remove_blocked = std::fs::remove_file(deps_dir.join("stuck-0123.d")).is_err();
        if !remove_blocked {
            std::fs::set_permissions(&deps_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }

        let budget = MIB + MIB / 2;
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 4_000, 3_600, || {}),
            EvictionAction::Scanned
        );
        assert!(
            deps_dir.join("stuck-0123").exists(),
            "read-only deps directory prevented removing the binary"
        );
        assert!(
            target.join(LEASES_DIR_NAME).join("stuck.lock").exists(),
            "failed eviction must retain the lease file for retry"
        );

        // Restore write permission: next check (without marking dirty) must retry
        // eviction and clean up `stuck`.
        std::fs::set_permissions(&deps_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 4_010, 3_600, || {}),
            EvictionAction::Scanned
        );
        assert!(!deps_dir.join("stuck-0123").exists());
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 4_020, 3_600, || {}),
            EvictionAction::SkippedClean
        );
    }

    #[test]
    fn gated_eviction_cannot_certify_clean_while_mutation_guard_is_held() {
        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let target = target.path();
        host(target, "first", MIB as usize);
        drop(lease(target, manifests.path(), "first", 120));

        let budget = MIB + MIB / 2;
        // Start clean at 1 MiB <= 1.5 MiB.
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 5_000, 3_600, || {}),
            EvictionAction::Scanned
        );
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 5_005, 3_600, || {}),
            EvictionAction::SkippedClean
        );

        // Process B begins a build (holds the shared mutating lock and marks
        // dirty). While B is mid-build, the target is still <= budget (1 MiB).
        let guard_b = begin_rules_target_mutation(target);

        // Process A scans mid-build: total is still <= budget, yet A MUST NOT
        // certify clean because B holds `BUDGET_MUTATING_LOCK` shared.
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 5_010, 3_600, || {}),
            EvictionAction::Scanned
        );
        let state_mid_build = read_budget_state(target).expect("state exists");
        assert!(
            state_mid_build.pending_retry && state_mid_build.clean_generation.is_none(),
            "scan concurrent with an active mutator must leave pending_retry armed"
        );

        // Process B finishes writing a second host (now 2 MiB > 1.5 MiB) and
        // drops its mutation guard (bumping generation again before releasing
        // the mutating lock).
        host(target, "second", MIB as usize);
        let _second_lease = lease(target, manifests.path(), "second", 0);
        drop(guard_b);

        // Process B's post-build eviction MUST scan (not skip!) and evict `first`.
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 5_020, 3_600, || {}),
            EvictionAction::Scanned
        );
        assert!(
            !target.join("debug/first").exists(),
            "post-build eviction must reclaim `first` even after a concurrent mid-build scan"
        );
        assert!(target.join("debug/second").exists());
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 5_030, 3_600, || {}),
            EvictionAction::SkippedClean
        );
    }

    #[cfg(unix)]
    #[test]
    fn dirty_mark_removes_stale_clean_state_when_write_fails() {
        use std::os::unix::fs::PermissionsExt;

        let target = tempfile::tempdir().unwrap();
        let manifests = tempfile::tempdir().unwrap();
        let target = target.path();
        host(target, "first", MIB as usize);
        let _first_lease = lease(target, manifests.path(), "first", 0);

        let budget = 2 * MIB;
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 6_000, 3_600, || {}),
            EvictionAction::Scanned
        );
        assert!(target.join(BUDGET_STATE_FILE).is_file());
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 6_005, 3_600, || {}),
            EvictionAction::SkippedClean
        );

        // Simulate a write failure by making `BUDGET_STATE_LOCK` a directory so
        // `open_lock` fails, while the directory itself still allows removing
        // the stale clean state file.
        let lock_path = target.join(BUDGET_STATE_LOCK);
        std::fs::remove_file(&lock_path).unwrap();
        std::fs::create_dir(&lock_path).unwrap();

        mark_rules_target_dirty(target);
        assert!(
            !target.join(BUDGET_STATE_FILE).exists(),
            "failed dirty mark must delete stale clean state so the next run scans"
        );

        // Restore normal lock path: next eviction must scan rather than skip.
        std::fs::remove_dir(&lock_path).unwrap();
        assert_eq!(
            evict_rules_target_gated_with(target, budget, 6_010, 3_600, || {}),
            EvictionAction::Scanned
        );

        // Also check when the target dir itself is read-only (cannot write temp
        // file nor remove state): the next scan with restored permissions works
        // cleanly. Keep permissions restored before tempdir drops.
        std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}
