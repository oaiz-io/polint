use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use sha2::{Digest as _, Sha256};

use crate::analysis_api::{
    Digest, DigestKind, FileCacheBatch, FileCacheKeyParts, FileCacheReadOutcome,
    FileCacheReadStatus, LayerCacheEntryDigests, LayerCacheReadOutcome, LayerCacheReadStatus,
    LayerCacheWriteStatus,
};
use crate::analysis_kernel::incremental::LayerKey;
use crate::repo_fs::VerifiedDir;
use crate::subprocess::embedded_cache::{
    verify_private_container_dir, verify_private_container_dir_metadata, verify_private_dir,
    verify_private_dir_metadata, verify_private_file_metadata,
};

mod retention;
#[cfg(all(test, unix))]
mod tests;
pub(super) use retention::status;

const TOUCH_INTERVAL: Duration = Duration::from_secs(3600);
const LAYER_LIMIT: u64 = 256 * 1_048_576;
const DEFAULT_BUDGET_MB: u64 = 2048;
const CHECKSUM_BYTES: usize = 32;
const MAX_METADATA: usize = 512;

#[derive(Debug)]
struct Location {
    root: PathBuf,
    family: String,
    budget: u64,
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
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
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
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(()),
        Err(_) => None,
    }
}

fn verify_gate_metadata(path: &Path, metadata: &fs::Metadata) -> Option<()> {
    verify_private_file_metadata(path, metadata).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return None;
        }
    }
    Some(())
}

impl Location {
    fn verify_existing(&self) -> Option<()> {
        let facts = self.root.parent()?;
        let user_cache = facts.parent()?;
        verify_optional_dir(user_cache, false)?;
        verify_optional_dir(facts, true)?;
        verify_optional_dir(&self.root, true)?;
        let gate = self.root.join("gate");
        match fs::symlink_metadata(&gate) {
            Ok(metadata) => verify_gate_metadata(&gate, &metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(()),
            Err(_) => None,
        }
    }

    fn resolve(repo: &Path) -> Option<Self> {
        let env = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        if !cfg!(unix)
            || [
                "CI",
                "GITHUB_ACTIONS",
                super::POLINT_CACHE_DIR_ENV,
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_COMMON_DIR",
            ]
            .iter()
            .any(|name| env(name).is_some())
            || env("POLINT_FACT_CACHE").is_some_and(|value| value != "auto")
        {
            return None;
        }
        let budget_mb = match env("POLINT_FACT_CACHE_MAX_MB") {
            Some(value) => value.to_str()?.parse::<u64>().ok()?,
            None => DEFAULT_BUDGET_MB,
        };
        if budget_mb == 0 {
            return None;
        }
        let raw_base = super::rules_store::platform_cache_dir(
            std::env::var("XDG_CACHE_HOME").ok().as_deref(),
            std::env::var("LOCALAPPDATA").ok().as_deref(),
            std::env::var("HOME").ok().as_deref(),
        )?;
        let base = canonicalize_base(&raw_base)?;
        let root = base.join("polint/facts/v1");
        let repo = repo.canonicalize().ok()?;
        if root.starts_with(&repo) || repo.starts_with(&root) {
            return None;
        }
        let location = Self {
            root,
            family: git_family(&repo)?,
            budget: budget_mb.checked_mul(1_048_576)?,
        };
        location.verify_existing()?;
        Some(location)
    }
}

fn git_family(repo: &Path) -> Option<String> {
    if !repo.ancestors().any(|dir| dir.join(".git").exists()) {
        return None;
    }
    let mut command = Command::new(std::env::var_os("POLINT_GIT").unwrap_or_else(|| "git".into()));
    command.arg("-C").arg(repo).args([
        "rev-parse",
        "--path-format=absolute",
        "--git-common-dir",
        "--show-toplevel",
        "--absolute-git-dir",
    ]);
    let result =
        crate::subprocess::run_bounded(command, Duration::from_secs(2), "git", "git_timeout")
            .ok()?;
    if !result.status.success() || result.stdout.len() > 32_768 {
        return None;
    }
    let mut lines = std::str::from_utf8(&result.stdout).ok()?.lines();
    let mut directory = || {
        let path = Path::new(lines.next()?);
        (path.is_absolute() && path.is_dir()).then(|| path.canonicalize().ok())?
    };
    let common = directory()?;
    let top = directory()?;
    let git_dir = directory()?;
    let marker = top.join(".git");
    let metadata = fs::symlink_metadata(&marker).ok()?;
    if lines.next().is_some() || metadata.is_symlink() {
        return None;
    }
    if common == git_dir {
        if !metadata.is_dir() || marker != common {
            return None;
        }
    } else {
        if !metadata.is_file() || git_dir.parent()? != common.join("worktrees") {
            return None;
        }
        let directory = VerifiedDir::open_existing(&git_dir, None).ok()??;
        let bytes = directory.read_file_with_limit("gitdir", 8192).ok()??;
        let backlink = std::str::from_utf8(&bytes).ok()?;
        if git_dir.join(backlink.trim_end()).canonicalize().ok()? != marker {
            return None;
        }
    }
    let subroot = repo.strip_prefix(top).ok()?;
    Some(identity(&["git-v1", common.to_str()?, subroot.to_str()?]))
}

fn identity(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

fn layer_name(key: &LayerKey) -> Option<String> {
    if key.input_digests.is_empty()
        || key
            .input_digests
            .iter()
            .any(|input| input.value.len() != 64)
        || key.shard.as_ref().is_some_and(|shard| !shard.is_valid())
    {
        return None;
    }
    Some(format!("{}.bin", key.streaming_sha256_hex()))
}

fn file_name(key: &FileCacheKeyParts) -> Option<String> {
    if key.content_hash.len() != 64 {
        return None;
    }
    let id = identity(&[
        "syntax-file-v1",
        super::CACHE_VERSION,
        &key.schema,
        &key.parser_identity,
        &key.relative_path,
        &key.content_hash,
        &key.config_hash,
        &key.rule_hash,
        &key.plan_hash,
    ]);
    Some(format!("{id}.bin"))
}

#[derive(Debug)]
pub(super) struct SharedSyntax {
    location: Location,
    root_dir: VerifiedDir,
    written: AtomicU64,
}

impl SharedSyntax {
    pub(super) fn open(repo: &Path) -> Option<Self> {
        Self::at(Location::resolve(repo)?)
    }

    fn at(location: Location) -> Option<Self> {
        location.verify_existing()?;
        let facts = location.root.parent()?;
        let user_cache = facts.parent()?;
        let base = user_cache.parent()?;
        if !base.exists() {
            super::rules_store::create_dir_all_private(base).ok()?;
        }
        let base_dir = VerifiedDir::open_existing(base, None).ok()??;
        let user_cache_name = user_cache.file_name()?.to_str()?;
        let facts_name = facts.file_name()?.to_str()?;
        let version_name = location.root.file_name()?.to_str()?;
        let user_cache_dir = base_dir.create_private_child_dir(user_cache_name).ok()?;
        verify_private_container_dir_metadata(user_cache, &user_cache_dir.metadata().ok()?).ok()?;
        let facts_dir = user_cache_dir.create_private_child_dir(facts_name).ok()?;
        verify_private_dir_metadata(facts, &facts_dir.metadata().ok()?).ok()?;
        let root_dir = facts_dir.create_private_child_dir(version_name).ok()?;
        verify_private_dir_metadata(&location.root, &root_dir.metadata().ok()?).ok()?;
        let gate = Self::open_gate(&location, &root_dir)?;
        retention::bootstrap_empty_gate(&location, &root_dir, gate)?;
        Some(Self {
            location,
            root_dir,
            written: AtomicU64::new(0),
        })
    }

    fn open_gate(location: &Location, root_dir: &VerifiedDir) -> Option<File> {
        verify_private_dir_metadata(&location.root, &root_dir.metadata().ok()?).ok()?;
        let gate = root_dir.open_private_append_file("gate").ok()?;
        let metadata = gate.metadata().ok()?;
        verify_gate_metadata(&location.root.join("gate"), &metadata)?;
        Some(gate)
    }

    fn gate(&self) -> Option<File> {
        Self::open_gate(&self.location, &self.root_dir)
    }

    fn batch(&self, category: &str) -> Option<Batch<'_>> {
        let gate = self.gate()?;
        gate.try_lock_shared().ok()?;
        let family_path = self.location.root.join(&self.location.family);
        let family_dir = self
            .root_dir
            .create_private_child_dir(&self.location.family)
            .ok()?;
        verify_private_dir_metadata(&family_path, &family_dir.metadata().ok()?).ok()?;
        let category_path = family_path.join(category);
        let dir = family_dir.create_private_child_dir(category).ok()?;
        verify_private_dir_metadata(&category_path, &dir.metadata().ok()?).ok()?;
        Some(Batch {
            store: self,
            _gate: gate,
            dir,
        })
    }

    pub(super) fn file_batch(&self) -> Box<dyn FileCacheBatch + '_> {
        Box::new(SharedFiles(self.batch("analysis")))
    }

    pub(super) fn layer_batch(&self) -> SharedLayers<'_> {
        SharedLayers(self.batch("layers"))
    }

    pub(super) fn read_layer(
        &self,
        key: &LayerKey,
        validate: &mut dyn FnMut(&[u8], LayerCacheEntryDigests<'_>) -> bool,
    ) -> LayerCacheReadOutcome {
        self.layer_batch().read_layer(key, validate)
    }

    pub(super) fn write_layer(
        &self,
        key: &LayerKey,
        output: &Digest,
        payload: &[u8],
    ) -> LayerCacheWriteStatus {
        self.layer_batch().write_layer(key, output, payload)
    }
}

pub(super) struct SharedLayers<'a>(Option<Batch<'a>>);

impl SharedLayers<'_> {
    pub(super) fn read_layer(
        &self,
        key: &LayerKey,
        validate: &mut dyn FnMut(&[u8], LayerCacheEntryDigests<'_>) -> bool,
    ) -> LayerCacheReadOutcome {
        let miss = LayerCacheReadOutcome {
            status: LayerCacheReadStatus::Miss,
            value: None,
            payload_digest: None,
            output_digest: None,
        };
        let Some(name) = layer_name(key) else {
            return miss;
        };
        let Some((bytes, Some(output), checksum_hex)) = self
            .0
            .as_ref()
            .and_then(|batch| batch.read(&name, LAYER_LIMIT))
        else {
            return miss;
        };
        let payload = Digest {
            kind: DigestKind::LayerOutput,
            value: checksum_hex,
        };
        if output.kind != DigestKind::ProviderOutput
            || !validate(
                &bytes,
                LayerCacheEntryDigests {
                    output: Some(&output),
                    payload: Some(&payload),
                },
            )
        {
            return miss;
        }
        LayerCacheReadOutcome {
            status: LayerCacheReadStatus::Hit,
            value: Some(bytes),
            output_digest: Some(output),
            payload_digest: Some(payload),
        }
    }

    pub(super) fn write_layer(
        &self,
        key: &LayerKey,
        output: &Digest,
        payload: &[u8],
    ) -> LayerCacheWriteStatus {
        if let Some(name) = layer_name(key)
            && let Some(batch) = &self.0
            && batch
                .write(&name, payload, Some(output), LAYER_LIMIT)
                .is_some()
        {
            LayerCacheWriteStatus::Written
        } else {
            LayerCacheWriteStatus::BypassedDisabled
        }
    }
}

struct Batch<'a> {
    store: &'a SharedSyntax,
    _gate: File,
    dir: VerifiedDir,
}

impl Batch<'_> {
    fn write(&self, name: &str, payload: &[u8], output: Option<&Digest>, limit: u64) -> Option<()> {
        if payload.len() as u64 > limit {
            return None;
        }
        let mut trailer = match output {
            Some(digest) => serde_json::to_vec(digest).ok()?,
            None => Vec::new(),
        };
        if trailer.len() > MAX_METADATA {
            return None;
        }
        trailer.extend_from_slice(&(trailer.len() as u16).to_le_bytes());
        let checksum = Sha256::new()
            .chain_update(name)
            .chain_update(payload)
            .chain_update(&trailer)
            .finalize();
        trailer.extend_from_slice(&checksum);
        let charge = retention::charge((payload.len() + trailer.len()) as u64);
        if charge > self.store.location.budget {
            return None;
        }
        self.dir
            .write_parts_atomic(name, &[payload, &trailer])
            .ok()?;
        self.store.written.fetch_add(charge, Ordering::Relaxed);
        Some(())
    }

    fn read(&self, name: &str, limit: u64) -> Option<(Vec<u8>, Option<Digest>, String)> {
        let max = limit + (MAX_METADATA + 2 + CHECKSUM_BYTES) as u64;
        self.dir
            .read_recent_file_if(name, max, Some(TOUCH_INTERVAL), |mut bytes| {
                let end = bytes.len().checked_sub(CHECKSUM_BYTES)?;
                let checksum = Sha256::new()
                    .chain_update(name)
                    .chain_update(&bytes[..end])
                    .finalize();
                if checksum[..] != bytes[end..] {
                    return None;
                }
                let end = end.checked_sub(2)?;
                let size = u16::from_le_bytes([bytes[end], bytes[end + 1]]) as usize;
                let start = end.checked_sub(size)?;
                if size > MAX_METADATA || start as u64 > limit {
                    return None;
                }
                let output = if size == 0 {
                    None
                } else {
                    Some(serde_json::from_slice(&bytes[start..end]).ok()?)
                };
                bytes.truncate(start);
                Some((bytes, output, format!("{checksum:x}")))
            })
            .ok()?
    }
}

struct SharedFiles<'a>(Option<Batch<'a>>);

impl FileCacheBatch for SharedFiles<'_> {
    fn shares_syntax(&self) -> bool {
        self.0.is_some()
    }

    fn read_file(&self, key: &FileCacheKeyParts) -> FileCacheReadOutcome {
        let value = self.0.as_ref().and_then(|batch| {
            let (bytes, output, _) =
                batch.read(&file_name(key)?, super::ANALYSIS_CACHE_MAX_BYTES)?;
            (output.is_none() && bytes.starts_with(b"PLF1")).then_some(bytes)
        });
        let status = if value.is_some() {
            FileCacheReadStatus::Hit
        } else {
            FileCacheReadStatus::Miss
        };
        FileCacheReadOutcome { status, value }
    }

    fn write_file(&self, key: &FileCacheKeyParts, bytes: &[u8]) -> Result<(), String> {
        if let Some(batch) = &self.0
            && let Some(name) = file_name(key)
        {
            batch.write(&name, bytes, None, super::ANALYSIS_CACHE_MAX_BYTES);
        }
        Ok(())
    }
}
