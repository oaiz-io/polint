//! Compact, lossless, verifiable binary framing (`PLPG`) for stored TS/JS
//! package graphs.
//!
//! Layout (92-byte header, all integers little-endian):
//! - `0..4`   magic `PLPG`
//! - `4..6`   format version (`u16` = 1)
//! - `6..8`   codec id (`u16` = 1: PLF1 + single-frame level-3 zstd)
//! - `8..12`  graph schema (`u32` = [`PACKAGE_GRAPH_SCHEMA`])
//! - `12..44` expected canonical [`GraphKey`] (32 bytes)
//! - `44..52` uncompressed PLF1 payload length (`u64`)
//! - `52..60` compressed frame length (`u64`)
//! - `60..92` SHA-256 over bytes `0..60` followed by compressed bytes `92..`
//! - `92..`   single zstd frame compressing the PLF1 bytes of the graph
//!
//! Readers verify header fields, exact sizes, expected key, and checksum before
//! decompressing, stream-bound decompression against [`PLPG_MAX_EXPANDED_BYTES`]
//! and exact `raw_len`, reject concatenated frames or trailing bytes, verify the
//! embedded identity matches the expected key, and validate every internal graph
//! reference before any caller projects or indexes the graph.

use std::collections::{BTreeMap, BTreeSet};

#[cfg(feature = "lang-typescript")]
use std::io::{Read as _, Write as _};

use sha2::{Digest as _, Sha256};
use thiserror::Error;

use crate::analysis_neutral::package_graph::{
    ConstraintEntry, GraphKey, NodeRole, PACKAGE_GRAPH_PRODUCER, PACKAGE_GRAPH_SCHEMA,
    PLPG_HEADER_LEN, PLPG_MAX_COMPRESSED_BYTES, PackageIdentity,
};
use crate::analysis_neutral::points_to::facts::PointsToBudgetStatus;
use crate::ts::points_to::package_graph::TsPackageGraph;
use crate::ts::semantic_graph_build::TsRequestResolution;

/// Magic bytes identifying a stored package graph object.
pub(crate) const PLPG_MAGIC: [u8; 4] = *b"PLPG";
/// Container framing format revision.
pub(crate) const PLPG_FORMAT_VERSION: u16 = 1;
/// Payload codec identifier: `PLF1` compressed in one level-3 zstd frame.
pub(crate) const PLPG_CODEC_PLF1_ZSTD: u16 = 1;
/// Single-threaded zstd compression level.
#[cfg(feature = "lang-typescript")]
pub(crate) const PLPG_ZSTD_LEVEL: i32 = 3;
/// Maximum expanded PLF1 payload size accepted (512 MiB).
pub(crate) const PLPG_MAX_EXPANDED_BYTES: u64 = 512 * 1_048_576;

#[derive(Debug, Error, PartialEq, Eq)]
pub(crate) enum PackageGraphCodecError {
    #[error("package graph object too small ({len} bytes, need at least {PLPG_HEADER_LEN})")]
    TooShort { len: usize },
    #[error("invalid PLPG magic header")]
    InvalidMagic,
    #[error("unsupported PLPG format version {0}")]
    UnsupportedFormat(u16),
    #[error("unsupported PLPG codec {0}")]
    UnsupportedCodec(u16),
    #[error("package graph schema mismatch: found {found}, expected {expected}")]
    SchemaMismatch { found: u32, expected: u32 },
    #[error("package graph key mismatch: header does not match expected key")]
    KeyMismatch,
    #[error("package graph compressed payload length mismatch: header {header}, actual {actual}")]
    StoredLengthMismatch { header: u64, actual: u64 },
    #[error("package graph compressed object exceeds limit ({len} > {PLPG_MAX_COMPRESSED_BYTES})")]
    CompressedTooLarge { len: u64 },
    #[error("package graph expanded payload exceeds limit ({len} > {PLPG_MAX_EXPANDED_BYTES})")]
    ExpandedTooLarge { len: u64 },
    #[error("package graph expanded length is zero")]
    EmptyPayload,
    #[error("package graph checksum mismatch")]
    ChecksumMismatch,
    #[error("package graph zstd compression failed: {0}")]
    Compression(String),
    #[error("package graph zstd decompression failed: {0}")]
    Decompression(String),
    #[error("package graph decompressed size mismatch: header {header}, actual {actual}")]
    ExpandedLengthMismatch { header: u64, actual: u64 },
    #[error("package graph compressed stream contains trailing bytes or concatenated frames")]
    TrailingCompressedBytes,
    #[error("package graph PLF1 encode/decode failed: {0}")]
    PlfCodec(String),
    #[error("package graph embedded identity mismatch: {0}")]
    IdentityMismatch(String),
    #[error("package graph failed structural validation: {0}")]
    InvalidGraph(String),
}

fn header_and_frame_checksum(prefix_60: &[u8], compressed: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(prefix_60);
    hasher.update(compressed);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Encodes and frames a validated [`TsPackageGraph`] into `PLPG` bytes.
#[cfg(feature = "lang-typescript")]
pub(crate) fn encode_ts_package_graph(
    graph: &TsPackageGraph,
    expected_key: &GraphKey,
) -> Result<Vec<u8>, PackageGraphCodecError> {
    if graph.identity.producer != PACKAGE_GRAPH_PRODUCER {
        return Err(PackageGraphCodecError::IdentityMismatch(format!(
            "unexpected producer `{}`",
            graph.identity.producer
        )));
    }
    if graph.identity.schema != PACKAGE_GRAPH_SCHEMA {
        return Err(PackageGraphCodecError::SchemaMismatch {
            found: graph.identity.schema,
            expected: PACKAGE_GRAPH_SCHEMA,
        });
    }
    if graph.identity.key() != *expected_key {
        return Err(PackageGraphCodecError::KeyMismatch);
    }
    validate_ts_package_graph(graph, None, None)?;

    let raw = crate::bin_codec::fast_to_vec_with_capacity(graph, 4096)
        .map_err(|e| PackageGraphCodecError::PlfCodec(e.to_string()))?;
    let raw_len = raw.len() as u64;
    if raw_len == 0 {
        return Err(PackageGraphCodecError::EmptyPayload);
    }
    if raw_len > PLPG_MAX_EXPANDED_BYTES {
        return Err(PackageGraphCodecError::ExpandedTooLarge { len: raw_len });
    }

    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), PLPG_ZSTD_LEVEL)
        .map_err(|e| PackageGraphCodecError::Compression(e.to_string()))?;
    encoder
        .set_pledged_src_size(Some(raw_len))
        .map_err(|e| PackageGraphCodecError::Compression(e.to_string()))?;
    encoder
        .include_checksum(false)
        .map_err(|e| PackageGraphCodecError::Compression(e.to_string()))?;
    encoder
        .write_all(&raw)
        .map_err(|e| PackageGraphCodecError::Compression(e.to_string()))?;
    let compressed = encoder
        .finish()
        .map_err(|e| PackageGraphCodecError::Compression(e.to_string()))?;

    let stored_len = compressed.len() as u64;
    if stored_len > PLPG_MAX_COMPRESSED_BYTES {
        return Err(PackageGraphCodecError::CompressedTooLarge { len: stored_len });
    }

    let mut out = Vec::with_capacity(PLPG_HEADER_LEN + compressed.len());
    out.extend_from_slice(&PLPG_MAGIC);
    out.extend_from_slice(&PLPG_FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&PLPG_CODEC_PLF1_ZSTD.to_le_bytes());
    out.extend_from_slice(&PACKAGE_GRAPH_SCHEMA.to_le_bytes());
    out.extend_from_slice(expected_key.as_bytes());
    out.extend_from_slice(&raw_len.to_le_bytes());
    out.extend_from_slice(&stored_len.to_le_bytes());
    debug_assert_eq!(out.len(), 60);
    let checksum = header_and_frame_checksum(&out[..60], &compressed);
    out.extend_from_slice(&checksum);
    debug_assert_eq!(out.len(), PLPG_HEADER_LEN);
    out.extend_from_slice(&compressed);
    Ok(out)
}

/// Decodes, verifies framing/checksum/identity, and structurally validates a
/// `PLPG` object before returning the [`TsPackageGraph`].
#[cfg(feature = "lang-typescript")]
pub(crate) fn decode_and_verify_ts_package_graph(
    bytes: &[u8],
    expected_key: &GraphKey,
    expected_identity: Option<&PackageIdentity>,
    expected_files: Option<&[String]>,
    expected_sources: Option<&BTreeMap<String, &str>>,
) -> Result<TsPackageGraph, PackageGraphCodecError> {
    if bytes.len() < PLPG_HEADER_LEN {
        return Err(PackageGraphCodecError::TooShort { len: bytes.len() });
    }
    let total_max = PLPG_MAX_COMPRESSED_BYTES.saturating_add(PLPG_HEADER_LEN as u64);
    if (bytes.len() as u64) > total_max {
        return Err(PackageGraphCodecError::CompressedTooLarge {
            len: (bytes.len() - PLPG_HEADER_LEN) as u64,
        });
    }
    if bytes[0..4] != PLPG_MAGIC {
        return Err(PackageGraphCodecError::InvalidMagic);
    }
    let format = u16::from_le_bytes([bytes[4], bytes[5]]);
    if format != PLPG_FORMAT_VERSION {
        return Err(PackageGraphCodecError::UnsupportedFormat(format));
    }
    let codec = u16::from_le_bytes([bytes[6], bytes[7]]);
    if codec != PLPG_CODEC_PLF1_ZSTD {
        return Err(PackageGraphCodecError::UnsupportedCodec(codec));
    }
    let schema = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if schema != PACKAGE_GRAPH_SCHEMA {
        return Err(PackageGraphCodecError::SchemaMismatch {
            found: schema,
            expected: PACKAGE_GRAPH_SCHEMA,
        });
    }
    if &bytes[12..44] != expected_key.as_bytes() {
        return Err(PackageGraphCodecError::KeyMismatch);
    }
    let raw_len = u64::from_le_bytes(bytes[44..52].try_into().expect("8-byte slice"));
    if raw_len == 0 {
        return Err(PackageGraphCodecError::EmptyPayload);
    }
    if raw_len > PLPG_MAX_EXPANDED_BYTES {
        return Err(PackageGraphCodecError::ExpandedTooLarge { len: raw_len });
    }
    let stored_len = u64::from_le_bytes(bytes[52..60].try_into().expect("8-byte slice"));
    if stored_len > PLPG_MAX_COMPRESSED_BYTES {
        return Err(PackageGraphCodecError::CompressedTooLarge { len: stored_len });
    }
    let actual_stored = (bytes.len() - PLPG_HEADER_LEN) as u64;
    if stored_len != actual_stored {
        return Err(PackageGraphCodecError::StoredLengthMismatch {
            header: stored_len,
            actual: actual_stored,
        });
    }
    let compressed = &bytes[PLPG_HEADER_LEN..];
    let expected_checksum = header_and_frame_checksum(&bytes[0..60], compressed);
    if bytes[60..92] != expected_checksum {
        return Err(PackageGraphCodecError::ChecksumMismatch);
    }

    // Stream-decompress strictly one zstd frame with bounded output allocation.
    let mut cursor = std::io::Cursor::new(compressed);
    let mut decoder = zstd::stream::read::Decoder::with_buffer(&mut cursor)
        .map_err(|e| PackageGraphCodecError::Decompression(e.to_string()))?
        .single_frame();
    // Cap window log to 29 (512 MiB) to bound memory inside libzstd as well.
    decoder
        .window_log_max(29)
        .map_err(|e| PackageGraphCodecError::Decompression(e.to_string()))?;
    let cap_usize = usize::try_from(raw_len)
        .map_err(|_| PackageGraphCodecError::ExpandedTooLarge { len: raw_len })?;
    let mut raw = Vec::with_capacity(cap_usize.min(4 * 1_048_576));
    let mut bounded = decoder.take(raw_len.saturating_add(1));
    bounded
        .read_to_end(&mut raw)
        .map_err(|e| PackageGraphCodecError::Decompression(e.to_string()))?;
    if (raw.len() as u64) > PLPG_MAX_EXPANDED_BYTES {
        return Err(PackageGraphCodecError::ExpandedTooLarge {
            len: raw.len() as u64,
        });
    }
    if (raw.len() as u64) != raw_len {
        return Err(PackageGraphCodecError::ExpandedLengthMismatch {
            header: raw_len,
            actual: raw.len() as u64,
        });
    }
    let inner_cursor = bounded.into_inner().finish();
    if inner_cursor.position() != stored_len {
        return Err(PackageGraphCodecError::TrailingCompressedBytes);
    }

    let graph: TsPackageGraph = crate::bin_codec::fast_from_slice(&raw)
        .map_err(|e| PackageGraphCodecError::PlfCodec(e.to_string()))?;
    if graph.identity.producer != PACKAGE_GRAPH_PRODUCER {
        return Err(PackageGraphCodecError::IdentityMismatch(format!(
            "unexpected embedded producer `{}`",
            graph.identity.producer
        )));
    }
    if graph.identity.schema != PACKAGE_GRAPH_SCHEMA {
        return Err(PackageGraphCodecError::SchemaMismatch {
            found: graph.identity.schema,
            expected: PACKAGE_GRAPH_SCHEMA,
        });
    }
    if graph.identity.key() != *expected_key {
        return Err(PackageGraphCodecError::IdentityMismatch(
            "embedded identity key does not match expected key".to_string(),
        ));
    }
    if let Some(expected_id) = expected_identity
        && graph.identity != *expected_id
    {
        return Err(PackageGraphCodecError::IdentityMismatch(
            "embedded identity does not match expected package identity".to_string(),
        ));
    }
    validate_ts_package_graph(&graph, expected_files, expected_sources)?;
    Ok(graph)
}

fn is_safe_label_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\0')
        && !path.contains('\\')
        && !path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
}

/// Validates every structural invariant, table sort order, node index,
/// caller/target/site consistency, base-constraint index, request/flow table,
/// and optional file-set / source-span consistency of a [`TsPackageGraph`].
pub(crate) fn validate_ts_package_graph(
    graph: &TsPackageGraph,
    expected_files: Option<&[String]>,
    expected_sources: Option<&BTreeMap<String, &str>>,
) -> Result<(), PackageGraphCodecError> {
    let invalid = |msg: String| PackageGraphCodecError::InvalidGraph(msg);

    if graph.budget.status != PointsToBudgetStatus::WithinBudget || !graph.budget.events.is_empty()
    {
        return Err(invalid(format!(
            "package graph budget was not within budget: {:?} {:?}",
            graph.budget.status, graph.budget.events
        )));
    }
    let node_count = u32::try_from(graph.nodes.len())
        .map_err(|_| invalid("node count exceeds u32::MAX".to_string()))?;
    if graph.node_roles.len() != graph.nodes.len() {
        return Err(invalid(format!(
            "node_roles length {} does not match nodes length {}",
            graph.node_roles.len(),
            graph.nodes.len()
        )));
    }
    for pair in graph.nodes.windows(2) {
        if pair[0] >= pair[1] {
            return Err(invalid(format!(
                "nodes table is not strictly sorted unique near {:?}",
                pair[0]
            )));
        }
    }
    let check_node = |idx: u32, label: &str| -> Result<(), PackageGraphCodecError> {
        if idx >= node_count {
            return Err(invalid(format!(
                "{label} node index {idx} out of bounds ({node_count})"
            )));
        }
        Ok(())
    };
    let check_constraint =
        |entry: &ConstraintEntry, label: &str| -> Result<(), PackageGraphCodecError> {
            for id in entry.kind.referenced_nodes() {
                let number = ConstraintEntry::try_node(id)
                    .ok_or_else(|| invalid(format!("{label} node id {} exceeds u32", id.0)))?;
                check_node(number, label)?;
            }
            Ok(())
        };

    // Functions table: strictly sorted unique by node, valid role/path/span.
    let mut function_nodes = BTreeSet::new();
    let mut function_paths = BTreeMap::new();
    let mut functions_by_node = BTreeMap::new();
    let mut prev_fn_node: Option<u32> = None;
    for func in &graph.functions {
        check_node(func.node, "function")?;
        if prev_fn_node.is_some_and(|prev| func.node <= prev) {
            return Err(invalid(format!(
                "functions table not strictly sorted by node at {}",
                func.node
            )));
        }
        prev_fn_node = Some(func.node);
        if graph.node_roles[func.node as usize] != NodeRole::Function {
            return Err(invalid(format!(
                "function entry {} does not have Function node role",
                func.node
            )));
        }
        if !is_safe_label_path(&func.identity.path) {
            return Err(invalid(format!(
                "invalid package-relative path {:?} on function {}",
                func.identity.path, func.node
            )));
        }
        if func.start > func.end {
            return Err(invalid(format!(
                "inverted span {}..{} on function {}",
                func.start, func.end, func.node
            )));
        }
        if let Some(sources) = expected_sources {
            let Some(src) = sources.get(&func.identity.path) else {
                return Err(invalid(format!(
                    "function {} references file `{}` absent from expected sources",
                    func.node, func.identity.path
                )));
            };
            let (s, e) = (func.start as usize, func.end as usize);
            if e > src.len() || !src.is_char_boundary(s) || !src.is_char_boundary(e) {
                return Err(invalid(format!(
                    "function {} span {}..{} out of source bounds in `{}`",
                    func.node, func.start, func.end, func.identity.path
                )));
            }
        }
        function_nodes.insert(func.node);
        function_paths.insert(func.node, func.identity.path.as_str());
        functions_by_node.insert(func.node, func);
    }

    // Callsites table: strictly sorted unique by node, valid caller/role/span.
    let mut callsites_by_node = BTreeMap::new();
    let mut prev_site_node: Option<u32> = None;
    for site in &graph.callsites {
        check_node(site.node, "callsite")?;
        if prev_site_node.is_some_and(|prev| site.node <= prev) {
            return Err(invalid(format!(
                "callsites table not strictly sorted by node at {}",
                site.node
            )));
        }
        prev_site_node = Some(site.node);
        if graph.node_roles[site.node as usize] != NodeRole::Callsite {
            return Err(invalid(format!(
                "callsite entry {} does not have Callsite node role",
                site.node
            )));
        }
        if !function_nodes.contains(&site.caller) {
            return Err(invalid(format!(
                "callsite {} references unknown caller function {}",
                site.node, site.caller
            )));
        }
        if site.start > site.end {
            return Err(invalid(format!(
                "inverted span {}..{} on callsite {}",
                site.start, site.end, site.node
            )));
        }
        if let Some(sources) = expected_sources {
            let path = function_paths[&site.caller];
            let Some(src) = sources.get(path) else {
                return Err(invalid(format!(
                    "callsite {} references missing file `{path}`",
                    site.node
                )));
            };
            let (s, e) = (site.start as usize, site.end as usize);
            if e > src.len() || !src.is_char_boundary(s) || !src.is_char_boundary(e) {
                return Err(invalid(format!(
                    "callsite {} span {}..{} out of source bounds in `{path}`",
                    site.node, site.start, site.end
                )));
            }
        }
        callsites_by_node.insert(site.node, site);
    }

    // Signatures table: strictly sorted unique by function, valid slots.
    let mut signatures_by_fn = BTreeMap::new();
    let mut prev_sig_fn: Option<u32> = None;
    for sig in &graph.signatures {
        if !function_nodes.contains(&sig.function) {
            return Err(invalid(format!(
                "signature references unknown function {}",
                sig.function
            )));
        }
        if prev_sig_fn.is_some_and(|prev| sig.function <= prev) {
            return Err(invalid(format!(
                "signatures table not strictly sorted at function {}",
                sig.function
            )));
        }
        prev_sig_fn = Some(sig.function);
        let mut prev_pos: Option<usize> = None;
        for &(pos, param) in &sig.params {
            if prev_pos.is_some_and(|prev| pos <= prev) {
                return Err(invalid(format!(
                    "signature params not strictly sorted for function {}",
                    sig.function
                )));
            }
            prev_pos = Some(pos);
            check_node(param, "signature param")?;
        }
        if let Some(rest) = sig.rest {
            check_node(rest, "signature rest")?;
        }
        if let Some(this) = sig.this {
            check_node(this, "signature this")?;
        }
        if let Some(ret) = sig.ret {
            check_node(ret, "signature return")?;
        }
        signatures_by_fn.insert(sig.function, sig);
    }

    // Constraints table: sorted unique, valid node indices.
    for pair in graph.constraints.windows(2) {
        if pair[0] >= pair[1] {
            return Err(invalid(
                "constraints table is not strictly sorted unique".to_string(),
            ));
        }
    }
    for entry in &graph.constraints {
        check_constraint(entry, "constraint")?;
    }

    // Sites table: exact 1:1 alignment with callsites, valid sorted unique targets.
    if graph.sites.len() != graph.callsites.len() {
        return Err(invalid(format!(
            "sites count {} does not match callsites count {}",
            graph.sites.len(),
            graph.callsites.len()
        )));
    }
    for (site_entry, callsite_entry) in graph.sites.iter().zip(&graph.callsites) {
        if site_entry.callsite != callsite_entry.node {
            return Err(invalid(format!(
                "site answer {} does not match callsite table node {}",
                site_entry.callsite, callsite_entry.node
            )));
        }
        let mut prev_target: Option<u32> = None;
        for &target in &site_entry.targets {
            if prev_target.is_some_and(|prev| target <= prev) {
                return Err(invalid(format!(
                    "site {} targets not strictly sorted unique",
                    site_entry.callsite
                )));
            }
            prev_target = Some(target);
            if !function_nodes.contains(&target) {
                return Err(invalid(format!(
                    "site {} target {} is not a known function",
                    site_entry.callsite, target
                )));
            }
        }
    }

    // Boundary: imports, modules, reversible base, per-file flows/requests.
    for import in &graph.boundary.imports {
        if !is_safe_label_path(&import.file) {
            return Err(invalid(format!(
                "invalid import file path {:?}",
                import.file
            )));
        }
        check_node(import.place, "import place")?;
        check_node(import.open, "import open")?;
    }
    let mut prev_mod_file: Option<&str> = None;
    for module in &graph.boundary.modules {
        if !is_safe_label_path(&module.file) {
            return Err(invalid(format!(
                "invalid module file path {:?}",
                module.file
            )));
        }
        if prev_mod_file.is_some_and(|prev| module.file.as_str() <= prev) {
            return Err(invalid(format!(
                "boundary modules table not strictly sorted at {:?}",
                module.file
            )));
        }
        prev_mod_file = Some(module.file.as_str());
        if let Some(m) = module.module {
            check_node(m, "module place")?;
        }
        if let Some(ns) = module.namespace {
            check_node(ns, "namespace place")?;
        }
    }

    let base = &graph.boundary.language.base;
    let mut prev_surviving: Option<u32> = None;
    for &idx in &base.surviving {
        if prev_surviving.is_some_and(|prev| idx <= prev) {
            return Err(invalid(format!(
                "surviving base index {idx} is not strictly sorted"
            )));
        }
        prev_surviving = Some(idx);
        if (idx as usize) >= graph.constraints.len() {
            return Err(invalid(format!(
                "surviving base index {idx} exceeds constraints len {}",
                graph.constraints.len()
            )));
        }
    }
    for displaced in &base.displaced {
        check_constraint(displaced, "displaced base constraint")?;
    }

    let mut file_set = BTreeSet::new();
    let mut prev_file_path: Option<&str> = None;
    for file in &graph.boundary.language.files {
        if !is_safe_label_path(&file.path) {
            return Err(invalid(format!(
                "invalid boundary file path {:?}",
                file.path
            )));
        }
        if prev_file_path.is_some_and(|prev| file.path.as_str() <= prev) {
            return Err(invalid(format!(
                "boundary files table not strictly sorted at {:?}",
                file.path
            )));
        }
        prev_file_path = Some(file.path.as_str());
        file_set.insert(file.path.as_str());
    }
    if let Some(expected) = expected_files {
        let expected_set: BTreeSet<&str> = expected.iter().map(String::as_str).collect();
        if file_set != expected_set {
            return Err(invalid(format!(
                "graph file set ({} files) does not match selected file set ({} files)",
                file_set.len(),
                expected_set.len()
            )));
        }
    }
    let mut seen_file_fn_nodes = BTreeSet::new();
    let mut seen_file_site_nodes = BTreeSet::new();
    let mut seen_file_site_keys = BTreeSet::new();
    for file in &graph.boundary.language.files {
        if file.requests.len() != file.flows.requests.len() {
            return Err(invalid(format!(
                "file `{}` request resolution count {} != flow request count {}",
                file.path,
                file.requests.len(),
                file.flows.requests.len()
            )));
        }
        for req in &file.requests {
            match req {
                TsRequestResolution::Local(target) => {
                    if !file_set.contains(target.as_str()) {
                        return Err(invalid(format!(
                            "file `{}` local request target `{target}` is not in package file set",
                            file.path
                        )));
                    }
                }
                TsRequestResolution::Open { alternatives } => {
                    for alt in alternatives {
                        if !file_set.contains(alt.as_str()) {
                            return Err(invalid(format!(
                                "file `{}` alternative target `{alt}` is not in package file set",
                                file.path
                            )));
                        }
                    }
                }
            }
        }
        file.flows
            .validate()
            .map_err(|reason| invalid(format!("file `{}` invalid flows: {reason}", file.path)))?;
        for f in &file.functions {
            if f.span.0 > f.span.1 {
                return Err(invalid(format!(
                    "file `{}` inverted function span {}..{}",
                    file.path, f.span.0, f.span.1
                )));
            }
            check_node(f.node, "file function node")?;
            check_node(f.this, "file function this")?;
            check_node(f.ret, "file function ret")?;
            if graph.node_roles[f.node as usize] != NodeRole::Function {
                return Err(invalid(format!(
                    "file `{}` function node {} does not have Function role",
                    file.path, f.node
                )));
            }
            if !seen_file_fn_nodes.insert(f.node) {
                return Err(invalid(format!(
                    "duplicate replay function mapping for node {} in `{}`",
                    f.node, file.path
                )));
            }
            let Some(canon_fn) = functions_by_node.get(&f.node) else {
                return Err(invalid(format!(
                    "file `{}` replay function node {} missing from canonical functions table",
                    file.path, f.node
                )));
            };
            if canon_fn.name == crate::analysis_api::TS_JS_MODULE_FUNCTION_NAME {
                return Err(invalid(format!(
                    "file `{}` replay function node {} must not reference synthetic module function",
                    file.path, f.node
                )));
            }
            if canon_fn.identity.path != file.path {
                return Err(invalid(format!(
                    "file `{}` replay function node {} belongs to `{}`",
                    file.path, f.node, canon_fn.identity.path
                )));
            }
            if (canon_fn.start, canon_fn.end) != f.span {
                return Err(invalid(format!(
                    "file `{}` replay function node {} span {}..{} disagrees with canonical {}..{}",
                    file.path, f.node, f.span.0, f.span.1, canon_fn.start, canon_fn.end
                )));
            }
            let Some(sig) = signatures_by_fn.get(&f.node) else {
                return Err(invalid(format!(
                    "file `{}` replay function node {} missing from canonical signatures table",
                    file.path, f.node
                )));
            };
            if sig.this != Some(f.this) || sig.ret != Some(f.ret) {
                return Err(invalid(format!(
                    "file `{}` replay function node {} this/ret ({}, {}) disagrees with signature ({:?}, {:?})",
                    file.path, f.node, f.this, f.ret, sig.this, sig.ret
                )));
            }
        }
        for site in &file.callsites {
            if site.span.0 > site.span.1 {
                return Err(invalid(format!(
                    "file `{}` inverted callsite span {}..{}",
                    file.path, site.span.0, site.span.1
                )));
            }
            check_node(site.node, "file callsite node")?;
            if graph.node_roles[site.node as usize] != NodeRole::Callsite {
                return Err(invalid(format!(
                    "file `{}` callsite node {} does not have Callsite role",
                    file.path, site.node
                )));
            }
            if site.site_key.is_empty() {
                return Err(invalid(format!(
                    "file `{}` callsite node {} has empty site_key",
                    file.path, site.node
                )));
            }
            if !seen_file_site_nodes.insert(site.node) {
                return Err(invalid(format!(
                    "duplicate replay callsite mapping for node {} in `{}`",
                    site.node, file.path
                )));
            }
            if !seen_file_site_keys.insert(site.site_key.as_str()) {
                return Err(invalid(format!(
                    "duplicate replay callsite site_key `{}` in `{}`",
                    site.site_key, file.path
                )));
            }
            let expected_node_key =
                crate::analysis_neutral::semantic_graph::build::node_key_from_identity(
                    "callsite",
                    &site.site_key,
                );
            if graph.nodes[site.node as usize] != expected_node_key {
                return Err(invalid(format!(
                    "file `{}` callsite node {} text does not equal canonical key for site_key `{}`",
                    file.path, site.node, site.site_key
                )));
            }
            let Some(canon_site) = callsites_by_node.get(&site.node) else {
                return Err(invalid(format!(
                    "file `{}` replay callsite node {} missing from canonical callsites table",
                    file.path, site.node
                )));
            };
            let canon_path = function_paths[&canon_site.caller];
            if canon_path != file.path {
                return Err(invalid(format!(
                    "file `{}` replay callsite node {} belongs to `{canon_path}`",
                    file.path, site.node
                )));
            }
            if (canon_site.start, canon_site.end) != site.span {
                return Err(invalid(format!(
                    "file `{}` replay callsite node {} span {}..{} disagrees with canonical {}..{}",
                    file.path,
                    site.node,
                    site.span.0,
                    site.span.1,
                    canon_site.start,
                    canon_site.end
                )));
            }
        }
    }
    for func in &graph.functions {
        if func.name != crate::analysis_api::TS_JS_MODULE_FUNCTION_NAME
            && !seen_file_fn_nodes.contains(&func.node)
        {
            return Err(invalid(format!(
                "canonical function {} in `{}` omitted from replay file functions table",
                func.node, func.identity.path
            )));
        }
    }
    for site in &graph.callsites {
        if !seen_file_site_nodes.contains(&site.node) {
            return Err(invalid(format!(
                "canonical callsite {} omitted from replay file callsites table",
                site.node
            )));
        }
    }

    Ok(())
}

#[cfg(all(test, feature = "lang-typescript"))]
mod tests {
    use super::*;
    use crate::analysis_kernel::AnalysisKernel;
    use crate::config::LoadedConfig;
    use crate::ts::module_graph::{TsLoaderProfile, TsResolverConfig};
    use crate::ts::points_to::package_graph::export_with_entry;

    fn sample_graph() -> TsPackageGraph {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"name":"codec-sample","version":"1.0.0","type":"module"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("index.mjs"),
            "function helper(x) { return x(); }\nexport function main() { return helper(() => 1); }\n",
        )
        .unwrap();
        let loaded = LoadedConfig::for_isolated_package_unit(dir.path());
        let out = AnalysisKernel::run_for_isolated_ts_package_build(
            &loaded,
            &["index.mjs".to_string()],
            TsResolverConfig::Configured(TsLoaderProfile::node()),
            false,
        )
        .expect("isolated build");
        let entry = crate::analysis_neutral::package_graph::EntryConfig::read(
            dir.path(),
            crate::ts::module_graph::EXPORT_CONDITIONS,
        );
        export_with_entry(&out.db, out.ts_capture, dir.path(), None, entry).expect("export")
    }

    /// Re-seals a raw graph into valid PLPG framing (bypassing encode validation)
    /// so structural validators can be tested independently of checksum checks.
    fn reseal_unchecked(graph: &TsPackageGraph, key: &GraphKey) -> Vec<u8> {
        let raw = crate::bin_codec::fast_to_vec_with_capacity(graph, 4096).expect("plf1");
        let raw_len = raw.len() as u64;
        let mut enc = zstd::stream::write::Encoder::new(Vec::new(), PLPG_ZSTD_LEVEL).unwrap();
        enc.set_pledged_src_size(Some(raw_len)).unwrap();
        enc.include_checksum(false).unwrap();
        enc.write_all(&raw).unwrap();
        let compressed = enc.finish().unwrap();
        let stored_len = compressed.len() as u64;
        let mut out = Vec::with_capacity(PLPG_HEADER_LEN + compressed.len());
        out.extend_from_slice(&PLPG_MAGIC);
        out.extend_from_slice(&PLPG_FORMAT_VERSION.to_le_bytes());
        out.extend_from_slice(&PLPG_CODEC_PLF1_ZSTD.to_le_bytes());
        out.extend_from_slice(&PACKAGE_GRAPH_SCHEMA.to_le_bytes());
        out.extend_from_slice(key.as_bytes());
        out.extend_from_slice(&raw_len.to_le_bytes());
        out.extend_from_slice(&stored_len.to_le_bytes());
        let checksum = header_and_frame_checksum(&out[..60], &compressed);
        out.extend_from_slice(&checksum);
        out.extend_from_slice(&compressed);
        out
    }

    #[test]
    fn round_trips_losslessly_and_is_deterministic() {
        let graph = sample_graph();
        let key = graph.identity.key();
        let encoded_a = encode_ts_package_graph(&graph, &key).expect("encode a");
        let encoded_b = encode_ts_package_graph(&graph, &key).expect("encode b");
        assert_eq!(encoded_a, encoded_b, "PLPG bytes must be deterministic");
        let decoded = decode_and_verify_ts_package_graph(
            &encoded_a,
            &key,
            Some(&graph.identity),
            Some(&["index.mjs".to_string()]),
            None,
        )
        .expect("decode");
        assert_eq!(decoded, graph);
    }

    #[test]
    fn rejects_framing_checksum_truncation_trailing_and_wrong_key() {
        let graph = sample_graph();
        let key = graph.identity.key();
        let encoded = encode_ts_package_graph(&graph, &key).expect("encode");

        // Too short.
        assert!(matches!(
            decode_and_verify_ts_package_graph(&encoded[..10], &key, None, None, None),
            Err(PackageGraphCodecError::TooShort { .. })
        ));
        // Bad magic.
        let mut bad = encoded.clone();
        bad[0] = b'X';
        assert_eq!(
            decode_and_verify_ts_package_graph(&bad, &key, None, None, None),
            Err(PackageGraphCodecError::InvalidMagic)
        );
        // Unsupported format.
        let mut bad = encoded.clone();
        bad[4..6].copy_from_slice(&2u16.to_le_bytes());
        assert_eq!(
            decode_and_verify_ts_package_graph(&bad, &key, None, None, None),
            Err(PackageGraphCodecError::UnsupportedFormat(2))
        );
        // Unsupported codec.
        let mut bad = encoded.clone();
        bad[6..8].copy_from_slice(&9u16.to_le_bytes());
        assert_eq!(
            decode_and_verify_ts_package_graph(&bad, &key, None, None, None),
            Err(PackageGraphCodecError::UnsupportedCodec(9))
        );
        // Wrong schema.
        let mut bad = encoded.clone();
        bad[8..12].copy_from_slice(&4u32.to_le_bytes());
        assert!(matches!(
            decode_and_verify_ts_package_graph(&bad, &key, None, None, None),
            Err(PackageGraphCodecError::SchemaMismatch { .. })
        ));
        // Wrong expected key.
        let wrong_key = GraphKey([0xAA; 32]);
        assert_eq!(
            decode_and_verify_ts_package_graph(&encoded, &wrong_key, None, None, None),
            Err(PackageGraphCodecError::KeyMismatch)
        );
        // Truncated.
        assert!(matches!(
            decode_and_verify_ts_package_graph(
                &encoded[..encoded.len() - 1],
                &key,
                None,
                None,
                None
            ),
            Err(PackageGraphCodecError::StoredLengthMismatch { .. })
        ));
        // Trailing bytes.
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(matches!(
            decode_and_verify_ts_package_graph(&trailing, &key, None, None, None),
            Err(PackageGraphCodecError::StoredLengthMismatch { .. })
        ));
        // Corrupt checksum / payload byte.
        let mut corrupt = encoded.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0xFF;
        assert_eq!(
            decode_and_verify_ts_package_graph(&corrupt, &key, None, None, None),
            Err(PackageGraphCodecError::ChecksumMismatch)
        );
        // Concatenated second valid zstd frame inside a resealed envelope.
        let compressed = &encoded[PLPG_HEADER_LEN..];
        let mut doubled = Vec::with_capacity(compressed.len() * 2);
        doubled.extend_from_slice(compressed);
        doubled.extend_from_slice(compressed);
        let mut concat_obj = encoded[..PLPG_HEADER_LEN].to_vec();
        concat_obj[52..60].copy_from_slice(&(doubled.len() as u64).to_le_bytes());
        let sum = header_and_frame_checksum(&concat_obj[..60], &doubled);
        concat_obj[60..92].copy_from_slice(&sum);
        concat_obj.extend_from_slice(&doubled);
        assert_eq!(
            decode_and_verify_ts_package_graph(&concat_obj, &key, None, None, None),
            Err(PackageGraphCodecError::TrailingCompressedBytes)
        );
    }

    #[test]
    fn rejects_resealed_structurally_broken_graphs_independently_of_checksum() {
        let base = sample_graph();
        let key = base.identity.key();

        // 1. Resealed with wrong embedded key (header matches expected key, payload identity does not).
        let mut wrong_id = base.clone();
        wrong_id.identity.content = "files:0000".to_string();
        let bytes = reseal_unchecked(&wrong_id, &key);
        assert!(matches!(
            decode_and_verify_ts_package_graph(&bytes, &key, None, None, None),
            Err(PackageGraphCodecError::IdentityMismatch(_))
        ));

        // 2. Budget-exceeded graph.
        let mut bad_budget = base.clone();
        bad_budget.budget.status = PointsToBudgetStatus::BudgetExceeded;
        let bytes = reseal_unchecked(&bad_budget, &key);
        assert!(matches!(
            decode_and_verify_ts_package_graph(&bytes, &key, None, None, None),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));

        // 3. Out-of-bounds callsite caller.
        let mut bad_caller = base.clone();
        bad_caller.callsites[0].caller = u32::MAX;
        let bytes = reseal_unchecked(&bad_caller, &key);
        assert!(matches!(
            decode_and_verify_ts_package_graph(&bytes, &key, None, None, None),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));

        // 4. Out-of-bounds surviving base index.
        let mut bad_base = base.clone();
        bad_base.boundary.language.base.surviving.push(999_999);
        let bytes = reseal_unchecked(&bad_base, &key);
        assert!(matches!(
            decode_and_verify_ts_package_graph(&bytes, &key, None, None, None),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));

        // 5. Request-count mismatch in file boundary.
        let mut bad_req = base.clone();
        bad_req.boundary.language.files[0]
            .requests
            .push(TsRequestResolution::Open {
                alternatives: Vec::new(),
            });
        let bytes = reseal_unchecked(&bad_req, &key);
        assert!(matches!(
            decode_and_verify_ts_package_graph(&bytes, &key, None, None, None),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));

        // 6. Impossible flow temp reference.
        let mut bad_flow = base.clone();
        bad_flow.boundary.language.files[0]
            .flows
            .globals
            .push((crate::ts::constraints::FlowVar::Temp(999_999), "bad".into()));
        let bytes = reseal_unchecked(&bad_flow, &key);
        assert!(matches!(
            decode_and_verify_ts_package_graph(&bytes, &key, None, None, None),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));

        // 7. File-set mismatch against selected files.
        let valid_bytes = encode_ts_package_graph(&base, &key).expect("encode");
        assert!(matches!(
            decode_and_verify_ts_package_graph(
                &valid_bytes,
                &key,
                None,
                Some(&["other.mjs".to_string()]),
                None
            ),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));

        // 8. Source span mismatch against actual loaded source.
        let mut sources = BTreeMap::new();
        sources.insert("index.mjs".to_string(), "x");
        assert!(matches!(
            decode_and_verify_ts_package_graph(&valid_bytes, &key, None, None, Some(&sources)),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));

        // 9. Swapped replay callsite nodes must be refused on both encode and read.
        let mut swapped_sites = base.clone();
        let sites = &mut swapped_sites.boundary.language.files[0].callsites;
        assert!(sites.len() >= 2);
        let first_node = sites[0].node;
        sites[0].node = sites[1].node;
        sites[1].node = first_node;
        assert!(matches!(
            encode_ts_package_graph(&swapped_sites, &key),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));
        let bytes = reseal_unchecked(&swapped_sites, &key);
        assert!(matches!(
            decode_and_verify_ts_package_graph(&bytes, &key, None, None, None),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));

        // 10. Swapped replay function nodes must be refused on both encode and read.
        let mut swapped_fns = base.clone();
        let fns = &mut swapped_fns.boundary.language.files[0].functions;
        assert!(fns.len() >= 2);
        let first_fn = fns[0].node;
        fns[0].node = fns[1].node;
        fns[1].node = first_fn;
        assert!(matches!(
            encode_ts_package_graph(&swapped_fns, &key),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));
        let bytes = reseal_unchecked(&swapped_fns, &key);
        assert!(matches!(
            decode_and_verify_ts_package_graph(&bytes, &key, None, None, None),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));

        // 11. Omitted replay callsite row must be refused.
        let mut omitted_site = base.clone();
        omitted_site.boundary.language.files[0].callsites.pop();
        let bytes = reseal_unchecked(&omitted_site, &key);
        assert!(matches!(
            decode_and_verify_ts_package_graph(&bytes, &key, None, None, None),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));

        // 12. Omitted replay function row must be refused.
        let mut omitted_fn = base.clone();
        omitted_fn.boundary.language.files[0].functions.pop();
        let bytes = reseal_unchecked(&omitted_fn, &key);
        assert!(matches!(
            decode_and_verify_ts_package_graph(&bytes, &key, None, None, None),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));

        // 13. Duplicate replay callsite row must be refused.
        let mut dup_site = base.clone();
        let clone_site = dup_site.boundary.language.files[0].callsites[0].clone();
        dup_site.boundary.language.files[0]
            .callsites
            .push(clone_site);
        let bytes = reseal_unchecked(&dup_site, &key);
        assert!(matches!(
            decode_and_verify_ts_package_graph(&bytes, &key, None, None, None),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));

        // 14. Duplicate replay function row must be refused.
        let mut dup_fn = base.clone();
        let clone_fn = dup_fn.boundary.language.files[0].functions[0].clone();
        dup_fn.boundary.language.files[0].functions.push(clone_fn);
        let bytes = reseal_unchecked(&dup_fn, &key);
        assert!(matches!(
            decode_and_verify_ts_package_graph(&bytes, &key, None, None, None),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));

        // 15. Mismatched function signature return slot must be refused.
        let mut bad_ret = base.clone();
        let f0 = &mut bad_ret.boundary.language.files[0].functions[0];
        f0.ret = f0.this;
        let bytes = reseal_unchecked(&bad_ret, &key);
        assert!(matches!(
            decode_and_verify_ts_package_graph(&bytes, &key, None, None, None),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));

        // 16. Replay callsite row with no canonical callsite entry must be
        // refused on both encode and resealed read.
        let mut orphan_site = base.clone();
        let removed = orphan_site.callsites.pop().expect("canonical callsite");
        assert_eq!(
            orphan_site.sites.pop().expect("site").callsite,
            removed.node
        );
        assert!(
            orphan_site.boundary.language.files[0]
                .callsites
                .iter()
                .any(|s| s.node == removed.node)
        );
        assert!(matches!(
            encode_ts_package_graph(&orphan_site, &key),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));
        let bytes = reseal_unchecked(&orphan_site, &key);
        assert!(matches!(
            decode_and_verify_ts_package_graph(&bytes, &key, None, None, None),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));

        // 17. Truncated replay callsite site_key (non-empty prefix of node
        // text) must be refused on both encode and resealed read.
        let mut truncated_key = base;
        let site0 = &mut truncated_key.boundary.language.files[0].callsites[0];
        let popped = site0.site_key.pop();
        assert!(popped.is_some() && !site0.site_key.is_empty());
        assert!(matches!(
            encode_ts_package_graph(&truncated_key, &key),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));
        let bytes = reseal_unchecked(&truncated_key, &key);
        assert!(matches!(
            decode_and_verify_ts_package_graph(&bytes, &key, None, None, None),
            Err(PackageGraphCodecError::InvalidGraph(_))
        ));
    }
}
