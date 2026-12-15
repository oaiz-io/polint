use crate::analysis_api::{
    AnalysisCache, BranchObligation, CacheStats, CachedFileFacts, Digest, DigestKind,
    DisabledAnalysisCache, FactDatabase, FileCacheBatch, FileCacheKeyParts, FileCacheReadStatus,
    FunctionFact, GO_PARSER_BACKEND, GO_PARSER_GRAMMAR, GoTypeDeclFact, GoTypeDeclKind, ImportFact,
    LayerCacheEntryDigests, LayerCacheKeyParts, LayerCacheKind, LayerCachePrecision,
    LayerCacheReadStatus, LayerCacheWriteStatus, PackageFact, ProviderRunResult, SourceFile,
    StringLiteralFact, TestFact,
};
use crate::internal_core::{
    BranchId, Diagnostic, DiagnosticRange as TextRange, FileId, FunctionId, Language, Span,
    fingerprint,
};
use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use tree_sitter::{Node, Parser};

use crate::go::local_db::LocalFactDb;

/// Names the layout of this cache's entries. They are stored in the positional
/// binary format, which carries no field names: any change to the cached
/// Go fact types (a field added, removed or reordered) changes this name,
/// or an old entry decodes into the wrong fields.
const GO_CACHE_SCHEMA: &str = "go-facts-v3";
const GO_PROVIDER_ID: &str = "polint.go.syntax";
const GO_SYNTAX_LAYER_SCHEMA: &str = "go-syntax-layer-v2";
const GO_SYNTAX_CONFIG_ABSENT: &str = "go_syntax_config_absent";
const GO_SYNTAX_RULE_ABSENT: &str = "go_syntax_rule_absent";
const GO_SYNTAX_PLAN_ABSENT: &str = "go_syntax_plan_absent";

thread_local! {
    static GO_PARSER: RefCell<Option<Parser>> = const { RefCell::new(None) };
}

/// Convenience wrapper used by Go-adapter unit tests (no cache, sequential).
#[cfg(test)]
pub(crate) fn analyze(db: &mut dyn FactDatabase) -> Vec<Diagnostic> {
    let cache = DisabledAnalysisCache;
    analyze_with_options(db, &cache, "", "", false)
}

/// Sequential, cache-aware analysis used by Go-adapter unit tests only.
#[cfg(test)]
pub(crate) fn analyze_with_cache(
    db: &mut dyn FactDatabase,
    cache: &dyn AnalysisCache,
    config_hash: &str,
    rule_hash: &str,
) -> Vec<Diagnostic> {
    analyze_with_options(db, cache, config_hash, rule_hash, false)
}

/// Used by `polint::_bench::go` / `polint-bench`.
#[allow(dead_code, unreachable_pub)]
pub fn analyze_with_options(
    db: &mut dyn FactDatabase,
    cache: &dyn AnalysisCache,
    config_hash: &str,
    rule_hash: &str,
    parallel: bool,
) -> Vec<Diagnostic> {
    analyze_with_plan_options(db, cache, config_hash, rule_hash, "", parallel)
}

pub(crate) fn analyze_with_plan_options(
    db: &mut dyn FactDatabase,
    cache: &dyn AnalysisCache,
    config_hash: &str,
    rule_hash: &str,
    plan_digest: &str,
    parallel: bool,
) -> Vec<Diagnostic> {
    analyze_with_plan_options_and_cache_stats(
        db,
        cache,
        config_hash,
        rule_hash,
        plan_digest,
        parallel,
    )
    .diagnostics
}

pub(crate) fn analyze_with_plan_options_and_cache_stats(
    db: &mut dyn FactDatabase,
    cache: &dyn AnalysisCache,
    config_hash: &str,
    rule_hash: &str,
    plan_digest: &str,
    parallel: bool,
) -> ProviderRunResult {
    let owned: Vec<SourceFile> = db
        .files()
        .iter()
        .filter(|file| file.language == Language::Go)
        .cloned()
        .collect();
    let files: Vec<&SourceFile> = owned.iter().collect();
    analyze_files_with_plan_options_and_cache_stats(
        db,
        &files,
        cache,
        config_hash,
        rule_hash,
        plan_digest,
        parallel,
    )
}

pub(crate) fn analyze_files_with_plan_options_and_cache_stats(
    db: &mut dyn FactDatabase,
    files: &[&SourceFile],
    cache: &dyn AnalysisCache,
    _config_hash: &str,
    _rule_hash: &str,
    _plan_digest: &str,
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

    let shares_syntax = cache.shares_syntax();
    let layer_key = go_syntax_layer_key(files, shares_syntax, parallel);
    // The validator parses the blob to check it; keep that payload so a hit does
    // not deserialize the same bytes a second time.
    let mut validated_payload: Option<SyntaxLayerPayload> = None;
    let read = {
        let mut validate = |bytes: &[u8], digests: LayerCacheEntryDigests<'_>| -> bool {
            let Ok(payload) = decode_syntax_layer_payload(bytes) else {
                return false;
            };
            if !validate_syntax_layer_payload(&payload, digests, GO_SYNTAX_LAYER_SCHEMA, files) {
                return false;
            }
            if shares_syntax && !payload.is_portable() {
                return false;
            }
            validated_payload = Some(payload);
            true
        };
        cache.read_layer_json(&layer_key, &mut validate)
    };

    match read.status {
        LayerCacheReadStatus::Hit => {
            cache_stats.record_hit();
            cache_stats.record_verified_reuse();
            let payload = validated_payload
                .take()
                .expect("layer cache hit ran the validator, which keeps the parsed payload");
            ProviderRunResult {
                counts: Default::default(),
                diagnostics: restore_syntax_layer_payload(db, payload),
                cache_stats,
                output_digest: read.output_digest,
                execution: Default::default(),
            }
        }
        LayerCacheReadStatus::BypassedDisabled => {
            cache_stats.record_disabled_bypass();
            cache_stats.record_recompute();
            let shared_source_digests = layer_key.shared_source_digests(shares_syntax, files.len());
            let payload =
                parse_go_syntax_layer_payload(files, cache, shared_source_digests, parallel);
            let output_digest = payload.output_digest.clone();
            ProviderRunResult {
                counts: Default::default(),
                diagnostics: restore_syntax_layer_payload(db, payload),
                cache_stats,
                output_digest,
                execution: Default::default(),
            }
        }
        LayerCacheReadStatus::Miss | LayerCacheReadStatus::InvalidEvicted => {
            if read.status == LayerCacheReadStatus::Miss {
                cache_stats.record_miss();
            } else {
                cache_stats.record_invalid_evicted_read();
            }
            cache_stats.record_recompute();
            let shared_source_digests = layer_key.shared_source_digests(shares_syntax, files.len());
            let payload =
                parse_go_syntax_layer_payload(files, cache, shared_source_digests, parallel);
            let mut write_diagnostics = Vec::new();
            let output_digest = write_syntax_layer_payload(
                cache,
                &layer_key,
                &payload,
                &mut cache_stats,
                &mut write_diagnostics,
            );
            let mut diagnostics = restore_syntax_layer_payload(db, payload);
            diagnostics.extend(write_diagnostics);
            ProviderRunResult {
                counts: Default::default(),
                diagnostics,
                cache_stats,
                output_digest,
                execution: Default::default(),
            }
        }
    }
}

struct GoFileAnalysis {
    relative_path: String,
    content_hash: String,
    diagnostics: Vec<Diagnostic>,
    facts: Option<crate::analysis_api::CachedFileFacts>,
    output_digest: Option<Digest>,
}

#[derive(Clone, Debug)]
struct SyntaxLayerPayload {
    schema: String,
    output_digest: Option<Digest>,
    files: Vec<SyntaxLayerFile>,
}

#[derive(Clone, Debug)]
struct SyntaxLayerFile {
    relative_path: String,
    content_hash: String,
    diagnostics: Vec<Diagnostic>,
    facts: Option<crate::analysis_api::CachedFileFacts>,
}

#[derive(Serialize, Deserialize)]
struct SyntaxLayerHeader {
    schema: String,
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

fn encode_syntax_layer_payload(payload: &SyntaxLayerPayload) -> crate::bin_codec::Result<Vec<u8>> {
    let header = SyntaxLayerHeader {
        schema: payload.schema.clone(),
        output_digest: payload.output_digest.clone(),
    };
    crate::bin_codec::encode_chunked_fast_with(&header, &payload.files, |chunk| {
        crate::bin_codec::fast_to_vec_with_capacity(
            &WireSyntaxChunk(chunk),
            chunk.len().saturating_mul(256),
        )
    })
}

fn decode_syntax_layer_payload(bytes: &[u8]) -> crate::bin_codec::Result<SyntaxLayerPayload> {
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
        output_digest: header.output_digest,
        files,
    })
}

/// Builds the cache key for the pure Go syntax layer.
///
/// Go syntax extraction consumes only source bytes, relative path, language,
/// schema, and parser/grammar identity. Unrelated repository config, rule, and
/// plan digests stay on downstream layers instead; any future parser-affecting
/// setting must enter this key.
fn go_syntax_layer_key(files: &[&SourceFile], shared: bool, parallel: bool) -> LayerCacheKeyParts {
    LayerCacheKeyParts {
        layer_kind: LayerCacheKind::GoSyntax,
        provider_id: GO_PROVIDER_ID.to_string(),
        provider_version: env!("CARGO_PKG_VERSION").to_string(),
        schema_version: GO_CACHE_SCHEMA.to_string(),
        parameter_digest: parser_parameter_digest(files),
        lifecycle_digest: Digest::absent(DigestKind::GoLifecycle, "go_syntax_lifecycle_absent"),
        config_digest: Digest::absent(DigestKind::Config, GO_SYNTAX_CONFIG_ABSENT),
        toolchain_digest: go_parser_toolchain_digest(GO_PARSER_BACKEND, GO_PARSER_GRAMMAR),
        input_digests: LayerCacheKeyParts::source_inputs(files, shared, parallel),
    }
}

/// Identity of the toolchain that produced a Go syntax layer: this engine plus
/// the parser it links. Facts are only reusable when both still match, so both
/// belong in the key rather than the engine version alone.
fn go_parser_toolchain_digest(backend: &str, grammar: &str) -> Digest {
    Digest::from_parts(
        DigestKind::ToolInvocation,
        "go_syntax_parser_toolchain",
        &[env!("CARGO_PKG_VERSION"), backend, grammar],
    )
}

/// Parser identity carried by every per-file Go cache entry, for the same reason
/// the layer key carries it.
fn go_parser_identity() -> String {
    format!("{GO_PARSER_BACKEND}+{GO_PARSER_GRAMMAR}")
}

/// Builds the per-file cache key for pure Go syntax facts.
///
/// Config, rule, and plan slots use fixed syntax-only sentinels because Go
/// syntax parsing does not read those inputs; any future parser-affecting
/// setting must enter this key as well as [`go_syntax_layer_key`].
fn go_file_cache_key(file: &SourceFile) -> FileCacheKeyParts {
    FileCacheKeyParts {
        relative_path: file.relative_path.clone(),
        content_hash: file.content_hash.clone(),
        config_hash: GO_SYNTAX_CONFIG_ABSENT.to_string(),
        rule_hash: GO_SYNTAX_RULE_ABSENT.to_string(),
        plan_hash: GO_SYNTAX_PLAN_ABSENT.to_string(),
        schema: GO_CACHE_SCHEMA.to_string(),
        parser_identity: go_parser_identity(),
    }
}

fn parser_parameter_digest(files: &[&SourceFile]) -> Digest {
    let mut parts = files
        .iter()
        .map(|file| format!("{}={:?}", file.relative_path, file.language))
        .collect::<Vec<_>>();
    parts.sort();
    let refs = parts.iter().map(String::as_str).collect::<Vec<_>>();
    Digest::from_parts(
        DigestKind::ProviderParameters,
        "go_parser_parameters",
        &refs,
    )
}

/// Accepts a cached payload when it describes exactly `files` and its embedded
/// native output digest matches the layer manifest.
///
/// The cache verifies the digest of the complete blob before calling this
/// validator, so the embedded identity is already covered by the payload's
/// integrity check. This avoids reserializing every fact on warm reads.
fn validate_syntax_layer_payload(
    payload: &SyntaxLayerPayload,
    digests: LayerCacheEntryDigests<'_>,
    schema: &str,
    files: &[&SourceFile],
) -> bool {
    if payload.schema != schema || payload.files.len() != files.len() {
        return false;
    }
    let mut expected = files
        .iter()
        .map(|file| (file.relative_path.as_str(), file.content_hash.as_str()))
        .collect::<Vec<_>>();
    expected.sort();
    let actual = payload
        .files
        .iter()
        .map(|file| (file.relative_path.as_str(), file.content_hash.as_str()))
        .collect::<Vec<_>>();
    actual == expected
        && digests.payload.is_some()
        && payload
            .output_digest
            .as_ref()
            .is_some_and(|expected| digests.output == Some(expected))
}

fn parse_go_syntax_layer_payload(
    files: &[&SourceFile],
    cache: &dyn AnalysisCache,
    shared_source_digests: Option<&[Digest]>,
    parallel: bool,
) -> SyntaxLayerPayload {
    let batch = cache.open_file_cache_batch();
    let shared_hash_at = |index: usize| {
        shared_source_digests
            .and_then(|digests| digests.get(index))
            .map(|digest| digest.value.as_str())
    };
    let mut results = if parallel {
        files
            .par_iter()
            .enumerate()
            .map(|(index, file)| {
                analyze_go_source_file(file, batch.as_ref(), shared_hash_at(index))
            })
            .collect::<Vec<_>>()
    } else {
        files
            .iter()
            .enumerate()
            .map(|(index, file)| {
                analyze_go_source_file(file, batch.as_ref(), shared_hash_at(index))
            })
            .collect::<Vec<_>>()
    };
    results.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));

    let output_digest = results
        .iter()
        .map(|result| result.output_digest.clone())
        .collect::<Option<Vec<_>>>()
        .map(|file_digests| go_syntax_output_digest(&file_digests));

    SyntaxLayerPayload {
        schema: GO_SYNTAX_LAYER_SCHEMA.to_string(),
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

fn restore_syntax_layer_payload(
    db: &mut dyn FactDatabase,
    payload: SyntaxLayerPayload,
) -> Vec<Diagnostic> {
    // FileId is dense; build a path→id index once so restore is O(F), not O(F²).
    let restores: Vec<(FileId, Option<_>, Vec<Diagnostic>)> = {
        let file_id_by_path: HashMap<&str, FileId> = db
            .files()
            .iter()
            .map(|source| (source.relative_path.as_str(), source.id))
            .collect();
        payload
            .files
            .into_iter()
            .filter_map(|file| {
                let &file_id = file_id_by_path.get(file.relative_path.as_str())?;
                Some((file_id, file.facts, file.diagnostics))
            })
            .collect()
    };
    let mut diagnostics = Vec::new();
    for (file_id, facts, file_diagnostics) in restores {
        if let Some(facts) = facts {
            db.restore_file_facts(file_id, facts);
        }
        diagnostics.extend(file_diagnostics);
    }
    diagnostics
}

impl SyntaxLayerPayload {
    fn is_portable(&self) -> bool {
        self.files.iter().all(|file| {
            file.facts.is_some()
                && crate::analysis_api::portable_parser_diagnostics(
                    "parser/go",
                    &file.relative_path,
                    &file.diagnostics,
                )
        })
    }
}

fn write_syntax_layer_payload(
    cache: &dyn AnalysisCache,
    layer_key: &LayerCacheKeyParts,
    payload: &SyntaxLayerPayload,
    stats: &mut CacheStats,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<Digest> {
    let output_digest = payload.output_digest.clone()?;
    if cache.shares_syntax() && !payload.is_portable() {
        return Some(output_digest);
    }
    let payload_bytes = match encode_syntax_layer_payload(payload) {
        Ok(bytes) => bytes,
        Err(error) => {
            diagnostics.push(cache_write_diagnostic(
                "go syntax layer",
                anyhow::anyhow!(error),
            ));
            return None;
        }
    };
    let payload_digest = if cache.shares_syntax() {
        Digest::absent(DigestKind::LayerOutput, "shared_syntax_checksummed")
    } else {
        match cache.payload_digest_for_json_bytes(&payload_bytes) {
            Ok(digest) => digest,
            Err(error) => {
                diagnostics.push(cache_write_diagnostic(
                    "go syntax layer",
                    anyhow::anyhow!(error),
                ));
                return None;
            }
        }
    };
    match cache.write_layer_json(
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
            diagnostics.push(cache_write_diagnostic(
                "go syntax layer",
                anyhow::anyhow!(error),
            ));
            None
        }
    }
}

#[derive(Serialize)]
struct WireCachedFileRef<'a> {
    schema: &'a str,
    diagnostics_plb1: Option<Vec<u8>>,
    facts: Option<&'a CachedFileFacts>,
}

#[derive(Deserialize)]
struct WireCachedFileOwned {
    schema: String,
    diagnostics_plb1: Option<Vec<u8>>,
    facts: Option<CachedFileFacts>,
}

fn encode_cached_file_binary(
    schema: &str,
    diagnostics: &[Diagnostic],
    facts: Option<&CachedFileFacts>,
) -> crate::bin_codec::Result<Vec<u8>> {
    let diagnostics_plb1 = if diagnostics.is_empty() {
        None
    } else {
        Some(crate::bin_codec::to_vec(diagnostics)?)
    };
    crate::bin_codec::fast_to_vec_with_capacity(
        &WireCachedFileRef {
            schema,
            diagnostics_plb1,
            facts,
        },
        256,
    )
}

fn decode_cached_file_binary(
    bytes: &[u8],
) -> crate::bin_codec::Result<(String, Vec<Diagnostic>, Option<CachedFileFacts>)> {
    let decoded: WireCachedFileOwned = crate::bin_codec::fast_from_slice(bytes)?;
    let diagnostics = match decoded.diagnostics_plb1 {
        None => Vec::new(),
        Some(diag_bytes) => crate::bin_codec::from_slice(&diag_bytes)?,
    };
    Ok((decoded.schema, diagnostics, decoded.facts))
}

fn go_file_output_digest_from_bytes(
    relative_path: &str,
    content_hash: &str,
    cached_file_bytes: &[u8],
) -> Digest {
    let mut domain = String::with_capacity(
        "go-syntax-file-output-v2|".len() + relative_path.len() + 1 + content_hash.len(),
    );
    domain.push_str("go-syntax-file-output-v2|");
    domain.push_str(relative_path);
    domain.push('|');
    domain.push_str(content_hash);
    Digest {
        kind: DigestKind::ProviderOutput,
        value: crate::bin_codec::fast_hash_128_hex(domain.as_bytes(), cached_file_bytes),
    }
}

fn go_file_output_digest(
    relative_path: &str,
    content_hash: &str,
    diagnostics: &[Diagnostic],
    facts: Option<&CachedFileFacts>,
) -> Option<Digest> {
    let bytes = encode_cached_file_binary(GO_CACHE_SCHEMA, diagnostics, facts).ok()?;
    Some(go_file_output_digest_from_bytes(
        relative_path,
        content_hash,
        &bytes,
    ))
}

fn go_syntax_output_digest(file_digests: &[Digest]) -> Digest {
    let mut digest = Digest::builder(DigestKind::ProviderOutput, "go-syntax-output-v1");
    digest.field("schema", GO_SYNTAX_LAYER_SCHEMA);
    digest.u64_field("file-count", file_digests.len() as u64);
    for file_digest in file_digests {
        digest.field("file", &file_digest.to_string());
    }
    digest.finish()
}

#[cfg(test)]
fn go_syntax_output_digest_for_payload(payload: &SyntaxLayerPayload) -> Option<Digest> {
    let file_digests = payload
        .files
        .iter()
        .map(|file| {
            go_file_output_digest(
                &file.relative_path,
                &file.content_hash,
                &file.diagnostics,
                file.facts.as_ref(),
            )
        })
        .collect::<Option<Vec<_>>>()?;
    Some(go_syntax_output_digest(&file_digests))
}

fn analyze_go_source_file(
    file: &SourceFile,
    cache: &dyn FileCacheBatch,
    precomputed_shared_hash: Option<&str>,
) -> GoFileAnalysis {
    let mut key = go_file_cache_key(file);
    if cache.shares_syntax() {
        key.content_hash = precomputed_shared_hash
            .map(str::to_owned)
            .unwrap_or_else(|| file.shared_syntax_hash().unwrap_or_default());
    }
    let read = cache.read_file(&key);
    if read.status == FileCacheReadStatus::Hit
        && let Some(bytes) = read.value
        && let Ok((schema, diagnostics, Some(facts))) = decode_cached_file_binary(&bytes)
        && schema == GO_CACHE_SCHEMA
        && (!cache.shares_syntax()
            || crate::analysis_api::portable_parser_diagnostics(
                "parser/go",
                &file.relative_path,
                &diagnostics,
            ))
    {
        let output_digest = Some(go_file_output_digest_from_bytes(
            &file.relative_path,
            &file.content_hash,
            &bytes,
        ));
        return GoFileAnalysis {
            relative_path: file.relative_path.clone(),
            content_hash: file.content_hash.clone(),
            diagnostics,
            facts: Some(facts),
            output_digest,
        };
    }

    let mut local_db = LocalFactDb::new();
    let local_file = local_db.add_source_file_from(file);
    let mut diagnostics = match parse_go_file(&mut local_db, local_file) {
        Ok(file_diagnostics) => file_diagnostics,
        Err(error) => {
            let diagnostics = vec![Diagnostic::error(
                "parser/go",
                file.relative_path.clone(),
                TextRange::point(1, 1),
                format!("Failed to parse Go file: {error}"),
            )];
            let output_digest =
                go_file_output_digest(&file.relative_path, &file.content_hash, &diagnostics, None);
            return GoFileAnalysis {
                relative_path: file.relative_path.clone(),
                content_hash: file.content_hash.clone(),
                diagnostics,
                facts: None,
                output_digest,
            };
        }
    };
    let facts = local_db.facts_for_file(local_file);
    let mut output_digest = None;
    if let Ok(bytes) = encode_cached_file_binary(GO_CACHE_SCHEMA, &diagnostics, Some(&facts)) {
        output_digest = Some(go_file_output_digest_from_bytes(
            &file.relative_path,
            &file.content_hash,
            &bytes,
        ));
        if (!cache.shares_syntax()
            || crate::analysis_api::portable_parser_diagnostics(
                "parser/go",
                &file.relative_path,
                &diagnostics,
            ))
            && let Err(error) = cache.write_file(&key, &bytes)
        {
            diagnostics.push(cache_write_diagnostic(
                file.relative_path.as_str(),
                anyhow::anyhow!(error),
            ));
            output_digest = None;
        }
    };
    GoFileAnalysis {
        relative_path: file.relative_path.clone(),
        content_hash: file.content_hash.clone(),
        diagnostics,
        facts: Some(facts),
        output_digest,
    }
}

fn cache_write_diagnostic(path: &str, error: anyhow::Error) -> Diagnostic {
    Diagnostic::warning(
        "internal/cache",
        path,
        TextRange::point(1, 1),
        format!("cache write failed: {error}"),
    )
}

fn parse_go_file(db: &mut dyn FactDatabase, file_id: FileId) -> Result<Vec<Diagnostic>> {
    let source_owned = {
        let file = db.file(file_id).context("missing source file")?;
        Arc::clone(&file.source)
    };
    let source = source_owned.as_ref();

    let tree = GO_PARSER.with(|cell| -> Result<_> {
        let mut slot = cell.borrow_mut();
        let parser = match slot.as_mut() {
            Some(parser) => parser,
            None => {
                let mut parser = Parser::new();
                parser.set_language(&super::grammar::language())?;
                slot.insert(parser)
            }
        };
        parser
            .parse(source, None)
            .context("tree-sitter returned no parse tree")
    })?;
    let root = tree.root_node();
    let mut diagnostics = Vec::new();

    if super::grammar::syntax_too_deep(root) {
        diagnostics.push(Diagnostic::error(
            "parser/go",
            db.path_for(file_id),
            TextRange::point(1, 1),
            format!(
                "Go source nests deeper than {} syntax levels; the file is not analysed.",
                super::grammar::MAX_SYNTAX_DEPTH
            ),
        ));
        return Ok(diagnostics);
    }
    if root.has_error() {
        diagnostics.push(parser_error_diagnostic(db, file_id, root));
    }

    extract_go_file_facts_single_pass(db, file_id, source, root);
    Ok(diagnostics)
}

fn parser_error_diagnostic(db: &dyn FactDatabase, file_id: FileId, root: Node<'_>) -> Diagnostic {
    let range = first_error_node(root)
        .map(|node| node_span(db, file_id, node).diagnostic_range())
        .unwrap_or_else(|| TextRange::point(1, 1));

    Diagnostic::error(
        "parser/go",
        db.path_for(file_id),
        range,
        "Go parser reported a syntax error.",
    )
}

#[derive(Clone, Copy)]
enum GoWalkFrameKind {
    Other,
    SourceFile,
    TypeDeclaration {
        start_byte: u32,
        is_grouped: bool,
        is_top_level: bool,
    },
    TypeSpec {
        suppressed_struct: bool,
    },
    CompositeLiteral {
        start_byte: usize,
    },
}

struct GoWalkFrame {
    kind: GoWalkFrameKind,
    entered_import: bool,
    ends_fn_body: bool,
    ends_function: bool,
}

impl GoWalkFrame {
    const fn plain() -> Self {
        Self {
            kind: GoWalkFrameKind::Other,
            entered_import: false,
            ends_fn_body: false,
            ends_function: false,
        }
    }
}

struct ActiveGoTestState {
    evidence_terms: std::collections::BTreeSet<String>,
    assertion_count: u32,
    subtest_count: u32,
    subtest_names: Vec<String>,
    table_rows: std::collections::BTreeSet<(usize, usize)>,
}

impl ActiveGoTestState {
    fn new() -> Self {
        Self {
            evidence_terms: std::collections::BTreeSet::new(),
            assertion_count: 0,
            subtest_count: 0,
            subtest_names: Vec::new(),
            table_rows: std::collections::BTreeSet::new(),
        }
    }
}

struct ActiveGoFunction {
    name: String,
    span: Span,
    is_test: bool,
    is_exported: bool,
    returns_error: bool,
    body_node_id: Option<usize>,
    in_body: bool,
    complexity: u32,
    calls: Vec<String>,
    branches: Vec<BranchObligation>,
    test_state: Option<ActiveGoTestState>,
}

/// Extracts packages, imports, string literals, functions, branches, tests, and
/// Go type declarations in one linear `TreeCursor` pass over `root`.
///
/// Walking with a single cursor avoids the quadratic `Node::named_child(i)` scan
/// and keeps parent context on a lightweight frame stack so type and table-test
/// extractors never walk back up to the root via `Node::parent()`.
fn extract_go_file_facts_single_pass(
    db: &mut dyn FactDatabase,
    file: FileId,
    source: &str,
    root: Node<'_>,
) {
    let file_path = db.path_for(file);
    let mut cursor = root.walk();
    let mut stack: Vec<GoWalkFrame> = Vec::with_capacity(64);
    let mut found_package = false;
    let mut in_import_depth: usize = 0;
    let mut fn_stack: Vec<ActiveGoFunction> = Vec::with_capacity(2);

    loop {
        let node = cursor.node();
        let (frame, descend) = if !node.is_named() {
            (GoWalkFrame::plain(), false)
        } else {
            let mut frame = GoWalkFrame::plain();
            let mut descend = true;
            let kind = node.kind();

            if let Some(active) = fn_stack.last_mut()
                && !active.in_body
                && active.body_node_id == Some(node.id())
            {
                active.in_body = true;
                frame.ends_fn_body = true;
            }

            let mut pre_unquoted_string: Option<Option<String>> = None;

            match kind {
                "source_file" => {
                    frame.kind = GoWalkFrameKind::SourceFile;
                }
                "package_clause" if !found_package => {
                    found_package = true;
                    push_package_from_clause(db, file, source, node);
                }
                "import_declaration" => {
                    extract_import_declaration(db, file, source, node);
                    if !node.has_error() {
                        descend = false;
                    } else {
                        in_import_depth += 1;
                        frame.entered_import = true;
                    }
                }
                "import_spec" => {
                    in_import_depth += 1;
                    frame.entered_import = true;
                }
                "interpreted_string_literal" | "raw_string_literal" => {
                    let unquoted = unquote_go_string_literal(source, node);
                    if in_import_depth == 0
                        && let Some(value) = unquoted.as_ref()
                    {
                        db.push_string_literal(StringLiteralFact::new(
                            file,
                            value.clone(),
                            node_span(db, file, node),
                            Language::Go,
                        ));
                    }
                    pre_unquoted_string = Some(unquoted);
                }
                "function_declaration" | "method_declaration" => {
                    if let Some(simple_name) = declaration_name(source, node) {
                        let body_node = node.child_by_field_name("body");
                        let name = if kind == "method_declaration" {
                            receiver_type_name(source, node)
                                .map(|receiver| format!("{receiver}.{simple_name}"))
                                .unwrap_or_else(|| simple_name.clone())
                        } else {
                            simple_name.clone()
                        };
                        let span = node_span(db, file, node);
                        let is_test = is_go_test_entry(&file_path, &simple_name, node, source);
                        let is_exported =
                            simple_name.chars().next().is_some_and(char::is_uppercase);
                        let returns_error =
                            body_node.is_some() && function_result_contains_error(source, node);
                        fn_stack.push(ActiveGoFunction {
                            name,
                            span,
                            is_test,
                            is_exported,
                            returns_error,
                            body_node_id: body_node.map(|body| body.id()),
                            in_body: false,
                            complexity: 1,
                            calls: Vec::new(),
                            branches: Vec::new(),
                            test_state: (is_test && body_node.is_some())
                                .then(ActiveGoTestState::new),
                        });
                        frame.ends_function = true;
                    }
                }
                "type_declaration" => {
                    let is_top_level = matches!(
                        stack.last().map(|parent| parent.kind),
                        Some(GoWalkFrameKind::SourceFile)
                    );
                    let is_grouped = is_grouped_go_declaration(node);
                    frame.kind = GoWalkFrameKind::TypeDeclaration {
                        start_byte: node.start_byte() as u32,
                        is_grouped,
                        is_top_level,
                    };
                }
                "type_spec" | "type_alias" => {
                    let is_alias = kind == "type_alias";
                    match stack.last().map(|parent| parent.kind) {
                        Some(GoWalkFrameKind::TypeDeclaration {
                            start_byte,
                            is_grouped,
                            is_top_level,
                        }) => {
                            push_named_go_type_with_decl(
                                db,
                                file,
                                source,
                                node,
                                is_alias,
                                is_grouped,
                                is_top_level,
                                start_byte,
                            );
                            frame.kind = GoWalkFrameKind::TypeSpec {
                                suppressed_struct: !is_alias && is_top_level && !is_grouped,
                            };
                        }
                        _ => {
                            if let Some((is_grouped, is_top_level)) =
                                push_named_go_type_fallback(db, file, source, node, is_alias)
                            {
                                frame.kind = GoWalkFrameKind::TypeSpec {
                                    suppressed_struct: !is_alias && is_top_level && !is_grouped,
                                };
                            }
                        }
                    }
                }
                "struct_type" => {
                    let suppressed = matches!(
                        stack.last().map(|parent| parent.kind),
                        Some(GoWalkFrameKind::TypeSpec {
                            suppressed_struct: true
                        })
                    );
                    if !suppressed {
                        push_anonymous_go_struct(db, file, node);
                    }
                }
                "composite_literal"
                    if fn_stack
                        .iter()
                        .any(|active| active.in_body && active.test_state.is_some()) =>
                {
                    frame.kind = GoWalkFrameKind::CompositeLiteral {
                        start_byte: node.start_byte(),
                    };
                }
                _ => {}
            }

            // Visit body facts for every active function whose body contains `node`.
            // In valid Go `fn_stack` has length at most 1.
            let parent_kind = stack.last().map(|parent| parent.kind);
            for active in &mut fn_stack {
                if !active.in_body {
                    continue;
                }
                visit_go_function_body_node(
                    db,
                    file,
                    &file_path,
                    source,
                    node,
                    kind,
                    parent_kind,
                    pre_unquoted_string.as_ref().and_then(|opt| opt.as_deref()),
                    active,
                );
            }

            (frame, descend)
        };

        if descend && cursor.goto_first_child() {
            stack.push(frame);
            continue;
        }

        finish_go_walk_frame(db, file, frame, &mut in_import_depth, &mut fn_stack);

        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return;
            }
            if let Some(parent_frame) = stack.pop() {
                finish_go_walk_frame(db, file, parent_frame, &mut in_import_depth, &mut fn_stack);
            }
        }
    }
}

fn finish_go_walk_frame(
    db: &mut dyn FactDatabase,
    file: FileId,
    frame: GoWalkFrame,
    in_import_depth: &mut usize,
    fn_stack: &mut Vec<ActiveGoFunction>,
) {
    if frame.entered_import {
        *in_import_depth = in_import_depth.saturating_sub(1);
    }
    if frame.ends_fn_body
        && let Some(active) = fn_stack.last_mut()
    {
        active.in_body = false;
    }
    if frame.ends_function
        && let Some(mut active) = fn_stack.pop()
    {
        active.calls.sort();
        active.calls.dedup();
        let fact = FunctionFact::new(
            FunctionId::from_raw(0),
            file,
            active.name.clone(),
            active.span.clone(),
            Language::Go,
            active.is_test,
            active.is_exported,
            active.complexity,
            active.calls,
        );
        let function_id = db.push_function(fact);
        for mut branch in active.branches {
            branch.function = Some(function_id);
            db.push_branch(branch);
        }
        if let Some(test_state) = active.test_state {
            db.push_test(TestFact::new(
                file,
                Some(function_id),
                active.name,
                active.span,
                test_state.evidence_terms.into_iter().collect(),
                test_state.assertion_count,
                test_state.subtest_count,
                test_state.subtest_names,
                test_state.table_rows.len() as u32,
            ));
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Single-pass body visitor threads active function state and pre-extracted literals without extra walks."
)]
fn visit_go_function_body_node(
    db: &dyn FactDatabase,
    file: FileId,
    file_path: &str,
    source: &str,
    node: Node<'_>,
    kind: &str,
    parent_kind: Option<GoWalkFrameKind>,
    pre_unquoted_string: Option<&str>,
    active: &mut ActiveGoFunction,
) {
    match kind {
        "if_statement" => {
            active.complexity += 1;
            let cond_opt = if_condition_text(source, node);
            push_if_branches_into(
                db,
                &mut active.branches,
                file,
                file_path,
                &active.name,
                active.returns_error,
                source,
                node,
                cond_opt,
            );
            if let Some(test_state) = active.test_state.as_mut()
                && let Some(condition) = cond_opt
            {
                if is_simple_assertion_condition_text(condition) {
                    test_state.assertion_count += 1;
                }
                if condition.contains("nil") {
                    test_state.evidence_terms.insert("nil".to_string());
                }
            }
        }
        "for_statement" => {
            active.complexity += 1;
            push_for_branch_into(
                db,
                &mut active.branches,
                file,
                file_path,
                &active.name,
                active.returns_error,
                source,
                node,
            );
        }
        "expression_switch_statement" | "type_switch_statement" => {
            push_switch_branch_into(
                db,
                &mut active.branches,
                file,
                file_path,
                &active.name,
                source,
                node,
            );
        }
        "expression_case" | "type_case" | "communication_case" => {
            active.complexity += 1;
            push_case_branch_into(
                db,
                &mut active.branches,
                file,
                file_path,
                &active.name,
                active.returns_error,
                source,
                node,
                "case",
            );
        }
        "default_case" => {
            active.complexity += 1;
            push_case_branch_into(
                db,
                &mut active.branches,
                file,
                file_path,
                &active.name,
                active.returns_error,
                source,
                node,
                "default",
            );
        }
        "select_statement" => {
            push_select_branch_into(
                db,
                &mut active.branches,
                file,
                file_path,
                &active.name,
                node,
            );
        }
        "binary_expression" => {
            active.complexity += boolean_operator_count(node);
        }
        "call_expression" => {
            if let Some(callee) = call_callee(source, node) {
                if let Some(test_state) = active.test_state.as_mut() {
                    if callee == "t.Run" {
                        test_state.subtest_count += 1;
                        if let Some(args) = node.child_by_field_name("arguments")
                            && let Some(first) = args.named_child(0)
                            && let Some(name) = unquote_go_string_literal(source, first)
                        {
                            test_state.subtest_names.push(name);
                        }
                    }
                    if is_go_assertion_callee(&callee) {
                        test_state.assertion_count += 1;
                    }
                }
                active.calls.push(callee);
            }
        }
        "identifier" | "field_identifier" | "package_identifier" => {
            if let Some(test_state) = active.test_state.as_mut()
                && let Some(text) = node_text(source, node)
                && let Some(word) = go_evidence_word_canonical(text)
            {
                test_state.evidence_terms.insert(word.to_string());
            }
        }
        "interpreted_string_literal" | "raw_string_literal" => {
            if let Some(test_state) = active.test_state.as_mut() {
                if let Some(text) = pre_unquoted_string {
                    add_string_evidence(&mut test_state.evidence_terms, source, node, text);
                } else if let Some(text) = unquote_go_string_literal(source, node) {
                    add_string_evidence(&mut test_state.evidence_terms, source, node, &text);
                }
            }
        }
        "nil" => {
            if let Some(test_state) = active.test_state.as_mut() {
                test_state.evidence_terms.insert("nil".to_string());
            }
        }
        "literal_value" => {
            if let Some(test_state) = active.test_state.as_mut()
                && let Some(GoWalkFrameKind::CompositeLiteral { start_byte }) = parent_kind
                && is_anonymous_struct_table_prefix(source, start_byte, node.start_byte())
            {
                collect_table_rows_from_literal(source, node, &mut test_state.table_rows);
            }
        }
        _ => {}
    }
}

fn push_package_from_clause(
    db: &mut dyn FactDatabase,
    file: FileId,
    source: &str,
    package_clause: Node<'_>,
) {
    let Some(identifier) =
        first_named_descendant(package_clause, &|node| node.kind() == "package_identifier")
    else {
        return;
    };

    let Some(name) = node_text(source, identifier) else {
        return;
    };

    db.push_package(PackageFact::new(
        crate::internal_core::PackageId::from_raw(0),
        file,
        name.to_string(),
        node_span(db, file, identifier),
        Language::Go,
    ));
}

fn indexed_span(db: &dyn FactDatabase, file: FileId, start_byte: usize, end_byte: usize) -> Span {
    db.file(file)
        .map(|source_file| source_file.span_from_byte_range(start_byte, end_byte))
        .unwrap_or_else(|| Span::point(file, 1, 1))
}

fn node_span(db: &dyn FactDatabase, file: FileId, node: Node<'_>) -> Span {
    indexed_span(db, file, node.start_byte(), node.end_byte())
}

fn node_text<'source>(source: &'source str, node: Node<'_>) -> Option<&'source str> {
    source.get(node.start_byte()..node.end_byte())
}

fn first_error_node(root: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if node.is_named() && (node.is_error() || node.is_missing()) {
            return Some(node);
        }
        if node.is_named() && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return None;
            }
        }
    }
}

fn first_named_descendant<'tree, F>(root: Node<'tree>, predicate: &F) -> Option<Node<'tree>>
where
    F: Fn(Node<'tree>) -> bool,
{
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if node.is_named() {
            if predicate(node) {
                return Some(node);
            }
            if cursor.goto_first_child() {
                continue;
            }
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return None;
            }
        }
    }
}

fn extract_import_declaration(
    db: &mut dyn FactDatabase,
    file: FileId,
    source: &str,
    import_decl: Node<'_>,
) {
    let mut found_spec = false;
    let mut cursor = import_decl.walk();
    loop {
        let node = cursor.node();
        if node.is_named() {
            if node.kind() == "import_spec" {
                found_spec = true;
                push_import_from_node(db, file, source, node);
            }
            if cursor.goto_first_child() {
                continue;
            }
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                if !found_spec {
                    push_import_from_node(db, file, source, import_decl);
                }
                return;
            }
        }
    }
}

fn push_import_from_node(db: &mut dyn FactDatabase, file: FileId, source: &str, node: Node<'_>) {
    let Some(path_node) = first_named_descendant(node, &is_go_string_literal) else {
        return;
    };
    let Some(path) = unquote_go_string_literal(source, path_node) else {
        return;
    };
    let package = import_alias(source, node, path_node);

    db.push_import(ImportFact::new(
        crate::internal_core::ImportId::from_raw(0),
        file,
        package,
        path,
        node_span(db, file, node),
        Language::Go,
    ));
}

fn import_alias(source: &str, spec: Node<'_>, path: Node<'_>) -> Option<String> {
    let raw = source.get(spec.start_byte()..path.start_byte())?.trim();
    let alias = raw
        .strip_prefix("import")
        .unwrap_or(raw)
        .trim()
        .trim_matches('(')
        .trim();
    if alias.is_empty() {
        None
    } else {
        Some(alias.to_string())
    }
}

fn unquote_go_string_literal(source: &str, node: Node<'_>) -> Option<String> {
    let text = node_text(source, node)?.trim();
    if text.len() < 2 {
        return None;
    }

    let first = text.as_bytes()[0] as char;
    let last = text.as_bytes()[text.len() - 1] as char;
    if matches!((first, last), ('"', '"') | ('`', '`')) {
        Some(text[1..text.len() - 1].to_string())
    } else {
        None
    }
}

fn is_go_string_literal(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "interpreted_string_literal" | "raw_string_literal"
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Threads precomputed enclosing type_declaration properties to avoid Node::parent() walks."
)]
fn push_named_go_type_with_decl(
    db: &mut dyn FactDatabase,
    file: FileId,
    source: &str,
    spec: Node<'_>,
    is_alias: bool,
    is_grouped: bool,
    is_top_level: bool,
    declaration_start_byte: u32,
) {
    let Some(name_node) = spec.child_by_field_name("name") else {
        return;
    };
    let Some(type_node) = spec.child_by_field_name("type") else {
        return;
    };
    let Some(name) = node_text(source, name_node).map(str::to_string) else {
        return;
    };

    let (kind, direct_name, body_range) = go_type_shape(source, type_node);
    let fact = GoTypeDeclFact::new(
        file,
        node_span(db, file, name_node),
        Some(name),
        kind,
        is_alias,
        is_grouped,
        is_top_level,
        spec.child_by_field_name("type_parameters").is_some(),
        direct_name,
        body_range,
        declaration_start_byte,
    );
    db.push_go_type(fact);
}

fn push_named_go_type_fallback(
    db: &mut dyn FactDatabase,
    file: FileId,
    source: &str,
    spec: Node<'_>,
    is_alias: bool,
) -> Option<(bool, bool)> {
    let declaration = spec.parent()?;
    let is_grouped = is_grouped_go_declaration(declaration);
    let is_top_level = declaration
        .parent()
        .is_some_and(|grand| grand.kind() == "source_file");
    push_named_go_type_with_decl(
        db,
        file,
        source,
        spec,
        is_alias,
        is_grouped,
        is_top_level,
        declaration.start_byte() as u32,
    );
    Some((is_grouped, is_top_level))
}

fn push_anonymous_go_struct(db: &mut dyn FactDatabase, file: FileId, node: Node<'_>) {
    let Some(open) = go_body_open_byte(node) else {
        return;
    };
    let end = node.end_byte() as u32;
    let fact = GoTypeDeclFact::new(
        file,
        node_span(db, file, node),
        None,
        GoTypeDeclKind::Struct,
        false,
        false,
        false,
        false,
        None,
        Some((open + 1, end.saturating_sub(1))),
        node.start_byte() as u32,
    );
    db.push_go_type(fact);
}

fn go_type_shape(
    source: &str,
    type_node: Node<'_>,
) -> (GoTypeDeclKind, Option<String>, Option<(u32, u32)>) {
    match type_node.kind() {
        "struct_type" => (GoTypeDeclKind::Struct, None, go_body_range(type_node)),
        "interface_type" => (GoTypeDeclKind::Interface, None, go_body_range(type_node)),
        _ => (
            GoTypeDeclKind::Named,
            go_direct_type_name(source, type_node),
            None,
        ),
    }
}

/// Final identifier of a named underlying type expression: `Y`, `Y.Z` -> `Z`,
/// `Y[T]` -> `Y`. Pointer, map, slice, function, and channel heads yield `None`.
fn go_direct_type_name(source: &str, type_node: Node<'_>) -> Option<String> {
    match type_node.kind() {
        "type_identifier" => node_text(source, type_node).map(str::to_string),
        "qualified_type" => type_node
            .child_by_field_name("name")
            .and_then(|name| node_text(source, name))
            .map(str::to_string),
        "parameterized_type" | "generic_type" => type_node
            .child_by_field_name("type")
            .and_then(|inner| go_direct_type_name(source, inner)),
        _ => None,
    }
}

/// Byte position of the `{` that opens a struct or interface body.
fn go_body_open_byte(node: Node<'_>) -> Option<u32> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "{" || child.kind() == "field_declaration_list" {
            return Some(child.start_byte() as u32);
        }
    }
    None
}

fn go_body_range(node: Node<'_>) -> Option<(u32, u32)> {
    let open = go_body_open_byte(node)?;
    let end = node.end_byte() as u32;
    Some((open + 1, end.saturating_sub(1)))
}

/// True when the `type_declaration` groups its specs: the first meaningful child
/// after the `type` keyword is an opening parenthesis.
fn is_grouped_go_declaration(declaration: Node<'_>) -> bool {
    let mut cursor = declaration.walk();
    let mut seen_type_keyword = false;
    for child in declaration.children(&mut cursor) {
        match child.kind() {
            "type" if !seen_type_keyword => seen_type_keyword = true,
            "comment" => {}
            "(" => return true,
            _ => return false,
        }
    }
    false
}

fn declaration_name(source: &str, node: Node<'_>) -> Option<String> {
    node.child_by_field_name("name")
        .and_then(|name| node_text(source, name))
        .map(str::to_string)
        .or_else(|| {
            first_named_descendant(node, &|child| {
                matches!(child.kind(), "identifier" | "field_identifier")
            })
            .and_then(|name| node_text(source, name))
            .map(str::to_string)
        })
}

fn receiver_type_name(source: &str, node: Node<'_>) -> Option<String> {
    let receiver = node.child_by_field_name("receiver")?;
    let receiver_text = node_text(source, receiver)?;
    let inner = receiver_text
        .trim()
        .trim_start_matches('(')
        .trim_end_matches(')')
        .trim();
    let raw_type = inner
        .split_whitespace()
        .last()
        .unwrap_or(inner)
        .trim_start_matches('*')
        .trim_start_matches('&');
    let without_package = raw_type.rsplit('.').next().unwrap_or(raw_type);
    let without_generics = without_package
        .split_once('[')
        .map(|(name, _)| name)
        .unwrap_or(without_package);

    (!without_generics.is_empty()).then(|| without_generics.to_string())
}

fn is_go_test_entry(path: &str, name: &str, node: Node<'_>, source: &str) -> bool {
    if !path.ends_with("_test.go") || node.kind() != "function_declaration" {
        return false;
    }

    let expected_parameter = if name.starts_with("Test") {
        "*testing.T"
    } else if name.starts_with("Benchmark") {
        "*testing.B"
    } else if name.starts_with("Fuzz") {
        "*testing.F"
    } else {
        return false;
    };

    let Some(parameters) = node
        .child_by_field_name("parameters")
        .or_else(|| first_named_child(node, "parameter_list"))
    else {
        return false;
    };
    let normalized = node_text(source, parameters)
        .unwrap_or_default()
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<String>();
    let Some(parameters) = normalized
        .strip_prefix('(')
        .and_then(|parameters| parameters.strip_suffix(')'))
    else {
        return false;
    };

    if parameters.contains(',') {
        return false;
    }

    parameters == expected_parameter
        || parameters
            .strip_suffix(expected_parameter)
            .is_some_and(|name| {
                !name.is_empty()
                    && name
                        .chars()
                        .all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
            })
}

fn call_callee(source: &str, node: Node<'_>) -> Option<String> {
    let function_node = node
        .child_by_field_name("function")
        .or_else(|| node.named_child(0))?;
    stable_call_name(source, function_node)
}

fn stable_call_name(source: &str, node: Node<'_>) -> Option<String> {
    let raw = node_text(source, node)?;
    if raw.is_empty() {
        return None;
    }
    if !raw
        .bytes()
        .any(|byte| is_split_whitespace_ascii(byte) || byte >= 0x80)
    {
        if raw.starts_with("func") {
            return None;
        }
        return Some(raw.to_string());
    }
    let mut text = String::with_capacity(raw.len());
    for part in raw.split_whitespace() {
        text.push_str(part);
    }
    if text.is_empty() || text.starts_with("func") {
        None
    } else {
        Some(text)
    }
}

fn is_go_assertion_callee(callee: &str) -> bool {
    matches!(callee, "t.Fatal" | "t.Fatalf" | "t.Error" | "t.Errorf")
        || callee.starts_with("require.")
        || callee.starts_with("assert.")
}

fn is_simple_assertion_condition_text(condition: &str) -> bool {
    let trimmed = condition.trim().trim_matches('(').trim_matches(')');
    let mut buf = [0u8; 10];
    let mut len = 0usize;
    for ch in trimmed.chars() {
        if ch.is_whitespace() {
            continue;
        }
        if !ch.is_ascii() || len >= buf.len() {
            return false;
        }
        buf[len] = ch as u8;
        len += 1;
    }
    matches!(&buf[..len], b"err==nil" | b"err!=nil" | b"got!=want")
}

fn if_condition_text<'source>(source: &'source str, node: Node<'_>) -> Option<&'source str> {
    if let Some(condition) = node.child_by_field_name("condition") {
        return node_text(source, condition);
    }

    let text = node_text(source, node)?.trim();
    let condition = text.strip_prefix("if")?.split('{').next()?.trim();
    condition.rsplit(';').next().map(str::trim)
}

fn is_anonymous_struct_table_prefix(
    source: &str,
    composite_start: usize,
    literal_start: usize,
) -> bool {
    let Some(type_text) = source.get(composite_start..literal_start) else {
        return false;
    };
    let compact = type_text
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect::<String>();
    compact.contains("[]struct") || compact.contains("[...]struct")
}

fn collect_table_rows_from_literal(
    source: &str,
    literal_value: Node<'_>,
    rows: &mut std::collections::BTreeSet<(usize, usize)>,
) {
    let mut cursor = literal_value.walk();
    for row in literal_value.named_children(&mut cursor) {
        let Some(text) = node_text(source, row).map(str::trim) else {
            continue;
        };
        if matches!(
            row.kind(),
            "literal_element" | "keyed_element" | "literal_value"
        ) && text.starts_with('{')
            && text.ends_with('}')
            && text.contains(':')
        {
            rows.insert((row.start_byte(), row.end_byte()));
        }
    }
}

fn go_evidence_word_canonical(text: &str) -> Option<&'static str> {
    if text.eq_ignore_ascii_case("allowed") {
        Some("allowed")
    } else if text.eq_ignore_ascii_case("denied") {
        Some("denied")
    } else if text.eq_ignore_ascii_case("err") {
        Some("err")
    } else if text.eq_ignore_ascii_case("error") {
        Some("error")
    } else if text.eq_ignore_ascii_case("fail") {
        Some("fail")
    } else if text.eq_ignore_ascii_case("invalid") {
        Some("invalid")
    } else if text.eq_ignore_ascii_case("nil") {
        Some("nil")
    } else {
        None
    }
}

fn add_string_evidence(
    terms: &mut std::collections::BTreeSet<String>,
    source: &str,
    node: Node<'_>,
    text: &str,
) {
    let words = evidence_words(text);
    let is_case_or_subtest_name = string_literal_looks_like_test_case_name(source, node);
    let has_marker = words.iter().any(|word| is_go_evidence_word(word));
    for word in words {
        if is_go_evidence_word(&word)
            || (is_case_or_subtest_name && !has_marker && !word.contains('_'))
        {
            terms.insert(word);
        }
    }
}

fn evidence_words(text: &str) -> Vec<String> {
    text.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
        .map(str::trim)
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn is_go_evidence_word(word: &str) -> bool {
    matches!(
        word,
        "allowed" | "denied" | "err" | "error" | "fail" | "invalid" | "nil"
    )
}

fn string_literal_looks_like_test_case_name(source: &str, node: Node<'_>) -> bool {
    let line_start = source[..node.start_byte()]
        .rfind('\n')
        .map(|index| index + 1)
        .unwrap_or(0);
    let prefix = &source[line_start..node.start_byte()];
    prefix.contains("name:") || prefix.contains("t.Run(")
}

fn boolean_operator_count(node: Node<'_>) -> u32 {
    let mut count = 0;
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if matches!(child.kind(), "&&" | "||") {
            count += 1;
        }
    }
    count
}

fn first_named_child<'tree>(node: Node<'tree>, kind: &str) -> Option<Node<'tree>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .find(|child| child.kind() == kind)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Feeds precomputed condition text and output buffer to avoid duplicate walks."
)]
fn push_if_branches_into(
    db: &dyn FactDatabase,
    out: &mut Vec<BranchObligation>,
    file: FileId,
    file_path: &str,
    function_name: &str,
    function_returns_error: bool,
    source: &str,
    node: Node<'_>,
    cond_opt: Option<&str>,
) {
    let decision = node.child_by_field_name("condition").unwrap_or(node);
    let condition = cond_opt
        .or_else(|| node_text(source, decision))
        .unwrap_or("if")
        .trim()
        .to_string();
    let span = node_span(db, file, decision);
    let true_body = node
        .child_by_field_name("consequence")
        .or_else(|| node.child_by_field_name("body"));
    let false_body = node.child_by_field_name("alternative");
    let true_is_error_path = branch_body_returns_error(source, true_body, function_returns_error)
        || condition_implies_error_edge(&condition, "true");
    let false_is_error_path = branch_body_returns_error(source, false_body, function_returns_error)
        || condition_implies_error_edge(&condition, "false");
    push_branch_into(
        out,
        file,
        file_path,
        function_name,
        span.clone(),
        condition.clone(),
        "true",
        true_is_error_path,
    );
    push_branch_into(
        out,
        file,
        file_path,
        function_name,
        span,
        condition,
        "false",
        false_is_error_path,
    );
}

fn push_switch_branch_into(
    db: &dyn FactDatabase,
    out: &mut Vec<BranchObligation>,
    file: FileId,
    file_path: &str,
    function_name: &str,
    source: &str,
    node: Node<'_>,
) {
    let Some((start, end)) = switch_decision_range(source, node) else {
        return;
    };
    let condition = trimmed_text(source, start, end)
        .unwrap_or("switch")
        .to_string();
    let decision_span = trimmed_span(db, file, source, start, end);
    let is_error = is_go_error_path_heuristic(source, &condition, Some(node), false);
    push_branch_into(
        out,
        file,
        file_path,
        function_name,
        decision_span,
        condition,
        "switch",
        is_error,
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "Builds a buffered BranchObligation during the single-pass Go walk."
)]
fn push_case_branch_into(
    db: &dyn FactDatabase,
    out: &mut Vec<BranchObligation>,
    file: FileId,
    file_path: &str,
    function_name: &str,
    function_returns_error: bool,
    source: &str,
    node: Node<'_>,
    edge_label: &str,
) {
    let (start, end) = if edge_label == "default" {
        (node.start_byte(), node.end_byte())
    } else {
        case_header_range(source, node)
    };
    let condition = if edge_label == "default" {
        "default".to_string()
    } else {
        trimmed_text(source, start, end)
            .unwrap_or("case")
            .to_string()
    };
    let decision_span = trimmed_span(db, file, source, start, end);
    let is_error =
        is_go_error_path_heuristic(source, &condition, Some(node), function_returns_error);
    push_branch_into(
        out,
        file,
        file_path,
        function_name,
        decision_span,
        condition,
        edge_label,
        is_error,
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "Builds a buffered BranchObligation during the single-pass Go walk."
)]
fn push_for_branch_into(
    db: &dyn FactDatabase,
    out: &mut Vec<BranchObligation>,
    file: FileId,
    file_path: &str,
    function_name: &str,
    function_returns_error: bool,
    source: &str,
    node: Node<'_>,
) {
    if let Some(range) = direct_range_clause(node) {
        let condition = node_text(source, range)
            .unwrap_or("range")
            .trim()
            .to_string();
        let decision_span = node_span(db, file, range);
        let is_error =
            is_go_error_path_heuristic(source, &condition, Some(node), function_returns_error);
        push_branch_into(
            out,
            file,
            file_path,
            function_name,
            decision_span,
            condition,
            "range",
            is_error,
        );
        return;
    }

    let (start, end) = statement_header_range(source, node);
    let condition = trimmed_text(source, start, end)
        .unwrap_or("for")
        .to_string();
    let decision_span = trimmed_span(db, file, source, start, end);
    let is_error =
        is_go_error_path_heuristic(source, &condition, Some(node), function_returns_error);
    push_branch_into(
        out,
        file,
        file_path,
        function_name,
        decision_span,
        condition,
        "loop",
        is_error,
    );
}

fn direct_range_clause(node: Node<'_>) -> Option<Node<'_>> {
    node.child_by_field_name("clause")
        .filter(|child| child.kind() == "range_clause")
        .or_else(|| first_named_child(node, "range_clause"))
}

fn push_select_branch_into(
    db: &dyn FactDatabase,
    out: &mut Vec<BranchObligation>,
    file: FileId,
    file_path: &str,
    function_name: &str,
    node: Node<'_>,
) {
    let end = node.start_byte().saturating_add("select".len());
    let decision_span = indexed_span(db, file, node.start_byte(), end);
    push_branch_into(
        out,
        file,
        file_path,
        function_name,
        decision_span,
        "select".to_string(),
        "select",
        false,
    );
}

fn switch_decision_range(source: &str, node: Node<'_>) -> Option<(usize, usize)> {
    if node.kind() == "expression_switch_statement"
        && let Some(value) = node.child_by_field_name("value")
    {
        return Some((value.start_byte(), value.end_byte()));
    }

    let (start, end) = statement_header_range(source, node);
    let header = source.get(start..end)?;
    let switch_offset = header.find("switch")? + "switch".len();
    let after_switch = start + switch_offset;
    let rest = source.get(after_switch..end)?;
    let leading = rest.len() - rest.trim_start().len();
    let decision_start = after_switch + leading;
    let trimmed_rest = source.get(decision_start..end)?.trim_end();
    if trimmed_rest.is_empty() {
        return Some((start, end));
    }
    Some((decision_start, decision_start + trimmed_rest.len()))
}

fn case_header_range(source: &str, node: Node<'_>) -> (usize, usize) {
    if let Some(case_text) = source.get(node.start_byte()..node.end_byte())
        && let Some(colon_offset) = case_delimiter_colon(case_text)
    {
        return (node.start_byte(), node.start_byte() + colon_offset + 1);
    }

    let Some(after_node) = source.get(node.end_byte()..node.end_byte().saturating_add(16)) else {
        return (node.start_byte(), node.end_byte());
    };
    let colon_offset = after_node.find(':').filter(|offset| {
        after_node[..*offset]
            .chars()
            .all(|character| character.is_whitespace())
    });

    let end = colon_offset
        .map(|offset| node.end_byte() + offset + 1)
        .unwrap_or_else(|| node.end_byte());
    (node.start_byte(), end)
}

fn case_delimiter_colon(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut paren_depth = 0_u32;
    let mut bracket_depth = 0_u32;
    let mut brace_depth = 0_u32;

    while index < bytes.len() {
        match bytes[index] {
            b'"' | b'\'' => index = skip_quoted_literal(bytes, index)?,
            b'`' => index = skip_raw_string_literal(bytes, index)?,
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b':' if paren_depth == 0
                && bracket_depth == 0
                && brace_depth == 0
                && bytes.get(index + 1) != Some(&b'=') =>
            {
                return Some(index);
            }
            _ => {}
        }
        index += 1;
    }
    None
}

fn skip_quoted_literal(bytes: &[u8], start: usize) -> Option<usize> {
    let quote = *bytes.get(start)?;
    let mut index = start + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            byte if byte == quote => return Some(index),
            _ => index += 1,
        }
    }
    None
}

fn skip_raw_string_literal(bytes: &[u8], start: usize) -> Option<usize> {
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == b'`' {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn statement_header_range(source: &str, node: Node<'_>) -> (usize, usize) {
    let body_start = node
        .child_by_field_name("body")
        .map(|body| body.start_byte())
        .or_else(|| {
            source
                .get(node.start_byte()..node.end_byte())
                .and_then(|text| text.find('{'))
                .map(|offset| node.start_byte() + offset)
        })
        .unwrap_or_else(|| node.end_byte());

    (node.start_byte(), body_start)
}

fn trimmed_text(source: &str, start: usize, end: usize) -> Option<&str> {
    source.get(start..end).map(str::trim)
}

fn trimmed_span(
    db: &dyn FactDatabase,
    file: FileId,
    source: &str,
    start: usize,
    end: usize,
) -> Span {
    let Some(text) = source.get(start..end) else {
        return indexed_span(db, file, start, end);
    };
    let leading = text.len() - text.trim_start().len();
    let trailing = text.len() - text.trim_end().len();
    indexed_span(db, file, start + leading, end - trailing)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Constructs one buffered BranchObligation during single-pass Go extraction."
)]
fn push_branch_into(
    out: &mut Vec<BranchObligation>,
    file: FileId,
    file_path: &str,
    function_name: &str,
    decision_span: Span,
    condition_text: String,
    edge_label: &str,
    is_error_path: bool,
) {
    let start_line = decision_span.start_line.to_string();
    let start_col = decision_span.start_col.to_string();
    let normalized_condition = normalize_branch_condition(&condition_text);
    let stable_fingerprint = fingerprint(&[
        file_path,
        function_name,
        &start_line,
        &start_col,
        &normalized_condition,
        edge_label,
    ]);
    out.push(BranchObligation::new(
        BranchId::from_raw(0),
        None,
        file,
        decision_span,
        condition_text,
        edge_label.to_string(),
        is_error_path,
        stable_fingerprint,
    ));
}

/// ASCII bytes that `str::split_whitespace` splits on. Unlike
/// `u8::is_ascii_whitespace`, this includes the vertical tab (`0x0B`), which
/// Unicode `White_Space` covers.
fn is_split_whitespace_ascii(byte: u8) -> bool {
    byte.is_ascii_whitespace() || byte == 0x0B
}

fn normalize_branch_condition(condition_text: &str) -> std::borrow::Cow<'_, str> {
    let bytes = condition_text.as_bytes();
    let needs_normalize = bytes
        .first()
        .copied()
        .is_some_and(is_split_whitespace_ascii)
        || bytes.last().copied().is_some_and(is_split_whitespace_ascii)
        || bytes
            .iter()
            .any(|&b| b >= 0x80 || (is_split_whitespace_ascii(b) && b != b' '))
        || bytes.windows(2).any(|w| w == b"  ");
    if !needs_normalize {
        return std::borrow::Cow::Borrowed(condition_text);
    }
    let mut normalized = String::with_capacity(condition_text.len());
    for (index, part) in condition_text.split_whitespace().enumerate() {
        if index > 0 {
            normalized.push(' ');
        }
        normalized.push_str(part);
    }
    std::borrow::Cow::Owned(normalized)
}

fn function_result_contains_error(source: &str, node: Node<'_>) -> bool {
    if node
        .child_by_field_name("result")
        .and_then(|result| node_text(source, result))
        .is_some_and(contains_error_word)
    {
        return true;
    }

    let (start, end) = statement_header_range(source, node);
    let Some(header) = trimmed_text(source, start, end) else {
        return false;
    };
    header
        .rsplit_once(')')
        .is_some_and(|(_, result)| contains_error_word(result))
}

// Syntax-only heuristic: this flags obvious Go error branches, not exact path coverage.
fn is_go_error_path_heuristic(
    source: &str,
    condition_text: &str,
    branch_node: Option<Node<'_>>,
    function_returns_error: bool,
) -> bool {
    condition_implies_error_edge(condition_text, "true")
        || branch_body_returns_error(source, branch_node, function_returns_error)
}

fn condition_implies_error_edge(condition_text: &str, edge_label: &str) -> bool {
    // Every matching pattern (`err!=nil`, `err==nil`, `errors.is(`, `errors.as(`,
    // `error`) contains an ASCII `'e'`/`'E'`.
    if !condition_text
        .bytes()
        .any(|byte| byte == b'e' || byte == b'E')
    {
        return false;
    }
    let mut compact = String::with_capacity(condition_text.len());
    for ch in condition_text.chars() {
        if !ch.is_whitespace() {
            compact.push(ch.to_ascii_lowercase());
        }
    }
    match edge_label {
        "true" => {
            compact.contains("err!=nil")
                || compact.contains("errors.is(")
                || compact.contains("errors.as(")
                || condition_text.to_ascii_lowercase().contains("error")
        }
        "false" => compact.contains("err==nil"),
        _ => false,
    }
}

fn branch_body_returns_error(
    source: &str,
    branch_node: Option<Node<'_>>,
    function_returns_error: bool,
) -> bool {
    function_returns_error
        && branch_node.is_some_and(|node| subtree_returns_error_looking_value(source, node))
}

fn subtree_returns_error_looking_value(source: &str, root: Node<'_>) -> bool {
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if node.is_named() {
            if node.kind() == "return_statement" && return_statement_looks_error(source, node) {
                return true;
            }
            if cursor.goto_first_child() {
                continue;
            }
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return false;
            }
        }
    }
}

fn return_statement_looks_error(source: &str, node: Node<'_>) -> bool {
    let Some(returned) = node_text(source, node)
        .map(str::trim)
        .and_then(|text| text.strip_prefix("return"))
        .map(str::trim)
    else {
        return false;
    };

    returned
        .split(',')
        .map(str::trim)
        .any(error_value_looks_error)
}

fn error_value_looks_error(value: &str) -> bool {
    if !value.bytes().any(|byte| byte == b'e' || byte == b'E') {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    let trimmed = lower.trim_matches(|character: char| !character.is_ascii_alphanumeric());
    !matches!(trimmed, "" | "nil" | "true" | "false")
        && (trimmed == "err"
            || trimmed.starts_with("err")
            || trimmed.contains("error")
            || trimmed.contains("errors.")
            || trimmed.contains("fmt.errorf"))
}

fn contains_error_word(text: &str) -> bool {
    text.split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
        .any(|word| word == "error")
}

#[cfg(test)]
mod subtest_name_tests {
    use super::*;

    #[test]
    fn harvests_literal_t_run_names() {
        let src = r#"
package foo

import "testing"

func TestFoo(t *testing.T) {
    t.Run("case_a", func(t *testing.T) {})
    t.Run(`case_b`, func(t *testing.T) {})
}
"#;
        let mut db = LocalFactDb::new();
        let fid = db.add_file(
            std::path::PathBuf::from("x_test.go"),
            "x_test.go".to_string(),
            src.to_string(),
        );
        let _ = parse_go_file(&mut db, fid).unwrap();
        let names: Vec<_> = db.tests()[0].subtest_names.clone();
        assert_eq!(names, vec!["case_a".to_string(), "case_b".to_string()]);
        assert_eq!(db.tests()[0].subtest_count, 2);
    }
}

#[cfg(test)]
mod parser_identity_tests {
    use super::*;

    fn source() -> SourceFile {
        SourceFile::new(
            FileId::from_raw(0),
            std::path::PathBuf::from("payment.go"),
            "payment.go".to_string(),
            Language::Go,
            "package payment\n".into(),
            "0123456789abcdef".to_string(),
        )
    }

    /// The parser labels are compile-time constants, so the guard is on the
    /// derivation: the layer key's toolchain component must be exactly the one
    /// built from the live labels, and must move when either label moves.
    #[test]
    fn a_changed_parser_label_changes_the_go_syntax_layer_key() {
        let file = source();
        let key = go_syntax_layer_key(&[&file], false, false);

        assert_eq!(
            key.config_digest,
            Digest::absent(DigestKind::Config, GO_SYNTAX_CONFIG_ABSENT)
        );
        assert_eq!(
            key.toolchain_digest,
            go_parser_toolchain_digest(GO_PARSER_BACKEND, GO_PARSER_GRAMMAR)
        );
        for (backend, grammar) in [
            ("tree-sitter-0.0.0", GO_PARSER_GRAMMAR),
            (GO_PARSER_BACKEND, "tree-sitter-go-0.0.0"),
        ] {
            let moved = LayerCacheKeyParts {
                toolchain_digest: go_parser_toolchain_digest(backend, grammar),
                ..key.clone()
            };
            assert_ne!(moved, key);
        }
    }

    #[test]
    fn the_per_file_cache_key_carries_the_parser_identity() {
        let file = source();
        let key = go_file_cache_key(&file);
        assert_eq!(
            key.parser_identity,
            format!("{GO_PARSER_BACKEND}+{GO_PARSER_GRAMMAR}")
        );
        assert_eq!(key.config_hash, GO_SYNTAX_CONFIG_ABSENT);
        assert_eq!(key.rule_hash, GO_SYNTAX_RULE_ABSENT);
        assert_eq!(key.plan_hash, GO_SYNTAX_PLAN_ABSENT);

        let changed_source = SourceFile::new(
            file.id,
            file.path.clone(),
            file.relative_path.clone(),
            file.language,
            "package payment\nfunc changed() {}\n".into(),
            "fedcba9876543210".to_string(),
        );
        assert_ne!(go_file_cache_key(&changed_source), key);
        assert_ne!(
            go_syntax_layer_key(&[&changed_source], false, false),
            go_syntax_layer_key(&[&file], false, false)
        );
    }

    #[test]
    fn shared_layer_miss_reuses_precomputed_hashes_and_preserves_fallbacks() {
        use std::sync::Mutex;

        struct RecordingSharedCache {
            read_keys: Mutex<Vec<FileCacheKeyParts>>,
            write_keys: Mutex<Vec<FileCacheKeyParts>>,
        }

        impl RecordingSharedCache {
            fn new() -> Self {
                Self {
                    read_keys: Mutex::new(Vec::new()),
                    write_keys: Mutex::new(Vec::new()),
                }
            }
        }

        impl AnalysisCache for RecordingSharedCache {
            fn shares_syntax(&self) -> bool {
                true
            }

            fn read_file_json(
                &self,
                key: &FileCacheKeyParts,
            ) -> crate::analysis_api::FileCacheReadOutcome {
                self.read_keys.lock().unwrap().push(key.clone());
                crate::analysis_api::FileCacheReadOutcome {
                    status: FileCacheReadStatus::Miss,
                    value: None,
                }
            }

            fn write_file_json(
                &self,
                key: &FileCacheKeyParts,
                _bytes: &[u8],
            ) -> Result<(), String> {
                self.write_keys.lock().unwrap().push(key.clone());
                Ok(())
            }

            fn read_layer_json(
                &self,
                _key: &LayerCacheKeyParts,
                _validate: &mut dyn FnMut(&[u8], LayerCacheEntryDigests<'_>) -> bool,
            ) -> crate::analysis_api::LayerCacheReadOutcome {
                crate::analysis_api::LayerCacheReadOutcome {
                    status: LayerCacheReadStatus::Miss,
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
                Ok(LayerCacheWriteStatus::Written)
            }

            fn payload_digest_for_json_bytes(&self, payload: &[u8]) -> Result<Digest, String> {
                DisabledAnalysisCache.payload_digest_for_json_bytes(payload)
            }
        }

        // Precomputed shared digests are used directly instead of recomputing SHA-256.
        let portable_a = SourceFile::new(
            FileId::from_raw(0),
            std::path::PathBuf::from("/repo/src/a.go"),
            "src/a.go".to_string(),
            Language::Go,
            "package a\nfunc Alpha() {}\n".into(),
            "short-a".to_string(),
        );
        let portable_b = SourceFile::new(
            FileId::from_raw(1),
            std::path::PathBuf::from("/repo/src/b.go"),
            "src/b.go".to_string(),
            Language::Go,
            "package b\nfunc Beta() {}\n".into(),
            "short-b".to_string(),
        );
        let sentinel_a = "a".repeat(64);
        let sentinel_b = "b".repeat(64);
        let precomputed = [
            Digest {
                kind: DigestKind::SourceText,
                value: sentinel_a.clone(),
            },
            Digest {
                kind: DigestKind::SourceText,
                value: sentinel_b.clone(),
            },
        ];

        for parallel in [false, true] {
            let cache = RecordingSharedCache::new();
            let payload = parse_go_syntax_layer_payload(
                &[&portable_a, &portable_b],
                &cache,
                Some(&precomputed),
                parallel,
            );
            assert_eq!(payload.files.len(), 2);
            let mut read_hashes = cache
                .read_keys
                .lock()
                .unwrap()
                .iter()
                .map(|key| (key.relative_path.clone(), key.content_hash.clone()))
                .collect::<Vec<_>>();
            read_hashes.sort();
            assert_eq!(
                read_hashes,
                vec![
                    ("src/a.go".to_string(), sentinel_a.clone()),
                    ("src/b.go".to_string(), sentinel_b.clone()),
                ]
            );
            let mut write_hashes = cache
                .write_keys
                .lock()
                .unwrap()
                .iter()
                .map(|key| (key.relative_path.clone(), key.content_hash.clone()))
                .collect::<Vec<_>>();
            write_hashes.sort();
            assert_eq!(write_hashes, read_hashes);
        }

        // Nonportable-path fallback: empty layer input_digests must still parse all files
        // and fall back to per-file shared_syntax_hash().
        let nonportable = SourceFile::new(
            FileId::from_raw(2),
            std::path::PathBuf::from("/outside/escape.go"),
            "../escape.go".to_string(),
            Language::Go,
            "package escape\nfunc Escape() {}\n".into(),
            "short-escape".to_string(),
        );
        for parallel in [false, true] {
            let cache = RecordingSharedCache::new();
            let mut db = LocalFactDb::new();
            db.add_source_file_from(&portable_a);
            db.add_source_file_from(&nonportable);
            let owned = db.files().to_vec();
            let refs = owned.iter().collect::<Vec<_>>();
            let result = analyze_files_with_plan_options_and_cache_stats(
                &mut db, &refs, &cache, "cfg", "rule", "plan", parallel,
            );
            assert!(result.diagnostics.is_empty());
            assert_eq!(db.functions().len(), 2);
            let mut observed = cache
                .read_keys
                .lock()
                .unwrap()
                .iter()
                .map(|key| (key.relative_path.clone(), key.content_hash.clone()))
                .collect::<Vec<_>>();
            observed.sort();
            assert_eq!(
                observed,
                vec![
                    ("../escape.go".to_string(), String::new()),
                    (
                        "src/a.go".to_string(),
                        portable_a.shared_syntax_hash().unwrap()
                    ),
                ]
            );
        }

        // Duplicate-path fallback: empty layer input_digests must not drop any file.
        let duplicate_a = SourceFile::new(
            FileId::from_raw(3),
            std::path::PathBuf::from("/repo/src/a.go"),
            "src/a.go".to_string(),
            Language::Go,
            "package a\nfunc AlphaTwo() {}\n".into(),
            "short-a-2".to_string(),
        );
        for parallel in [false, true] {
            let cache = RecordingSharedCache::new();
            let payload = parse_go_syntax_layer_payload(
                &[&portable_a, &duplicate_a],
                &cache,
                go_syntax_layer_key(&[&portable_a, &duplicate_a], true, parallel)
                    .shared_source_digests(true, 2),
                parallel,
            );
            assert_eq!(payload.files.len(), 2);
            let mut observed = cache
                .read_keys
                .lock()
                .unwrap()
                .iter()
                .map(|key| key.content_hash.clone())
                .collect::<Vec<_>>();
            observed.sort();
            let mut expected = vec![
                portable_a.shared_syntax_hash().unwrap(),
                duplicate_a.shared_syntax_hash().unwrap(),
            ];
            expected.sort();
            assert_eq!(observed, expected);
        }
    }
}

#[cfg(test)]
mod layer_digest_tests {
    use super::*;
    use crate::go::local_db::LocalFactDb;
    use crate::go::test_cache::FsAnalysisCache;
    use std::sync::atomic::{AtomicU64, Ordering};

    static CACHE_ROOT_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_cache_root() -> std::path::PathBuf {
        let sequence = CACHE_ROOT_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "polint-go-layer-digest-{}-{sequence}",
            std::process::id()
        ))
    }

    fn payload_for(source: &str) -> (LocalFactDb, SyntaxLayerPayload) {
        let mut db = LocalFactDb::new();
        FactDatabase::add_file(
            &mut db,
            std::path::PathBuf::from("main.go"),
            "main.go".to_string(),
            source.to_string(),
        );
        let owned = db.files().to_vec();
        let files = owned.iter().collect::<Vec<_>>();
        let payload = parse_go_syntax_layer_payload(&files, &DisabledAnalysisCache, None, false);
        (db, payload)
    }

    #[test]
    fn native_output_digest_survives_a_validated_write_and_read() {
        let cache_root = unique_cache_root();
        let cache = FsAnalysisCache::new(cache_root.join("analysis"), true);
        let (db, payload) = payload_for("package main\nfunc main() {}\n");
        let owned = db.files().to_vec();
        let files = owned.iter().collect::<Vec<_>>();
        let layer_key = go_syntax_layer_key(&files, false, false);

        let mut stats = CacheStats::default();
        let mut write_diagnostics = Vec::new();
        let written = write_syntax_layer_payload(
            &cache,
            &layer_key,
            &payload,
            &mut stats,
            &mut write_diagnostics,
        )
        .expect("layer cache write records an output digest");
        assert!(write_diagnostics.is_empty());

        let mut validated_digest = None;
        let read = {
            let mut validate = |bytes: &[u8], digests: LayerCacheEntryDigests<'_>| -> bool {
                let payload = decode_syntax_layer_payload(bytes).expect("written payload parses");
                let recorded = payload
                    .output_digest
                    .clone()
                    .expect("written payload records its native output identity");
                let recomputed = go_syntax_output_digest_for_payload(&payload)
                    .expect("written payload can be independently digested");
                assert_eq!(recorded, recomputed);
                validated_digest = Some(recorded);
                validate_syntax_layer_payload(&payload, digests, GO_SYNTAX_LAYER_SCHEMA, &files)
            };
            cache.read_layer_json(&layer_key, &mut validate)
        };

        assert_eq!(read.status, LayerCacheReadStatus::Hit);
        let validated_digest = validated_digest.expect("a hit runs the validator");
        assert_eq!(read.output_digest, Some(written));
        assert_eq!(read.output_digest, Some(validated_digest));

        std::fs::remove_dir_all(&cache_root).ok();
    }

    /// A blob swapped for a different but well-formed payload must not be
    /// accepted: the payload-digest gate has to fire before the validator sees
    /// bytes the manifest does not describe.
    #[test]
    fn a_substituted_payload_is_evicted_rather_than_reused() {
        let cache_root = unique_cache_root();
        let cache = FsAnalysisCache::new(cache_root.join("analysis"), true);
        let (db, payload) = payload_for("package main\nfunc main() {}\n");
        let owned = db.files().to_vec();
        let files = owned.iter().collect::<Vec<_>>();
        let layer_key = go_syntax_layer_key(&files, false, false);

        let mut stats = CacheStats::default();
        let mut write_diagnostics = Vec::new();
        write_syntax_layer_payload(
            &cache,
            &layer_key,
            &payload,
            &mut stats,
            &mut write_diagnostics,
        )
        .expect("layer cache write records an output digest");

        let (_, other) = payload_for("package main\nfunc other() {}\n");
        let payload_bytes = encode_syntax_layer_payload(&payload).expect("payload serializes");
        let payload_digest = DisabledAnalysisCache
            .payload_digest_for_json_bytes(&payload_bytes)
            .expect("payload digest");
        let blob = cache_root
            .join("layers")
            .join("blobs")
            .join(format!("{}.bin", payload_digest.value));
        std::fs::write(
            &blob,
            encode_syntax_layer_payload(&other).expect("substitute payload serializes"),
        )
        .expect("write substituted blob");

        let read = {
            let mut validate = |bytes: &[u8], digests: LayerCacheEntryDigests<'_>| -> bool {
                let Ok(payload) = decode_syntax_layer_payload(bytes) else {
                    return false;
                };
                validate_syntax_layer_payload(&payload, digests, GO_SYNTAX_LAYER_SCHEMA, &files)
            };
            cache.read_layer_json(&layer_key, &mut validate)
        };

        assert_eq!(read.status, LayerCacheReadStatus::InvalidEvicted);

        std::fs::remove_dir_all(&cache_root).ok();
    }
}

#[cfg(test)]
mod deferred_metadata_tests {
    use super::*;
    use crate::analysis_api::{FactMeta, FactRef};
    use crate::core::AnalysisDb;

    const SOURCES: [(&str, &str); 2] = [
        (
            "svc/a.go",
            "package svc\n\nimport (\n\t\"errors\"\n\t\"fmt\"\n)\n\ntype Row struct{ Name string }\n\nfunc Check(x int) error {\n\tif x > 0 {\n\t\treturn fmt.Errorf(\"positive %d\", x)\n\t}\n\tfor i := 0; i < x; i++ {\n\t\t_ = i\n\t}\n\treturn errors.New(\"done\")\n}\n",
        ),
        (
            "svc/a_test.go",
            "package svc\n\nimport \"testing\"\n\nfunc TestCheck(t *testing.T) {\n\tcases := []struct{ in int }{{in: 1}, {in: 2}}\n\tfor _, c := range cases {\n\t\tt.Run(\"case\", func(t *testing.T) {\n\t\t\tif Check(c.in) == nil {\n\t\t\t\tt.Fatal(\"want error\")\n\t\t\t}\n\t\t})\n\t}\n}\n",
        ),
    ];

    fn parsed() -> Vec<(&'static str, &'static str, CachedFileFacts)> {
        SOURCES
            .iter()
            .map(|(path, source)| {
                let mut local = LocalFactDb::new();
                let file = local.add_file(
                    std::path::PathBuf::from(path),
                    (*path).to_string(),
                    (*source).to_string(),
                );
                parse_go_file(&mut local, file).expect("parse go");
                (*path, *source, local.facts_for_file(file))
            })
            .collect()
    }

    /// A database with a stable-key interner of its own: the one test builds
    /// share process-wide hands every database the same id for the same key,
    /// whatever order each interned in.
    fn database() -> AnalysisDb {
        let mut db = AnalysisDb::new();
        db.stable_keys = crate::core::StableKeyInterner::default();
        db
    }

    /// Loads every file, then restores their facts: the kernel's order.
    fn load_and_restore(db: &mut AnalysisDb, defer: bool) {
        let files = parsed()
            .into_iter()
            .map(|(path, source, facts)| {
                let file = db.add_file(path.into(), path.to_string(), source.to_string());
                (file, facts)
            })
            .collect::<Vec<_>>();
        if defer {
            db.defer_syntax_fact_metadata();
        }
        for (file, facts) in files {
            db.restore_file_facts(file, facts);
        }
    }

    fn restore(defer: bool) -> AnalysisDb {
        let mut db = database();
        load_and_restore(&mut db, defer);
        db
    }

    fn metadata_rows(db: &AnalysisDb) -> Vec<(FactRef, String, FactMeta)> {
        db.fact_meta()
            .rows()
            .map(|(reference, metadata)| {
                let key = db.resolve_stable_key(metadata.stable_key).to_string();
                (reference, key, metadata.clone())
            })
            .collect()
    }

    fn json<T: serde::Serialize>(facts: &[T]) -> String {
        serde_json::to_string(facts).expect("facts serialize")
    }

    #[test]
    fn deferred_metadata_records_what_an_eager_restore_records() {
        let eager = restore(false);
        let mut deferred = restore(true);
        assert!(deferred.deferred_syntax_metadata_len() > 0);
        assert!(metadata_rows(&deferred).len() < metadata_rows(&eager).len());

        deferred.record_deferred_syntax_metadata();
        assert_eq!(deferred.deferred_syntax_metadata_len(), 0);
        assert_eq!(metadata_rows(&deferred), metadata_rows(&eager));
        assert_eq!(json(deferred.packages()), json(eager.packages()));
        assert_eq!(json(deferred.functions()), json(eager.functions()));
        assert_eq!(json(deferred.imports()), json(eager.imports()));
        assert_eq!(json(deferred.branches()), json(eager.branches()));
        assert_eq!(json(deferred.tests()), json(eager.tests()));
        assert_eq!(
            json(deferred.string_literals()),
            json(eager.string_literals())
        );
        assert_eq!(json(deferred.go_types()), json(eager.go_types()));
    }

    #[test]
    fn restores_after_recording_are_eager_again() {
        let mut db = database();
        db.defer_syntax_fact_metadata();
        db.record_deferred_syntax_metadata();
        load_and_restore(&mut db, false);
        assert_eq!(db.deferred_syntax_metadata_len(), 0);
        assert_eq!(metadata_rows(&db), metadata_rows(&restore(false)));
    }
}

#[cfg(test)]
mod multi_pass_reference;

#[cfg(test)]
mod single_pass_oracle_tests;
