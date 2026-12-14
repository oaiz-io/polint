//! Object-safe cache contracts for language frontends.
//!
//! The composition root (`polint`) implements [`AnalysisCache`] for its disk cache.
//! Frontends (`polint-go`, `polint-ts`) depend only on this trait.

use crate::analysis_api::digest::Digest;
use crate::analysis_api::{DigestKind, SourceFile};
use crate::internal_core::{Diagnostic, Language};
use rayon::prelude::*;
use sha2::{Digest as _, Sha256};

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

/// Object-safe analysis cache used by language frontends.
pub trait AnalysisCache: Send + Sync {
    fn shares_syntax(&self) -> bool {
        false
    }

    fn read_file_json(&self, key: &FileCacheKeyParts) -> FileCacheReadOutcome;
    fn write_file_json(&self, key: &FileCacheKeyParts, bytes: &[u8]) -> Result<(), String>;

    fn open_file_cache_batch(&self) -> Box<dyn FileCacheBatch + '_> {
        Box::new(FallbackFileCacheBatch(self))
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
