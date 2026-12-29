//! Package graphs: the call graph of one package version with its boundary,
//! built once and stitched with the graphs of other packages into the graph
//! of a whole program.
//!
//! A package graph names every node by stable text, never by a run-local id,
//! so the graph of the same package content, engine and model set is the same
//! bytes on any machine and in any checkout.

mod format;
mod identity;
mod layout;

pub(crate) use format::{
    Boundary, BudgetEntry, CallsiteEntry, ConstraintEntry, FunctionEntry, ImportEntry, ModuleEntry,
    ModuleValue, NodeRole, PACKAGE_GRAPH_SCHEMA, PackageGraph, SignatureEntry, SiteEntry,
};
#[cfg(feature = "lang-typescript")]
pub(crate) use format::{PLPG_HEADER_LEN, PLPG_MAX_COMPRESSED_BYTES};
pub(crate) use identity::{
    CallsiteIdentity, CanonicalHasher, EntryConfig, FileCallsiteSpec, FileFunctionSpec,
    FunctionIdentity, GraphKey, LocalRequestFingerprint, PACKAGE_GRAPH_ANALYSIS_REVISION,
    PACKAGE_GRAPH_PRODUCER, PackageIdentity, compute_file_callsite_identities,
    compute_file_function_identities, compute_package_local_fingerprint, content_digest,
    engine_identity_for_budget, normalize_anchor_name, read_manifest_json,
};
pub(crate) use layout::{install_of, is_loose_node_modules_file};
