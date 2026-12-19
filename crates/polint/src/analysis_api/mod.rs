//! Cross-crate analysis contracts for polint.
//!
//! Depends only on `polint-core` and `polint-ir`. Must not import concrete analyses or frontends.

#[cfg(feature = "engine")]
mod cache_api;
#[cfg(feature = "engine")]
mod callable_names;
#[cfg(feature = "engine")]
mod digest;
#[cfg(feature = "engine")]
mod fact_store;
#[cfg(feature = "engine")]
mod metadata;
mod module_facts;
#[cfg(feature = "engine")]
mod parser_identity;
#[cfg(feature = "engine")]
mod provider;
mod source_file;
mod symbol_facts;
mod syntax_facts;

#[cfg(feature = "engine")]
pub use cache_api::{
    AnalysisCache, DisabledAnalysisCache, FileCacheBatch, FileCacheKeyParts, FileCacheReadOutcome,
    FileCacheReadStatus, LayerCacheEntryDigests, LayerCacheKeyParts, LayerCacheKind,
    LayerCachePrecision, LayerCacheReadOutcome, LayerCacheReadStatus, LayerCacheWriteStatus,
};
#[cfg(feature = "engine")]
pub(crate) use cache_api::{
    LayerCacheBatch, LayerShard, SYNTAX_SHARD_COUNT, SYNTAX_SHARD_LAYOUT, SyntaxFileAnalysis,
    SyntaxLayerFile, SyntaxLayerPayload, SyntaxShardDriver, decode_syntax_layer_payload,
    encode_syntax_layer_payload, is_portable_relative_path, parse_syntax_shard_payload_with_batch,
    portable_parser_diagnostics, run_sharded_syntax_provider, syntax_provider_output_digest,
    syntax_shard_bucket, syntax_shard_output_digest, validate_syntax_layer_payload,
    write_syntax_layer_payload_to_batch,
};
#[cfg(feature = "engine")]
pub use callable_names::{
    ANONYMOUS_CALLABLE_PREFIX, anonymous_callable_name, is_anonymous_callable_name,
};
#[cfg(feature = "engine")]
pub(crate) use digest::DigestParts;
#[cfg(feature = "engine")]
pub use digest::{
    CacheStats, Digest, DigestBuilder, DigestKind, FileSnapshot, GoLifecycleSnapshot,
    INPUT_SNAPSHOT_SCHEMA_VERSION, InputComponent, InputComponentStatus, InputSnapshot, LayerKind,
    PrecisionTier, ProviderSchemaSnapshot, QueryKey, TsJsLifecycleSnapshot,
};
#[cfg(feature = "engine")]
pub use fact_store::{FactStore, FactStoreEntry};
#[cfg(feature = "lang-typescript")]
pub(crate) use metadata::frontend_key_text;
#[cfg(feature = "engine")]
pub use metadata::{
    FactConfidence, FactFamily, FactMeta, FactMetaInsert, FactMetaStore, FactPrecision, FactRef,
    MissingFactMeta, StableKeyConflict, StableKeyOwner, ValidationStatus, compact_key_reference,
    stable_key_from_parts, stable_key_text_from_parts, write_stable_key_text,
};
pub use module_facts::{
    ModuleEdge, ModuleEdgeKind, ModuleNode, ModuleNodeKind, ResolutionPrecision, ResolutionStatus,
    ResolvedImportFact, UnresolvedReason,
};
#[cfg(feature = "engine")]
pub use parser_identity::{
    GO_PARSER_BACKEND, GO_PARSER_GRAMMAR, TS_MODULE_RESOLVER, TS_PARSER_BACKEND,
    engine_parser_identity,
};
#[cfg(feature = "engine")]
pub use provider::{
    CachePolicy, CaptureEnrichment, FactDatabase, HostAttachment, NullCaptureEnrichment,
    NullHostAttachment, PrecisionCeiling, Provider, ProviderCtx, ProviderExecution,
    ProviderFailureReason, ProviderFailureStage, ProviderHostServices, ProviderKind,
    ProviderManifest, ProviderRunResult, SchemaVersion,
};
pub use source_file::SourceFile;
pub use symbol_facts::{
    ComplexityMetricFact, DefinitionFact, DefinitionKind, FileMetricFact, FunctionMetricFact,
    ReferenceFact, ReferenceKind, SymbolFact, SymbolKind, SymbolNamespace, SymbolPrecision,
    SymbolResolutionStatus,
};
#[cfg(feature = "engine")]
pub use symbol_facts::{
    ScopeId, SemanticImportFact, SemanticImportId, SemanticImportKind, SemanticStatus,
};
pub(crate) use syntax_facts::ImportSyntax;
pub use syntax_facts::{
    BranchObligation, CoverageFact, FunctionFact, GoTypeDeclFact, GoTypeDeclKind, ImportFact,
    JsxAttributeFact, PackageFact, StringLiteralFact, TestFact, TsClassFact, TsComponentFact,
};
#[cfg(feature = "engine")]
pub use syntax_facts::{
    CachedFileAnalysis, CachedFileFacts, TS_JS_MODULE_FUNCTION_NAME,
    is_synthetic_ts_js_module_function,
};

/// MIR identifiers shared with analysis contracts.
#[cfg(feature = "engine")]
pub use crate::ir::{MirBodyId, PlaceId};
