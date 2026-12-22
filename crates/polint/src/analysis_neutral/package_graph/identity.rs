//! Identity of a package graph and of the functions and call sites in it.
//!
//! These identities are the same in two scans of the same content on any
//! machine: they hold paths relative to the package root, stable semantic names,
//! hashes of own source text (without byte positions), and deterministic
//! duplicate ordinals, never a run-local id.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::format::PACKAGE_GRAPH_SCHEMA;
use crate::analysis_api::{
    ANONYMOUS_CALLABLE_PREFIX, ImportSyntax, TS_MODULE_RESOLVER, TS_PARSER_BACKEND,
};
use crate::analysis_neutral::solver::budget::SolverBudget;

/// Producer name stamped inside every package graph identity and verified on load.
pub(crate) const PACKAGE_GRAPH_PRODUCER: &str = "polint";

/// Monotonic revision for graph-affecting package-analysis changes that do not
/// bump the crate version.
pub(crate) const PACKAGE_GRAPH_ANALYSIS_REVISION: u32 = 1;

/// Fixed 32-byte canonical key of one stored package graph object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) struct GraphKey(pub(crate) [u8; 32]);

impl GraphKey {
    pub(crate) fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub(crate) fn to_hex(self) -> String {
        hex(&self.0)
    }

    pub(crate) fn from_hex(text: &str) -> Option<Self> {
        if text.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, slot) in out.iter_mut().enumerate() {
            let chunk = &text[i * 2..i * 2 + 2];
            if !chunk
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return None;
            }
            *slot = u8::from_str_radix(chunk, 16).ok()?;
        }
        Some(Self(out))
    }

    /// Computes the canonical 32-byte storage key from a complete [`PackageIdentity`].
    pub(crate) fn from_identity(identity: &PackageIdentity) -> Self {
        let mut hasher = CanonicalHasher::new("polint-package-graph-key-v1");
        hasher.update_str(&identity.producer);
        hasher.update_opt_str(identity.name.as_deref());
        hasher.update_opt_str(identity.version.as_deref());
        hasher.update_str(&identity.content);
        hasher.update_opt_str(identity.entry.main.as_deref());
        hasher.update_str_slice(&identity.entry.conditions);
        hasher.update_str(&identity.entry.module_format);
        hasher.update_str(&identity.entry.resolver_policy);
        hasher.update_str(&identity.entry.local_fingerprint);
        hasher.update_str(&identity.engine);
        hasher.update_u32(identity.schema);
        hasher.update_str(&identity.models);
        Self(hasher.finalize())
    }
}

impl fmt::Display for GraphKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Domain-separated SHA-256 hasher with tagged, fixed-width little-endian
/// length-prefixed framing for deterministic key derivation.
pub(crate) struct CanonicalHasher {
    hasher: Sha256,
}

impl CanonicalHasher {
    pub(crate) fn new(domain: &str) -> Self {
        let mut hasher = Sha256::new();
        hasher.update((domain.len() as u64).to_le_bytes());
        hasher.update(domain.as_bytes());
        hasher.update([0]);
        Self { hasher }
    }

    pub(crate) fn update_tag(&mut self, tag: u8) {
        self.hasher.update([tag]);
    }

    pub(crate) fn update_u32(&mut self, value: u32) {
        self.hasher.update(value.to_le_bytes());
    }

    pub(crate) fn update_u64(&mut self, value: u64) {
        self.hasher.update(value.to_le_bytes());
    }

    pub(crate) fn update_bytes(&mut self, bytes: &[u8]) {
        self.update_u64(bytes.len() as u64);
        self.hasher.update(bytes);
    }

    pub(crate) fn update_str(&mut self, value: &str) {
        self.update_bytes(value.as_bytes());
    }

    pub(crate) fn update_opt_str(&mut self, value: Option<&str>) {
        match value {
            None => self.update_tag(0),
            Some(text) => {
                self.update_tag(1);
                self.update_str(text);
            }
        }
    }

    pub(crate) fn update_str_slice(&mut self, values: &[String]) {
        self.update_u64(values.len() as u64);
        for value in values {
            self.update_str(value);
        }
    }

    pub(crate) fn finalize(self) -> [u8; 32] {
        let digest = self.hasher.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }

    pub(crate) fn finalize_hex(self) -> String {
        hex(&self.finalize())
    }
}

/// What a package graph was built from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PackageIdentity {
    /// Producer that generated this graph (`"polint"`).
    pub(crate) producer: String,
    /// `name` of the package's `package.json`, when it has one.
    pub(crate) name: Option<String>,
    /// `version` of the package's `package.json`, when it has one.
    pub(crate) version: Option<String>,
    /// The registry integrity value of the package tarball when the caller
    /// knows it (`integrity:<value>`), and a SHA-256 hash of the selected files
    /// otherwise (`files:<sha256>`).
    pub(crate) content: String,
    pub(crate) entry: EntryConfig,
    /// The engine version, analysis revision, parser/resolver identity, and
    /// semantic/solver parameter digest that built the graph.
    pub(crate) engine: String,
    pub(crate) schema: u32,
    /// The digest of the models the engine applied.
    pub(crate) models: String,
}

/// Which entry and local resolution context of the package was analysed:
/// `exports` in `package.json` and local resolver configuration can select
/// different files for each condition, loader policy, and module format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EntryConfig {
    /// `main` of `package.json`, when it has one.
    pub(crate) main: Option<String>,
    /// The export conditions the resolver matched, in its order.
    pub(crate) conditions: Vec<String>,
    /// `module` when `package.json` sets `"type": "module"`, else `commonjs`.
    pub(crate) module_format: String,
    /// Canonical resolver policy label (`conservative` vs ordered configured conditions).
    pub(crate) resolver_policy: String,
    /// Canonical SHA-256 fingerprint of bounded package-local manifests/configs,
    /// selected data files, and local request resolution projections.
    pub(crate) local_fingerprint: String,
}

/// Canonical projection of one package-local import/require request for keying.
/// External link targets (install names or versions outside this package) are
/// intentionally excluded so the caller graph stays reusable across relinks.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct LocalRequestFingerprint {
    pub(crate) file: String,
    pub(crate) specifier: String,
    pub(crate) syntax: ImportSyntax,
    /// Sorted package-relative resolved targets inside the same install.
    pub(crate) local_targets: Vec<String>,
    /// Whether the resolution was open or had alternatives/refusals.
    pub(crate) open_or_alternatives: bool,
    /// Whether the request crossed an external package boundary (target outside
    /// this install).
    pub(crate) external_boundary: bool,
}

/// Computes the canonical engine identity string covering producer, crate
/// version, schema/codec/analysis revisions, parser/resolver identities,
/// semantic/binding/solver parameter digests, and solver budgets.
pub(crate) fn engine_identity_for_budget(
    budget: &SolverBudget,
    frontend_parameters: &str,
) -> String {
    let mut hasher = CanonicalHasher::new("polint-package-graph-engine-v1");
    hasher.update_str(PACKAGE_GRAPH_PRODUCER);
    hasher.update_str(env!("CARGO_PKG_VERSION"));
    hasher.update_u32(PACKAGE_GRAPH_SCHEMA);
    hasher.update_u32(PACKAGE_GRAPH_ANALYSIS_REVISION);
    hasher.update_str(TS_PARSER_BACKEND);
    hasher.update_str(TS_MODULE_RESOLVER);
    hasher.update_str(
        &crate::analysis_neutral::semantic_graph::cache_key::semantic_graph_provider_parameter_digest()
            .value,
    );
    hasher.update_str(frontend_parameters);
    hasher.update_str(
        &crate::analysis_neutral::solver::cache_key::solver_provider_parameter_digest(budget).value,
    );
    hasher.update_str(&crate::analysis_neutral::adaptation::platform::digest_evidence());
    format!(
        "{}:r{}:{}",
        env!("CARGO_PKG_VERSION"),
        PACKAGE_GRAPH_ANALYSIS_REVISION,
        hasher.finalize_hex()
    )
}

/// Computes the canonical local fingerprint for one package install from its
/// selected source/data SHA-256 hashes, bounded package-local manifests and
/// TS/JS configs (plus caller-supplied extended config paths), resolver policy,
/// and projected local request outcomes.
///
/// Refuses persistent reuse (returns `Err`) if a required local manifest or
/// config exists but cannot be read safely within bounds.
pub(crate) fn compute_package_local_fingerprint(
    pkg_root: &Path,
    resolver_policy: &str,
    source_files: &[(&str, &str)],
    data_files: &[(&str, &str)],
    local_requests: &[LocalRequestFingerprint],
    extra_config_candidates: &[String],
) -> Result<String> {
    let mut hasher = CanonicalHasher::new("polint-package-local-fp-v1");
    hasher.update_str(resolver_policy);

    // 1. Selected TS/JS source files (sorted by package-relative path).
    let mut sorted_sources = source_files.to_vec();
    sorted_sources.sort_unstable();
    hasher.update_u64(sorted_sources.len() as u64);
    for (path, sha) in &sorted_sources {
        hasher.update_str(path);
        hasher.update_str(sha);
    }

    // 2. Selected JSON data files (sorted by package-relative path).
    let mut sorted_data = data_files.to_vec();
    sorted_data.sort_unstable();
    hasher.update_u64(sorted_data.len() as u64);
    for (path, sha) in &sorted_data {
        hasher.update_str(path);
        hasher.update_str(sha);
    }

    // 3. Bounded manifests and TS/JS config files inside `pkg_root` across
    //    every ancestor directory of selected files.
    let mut dirs = BTreeSet::new();
    dirs.insert(String::new());
    for (path, _) in sorted_sources.iter().chain(sorted_data.iter()) {
        let mut parent = Path::new(path).parent();
        while let Some(dir) = parent {
            let norm = normalize_package_relative_path(&dir.to_string_lossy());
            if norm.is_empty() {
                break;
            }
            dirs.insert(norm);
            parent = dir.parent();
        }
    }

    let mut config_candidates = Vec::new();
    for dir in &dirs {
        for file_name in ["package.json", "tsconfig.json", "jsconfig.json"] {
            let rel = if dir.is_empty() {
                file_name.to_string()
            } else {
                format!("{dir}/{file_name}")
            };
            config_candidates.push(rel);
        }
    }
    config_candidates.extend(extra_config_candidates.iter().cloned());
    config_candidates.sort();
    config_candidates.dedup();

    let canonical_root = crate::repo_fs::canonical_repo_root(pkg_root).ok();
    hasher.update_u64(config_candidates.len() as u64);
    for rel in &config_candidates {
        let norm = normalize_package_relative_path(rel);
        hasher.update_str(&norm);
        let read_result = match canonical_root.as_deref() {
            Some(canonical) => crate::repo_fs::read_repo_file_with_limit_under_canonical_root(
                canonical,
                &norm,
                crate::repo_fs::TOPOLOGY_MANIFEST_MAX_BYTES,
            ),
            None => crate::repo_fs::read_repo_file_with_limit(
                pkg_root,
                &norm,
                crate::repo_fs::TOPOLOGY_MANIFEST_MAX_BYTES,
            ),
        };
        match read_result {
            Ok(bytes) => {
                hasher.update_tag(1);
                hasher.update_bytes(&Sha256::digest(&bytes));
            }
            Err(error) if error.is_not_found() => {
                hasher.update_tag(0);
            }
            Err(error) => {
                bail!(
                    "cannot pin package manifest/config `{norm}` under {}: {error}",
                    pkg_root.display()
                );
            }
        }
    }

    // 4. Local request resolution projections (sorted, excluding external install identities).
    let mut sorted_requests = local_requests.to_vec();
    sorted_requests.sort();
    hasher.update_u64(sorted_requests.len() as u64);
    for req in &sorted_requests {
        hasher.update_str(&req.file);
        hasher.update_str(&req.specifier);
        hasher.update_tag(match req.syntax {
            ImportSyntax::Import => 1,
            ImportSyntax::Require => 2,
            ImportSyntax::DynamicImport => 3,
        });
        hasher.update_str_slice(&req.local_targets);
        hasher.update_tag(u8::from(req.open_or_alternatives));
        hasher.update_tag(u8::from(req.external_boundary));
    }

    Ok(hasher.finalize_hex())
}

fn read_manifest_json(root: &Path) -> serde_json::Value {
    crate::repo_fs::read_file_with_limit(
        &root.join("package.json"),
        crate::repo_fs::TOPOLOGY_MANIFEST_MAX_BYTES,
    )
    .ok()
    .and_then(|bytes| {
        crate::bounded_json::from_slice::<serde_json::Value>(
            &bytes,
            crate::repo_fs::TOPOLOGY_MANIFEST_MAX_BYTES,
        )
        .ok()
    })
    .unwrap_or(serde_json::Value::Null)
}

impl EntryConfig {
    /// Reads the package's `main` and `module_format` from its bounded
    /// `package.json` and records the active export `conditions` in order.
    pub(crate) fn read<S: AsRef<str>>(root: &Path, conditions: &[S]) -> Self {
        let manifest = read_manifest_json(root);
        Self::from_manifest(&manifest, conditions, "conservative", String::new())
    }

    /// Like [`Self::read`], also binding the ordered resolver policy label and
    /// canonical local fingerprint computed before cache lookup.
    pub(crate) fn read_with_policy<S: AsRef<str>>(
        root: &Path,
        conditions: &[S],
        resolver_policy: &str,
        local_fingerprint: String,
    ) -> Self {
        let manifest = read_manifest_json(root);
        Self::from_manifest(&manifest, conditions, resolver_policy, local_fingerprint)
    }

    fn from_manifest<S: AsRef<str>>(
        manifest: &serde_json::Value,
        conditions: &[S],
        resolver_policy: &str,
        local_fingerprint: String,
    ) -> Self {
        let text = |field: &str| manifest.get(field).and_then(|value| value.as_str());
        Self {
            main: text("main").map(str::to_string),
            conditions: conditions
                .iter()
                .map(|name| name.as_ref().to_string())
                .collect(),
            module_format: match text("type") {
                Some("module") => "module",
                _ => "commonjs",
            }
            .to_string(),
            resolver_policy: resolver_policy.to_string(),
            local_fingerprint,
        }
    }
}

impl PackageIdentity {
    /// Computes the canonical 32-byte storage key for this package identity.
    pub(crate) fn key(&self) -> GraphKey {
        GraphKey::from_identity(self)
    }

    /// The identity of the package rooted at `root`. `files` holds the path
    /// relative to `root` and the content hash of every analysed file.
    pub(crate) fn read<'a>(
        root: &Path,
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
        integrity: Option<&str>,
        conditions: &[&str],
        models: &str,
    ) -> Self {
        let manifest = read_manifest_json(root);
        let entry =
            EntryConfig::from_manifest(&manifest, conditions, "conservative", String::new());
        Self::from_manifest_and_entry(
            &manifest,
            files,
            integrity,
            entry,
            &SolverBudget::default(),
            "",
            models,
        )
    }

    /// Like [`Self::read`], using a pre-constructed [`EntryConfig`] chosen
    /// before traversal so identity matches the active entry configuration.
    pub(crate) fn read_with_entry<'a>(
        root: &Path,
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
        integrity: Option<&str>,
        entry: EntryConfig,
        models: &str,
    ) -> Self {
        Self::read_with_entry_and_budget(
            root,
            files,
            integrity,
            entry,
            &SolverBudget::default(),
            "",
            models,
        )
    }

    /// Like [`Self::read_with_entry`], also folding an explicit [`SolverBudget`]
    /// and language-frontend parameter digest into the engine identity component.
    pub(crate) fn read_with_entry_and_budget<'a>(
        root: &Path,
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
        integrity: Option<&str>,
        entry: EntryConfig,
        budget: &SolverBudget,
        frontend_parameters: &str,
        models: &str,
    ) -> Self {
        let manifest = read_manifest_json(root);
        Self::from_manifest_and_entry(
            &manifest,
            files,
            integrity,
            entry,
            budget,
            frontend_parameters,
            models,
        )
    }

    fn from_manifest_and_entry<'a>(
        manifest: &serde_json::Value,
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
        integrity: Option<&str>,
        entry: EntryConfig,
        budget: &SolverBudget,
        frontend_parameters: &str,
        models: &str,
    ) -> Self {
        let text = |field: &str| manifest.get(field).and_then(|value| value.as_str());
        let content = match integrity {
            Some(integrity) => format!("integrity:{integrity}"),
            None => {
                let mut files = files.into_iter().collect::<Vec<_>>();
                files.sort_unstable();
                let mut hasher = CanonicalHasher::new("polint-package-content-files-v1");
                hasher.update_u64(files.len() as u64);
                for (path, hash) in files {
                    hasher.update_str(path);
                    hasher.update_str(hash);
                }
                format!("files:{}", hasher.finalize_hex())
            }
        };
        Self {
            producer: PACKAGE_GRAPH_PRODUCER.to_string(),
            name: text("name").map(str::to_string),
            version: text("version").map(str::to_string),
            content,
            entry,
            engine: engine_identity_for_budget(budget, frontend_parameters),
            schema: PACKAGE_GRAPH_SCHEMA,
            models: models.to_string(),
        }
    }
}

/// A portable, position-free identity for a function: its package-relative path,
/// stable semantic name, own-body SHA-256 hash (with nested function ranges
/// replaced by framed child markers), and zero-based duplicate ordinal in
/// lexical source order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FunctionIdentity {
    pub(crate) path: String,
    pub(crate) name: String,
    /// SHA-256 of the function's own source bytes (excluding nested functions),
    /// in lowercase hex.
    pub(crate) body: String,
    /// Zero-based occurrence ordinal within `(path, name, body)` in lexical
    /// source order.
    pub(crate) ordinal: u32,
}

/// A portable, position-free identity for a call site within its enclosing
/// caller function: the SHA-256 of the call expression's exact bytes and its
/// zero-based occurrence ordinal among equal hashes in that caller.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CallsiteIdentity {
    /// SHA-256 of the call expression source bytes, in lowercase hex.
    pub(crate) text: String,
    /// Zero-based occurrence ordinal among equal `text` hashes within the
    /// enclosing caller function, in lexical source order.
    pub(crate) ordinal: u32,
}

/// Normalizes a package-relative path to forward slashes without a leading `./`.
pub(crate) fn normalize_package_relative_path(path: &str) -> String {
    path.replace('\\', "/").trim_start_matches("./").to_string()
}

/// Strips byte-offset coordinates from generated `<polint:anonymous:start:end>`
/// segments while keeping meaningful member suffixes and non-generated names
/// verbatim.
pub(crate) fn normalize_anchor_name(display_name: &str) -> String {
    if !display_name.contains(ANONYMOUS_CALLABLE_PREFIX) {
        return display_name.to_string();
    }
    let mut out = String::with_capacity(display_name.len());
    let mut rest = display_name;
    while let Some(pos) = rest.find(ANONYMOUS_CALLABLE_PREFIX) {
        out.push_str(&rest[..pos]);
        let after_prefix = &rest[pos + ANONYMOUS_CALLABLE_PREFIX.len()..];
        if let Some(close) = after_prefix.find('>') {
            let coords = &after_prefix[..close];
            if let Some((start, end)) = coords.split_once(':')
                && !start.is_empty()
                && !end.is_empty()
                && start.bytes().all(|b| b.is_ascii_digit())
                && end.bytes().all(|b| b.is_ascii_digit())
            {
                out.push_str("<polint:anonymous>");
                rest = &after_prefix[close + 1..];
                continue;
            }
        }
        out.push_str(ANONYMOUS_CALLABLE_PREFIX);
        rest = after_prefix;
    }
    out.push_str(rest);
    out
}

/// Input specification for one function in a file when computing portable
/// [`FunctionIdentity`] values.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FileFunctionSpec<'a> {
    pub(crate) start: u32,
    pub(crate) end: u32,
    pub(crate) raw_name: &'a str,
    pub(crate) is_module: bool,
    pub(crate) tie_breaker: &'a str,
}

/// Input specification for one call site in a file when computing portable
/// [`CallsiteIdentity`] values.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FileCallsiteSpec<'a> {
    pub(crate) caller: u32,
    pub(crate) start: u32,
    pub(crate) end: u32,
    pub(crate) tie_breaker: &'a str,
}

fn validate_source_range(path: &str, source: &str, start: u32, end: u32, what: &str) -> Result<()> {
    let start_usize = start as usize;
    let end_usize = end as usize;
    if start > end || end_usize > source.len() {
        bail!(
            "{what} range {start}..{end} out of bounds for `{path}` ({} bytes)",
            source.len()
        );
    }
    if !source.is_char_boundary(start_usize) || !source.is_char_boundary(end_usize) {
        bail!("{what} range {start}..{end} does not align to UTF-8 boundaries in `{path}`");
    }
    Ok(())
}

/// Computes position-free [`FunctionIdentity`] values for every function in one
/// file, hashing each function's own source bytes with maximal nested function
/// ranges replaced by framed child markers.
pub(crate) fn compute_file_function_identities(
    path: &str,
    source: &str,
    specs: &[FileFunctionSpec<'_>],
) -> Result<Vec<FunctionIdentity>> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    let norm_path = normalize_package_relative_path(path);
    let mut anchor_names = Vec::with_capacity(specs.len());
    for spec in specs {
        validate_source_range(&norm_path, source, spec.start, spec.end, "function")?;
        anchor_names.push(normalize_anchor_name(spec.raw_name));
    }

    // Sort by start ascending, end descending, module first on ties, then stable
    // semantic tie-breakers.
    let mut containment_order: Vec<usize> = (0..specs.len()).collect();
    containment_order.sort_by(|&a, &b| {
        let sa = &specs[a];
        let sb = &specs[b];
        sa.start
            .cmp(&sb.start)
            .then_with(|| sb.end.cmp(&sa.end))
            .then_with(|| sb.is_module.cmp(&sa.is_module))
            .then_with(|| anchor_names[a].cmp(&anchor_names[b]))
            .then_with(|| sa.raw_name.cmp(sb.raw_name))
            .then_with(|| sa.tie_breaker.cmp(sb.tie_breaker))
    });

    struct ExtentGroup {
        start: u32,
        end: u32,
        is_module: bool,
        members: Vec<usize>,
        children: Vec<usize>,
    }

    // Group equal `(start, end, is_module)` extents as siblings so equal-span
    // functions do not nest inside one another, while a synthetic module
    // enclosing the entire file remains parent of a full-file regular function.
    let mut groups: Vec<ExtentGroup> = Vec::new();
    for idx in containment_order {
        let spec = &specs[idx];
        if let Some(last) = groups.last_mut()
            && last.start == spec.start
            && last.end == spec.end
            && last.is_module == spec.is_module
        {
            last.members.push(idx);
        } else {
            groups.push(ExtentGroup {
                start: spec.start,
                end: spec.end,
                is_module: spec.is_module,
                members: vec![idx],
                children: Vec::new(),
            });
        }
    }

    let mut stack: Vec<usize> = Vec::new();
    for g_idx in 0..groups.len() {
        let g_start = groups[g_idx].start;
        let g_end = groups[g_idx].end;
        let g_mod = groups[g_idx].is_module;
        while let Some(&top) = stack.last() {
            let t_start = groups[top].start;
            let t_end = groups[top].end;
            let t_mod = groups[top].is_module;
            let equal_module_enclosing = t_mod && !g_mod && t_start == g_start && t_end == g_end;
            if t_end < g_start || (t_end == g_start && !equal_module_enclosing) {
                stack.pop();
            } else {
                break;
            }
        }
        if let Some(&parent) = stack.last() {
            let p_end = groups[parent].end;
            if g_end > p_end {
                bail!(
                    "partial overlap between functions in `{norm_path}`: {}..{} and {g_start}..{g_end}",
                    groups[parent].start,
                    p_end
                );
            }
            groups[parent].children.push(g_idx);
        }
        stack.push(g_idx);
    }

    let src = source.as_bytes();
    let mut bodies = vec![String::new(); specs.len()];
    for group in &groups {
        let mut hasher = Sha256::new();
        hasher.update(b"polint-fn-own-v1\0");
        let mut cursor = group.start as usize;
        for &child_idx in &group.children {
            let child = &groups[child_idx];
            let c_start = child.start as usize;
            let c_end = child.end as usize;
            if c_start > cursor {
                let slice = &src[cursor..c_start];
                hasher.update([b'T']);
                hasher.update((slice.len() as u64).to_le_bytes());
                hasher.update(slice);
            }
            hasher.update([b'C']);
            cursor = c_end;
        }
        let g_end = group.end as usize;
        if cursor < g_end {
            let slice = &src[cursor..g_end];
            hasher.update([b'T']);
            hasher.update((slice.len() as u64).to_le_bytes());
            hasher.update(slice);
        }
        let body_hash = hex(&hasher.finalize());
        for &member in &group.members {
            bodies[member] = body_hash.clone();
        }
    }

    // Order duplicates in lexical source order before assigning ordinals.
    let mut lexical_order: Vec<usize> = (0..specs.len()).collect();
    lexical_order.sort_by(|&a, &b| {
        let sa = &specs[a];
        let sb = &specs[b];
        sa.start
            .cmp(&sb.start)
            .then_with(|| sa.end.cmp(&sb.end))
            .then_with(|| sb.is_module.cmp(&sa.is_module))
            .then_with(|| anchor_names[a].cmp(&anchor_names[b]))
            .then_with(|| sa.raw_name.cmp(sb.raw_name))
            .then_with(|| sa.tie_breaker.cmp(sb.tie_breaker))
    });

    for pair in lexical_order.windows(2) {
        let a = pair[0];
        let b = pair[1];
        if specs[a].start == specs[b].start
            && specs[a].end == specs[b].end
            && specs[a].is_module == specs[b].is_module
            && anchor_names[a] == anchor_names[b]
            && bodies[a] == bodies[b]
        {
            bail!(
                "irreducibly ambiguous duplicate function `{}` at {}..{} in `{norm_path}`",
                anchor_names[a],
                specs[a].start,
                specs[a].end
            );
        }
    }

    let mut counts = BTreeMap::<(&str, &str), u32>::new();
    let mut ordinals = vec![0u32; specs.len()];
    for idx in lexical_order {
        let entry = counts
            .entry((anchor_names[idx].as_str(), bodies[idx].as_str()))
            .or_insert(0);
        ordinals[idx] = *entry;
        *entry = entry.checked_add(1).ok_or_else(|| {
            anyhow::anyhow!("function duplicate ordinal overflow in `{norm_path}`")
        })?;
    }

    Ok((0..specs.len())
        .map(|idx| FunctionIdentity {
            path: norm_path.clone(),
            name: std::mem::take(&mut anchor_names[idx]),
            body: std::mem::take(&mut bodies[idx]),
            ordinal: ordinals[idx],
        })
        .collect())
}

/// Computes position-free [`CallsiteIdentity`] values for every call site in one
/// file, ordered lexically within each enclosing caller function.
pub(crate) fn compute_file_callsite_identities(
    path: &str,
    source: &str,
    specs: &[FileCallsiteSpec<'_>],
) -> Result<Vec<CallsiteIdentity>> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    let norm_path = normalize_package_relative_path(path);
    let src = source.as_bytes();
    let mut hashes = Vec::with_capacity(specs.len());
    for spec in specs {
        validate_source_range(&norm_path, source, spec.start, spec.end, "callsite")?;
        let slice = &src[spec.start as usize..spec.end as usize];
        hashes.push(hex(&Sha256::digest(slice)));
    }

    let mut lexical_order: Vec<usize> = (0..specs.len()).collect();
    lexical_order.sort_by(|&a, &b| {
        let sa = &specs[a];
        let sb = &specs[b];
        sa.caller
            .cmp(&sb.caller)
            .then_with(|| sa.start.cmp(&sb.start))
            .then_with(|| sa.end.cmp(&sb.end))
            .then_with(|| sa.tie_breaker.cmp(sb.tie_breaker))
    });

    for pair in lexical_order.windows(2) {
        let a = pair[0];
        let b = pair[1];
        if specs[a].caller == specs[b].caller
            && specs[a].start == specs[b].start
            && specs[a].end == specs[b].end
            && hashes[a] == hashes[b]
        {
            bail!(
                "irreducibly ambiguous duplicate callsite at {}..{} in `{norm_path}`",
                specs[a].start,
                specs[a].end
            );
        }
    }

    let mut counts = BTreeMap::<(u32, &str), u32>::new();
    let mut ordinals = vec![0u32; specs.len()];
    for idx in lexical_order {
        let entry = counts
            .entry((specs[idx].caller, hashes[idx].as_str()))
            .or_insert(0);
        ordinals[idx] = *entry;
        *entry = entry.checked_add(1).ok_or_else(|| {
            anyhow::anyhow!("callsite duplicate ordinal overflow in `{norm_path}`")
        })?;
    }

    Ok((0..specs.len())
        .map(|idx| CallsiteIdentity {
            text: std::mem::take(&mut hashes[idx]),
            ordinal: ordinals[idx],
        })
        .collect())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_function_identity_follows_its_own_body_without_byte_offsets() {
        let source = "function a() { return 1; }\nfunction b() { return 2; }\n";
        let specs = [
            FileFunctionSpec {
                start: 0,
                end: 26,
                raw_name: "a",
                is_module: false,
                tie_breaker: "a",
            },
            FileFunctionSpec {
                start: 27,
                end: 53,
                raw_name: "b",
                is_module: false,
                tie_breaker: "b",
            },
        ];
        let first = compute_file_function_identities("index.js", source, &specs).unwrap();
        let prefixed = format!("// header comment\n{source}");
        let delta = "// header comment\n".len() as u32;
        let shifted_specs = [
            FileFunctionSpec {
                start: delta,
                end: delta + 26,
                raw_name: "a",
                is_module: false,
                tie_breaker: "a",
            },
            FileFunctionSpec {
                start: delta + 27,
                end: delta + 53,
                raw_name: "b",
                is_module: false,
                tie_breaker: "b",
            },
        ];
        let shifted =
            compute_file_function_identities("index.js", &prefixed, &shifted_specs).unwrap();
        assert_eq!(
            first, shifted,
            "prefix edit must not change function identity"
        );

        let edited = "function a() { return 3; }\nfunction b() { return 2; }\n";
        let after_edit = compute_file_function_identities("index.js", edited, &specs).unwrap();
        assert_ne!(first[0].body, after_edit[0].body);
        assert_eq!(first[1], after_edit[1]);
    }

    #[test]
    fn nested_function_edit_leaves_enclosing_function_identity_unchanged() {
        let before = "function outer() { function inner() { return 1; } return inner(); }";
        let after = "function outer() { function inner() { return 999999; } return inner(); }";
        let compute = |src: &str| {
            let inner_start = src.find("function inner").unwrap() as u32;
            let inner_end = src.find("} return").unwrap() as u32 + 1;
            compute_file_function_identities(
                "nested.js",
                src,
                &[
                    FileFunctionSpec {
                        start: 0,
                        end: src.len() as u32,
                        raw_name: "outer",
                        is_module: false,
                        tie_breaker: "outer",
                    },
                    FileFunctionSpec {
                        start: inner_start,
                        end: inner_end,
                        raw_name: "inner",
                        is_module: false,
                        tie_breaker: "inner",
                    },
                ],
            )
            .unwrap()
        };
        let ids_before = compute(before);
        let ids_after = compute(after);
        assert_eq!(
            ids_before[0], ids_after[0],
            "outer identity must survive inner edit"
        );
        assert_ne!(ids_before[1], ids_after[1], "inner identity must change");
    }

    #[test]
    fn normalize_anchor_name_strips_anonymous_byte_offsets_and_keeps_member_suffix() {
        assert_eq!(
            normalize_anchor_name("<polint:anonymous:3771:3824>"),
            "<polint:anonymous>"
        );
        assert_eq!(
            normalize_anchor_name("<polint:anonymous:10:50>.destroy"),
            "<polint:anonymous>.destroy"
        );
        assert_eq!(normalize_anchor_name("Agent.destroy"), "Agent.destroy");
    }

    #[test]
    fn rejects_partial_overlap_and_bad_utf8_boundaries() {
        let src = "function f() { return 'é'; }";
        assert!(
            compute_file_function_identities(
                "x.js",
                src,
                &[
                    FileFunctionSpec {
                        start: 0,
                        end: 15,
                        raw_name: "a",
                        is_module: false,
                        tie_breaker: "a",
                    },
                    FileFunctionSpec {
                        start: 10,
                        end: 20,
                        raw_name: "b",
                        is_module: false,
                        tie_breaker: "b",
                    },
                ],
            )
            .is_err()
        );
        let accent = src.find('é').unwrap() as u32;
        assert!(
            compute_file_function_identities(
                "x.js",
                src,
                &[FileFunctionSpec {
                    start: accent + 1,
                    end: src.len() as u32,
                    raw_name: "bad",
                    is_module: false,
                    tie_breaker: "bad",
                }],
            )
            .is_err()
        );
    }

    #[test]
    fn equal_span_module_encloses_full_file_function() {
        let src = "function only() { return 1; }";
        let ids = compute_file_function_identities(
            "only.js",
            src,
            &[
                FileFunctionSpec {
                    start: 0,
                    end: src.len() as u32,
                    raw_name: "only",
                    is_module: false,
                    tie_breaker: "only",
                },
                FileFunctionSpec {
                    start: 0,
                    end: src.len() as u32,
                    raw_name: "<module>",
                    is_module: true,
                    tie_breaker: "<module>",
                },
            ],
        )
        .unwrap();
        assert_ne!(
            ids[0].body, ids[1].body,
            "module hashes a child marker while full-file function hashes its own source"
        );
    }

    #[test]
    fn the_content_hash_ignores_the_order_files_are_listed_in() {
        let root = Path::new("/nonexistent");
        let one = PackageIdentity::read(root, [("a.js", "1"), ("b.js", "2")], None, &[], "");
        let two = PackageIdentity::read(root, [("b.js", "2"), ("a.js", "1")], None, &[], "");
        assert_eq!(one, two);
        assert!(one.content.starts_with("files:"));
        let pinned = PackageIdentity::read(root, [], Some("sha512-x"), &[], "");
        assert_eq!(pinned.content, "integrity:sha512-x");
    }
}
