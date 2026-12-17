//! Object-safe cache contracts for language frontends.
//!
//! The composition root (`polint`) implements [`AnalysisCache`] for its disk cache.
//! Frontends (`polint-go`, `polint-ts`) depend only on this trait.

use crate::analysis_api::digest::Digest;
use crate::analysis_api::{DigestKind, SourceFile};
use crate::internal_core::{Diagnostic, Language};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::borrow::Cow;

/// Number of deterministic path-based syntax cache shards per language.
pub(crate) const SYNTAX_SHARD_COUNT: usize = 32;

/// Versioned layout identifier for deterministic 32-way path sharding of syntax layers.
pub(crate) const SYNTAX_SHARD_LAYOUT: &str = "syntax-path-sha256-32-v1";

/// Explicit shard identity carried by sharded syntax layer keys.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct LayerShard {
    pub layout: String,
    pub bucket: u8,
}

impl LayerShard {
    pub(crate) fn syntax(bucket: u8) -> Self {
        debug_assert!((bucket as usize) < SYNTAX_SHARD_COUNT);
        Self {
            layout: SYNTAX_SHARD_LAYOUT.to_string(),
            bucket,
        }
    }

    pub(crate) fn is_valid(&self) -> bool {
        !self.layout.is_empty()
            && (self.layout != SYNTAX_SHARD_LAYOUT || (self.bucket as usize) < SYNTAX_SHARD_COUNT)
    }
}

pub(crate) fn is_portable_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', ':', '\0', '\u{fffd}'])
        && !path.split('/').any(|part| matches!(part, "" | "." | ".."))
}

fn normalize_shard_path(relative_path: &str) -> Cow<'_, str> {
    if is_portable_relative_path(relative_path) {
        return Cow::Borrowed(relative_path);
    }
    if relative_path.is_empty()
        || relative_path.starts_with('/')
        || relative_path.starts_with('\\')
        || relative_path.contains([':', '\0', '\u{fffd}'])
    {
        return Cow::Borrowed(relative_path);
    }
    let replaced = relative_path.replace('\\', "/");
    let mut segments = Vec::new();
    for segment in replaced.split('/') {
        match segment {
            "" | "." => {}
            ".." => return Cow::Borrowed(relative_path),
            part => segments.push(part),
        }
    }
    if segments.is_empty() {
        Cow::Borrowed(relative_path)
    } else {
        Cow::Owned(segments.join("/"))
    }
}

/// Deterministically maps a normalized repo-relative path to one of 32 buckets
/// using the low 5 bits of a domain-separated SHA-256 digest of the path alone.
pub(crate) fn syntax_shard_bucket(relative_path: &str) -> u8 {
    let normalized = normalize_shard_path(relative_path);
    let mut hasher = Sha256::new();
    hasher.update((SYNTAX_SHARD_LAYOUT.len() as u64).to_le_bytes());
    hasher.update(SYNTAX_SHARD_LAYOUT.as_bytes());
    hasher.update((normalized.len() as u64).to_le_bytes());
    hasher.update(normalized.as_bytes());
    let digest = hasher.finalize();
    digest[0] & 0x1f
}

impl SourceFile {
    pub(crate) fn shared_syntax_hash(&self) -> Option<String> {
        let path = &self.relative_path;
        if path.contains(['\\', ':', '\0', '\u{fffd}'])
            || path.split('/').any(|part| matches!(part, "" | "." | ".."))
            || !self.path.ends_with(path)
        {
            return None;
        }
        let language = match self.language {
            Language::Go => "go",
            Language::TypeScript => "typescript",
            Language::Tsx => "tsx",
            Language::JavaScript => "javascript",
            Language::Jsx => "jsx",
            Language::Unknown => "unknown",
        };
        let mut hash = Sha256::new();
        for field in [
            "syntax-source-v1",
            path,
            language,
            &self.content_hash,
            &self.source,
        ] {
            hash.update((field.len() as u64).to_le_bytes());
            hash.update(field.as_bytes());
        }
        Some(format!("{:x}", hash.finalize()))
    }
}

pub(crate) fn portable_parser_diagnostics(
    expected_rule_id: &str,
    path: &str,
    diagnostics: &[Diagnostic],
) -> bool {
    diagnostics.iter().all(|finding| {
        finding.rule_id == expected_rule_id
            && finding.file == path
            && finding.labels.is_empty()
            && finding.help.is_none()
            && finding.evidence.is_empty()
            && finding.evidence_v1.is_none()
            && finding.evidence_bundle.is_none()
            && finding.suggestions.is_empty()
            && finding.fix.is_none()
    })
}

/// File-level JSON cache key parts (mirrors facade `CacheKey::for_file` inputs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCacheKeyParts {
    pub relative_path: String,
    pub content_hash: String,
    pub config_hash: String,
    pub rule_hash: String,
    pub plan_hash: String,
    pub schema: String,
    /// Parser that produced the cached facts (see [`crate::analysis_api::GO_PARSER_BACKEND`]).
    /// Cached facts are only interchangeable with freshly parsed ones when the
    /// parser matches, so it is part of the identity of the entry.
    pub parser_identity: String,
}

/// Layer-cache identity parts used by syntax frontends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerCacheKeyParts {
    pub layer_kind: LayerCacheKind,
    pub provider_id: String,
    pub provider_version: String,
    pub schema_version: String,
    pub shard: Option<LayerShard>,
    pub parameter_digest: Digest,
    pub lifecycle_digest: Digest,
    pub config_digest: Digest,
    pub toolchain_digest: Digest,
    pub input_digests: Vec<Digest>,
}

impl LayerCacheKeyParts {
    pub(crate) fn source_inputs(
        files: &[&SourceFile],
        shared: bool,
        parallel: bool,
    ) -> Vec<Digest> {
        if !shared {
            return files
                .iter()
                .map(|file| {
                    Digest::from_parts(
                        DigestKind::SourceText,
                        "source_file",
                        &[&file.relative_path, &file.content_hash],
                    )
                })
                .collect();
        }
        let mut paths = std::collections::HashSet::with_capacity(files.len());
        if files
            .iter()
            .any(|file| !paths.insert(file.relative_path.as_str()))
        {
            return Vec::new();
        }
        let digest = |file: &&SourceFile| {
            Some(Digest {
                kind: DigestKind::SourceText,
                value: file.shared_syntax_hash()?,
            })
        };
        if parallel {
            files
                .par_iter()
                .map(digest)
                .collect::<Option<_>>()
                .unwrap_or_default()
        } else {
            files
                .iter()
                .map(digest)
                .collect::<Option<_>>()
                .unwrap_or_default()
        }
    }

    /// Returns the ordered shared-syntax source digests produced by
    /// [`Self::source_inputs`] when `shared` is enabled and every file in
    /// `files` was portable with a unique relative path.
    ///
    /// Callers must check this instead of indexing `input_digests` directly:
    /// local keys store non-shared `source_file` digests, and shared keys leave
    /// `input_digests` empty whenever any path is duplicate or nonportable.
    pub(crate) fn shared_source_digests(
        &self,
        shared: bool,
        file_count: usize,
    ) -> Option<&[Digest]> {
        if shared && self.input_digests.len() == file_count {
            Some(&self.input_digests)
        } else {
            None
        }
    }

    /// Computes a domain-separated streaming SHA-256 hex digest over every
    /// field of this syntax layer key, independent of input digest order.
    #[cfg(test)]
    pub(crate) fn streaming_sha256_hex(&self) -> String {
        fn update_str(hasher: &mut Sha256, value: &str) {
            hasher.update((value.len() as u64).to_le_bytes());
            hasher.update(value.as_bytes());
        }
        fn update_tag_str(hasher: &mut Sha256, tag: &str, value: &str) {
            update_str(hasher, tag);
            update_str(hasher, value);
        }
        fn update_digest(hasher: &mut Sha256, tag: &str, digest: &Digest) {
            update_str(hasher, tag);
            update_str(hasher, digest.kind.as_str());
            update_str(hasher, &digest.value);
        }

        let mut hasher = Sha256::new();
        update_str(&mut hasher, "polint-layer-key-parts-sha256-v1");
        let layer_kind = match self.layer_kind {
            LayerCacheKind::GoSyntax => "go_syntax",
            LayerCacheKind::TsSyntax => "ts_syntax",
        };
        update_tag_str(&mut hasher, "layer_kind", layer_kind);
        update_tag_str(&mut hasher, "provider_id", &self.provider_id);
        update_tag_str(&mut hasher, "provider_version", &self.provider_version);
        update_tag_str(&mut hasher, "schema_version", &self.schema_version);
        update_str(&mut hasher, "shard");
        match &self.shard {
            None => hasher.update([0u8]),
            Some(shard) => {
                hasher.update([1u8]);
                update_str(&mut hasher, &shard.layout);
                hasher.update([shard.bucket]);
            }
        }
        update_digest(&mut hasher, "parameter_digest", &self.parameter_digest);
        update_digest(&mut hasher, "lifecycle_digest", &self.lifecycle_digest);
        update_digest(&mut hasher, "config_digest", &self.config_digest);
        update_digest(&mut hasher, "toolchain_digest", &self.toolchain_digest);

        let mut sorted_inputs: Vec<&Digest> = self.input_digests.iter().collect();
        sorted_inputs.sort();
        update_str(&mut hasher, "input_digests");
        hasher.update((sorted_inputs.len() as u64).to_le_bytes());
        for digest in sorted_inputs {
            update_str(&mut hasher, digest.kind.as_str());
            update_str(&mut hasher, &digest.value);
        }

        format!("{:x}", hasher.finalize())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerCacheKind {
    GoSyntax,
    TsSyntax,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileCacheReadStatus {
    Disabled,
    Miss,
    Hit,
    InvalidEvicted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCacheReadOutcome {
    pub status: FileCacheReadStatus,
    pub value: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerCacheReadStatus {
    Hit,
    Miss,
    InvalidEvicted,
    BypassedDisabled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerCacheReadOutcome {
    pub status: LayerCacheReadStatus,
    pub output_digest: Option<Digest>,
    pub payload_digest: Option<Digest>,
    pub value: Option<Vec<u8>>,
}

/// Digests a cache recorded for the entry a read validator is inspecting.
///
/// `payload` is an opaque cache-verified digest covering the very bytes handed
/// to the validator (different cache backends may use different hash schemes,
/// so callers should not assume it matches `payload_digest_for_json_bytes`).
/// Because the cache verifies payload integrity before running the validator, a
/// validator can trust the embedded output identity instead of re-serializing
/// the payload it just parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerCacheEntryDigests<'a> {
    pub output: Option<&'a Digest>,
    pub payload: Option<&'a Digest>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerCacheWriteStatus {
    Written,
    BypassedDisabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerCachePrecision {
    Syntax,
    SetupAware,
    Exact,
}

/// Batch handle for repeated per-file cache operations inside a single layer
/// build. Implementations may verify the cache directory once at batch open and
/// reuse that verified handle across parallel worker threads.
pub trait FileCacheBatch: Send + Sync {
    fn shares_syntax(&self) -> bool {
        false
    }

    fn read_file(&self, key: &FileCacheKeyParts) -> FileCacheReadOutcome;
    fn write_file(&self, key: &FileCacheKeyParts, bytes: &[u8]) -> Result<(), String>;
}

struct FallbackFileCacheBatch<'a, C: AnalysisCache + ?Sized>(&'a C);

impl<C: AnalysisCache + ?Sized> FileCacheBatch for FallbackFileCacheBatch<'_, C> {
    fn shares_syntax(&self) -> bool {
        self.0.shares_syntax()
    }

    fn read_file(&self, key: &FileCacheKeyParts) -> FileCacheReadOutcome {
        self.0.read_file_json(key)
    }

    fn write_file(&self, key: &FileCacheKeyParts, bytes: &[u8]) -> Result<(), String> {
        self.0.write_file_json(key, bytes)
    }
}

/// Batch handle for repeated layer cache operations inside a single provider
/// execution. Implementations may open/verify cache directories once, reuse a
/// shared handle across parallel shard reads and writes, and reconcile stale
/// manifests once at batch completion.
pub trait LayerCacheBatch: Send + Sync {
    fn read_layer_json(
        &self,
        key: &LayerCacheKeyParts,
        validate: &mut dyn FnMut(&[u8], LayerCacheEntryDigests<'_>) -> bool,
    ) -> LayerCacheReadOutcome;

    fn write_layer_json(
        &self,
        key: &LayerCacheKeyParts,
        output_digest: &Digest,
        payload_digest: &Digest,
        precision: LayerCachePrecision,
        validation: &str,
        payload: &[u8],
    ) -> Result<LayerCacheWriteStatus, String>;

    fn finish(self: Box<Self>) {}
}

struct FallbackLayerCacheBatch<'a, C: AnalysisCache + ?Sized>(&'a C);

impl<C: AnalysisCache + ?Sized> LayerCacheBatch for FallbackLayerCacheBatch<'_, C> {
    fn read_layer_json(
        &self,
        key: &LayerCacheKeyParts,
        validate: &mut dyn FnMut(&[u8], LayerCacheEntryDigests<'_>) -> bool,
    ) -> LayerCacheReadOutcome {
        self.0.read_layer_json(key, validate)
    }

    fn write_layer_json(
        &self,
        key: &LayerCacheKeyParts,
        output_digest: &Digest,
        payload_digest: &Digest,
        precision: LayerCachePrecision,
        validation: &str,
        payload: &[u8],
    ) -> Result<LayerCacheWriteStatus, String> {
        self.0.write_layer_json(
            key,
            output_digest,
            payload_digest,
            precision,
            validation,
            payload,
        )
    }
}

/// Object-safe analysis cache used by language frontends.
pub trait AnalysisCache: Send + Sync {
    fn is_enabled(&self) -> bool {
        true
    }

    fn shares_syntax(&self) -> bool {
        false
    }

    fn read_file_json(&self, key: &FileCacheKeyParts) -> FileCacheReadOutcome;
    fn write_file_json(&self, key: &FileCacheKeyParts, bytes: &[u8]) -> Result<(), String>;

    fn open_file_cache_batch(&self) -> Box<dyn FileCacheBatch + '_> {
        Box::new(FallbackFileCacheBatch(self))
    }

    fn open_layer_cache_batch(&self) -> Box<dyn LayerCacheBatch + '_> {
        Box::new(FallbackLayerCacheBatch(self))
    }

    fn read_layer_json(
        &self,
        key: &LayerCacheKeyParts,
        validate: &mut dyn FnMut(&[u8], LayerCacheEntryDigests<'_>) -> bool,
    ) -> LayerCacheReadOutcome;

    fn write_layer_json(
        &self,
        key: &LayerCacheKeyParts,
        output_digest: &Digest,
        payload_digest: &Digest,
        precision: LayerCachePrecision,
        validation: &str,
        payload: &[u8],
    ) -> Result<LayerCacheWriteStatus, String>;

    fn payload_digest_for_json_bytes(&self, payload: &[u8]) -> Result<Digest, String>;
}

/// Always-disabled cache for unit tests and cache-bypass paths.
#[derive(Debug, Default, Clone, Copy)]
pub struct DisabledAnalysisCache;

impl AnalysisCache for DisabledAnalysisCache {
    fn is_enabled(&self) -> bool {
        false
    }

    fn read_file_json(&self, _key: &FileCacheKeyParts) -> FileCacheReadOutcome {
        FileCacheReadOutcome {
            status: FileCacheReadStatus::Disabled,
            value: None,
        }
    }

    fn write_file_json(&self, _key: &FileCacheKeyParts, _bytes: &[u8]) -> Result<(), String> {
        Ok(())
    }

    fn read_layer_json(
        &self,
        _key: &LayerCacheKeyParts,
        _validate: &mut dyn FnMut(&[u8], LayerCacheEntryDigests<'_>) -> bool,
    ) -> LayerCacheReadOutcome {
        LayerCacheReadOutcome {
            status: LayerCacheReadStatus::BypassedDisabled,
            output_digest: None,
            payload_digest: None,
            value: None,
        }
    }

    fn write_layer_json(
        &self,
        _key: &LayerCacheKeyParts,
        _output_digest: &Digest,
        _payload_digest: &Digest,
        _precision: LayerCachePrecision,
        _validation: &str,
        _payload: &[u8],
    ) -> Result<LayerCacheWriteStatus, String> {
        Ok(LayerCacheWriteStatus::BypassedDisabled)
    }

    fn payload_digest_for_json_bytes(&self, payload: &[u8]) -> Result<Digest, String> {
        use crate::analysis_api::digest::DigestKind;
        Ok(Digest {
            kind: DigestKind::LayerOutput,
            value: crate::bin_codec::fast_hash_128_hex(b"PLB1-layer-cache-payload", payload),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::internal_core::FileId;
    use std::path::PathBuf;

    fn sample_file(id: u32, path: &str, relative_path: &str, source: &str) -> SourceFile {
        SourceFile::new(
            FileId::from_raw(id),
            PathBuf::from(path),
            relative_path.to_string(),
            Language::Go,
            source.into(),
            format!("short-digest-{id}"),
        )
    }

    fn key_with_inputs(input_digests: Vec<Digest>) -> LayerCacheKeyParts {
        LayerCacheKeyParts {
            layer_kind: LayerCacheKind::GoSyntax,
            provider_id: "polint.go.syntax".to_string(),
            provider_version: "0.0.0".to_string(),
            schema_version: "go-facts-test".to_string(),
            shard: Some(LayerShard::syntax(0)),
            parameter_digest: Digest::absent(DigestKind::ProviderParameters, "params"),
            lifecycle_digest: Digest::absent(DigestKind::GoLifecycle, "lifecycle"),
            config_digest: Digest::absent(DigestKind::Config, "config"),
            toolchain_digest: Digest::absent(DigestKind::ToolInvocation, "toolchain"),
            input_digests,
        }
    }

    #[test]
    fn shared_source_digests_preserve_file_order_for_unique_portable_inputs() {
        let first = sample_file(0, "/repo/src/b.go", "src/b.go", "package b\n");
        let second = sample_file(1, "/repo/src/a.go", "src/a.go", "package a\n");
        let files = [&first, &second];

        for parallel in [false, true] {
            let shared_key =
                key_with_inputs(LayerCacheKeyParts::source_inputs(&files, true, parallel));
            let digests = shared_key
                .shared_source_digests(true, files.len())
                .expect("unique portable shared files expose precomputed digests");
            assert_eq!(digests.len(), 2);
            assert_eq!(digests[0].kind, DigestKind::SourceText);
            assert_eq!(digests[0].value, first.shared_syntax_hash().unwrap());
            assert_eq!(digests[1].value, second.shared_syntax_hash().unwrap());
            assert!(
                shared_key
                    .shared_source_digests(false, files.len())
                    .is_none()
            );
        }

        let local_key = key_with_inputs(LayerCacheKeyParts::source_inputs(&files, false, false));
        assert_eq!(local_key.input_digests.len(), 2);
        assert!(
            local_key
                .shared_source_digests(false, files.len())
                .is_none()
        );
    }

    #[test]
    fn shared_source_digests_return_none_on_duplicate_or_nonportable_paths() {
        let first = sample_file(0, "/repo/src/a.go", "src/a.go", "package first\n");
        let duplicate = sample_file(1, "/repo/src/a.go", "src/a.go", "package second\n");
        let nonportable = sample_file(2, "/outside/bad.go", "../bad.go", "package bad\n");

        for files in [[&first, &duplicate], [&first, &nonportable]] {
            for parallel in [false, true] {
                let key =
                    key_with_inputs(LayerCacheKeyParts::source_inputs(&files, true, parallel));
                assert!(key.input_digests.is_empty());
                assert!(key.shared_source_digests(true, files.len()).is_none());
            }
        }
    }

    #[test]
    fn syntax_shard_bucket_depends_only_on_normalized_relative_path() {
        // Fixed test vectors pinned against the domain-separated SHA-256 layout.
        let pinned_vectors: [(&str, u8); 9] = [
            ("src/a.go", 13),
            ("src/b.go", 31),
            ("src/main.go", 23),
            ("src/broken.go", 14),
            ("src/app.ts", 0),
            ("src/b.tsx", 15),
            ("src/broken.ts", 16),
            ("internal/service/handler.go", 21),
            ("apps/web/src/lib/utils.ts", 26),
        ];
        for (path, expected_bucket) in pinned_vectors {
            let bucket = syntax_shard_bucket(path);
            assert!((bucket as usize) < SYNTAX_SHARD_COUNT);
            assert_eq!(bucket, expected_bucket, "pinned vector drifted for {path}");
        }

        // Equivalent relative path spellings map to the identical bucket.
        assert_eq!(syntax_shard_bucket("./src/main.go"), 23);
        assert_eq!(syntax_shard_bucket("src\\main.go"), 23);
        assert_eq!(syntax_shard_bucket("src//./main.go"), 23);

        // Content, absolute checkout root, and FileId never influence bucket choice.
        let file_a = sample_file(0, "/checkout-one/src/main.go", "src/main.go", "package a\n");
        let file_b = sample_file(
            999,
            "/checkout-two/nested/src/main.go",
            "src/main.go",
            "package b\nfunc changed() {}\n",
        );
        assert_eq!(
            syntax_shard_bucket(&file_a.relative_path),
            syntax_shard_bucket(&file_b.relative_path)
        );

        // Covers all 32 buckets cleanly across a small deterministic path set.
        let mut seen = [false; SYNTAX_SHARD_COUNT];
        for index in 0..256 {
            let bucket = syntax_shard_bucket(&format!("pkg/file_{index:03}.go")) as usize;
            seen[bucket] = true;
        }
        assert!(seen.iter().all(|present| *present));
    }
}
