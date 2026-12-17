//! [`crate::analysis_api::AnalysisCache`] adapter over the facade disk cache.

use std::sync::Arc;

use crate::analysis_api::{
    AnalysisCache, Digest, FileCacheBatch, FileCacheKeyParts, FileCacheReadOutcome,
    FileCacheReadStatus, LayerCacheBatch, LayerCacheEntryDigests, LayerCacheKeyParts,
    LayerCacheKind, LayerCachePrecision, LayerCacheReadOutcome, LayerCacheReadStatus,
    LayerCacheWriteStatus,
};

use super::shared_syntax::{SharedLayers, SharedSyntax};
use crate::analysis_kernel::incremental::{
    CacheNode, DependencyEdge, DependencyKind, LayerCacheManifest,
    LayerCacheReadStatus as FacadeLayerReadStatus, LayerCacheStoreBatch,
    LayerCacheWriteStatus as FacadeLayerWriteStatus, LayerKey, LayerKind, PrecisionTier, ShapeKind,
};
use crate::cache::{BinaryFileCacheBatch, Cache, CacheKey, CacheReadStatus};

/// Arc-wrapped adapter so [`crate::analysis_kernel::host::FacadeHostServices`] can share it.
pub(crate) type SharedAnalysisCache = Arc<CacheAnalysisCache>;

#[derive(Debug)]
pub(crate) struct CacheAnalysisCache {
    cache: Cache,
    shared: Option<SharedSyntax>,
}

impl CacheAnalysisCache {
    pub(crate) fn new(cache: Cache) -> SharedAnalysisCache {
        let shared = cache
            .repo_root
            .as_deref()
            .filter(|_| cache.enabled)
            .and_then(SharedSyntax::open);
        Arc::new(Self { cache, shared })
    }

    pub(crate) fn local_only(cache: Cache) -> SharedAnalysisCache {
        Arc::new(Self {
            cache,
            shared: None,
        })
    }
}

impl AnalysisCache for CacheAnalysisCache {
    fn is_enabled(&self) -> bool {
        self.cache.is_enabled()
    }

    fn shares_syntax(&self) -> bool {
        self.shared.is_some()
    }

    fn read_file_json(&self, key: &FileCacheKeyParts) -> FileCacheReadOutcome {
        let facade_key = CacheKey::for_file(
            &key.relative_path,
            &key.content_hash,
            &key.config_hash,
            &key.rule_hash,
            &key.plan_hash,
            &key.schema,
            &key.parser_identity,
        );
        let read = self.cache.read_json_bytes_with_status(&facade_key);
        let status = match read.status {
            CacheReadStatus::Disabled => FileCacheReadStatus::Disabled,
            CacheReadStatus::Miss => FileCacheReadStatus::Miss,
            CacheReadStatus::Hit => FileCacheReadStatus::Hit,
            CacheReadStatus::InvalidEvicted => FileCacheReadStatus::InvalidEvicted,
        };
        FileCacheReadOutcome {
            status,
            value: read.value,
        }
    }

    fn write_file_json(&self, key: &FileCacheKeyParts, bytes: &[u8]) -> Result<(), String> {
        let facade_key = CacheKey::for_file(
            &key.relative_path,
            &key.content_hash,
            &key.config_hash,
            &key.rule_hash,
            &key.plan_hash,
            &key.schema,
            &key.parser_identity,
        );
        self.cache
            .write_json_bytes_with_status(&facade_key, bytes)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn open_file_cache_batch(&self) -> Box<dyn FileCacheBatch + '_> {
        if let Some(shared) = &self.shared {
            return shared.file_batch();
        }
        Box::new(CacheBinaryFileBatch(self.cache.open_binary_batch()))
    }

    fn open_layer_cache_batch(&self) -> Box<dyn LayerCacheBatch + '_> {
        if let Some(shared) = &self.shared {
            return Box::new(SharedLayerCacheBatch(shared.layer_batch()));
        }
        Box::new(LocalLayerCacheBatch(
            self.cache.layer_cache_store().into_batch(),
        ))
    }

    fn read_layer_json(
        &self,
        key: &LayerCacheKeyParts,
        validate: &mut dyn FnMut(&[u8], LayerCacheEntryDigests<'_>) -> bool,
    ) -> LayerCacheReadOutcome {
        let layer_key = to_layer_key(key);
        if let Some(shared) = &self.shared {
            return shared.read_layer(&layer_key, validate);
        }
        let store = self.cache.layer_cache_store();
        let read = store.read_json_bytes_validated(&layer_key, |bytes, manifest| {
            validate(
                bytes,
                LayerCacheEntryDigests {
                    output: Some(&manifest.output_digest),
                    payload: Some(&manifest.payload_digest),
                },
            )
        });
        LayerCacheReadOutcome {
            status: map_layer_read_status(read.status),
            output_digest: read.output_digest,
            payload_digest: read.payload_digest,
            value: read.value,
        }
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
        let layer_key = to_layer_key(key);
        if let Some(shared) = &self.shared {
            if precision != LayerCachePrecision::Syntax || validation != "native_trusted" {
                return Ok(LayerCacheWriteStatus::BypassedDisabled);
            }
            return Ok(shared.write_layer(&layer_key, output_digest, payload));
        }
        let manifest = build_local_layer_manifest(
            layer_key,
            output_digest,
            payload_digest,
            precision,
            validation,
        );
        let store = self.cache.layer_cache_store();
        match store.write_json_bytes(&manifest, payload) {
            Ok(FacadeLayerWriteStatus::Written) => Ok(LayerCacheWriteStatus::Written),
            Ok(FacadeLayerWriteStatus::BypassedDisabled) => {
                Ok(LayerCacheWriteStatus::BypassedDisabled)
            }
            Err(error) => Err(error.to_string()),
        }
    }

    fn payload_digest_for_json_bytes(&self, payload: &[u8]) -> Result<Digest, String> {
        crate::analysis_kernel::incremental::LayerCacheStore::payload_digest_for_json_bytes(payload)
            .map_err(|error| error.to_string())
    }
}

struct CacheBinaryFileBatch(BinaryFileCacheBatch);

impl FileCacheBatch for CacheBinaryFileBatch {
    fn read_file(&self, key: &FileCacheKeyParts) -> FileCacheReadOutcome {
        let facade_key = CacheKey::for_file(
            &key.relative_path,
            &key.content_hash,
            &key.config_hash,
            &key.rule_hash,
            &key.plan_hash,
            &key.schema,
            &key.parser_identity,
        );
        let read = self.0.read_bytes_with_status(&facade_key);
        let status = match read.status {
            CacheReadStatus::Disabled => FileCacheReadStatus::Disabled,
            CacheReadStatus::Miss => FileCacheReadStatus::Miss,
            CacheReadStatus::Hit => FileCacheReadStatus::Hit,
            CacheReadStatus::InvalidEvicted => FileCacheReadStatus::InvalidEvicted,
        };
        FileCacheReadOutcome {
            status,
            value: read.value,
        }
    }

    fn write_file(&self, key: &FileCacheKeyParts, bytes: &[u8]) -> Result<(), String> {
        let facade_key = CacheKey::for_file(
            &key.relative_path,
            &key.content_hash,
            &key.config_hash,
            &key.rule_hash,
            &key.plan_hash,
            &key.schema,
            &key.parser_identity,
        );
        self.0
            .write_bytes_with_status(&facade_key, bytes)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

fn build_local_layer_manifest(
    layer_key: LayerKey,
    output_digest: &Digest,
    payload_digest: &Digest,
    precision: LayerCachePrecision,
    validation: &str,
) -> LayerCacheManifest {
    let precision = match precision {
        LayerCachePrecision::Syntax => PrecisionTier::Syntax,
        LayerCachePrecision::SetupAware => PrecisionTier::SetupAware,
        LayerCachePrecision::Exact => PrecisionTier::Exact,
    };
    let dependencies = layer_key
        .input_digests
        .iter()
        .map(|digest| DependencyEdge {
            from: CacheNode::Input("syntax-layer".to_string()),
            to: CacheNode::Input(format!("syntax-input:{digest}")),
            kind: DependencyKind::SourceText,
            required_shape: ShapeKind::Content,
        })
        .collect();
    LayerCacheManifest::new(
        layer_key,
        output_digest.clone(),
        payload_digest.clone(),
        dependencies,
        precision,
        validation,
        Vec::new(),
    )
}

fn map_layer_read_status(status: FacadeLayerReadStatus) -> LayerCacheReadStatus {
    match status {
        FacadeLayerReadStatus::Hit => LayerCacheReadStatus::Hit,
        FacadeLayerReadStatus::Miss => LayerCacheReadStatus::Miss,
        FacadeLayerReadStatus::InvalidEvicted => LayerCacheReadStatus::InvalidEvicted,
        FacadeLayerReadStatus::BypassedDisabled => LayerCacheReadStatus::BypassedDisabled,
    }
}

struct SharedLayerCacheBatch<'a>(SharedLayers<'a>);

impl LayerCacheBatch for SharedLayerCacheBatch<'_> {
    fn read_layer_json(
        &self,
        key: &LayerCacheKeyParts,
        validate: &mut dyn FnMut(&[u8], LayerCacheEntryDigests<'_>) -> bool,
    ) -> LayerCacheReadOutcome {
        let layer_key = to_layer_key(key);
        self.0.read_layer(&layer_key, validate)
    }

    fn write_layer_json(
        &self,
        key: &LayerCacheKeyParts,
        output_digest: &Digest,
        _payload_digest: &Digest,
        precision: LayerCachePrecision,
        validation: &str,
        payload: &[u8],
    ) -> Result<LayerCacheWriteStatus, String> {
        if precision != LayerCachePrecision::Syntax || validation != "native_trusted" {
            return Ok(LayerCacheWriteStatus::BypassedDisabled);
        }
        let layer_key = to_layer_key(key);
        Ok(self.0.write_layer(&layer_key, output_digest, payload))
    }
}

struct LocalLayerCacheBatch(LayerCacheStoreBatch);

impl LayerCacheBatch for LocalLayerCacheBatch {
    fn read_layer_json(
        &self,
        key: &LayerCacheKeyParts,
        validate: &mut dyn FnMut(&[u8], LayerCacheEntryDigests<'_>) -> bool,
    ) -> LayerCacheReadOutcome {
        let layer_key = to_layer_key(key);
        let read = self
            .0
            .read_json_bytes_validated(&layer_key, |bytes, manifest| {
                validate(
                    bytes,
                    LayerCacheEntryDigests {
                        output: Some(&manifest.output_digest),
                        payload: Some(&manifest.payload_digest),
                    },
                )
            });
        LayerCacheReadOutcome {
            status: map_layer_read_status(read.status),
            output_digest: read.output_digest,
            payload_digest: read.payload_digest,
            value: read.value,
        }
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
        let layer_key = to_layer_key(key);
        let manifest = build_local_layer_manifest(
            layer_key,
            output_digest,
            payload_digest,
            precision,
            validation,
        );
        match self.0.write_json_bytes(&manifest, payload) {
            Ok(FacadeLayerWriteStatus::Written) => Ok(LayerCacheWriteStatus::Written),
            Ok(FacadeLayerWriteStatus::BypassedDisabled) => {
                Ok(LayerCacheWriteStatus::BypassedDisabled)
            }
            Err(error) => Err(error.to_string()),
        }
    }

    fn finish(self: Box<Self>) {
        self.0.finish();
    }
}

fn to_layer_key(key: &LayerCacheKeyParts) -> LayerKey {
    let layer_kind = match key.layer_kind {
        LayerCacheKind::GoSyntax => LayerKind::GoSyntax,
        LayerCacheKind::TsSyntax => LayerKind::TsSyntax,
    };
    LayerKey::syntax_layer_key(
        layer_kind,
        key.provider_id.clone(),
        key.provider_version.clone(),
        key.schema_version.clone(),
        key.shard.clone(),
        key.input_digests.clone(),
        key.config_digest.clone(),
        key.lifecycle_digest.clone(),
        key.toolchain_digest.clone(),
        key.parameter_digest.clone(),
    )
}
