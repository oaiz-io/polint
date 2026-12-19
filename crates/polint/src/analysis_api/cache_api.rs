//! Object-safe cache contracts for language frontends.
//!
//! The composition root (`polint`) implements [`AnalysisCache`] for its disk cache.
//! Frontends (`polint-go`, `polint-ts`) depend only on this trait.

use crate::analysis_api::digest::{CacheStats, Digest};
use crate::analysis_api::{
    CachedFileFacts, DigestKind, FactDatabase, ProviderRunResult, SourceFile,
};
use crate::internal_core::{Diagnostic, DiagnosticRange as TextRange, FileId, Language};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::borrow::Cow;
use std::collections::HashMap;

/// Number of deterministic path-based syntax cache shards per language.
pub(crate) const SYNTAX_SHARD_COUNT: usize = 32;

/// Versioned layout identifier for deterministic 32-way path sharding of syntax layers.
pub(crate) const SYNTAX_SHARD_LAYOUT: &str = "syntax-path-sha256-32-v1";

/// Explicit shard identity carried by sharded syntax layer keys.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) struct LayerShard {
    pub(crate) layout: String,
    pub(crate) bucket: u8,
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
    pub(crate) shard: Option<LayerShard>,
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
pub(crate) trait LayerCacheBatch: Send + Sync {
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

struct DisabledLayerCacheBatch;

impl LayerCacheBatch for DisabledLayerCacheBatch {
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
}

struct DisabledFileCacheBatch;

impl FileCacheBatch for DisabledFileCacheBatch {
    fn read_file(&self, _key: &FileCacheKeyParts) -> FileCacheReadOutcome {
        FileCacheReadOutcome {
            status: FileCacheReadStatus::Disabled,
            value: None,
        }
    }

    fn write_file(&self, _key: &FileCacheKeyParts, _bytes: &[u8]) -> Result<(), String> {
        Ok(())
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

    fn open_layer_cache_batch(&self) -> Box<dyn LayerCacheBatch + '_>;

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

    fn open_layer_cache_batch(&self) -> Box<dyn LayerCacheBatch + '_> {
        Box::new(DisabledLayerCacheBatch)
    }

    fn payload_digest_for_json_bytes(&self, payload: &[u8]) -> Result<Digest, String> {
        use crate::analysis_api::digest::DigestKind;
        Ok(Digest {
            kind: DigestKind::LayerOutput,
            value: crate::bin_codec::fast_hash_128_hex(b"PLB1-layer-cache-payload", payload),
        })
    }
}

impl CacheStats {
    pub(crate) fn merge(&mut self, delta: &Self) {
        self.hits += delta.hits;
        self.misses += delta.misses;
        self.recomputes += delta.recomputes;
        self.writes += delta.writes;
        self.bypasses_disabled += delta.bypasses_disabled;
        self.invalid_evicted_reads += delta.invalid_evicted_reads;
        self.verified_reuse += delta.verified_reuse;
        self.quarantines += delta.quarantines;
    }
}

pub(crate) struct SyntaxFileAnalysis {
    pub(crate) relative_path: String,
    pub(crate) content_hash: String,
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) facts: Option<CachedFileFacts>,
    pub(crate) output_digest: Option<Digest>,
}

#[derive(Clone, Debug)]
pub(crate) struct SyntaxLayerPayload {
    pub(crate) schema: String,
    pub(crate) shard: Option<LayerShard>,
    pub(crate) output_digest: Option<Digest>,
    pub(crate) files: Vec<SyntaxLayerFile>,
}

#[derive(Clone, Debug)]
pub(crate) struct SyntaxLayerFile {
    pub(crate) relative_path: String,
    pub(crate) content_hash: String,
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) facts: Option<CachedFileFacts>,
}

impl SyntaxLayerPayload {
    pub(crate) fn is_portable(&self, expected_parser_rule: &str) -> bool {
        self.files.iter().all(|file| {
            file.facts.is_some()
                && portable_parser_diagnostics(
                    expected_parser_rule,
                    &file.relative_path,
                    &file.diagnostics,
                )
        })
    }
}

#[derive(Serialize, Deserialize)]
struct SyntaxLayerHeader {
    schema: String,
    #[serde(default)]
    shard: Option<LayerShard>,
    #[serde(default)]
    output_digest: Option<Digest>,
}

#[derive(Serialize)]
struct WireSyntaxLayerFileRef<'a> {
    relative_path: &'a str,
    content_hash: &'a str,
    diagnostics_plb1: Option<Vec<u8>>,
    facts: Option<&'a CachedFileFacts>,
}

#[derive(Deserialize)]
struct WireSyntaxLayerFileOwned {
    relative_path: String,
    content_hash: String,
    diagnostics_plb1: Option<Vec<u8>>,
    facts: Option<CachedFileFacts>,
}

struct WireSyntaxChunk<'a>(&'a [SyntaxLayerFile]);

impl Serialize for WireSyntaxChunk<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for file in self.0 {
            let diagnostics_plb1 = if file.diagnostics.is_empty() {
                None
            } else {
                Some(
                    crate::bin_codec::to_vec(&file.diagnostics)
                        .map_err(serde::ser::Error::custom)?,
                )
            };
            seq.serialize_element(&WireSyntaxLayerFileRef {
                relative_path: &file.relative_path,
                content_hash: &file.content_hash,
                diagnostics_plb1,
                facts: file.facts.as_ref(),
            })?;
        }
        seq.end()
    }
}

pub(crate) fn encode_syntax_layer_payload(
    payload: &SyntaxLayerPayload,
) -> crate::bin_codec::Result<Vec<u8>> {
    let header = SyntaxLayerHeader {
        schema: payload.schema.clone(),
        shard: payload.shard.clone(),
        output_digest: payload.output_digest.clone(),
    };
    crate::bin_codec::encode_chunked_fast_with(&header, &payload.files, |chunk| {
        crate::bin_codec::fast_to_vec_with_capacity(
            &WireSyntaxChunk(chunk),
            chunk.len().saturating_mul(256),
        )
    })
}

pub(crate) fn decode_syntax_layer_payload(
    bytes: &[u8],
) -> crate::bin_codec::Result<SyntaxLayerPayload> {
    let (header, files) = crate::bin_codec::decode_chunked_fast_with::<
        SyntaxLayerHeader,
        SyntaxLayerFile,
        _,
    >(bytes, |chunk_bytes| {
        let raw: Vec<WireSyntaxLayerFileOwned> = crate::bin_codec::fast_from_slice(chunk_bytes)?;
        raw.into_iter()
            .map(|file| {
                let diagnostics = match file.diagnostics_plb1 {
                    None => Vec::new(),
                    Some(diag_bytes) => crate::bin_codec::from_slice(&diag_bytes)?,
                };
                Ok(SyntaxLayerFile {
                    relative_path: file.relative_path,
                    content_hash: file.content_hash,
                    diagnostics,
                    facts: file.facts,
                })
            })
            .collect()
    })?;
    Ok(SyntaxLayerPayload {
        schema: header.schema,
        shard: header.shard,
        output_digest: header.output_digest,
        files,
    })
}

pub(crate) fn syntax_shard_output_digest(
    domain: &'static str,
    schema: &str,
    bucket: u8,
    file_digests: &[Digest],
) -> Digest {
    let mut digest = Digest::builder(DigestKind::ProviderOutput, domain);
    digest.field("schema", schema);
    digest.field("layout", SYNTAX_SHARD_LAYOUT);
    digest.u64_field("bucket", u64::from(bucket));
    digest.u64_field("file-count", file_digests.len() as u64);
    for file_digest in file_digests {
        digest.field("file", &file_digest.to_string());
    }
    digest.finish()
}

pub(crate) fn syntax_provider_output_digest(
    domain: &'static str,
    schema: &str,
    shard_digests: &[(u8, Digest)],
) -> Digest {
    let mut digest = Digest::builder(DigestKind::ProviderOutput, domain);
    digest.field("schema", schema);
    digest.field("layout", SYNTAX_SHARD_LAYOUT);
    digest.u64_field("shard-count", shard_digests.len() as u64);
    for (bucket, shard_digest) in shard_digests {
        digest.u64_field("bucket", u64::from(*bucket));
        digest.field("shard", &shard_digest.to_string());
    }
    digest.finish()
}

/// Accepts a cached shard payload when it describes the exact `expected_shard`
/// and `files` in canonical order, and its embedded native output digest matches
/// the layer manifest.
///
/// The cache verifies the digest of the complete blob before calling this
/// validator, so the embedded identity is already covered by the payload's
/// integrity check. This avoids reserializing every fact on warm reads.
pub(crate) fn validate_syntax_layer_payload(
    payload: &SyntaxLayerPayload,
    digests: LayerCacheEntryDigests<'_>,
    schema: &str,
    expected_shard: &LayerShard,
    files: &[&SourceFile],
) -> bool {
    if payload.schema != schema
        || payload.shard.as_ref() != Some(expected_shard)
        || !expected_shard.is_valid()
        || payload.files.len() != files.len()
        || digests.payload.is_none()
        || payload
            .output_digest
            .as_ref()
            .is_none_or(|expected| digests.output != Some(expected))
    {
        return false;
    }
    if payload
        .files
        .iter()
        .any(|file| !is_portable_relative_path(&file.relative_path))
        || payload
            .files
            .windows(2)
            .any(|pair| pair[0].relative_path >= pair[1].relative_path)
    {
        return false;
    }
    if files
        .windows(2)
        .all(|pair| pair[0].relative_path < pair[1].relative_path)
    {
        return payload
            .files
            .iter()
            .zip(files.iter())
            .all(|(actual, expected)| {
                actual.relative_path == expected.relative_path
                    && actual.content_hash == expected.content_hash
            });
    }
    let mut expected = files
        .iter()
        .map(|file| (file.relative_path.as_str(), file.content_hash.as_str()))
        .collect::<Vec<_>>();
    expected.sort();
    if expected.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return false;
    }
    payload
        .files
        .iter()
        .zip(expected.iter())
        .all(|(actual, (path, hash))| actual.relative_path == *path && actual.content_hash == *hash)
}

pub(crate) trait SyntaxShardDriver: Sync {
    fn parser_rule_id(&self) -> &'static str;
    fn layer_label(&self) -> &'static str;
    fn layer_schema(&self) -> &'static str;
    fn shard_digest_domain(&self) -> &'static str;
    fn provider_digest_domain(&self) -> &'static str;

    fn layer_key(
        &self,
        files: &[&SourceFile],
        shard: LayerShard,
        shared: bool,
        parallel: bool,
    ) -> LayerCacheKeyParts;

    fn analyze_file(
        &self,
        file: &SourceFile,
        batch: &dyn FileCacheBatch,
        precomputed_shared_hash: Option<&str>,
    ) -> SyntaxFileAnalysis;
}

pub(crate) fn parse_syntax_shard_payload_with_batch<D: SyntaxShardDriver>(
    driver: &D,
    files: &[&SourceFile],
    shard: LayerShard,
    batch: &dyn FileCacheBatch,
    shared_source_digests: Option<&[Digest]>,
    parallel: bool,
) -> SyntaxLayerPayload {
    let mut results = parse_syntax_files(driver, files, batch, shared_source_digests, parallel);
    if !results
        .windows(2)
        .all(|pair| pair[0].relative_path <= pair[1].relative_path)
    {
        results.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    }

    let bucket = shard.bucket;
    let output_digest = results
        .iter()
        .map(|result| result.output_digest.clone())
        .collect::<Option<Vec<_>>>()
        .map(|file_digests| {
            syntax_shard_output_digest(
                driver.shard_digest_domain(),
                driver.layer_schema(),
                bucket,
                &file_digests,
            )
        });

    SyntaxLayerPayload {
        schema: driver.layer_schema().to_string(),
        shard: Some(shard),
        output_digest,
        files: results
            .into_iter()
            .map(|result| SyntaxLayerFile {
                relative_path: result.relative_path,
                content_hash: result.content_hash,
                diagnostics: result.diagnostics,
                facts: result.facts,
            })
            .collect(),
    }
}

fn parse_syntax_files<D: SyntaxShardDriver>(
    driver: &D,
    files: &[&SourceFile],
    batch: &dyn FileCacheBatch,
    shared_source_digests: Option<&[Digest]>,
    parallel: bool,
) -> Vec<SyntaxFileAnalysis> {
    let shared_hash_at = |index: usize| {
        shared_source_digests
            .and_then(|digests| digests.get(index))
            .map(|digest| digest.value.as_str())
    };
    if parallel && files.len() > 1 && !SourceFile::small_batch(files) {
        files
            .par_iter()
            .enumerate()
            .map(|(index, file)| driver.analyze_file(file, batch, shared_hash_at(index)))
            .collect()
    } else {
        files
            .iter()
            .enumerate()
            .map(|(index, file)| driver.analyze_file(file, batch, shared_hash_at(index)))
            .collect()
    }
}

fn parse_syntax_files_for_uncached_restore<D: SyntaxShardDriver>(
    driver: &D,
    files: &[&SourceFile],
    batch: &dyn FileCacheBatch,
    parallel: bool,
    restore_mask: crate::analysis_plan::SyntaxRestoreMask,
) -> Vec<SyntaxFileAnalysis> {
    let analyze = |file: &&SourceFile| {
        let mut parsed = driver.analyze_file(file, batch, None);
        if !restore_mask.is_all()
            && let Some(facts) = parsed.facts.as_mut()
        {
            restore_mask.project_cached_file_facts(facts);
        }
        parsed
    };
    if parallel && files.len() > 1 && !SourceFile::small_batch(files) {
        files.par_iter().map(analyze).collect()
    } else {
        files.iter().map(analyze).collect()
    }
}

fn project_syntax_layer_files(
    files: &mut [SyntaxLayerFile],
    mask: crate::analysis_plan::SyntaxRestoreMask,
) {
    if mask.is_all() {
        return;
    }
    for file in files {
        if let Some(facts) = file.facts.as_mut() {
            mask.project_cached_file_facts(facts);
        }
    }
}

pub(crate) fn write_syntax_layer_payload_to_batch<D: SyntaxShardDriver>(
    driver: &D,
    layer_batch: &dyn LayerCacheBatch,
    cache: &dyn AnalysisCache,
    layer_key: &LayerCacheKeyParts,
    payload: &SyntaxLayerPayload,
    stats: &mut CacheStats,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<Digest> {
    let output_digest = payload.output_digest.clone()?;
    if cache.shares_syntax() && !payload.is_portable(driver.parser_rule_id()) {
        return Some(output_digest);
    }
    let layer_label = driver.layer_label();
    let payload_bytes = match encode_syntax_layer_payload(payload) {
        Ok(bytes) => bytes,
        Err(error) => {
            diagnostics.push(cache_write_diagnostic(layer_label, error.to_string()));
            return None;
        }
    };
    let payload_digest = if cache.shares_syntax() {
        Digest::absent(DigestKind::LayerOutput, "shared_syntax_checksummed")
    } else {
        match cache.payload_digest_for_json_bytes(&payload_bytes) {
            Ok(digest) => digest,
            Err(error) => {
                diagnostics.push(cache_write_diagnostic(layer_label, error));
                return None;
            }
        }
    };
    match layer_batch.write_layer_json(
        layer_key,
        &output_digest,
        &payload_digest,
        LayerCachePrecision::Syntax,
        "native_trusted",
        &payload_bytes,
    ) {
        Ok(LayerCacheWriteStatus::Written) => {
            stats.record_write();
            Some(output_digest)
        }
        Ok(LayerCacheWriteStatus::BypassedDisabled) => {
            stats.record_disabled_bypass();
            Some(output_digest)
        }
        Err(error) => {
            diagnostics.push(cache_write_diagnostic(layer_label, error));
            None
        }
    }
}

fn cache_write_diagnostic(path: &str, error: String) -> Diagnostic {
    Diagnostic::warning(
        "internal/cache",
        path,
        TextRange::point(1, 1),
        format!("cache write failed: {error}"),
    )
}

/// Executes a syntax language provider across up to 32 deterministic path-based
/// shards, restoring all facts once into `db` in global canonical file order.
pub(crate) fn run_sharded_syntax_provider<'src, D: SyntaxShardDriver>(
    driver: &D,
    db: &mut dyn FactDatabase,
    files: &[&'src SourceFile],
    cache: &dyn AnalysisCache,
    parallel: bool,
) -> ProviderRunResult {
    let mut cache_stats = CacheStats::default();
    if files.is_empty() {
        return ProviderRunResult {
            counts: Default::default(),
            diagnostics: Vec::new(),
            cache_stats,
            output_digest: None,
            execution: Default::default(),
        };
    }

    let mut canonical_files: Vec<&'src SourceFile> = files.to_vec();
    if !canonical_files
        .windows(2)
        .all(|pair| pair[0].relative_path <= pair[1].relative_path)
    {
        canonical_files.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    }

    let mut buckets: [Vec<(usize, &'src SourceFile)>; SYNTAX_SHARD_COUNT] =
        std::array::from_fn(|_| Vec::new());
    for (slot, &file) in canonical_files.iter().enumerate() {
        let bucket = syntax_shard_bucket(&file.relative_path) as usize;
        buckets[bucket].push((slot, file));
    }
    let populated_buckets: Vec<(u8, Vec<(usize, &'src SourceFile)>)> = buckets
        .into_iter()
        .enumerate()
        .filter_map(|(bucket, entries)| (!entries.is_empty()).then_some((bucket as u8, entries)))
        .collect();

    let restore_mask = db
        .as_any()
        .downcast_ref::<crate::core::AnalysisDb>()
        .map_or(
            crate::analysis_plan::SyntaxRestoreMask::ALL,
            crate::core::AnalysisDb::syntax_restore_mask,
        );

    if !cache.is_enabled() {
        cache_stats.record_disabled_bypass();
        cache_stats.record_recompute();
        let file_batch = cache.open_file_cache_batch();
        let results = parse_syntax_files_for_uncached_restore(
            driver,
            &canonical_files,
            file_batch.as_ref(),
            parallel,
            restore_mask,
        );
        let mut slot_digests = Vec::with_capacity(results.len());
        let mut slots = Vec::with_capacity(results.len());
        for result in results {
            slot_digests.push(result.output_digest);
            slots.push(SyntaxLayerFile {
                relative_path: result.relative_path,
                content_hash: result.content_hash,
                diagnostics: result.diagnostics,
                facts: result.facts,
            });
        }
        let shard_digests = populated_buckets
            .iter()
            .map(|(bucket, entries)| {
                let file_digests = entries
                    .iter()
                    .map(|(slot, _)| slot_digests[*slot].clone())
                    .collect::<Option<Vec<_>>>()?;
                Some((
                    *bucket,
                    syntax_shard_output_digest(
                        driver.shard_digest_domain(),
                        driver.layer_schema(),
                        *bucket,
                        &file_digests,
                    ),
                ))
            })
            .collect::<Option<Vec<_>>>();
        let output_digest = shard_digests.map(|digests| {
            syntax_provider_output_digest(
                driver.provider_digest_domain(),
                driver.layer_schema(),
                &digests,
            )
        });
        return ProviderRunResult {
            counts: Default::default(),
            diagnostics: restore_syntax_slots(db, &canonical_files, slots, restore_mask),
            cache_stats,
            output_digest,
            execution: Default::default(),
        };
    }

    let shares_syntax = cache.shares_syntax();
    let layer_batch = cache.open_layer_cache_batch();
    let shard_count = populated_buckets.len();
    let inner_key_parallel = parallel && shard_count == 1;

    enum ShardRead<'a> {
        Hit {
            bucket: u8,
            entries: Vec<(usize, &'a SourceFile)>,
            payload: SyntaxLayerPayload,
            output_digest: Option<Digest>,
        },
        Miss {
            bucket: u8,
            entries: Vec<(usize, &'a SourceFile)>,
            status: LayerCacheReadStatus,
            layer_key: Option<LayerCacheKeyParts>,
        },
    }

    let read_bucket = |(bucket, entries): (u8, Vec<(usize, &'src SourceFile)>)| -> ShardRead<'src> {
        let has_duplicate_paths = entries
            .windows(2)
            .any(|pair| pair[0].1.relative_path == pair[1].1.relative_path);
        let has_nonportable_paths = entries
            .iter()
            .any(|(_, file)| !is_portable_relative_path(&file.relative_path));
        if has_duplicate_paths || has_nonportable_paths {
            return ShardRead::Miss {
                bucket,
                entries,
                status: LayerCacheReadStatus::Miss,
                layer_key: None,
            };
        }

        let bucket_files: Vec<&SourceFile> = entries.iter().map(|(_, file)| *file).collect();
        let shard = LayerShard::syntax(bucket);
        let layer_key = driver.layer_key(
            &bucket_files,
            shard.clone(),
            shares_syntax,
            inner_key_parallel,
        );
        // The validator parses the blob to check it; keep that payload so a hit does
        // not deserialize the same bytes a second time.
        let mut validated_payload: Option<SyntaxLayerPayload> = None;
        let read = {
            let mut validate = |bytes: &[u8], digests: LayerCacheEntryDigests<'_>| -> bool {
                let Ok(payload) = decode_syntax_layer_payload(bytes) else {
                    return false;
                };
                if !validate_syntax_layer_payload(
                    &payload,
                    digests,
                    driver.layer_schema(),
                    &shard,
                    &bucket_files,
                ) {
                    return false;
                }
                if shares_syntax && !payload.is_portable(driver.parser_rule_id()) {
                    return false;
                }
                validated_payload = Some(payload);
                true
            };
            layer_batch.read_layer_json(&layer_key, &mut validate)
        };
        let LayerCacheReadOutcome {
            status,
            output_digest,
            payload_digest: _,
            value,
        } = read;
        drop(value);
        if status == LayerCacheReadStatus::Hit
            && let Some(mut payload) = validated_payload.take()
        {
            // Complete payload decoding, digest verification, membership checks,
            // and portability checks have already succeeded; drop unreachable
            // syntax rows before keeping this shard in memory.
            project_syntax_layer_files(&mut payload.files, restore_mask);
            ShardRead::Hit {
                bucket,
                entries,
                payload,
                output_digest,
            }
        } else {
            ShardRead::Miss {
                bucket,
                entries,
                status,
                layer_key: Some(layer_key),
            }
        }
    };

    let read_results: Vec<ShardRead<'src>> = if parallel && shard_count > 1 {
        populated_buckets.into_par_iter().map(read_bucket).collect()
    } else {
        populated_buckets.into_iter().map(read_bucket).collect()
    };

    let all_bypassed_disabled = read_results.iter().all(|result| {
        matches!(
            result,
            ShardRead::Miss {
                status: LayerCacheReadStatus::BypassedDisabled,
                ..
            }
        )
    });
    let missed_count = read_results
        .iter()
        .filter(|result| matches!(result, ShardRead::Miss { .. }))
        .count();

    struct ShardResult {
        bucket: u8,
        stats: CacheStats,
        output_digest: Option<Digest>,
        files: Vec<(usize, SyntaxLayerFile)>,
        write_diagnostics: Vec<Diagnostic>,
    }

    let hit_to_result = |bucket: u8,
                         entries: Vec<(usize, &'src SourceFile)>,
                         payload: SyntaxLayerPayload,
                         output_digest: Option<Digest>|
     -> ShardResult {
        let mut stats = CacheStats::default();
        stats.record_hit();
        stats.record_verified_reuse();
        let files = entries
            .into_iter()
            .zip(payload.files)
            .map(|((slot, _), file)| (slot, file))
            .collect();
        ShardResult {
            bucket,
            stats,
            output_digest,
            files,
            write_diagnostics: Vec::new(),
        }
    };

    let shard_results: Vec<ShardResult> = if missed_count == 0 {
        read_results
            .into_iter()
            .filter_map(|read| match read {
                ShardRead::Hit {
                    bucket,
                    entries,
                    payload,
                    output_digest,
                } => Some(hit_to_result(bucket, entries, payload, output_digest)),
                ShardRead::Miss { .. } => None,
            })
            .collect()
    } else {
        let file_batch = cache.open_file_cache_batch();
        let finish_bucket = |read: ShardRead<'src>| -> ShardResult {
            match read {
                ShardRead::Hit {
                    bucket,
                    entries,
                    payload,
                    output_digest,
                } => hit_to_result(bucket, entries, payload, output_digest),
                ShardRead::Miss {
                    bucket,
                    entries,
                    status,
                    layer_key,
                } => {
                    let mut stats = CacheStats::default();
                    let bucket_files: Vec<&SourceFile> =
                        entries.iter().map(|(_, file)| *file).collect();
                    let shared_source_digests = layer_key.as_ref().and_then(|key| {
                        key.shared_source_digests(shares_syntax, bucket_files.len())
                    });
                    let shard = LayerShard::syntax(bucket);
                    let mut payload = parse_syntax_shard_payload_with_batch(
                        driver,
                        &bucket_files,
                        shard,
                        file_batch.as_ref(),
                        shared_source_digests,
                        parallel,
                    );
                    let mut write_diagnostics = Vec::new();
                    let output_digest = if status == LayerCacheReadStatus::BypassedDisabled {
                        if !all_bypassed_disabled {
                            stats.record_disabled_bypass();
                            stats.record_recompute();
                        }
                        payload.output_digest.clone()
                    } else {
                        if status == LayerCacheReadStatus::Miss {
                            stats.record_miss();
                        } else {
                            stats.record_invalid_evicted_read();
                        }
                        stats.record_recompute();
                        if let Some(layer_key) = &layer_key {
                            write_syntax_layer_payload_to_batch(
                                driver,
                                layer_batch.as_ref(),
                                cache,
                                layer_key,
                                &payload,
                                &mut stats,
                                &mut write_diagnostics,
                            )
                        } else {
                            payload.output_digest.clone()
                        }
                    };
                    // Full parsing, digesting, and cache persistence finished
                    // above; drop unreachable rows before holding this shard.
                    project_syntax_layer_files(&mut payload.files, restore_mask);
                    let files = entries
                        .into_iter()
                        .zip(payload.files)
                        .map(|((slot, _), file)| (slot, file))
                        .collect();
                    ShardResult {
                        bucket,
                        stats,
                        output_digest,
                        files,
                        write_diagnostics,
                    }
                }
            }
        };

        if parallel && missed_count > 1 {
            read_results.into_par_iter().map(finish_bucket).collect()
        } else {
            read_results.into_iter().map(finish_bucket).collect()
        }
    };
    layer_batch.finish();

    if all_bypassed_disabled {
        cache_stats.record_disabled_bypass();
        cache_stats.record_recompute();
    }

    let mut slots: Vec<Option<SyntaxLayerFile>> = vec![None; canonical_files.len()];
    let mut shard_digests: Option<Vec<(u8, Digest)>> =
        Some(Vec::with_capacity(shard_results.len()));
    let mut write_diagnostics = Vec::new();
    for result in shard_results {
        cache_stats.merge(&result.stats);
        match (&mut shard_digests, result.output_digest) {
            (Some(digests), Some(digest)) => digests.push((result.bucket, digest)),
            _ => shard_digests = None,
        }
        write_diagnostics.extend(result.write_diagnostics);
        for (slot, file) in result.files {
            if slot < slots.len()
                && file.relative_path == canonical_files[slot].relative_path
                && slots[slot].is_none()
            {
                slots[slot] = Some(file);
            }
        }
    }

    // Recompute any slot that was left unfilled so release builds never drop facts.
    let mut recovered_slot = false;
    let resolved_slots: Vec<SyntaxLayerFile> = slots
        .into_iter()
        .enumerate()
        .map(|(slot, entry)| match entry {
            Some(file) => file,
            None => {
                recovered_slot = true;
                let mut parsed =
                    driver.analyze_file(canonical_files[slot], &DisabledFileCacheBatch, None);
                if !restore_mask.is_all()
                    && let Some(facts) = parsed.facts.as_mut()
                {
                    restore_mask.project_cached_file_facts(facts);
                }
                SyntaxLayerFile {
                    relative_path: parsed.relative_path,
                    content_hash: parsed.content_hash,
                    diagnostics: parsed.diagnostics,
                    facts: parsed.facts,
                }
            }
        })
        .collect();
    if recovered_slot {
        shard_digests = None;
    }

    let output_digest = shard_digests.map(|digests| {
        syntax_provider_output_digest(
            driver.provider_digest_domain(),
            driver.layer_schema(),
            &digests,
        )
    });
    let mut diagnostics = restore_syntax_slots(db, &canonical_files, resolved_slots, restore_mask);
    diagnostics.extend(write_diagnostics);
    ProviderRunResult {
        counts: Default::default(),
        diagnostics,
        cache_stats,
        output_digest,
        execution: Default::default(),
    }
}

fn restore_syntax_slots(
    db: &mut dyn FactDatabase,
    canonical_files: &[&SourceFile],
    slots: Vec<SyntaxLayerFile>,
    restore_mask: crate::analysis_plan::SyntaxRestoreMask,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    let mut path_to_id: Option<HashMap<String, FileId>> = None;
    let mut batch = Vec::with_capacity(slots.len());
    for (slot, layer_file) in slots.into_iter().enumerate() {
        let target = canonical_files[slot];
        let file_id = if db
            .file(target.id)
            .is_some_and(|source| source.relative_path == target.relative_path)
        {
            Some(target.id)
        } else {
            let index = path_to_id.get_or_insert_with(|| {
                db.files()
                    .iter()
                    .map(|source| (source.relative_path.clone(), source.id))
                    .collect()
            });
            index.get(&target.relative_path).copied()
        };
        let Some(file_id) = file_id else {
            continue;
        };
        if let Some(facts) = layer_file.facts {
            batch.push((file_id, facts));
        }
        diagnostics.extend(layer_file.diagnostics);
    }
    if let Some(analysis_db) = db.as_any_mut().downcast_mut::<crate::core::AnalysisDb>() {
        analysis_db.restore_syntax_facts_batch(batch, restore_mask);
    } else {
        for (file_id, facts) in batch {
            db.restore_file_facts(file_id, facts);
        }
    }
    diagnostics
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
