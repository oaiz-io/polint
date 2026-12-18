use crate::config::LoadedConfig;
use crate::core::rule_id_matches;
use crate::diagnostics::{
    Diagnostic, RULE_OUTCOME_ANALYZED, RunSummary, diagnostic_fingerprint, fingerprint,
};
use crate::repo_fs::{read_repo_file_to_string_with_limit, write_repo_file_atomic};
use globset::GlobSet;
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use thiserror::Error;

pub(crate) const DEFAULT_BASELINE_PATH: &str = ".polint/baseline.yaml";
const BASELINE_VERSION: u32 = 1;
const BASELINE_MAX_BYTES: u64 = 16 * 1_048_576;

#[derive(Debug, Error)]
pub(crate) enum BaselineError {
    #[error("refusing baseline path {path}: {reason}")]
    Path { path: PathBuf, reason: &'static str },
    #[error("failed to parse baseline YAML: {0}")]
    Yaml(#[from] serde_norway::Error),
    #[error("unsupported baseline version {0}; expected version 1")]
    UnsupportedVersion(u32),
    #[error("invalid {section} entry #{index}: {reason}; entry was `{entry}`")]
    InvalidEntry {
        section: &'static str,
        index: usize,
        entry: String,
        reason: &'static str,
    },
    #[error("baseline entry contains a newline and cannot be rendered compactly: `{0}`")]
    MultilineEntry(String),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct BaselineEntry {
    pub(crate) rule_id: String,
    pub(crate) fingerprint: String,
    pub(crate) file: String,
}

impl BaselineEntry {
    fn from_identity(identity: &DiagnosticIdentity<'_>) -> Self {
        Self {
            rule_id: identity.rule_id.to_string(),
            fingerprint: identity.baseline_fingerprint.clone(),
            file: identity.file.to_string(),
        }
    }

    #[cfg(test)]
    fn key(&self) -> BaselineKey {
        BaselineKey {
            rule_id: self.rule_id.clone(),
            fingerprint: self.fingerprint.clone(),
        }
    }

    fn as_protocol_string(&self) -> String {
        format!("{} {} {}", self.rule_id, self.fingerprint, self.file)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BaselineConfig {
    pub(crate) baseline: Vec<BaselineEntry>,
    pub(crate) ignore: Vec<BaselineEntry>,
}

#[derive(Debug, Clone)]
pub(crate) struct BaselineUpdate {
    pub(crate) config: BaselineConfig,
    pub(crate) replacements: BTreeMap<BaselineEntry, BaselineEntry>,
}

/// Scope of rules and file paths covered by a single `polint check` or
/// `polint baseline update` run.
///
/// Entries outside this scope were not evaluated in the current run, so they
/// must be reported as `out_of_scope` rather than `fixed`, must not participate
/// in cross-file relocation matching, and must be preserved untouched by
/// `polint baseline update`.
#[derive(Debug, Clone, Default)]
pub(crate) struct BaselineScope {
    profile_patterns: Option<BTreeSet<String>>,
    only_rule: Option<String>,
    unexecuted_rules: BTreeSet<String>,
    analyzed_rules: BTreeSet<String>,
    succeeded_providers: BTreeSet<String>,
    has_rule_telemetry: bool,
    has_provider_telemetry: bool,
    is_rule_filtered: bool,
    is_narrowed: bool,
    include_paths: Option<GlobSet>,
    rule_scope_paths: Option<GlobSet>,
}

impl BaselineScope {
    #[cfg(test)]
    pub(crate) fn unscoped() -> Self {
        Self::default()
    }

    pub(crate) fn from_run(
        loaded: &LoadedConfig,
        cli_paths: &[PathBuf],
        profile_patterns: Option<&BTreeSet<String>>,
        only_rule: Option<&str>,
        run_summary: &RunSummary,
        diagnostics: &[Diagnostic],
    ) -> anyhow::Result<Self> {
        let mut unexecuted_rules = BTreeSet::new();
        let mut analyzed_rules = BTreeSet::new();
        for row in &run_summary.rules {
            if row.outcome == RULE_OUTCOME_ANALYZED {
                analyzed_rules.insert(row.rule_id.clone());
            } else {
                unexecuted_rules.insert(row.rule_id.clone());
            }
        }
        for diagnostic in diagnostics {
            if let Some(failed_rule) = diagnostic.rule_id.strip_prefix("internal/") {
                unexecuted_rules.insert(failed_rule.to_string());
                analyzed_rules.remove(failed_rule);
            }
        }
        let succeeded_providers = run_summary
            .providers
            .iter()
            .filter(|provider| provider.status == "succeeded")
            .map(|provider| provider.provider_id.clone())
            .collect::<BTreeSet<_>>();

        let has_cli_paths = !cli_paths.is_empty();
        let is_rule_filtered = profile_patterns.is_some() || only_rule.is_some();
        let is_narrowed = is_rule_filtered || has_cli_paths;

        let include_paths = if has_cli_paths {
            baseline_cli_include_set(&loaded.config.workspace.include)?
        } else {
            None
        };

        let rule_scope_paths = if is_rule_filtered {
            effective_rule_scope_globset(loaded, profile_patterns, only_rule, run_summary)
        } else {
            None
        };

        Ok(Self {
            profile_patterns: profile_patterns.cloned(),
            only_rule: only_rule.map(ToString::to_string),
            unexecuted_rules,
            analyzed_rules,
            succeeded_providers,
            has_rule_telemetry: !run_summary.rules.is_empty(),
            has_provider_telemetry: !run_summary.providers.is_empty(),
            is_rule_filtered,
            is_narrowed,
            include_paths,
            rule_scope_paths,
        })
    }

    pub(crate) fn contains_entry(&self, entry: &BaselineEntry) -> bool {
        if self.unexecuted_rules.contains(&entry.rule_id) {
            return false;
        }
        if let Some(only_rule) = &self.only_rule
            && !rule_id_matches(only_rule, &entry.rule_id)
        {
            return false;
        }
        if let Some(provider_id) = parser_syntax_provider_id(&entry.rule_id) {
            if (self.has_rule_telemetry || self.has_provider_telemetry || self.is_rule_filtered)
                && !self.succeeded_providers.contains(&provider_id)
            {
                return false;
            }
        } else {
            let is_engine_rule = is_non_parser_engine_rule(&entry.rule_id);
            if let Some(patterns) = &self.profile_patterns
                && !patterns
                    .iter()
                    .any(|pattern| rule_id_matches(pattern, &entry.rule_id))
            {
                return false;
            }
            if self.has_rule_telemetry
                && self.is_narrowed
                && !is_engine_rule
                && !self.analyzed_rules.contains(&entry.rule_id)
            {
                return false;
            }
        }
        if self.include_paths.is_some() || self.rule_scope_paths.is_some() {
            let normalized_file = normalize_baseline_file_path(&entry.file);
            if let Some(include_paths) = &self.include_paths
                && !matches_globset(include_paths, normalized_file.as_ref())
            {
                return false;
            }
            if let Some(rule_scope_paths) = &self.rule_scope_paths
                && !matches_globset(rule_scope_paths, normalized_file.as_ref())
            {
                return false;
            }
        }
        true
    }
}

fn is_non_parser_engine_rule(rule_id: &str) -> bool {
    rule_id.starts_with("polint/") || rule_id.starts_with("internal/")
}

/// Maps a language parser diagnostic rule id (`parser/<lang>`) to the syntax
/// provider id that emits it (`polint.<lang>.syntax`, e.g. `parser/go` ->
/// `polint.go.syntax`, `parser/ts` -> `polint.ts.syntax`).
///
/// Any new language frontend that emits `parser/<lang>` diagnostics must follow
/// this provider naming convention (or extend this mapping) so scoped baseline
/// updates know whether that parser ran.
fn parser_syntax_provider_id(rule_id: &str) -> Option<String> {
    let lang = rule_id.strip_prefix("parser/")?;
    (!lang.is_empty()).then(|| format!("polint.{lang}.syntax"))
}

fn baseline_cli_include_set(patterns: &[String]) -> anyhow::Result<Option<GlobSet>> {
    let mut expanded = Vec::with_capacity(patterns.len() * 2);
    for pattern in patterns {
        let normalized = pattern.replace('\\', "/");
        let trimmed = normalized.trim_start_matches("./").trim_start_matches('/');
        if matches!(trimmed, "" | "." | "**" | "**/*") {
            return Ok(None);
        }
        expanded.push(pattern.clone());
        // A deleted directory passed without a trailing slash cannot be
        // detected with `Path::is_dir()`, so `check_path_pattern` emits the
        // literal path without `/**`. Match both the literal path and any
        // descendants so `polint baseline update <deleted-dir>` still prunes
        // entries inside that directory.
        if !trimmed.contains(['*', '?', '[', ']', '{', '}']) {
            expanded.push(format!("{}/**", trimmed.trim_end_matches('/')));
        }
    }
    if expanded.is_empty() {
        return Ok(None);
    }
    Ok(Some(crate::config::build_glob_set(&expanded)?))
}

fn normalize_baseline_file_path(file: &str) -> Cow<'_, str> {
    if !file.contains('\\') {
        return Cow::Borrowed(file.trim_start_matches("./"));
    }
    Cow::Owned(file.replace('\\', "/").trim_start_matches("./").to_string())
}

fn matches_globset(globs: &GlobSet, normalized_path: &str) -> bool {
    if globs.is_empty() {
        return false;
    }
    if globs.is_match(normalized_path) {
        return true;
    }
    globs.is_match(format!("./{normalized_path}"))
}

fn effective_rule_scope_globset(
    loaded: &LoadedConfig,
    profile_patterns: Option<&BTreeSet<String>>,
    only_rule: Option<&str>,
    run_summary: &RunSummary,
) -> Option<GlobSet> {
    if !run_summary.rules.is_empty() {
        let mut patterns = Vec::new();
        let mut matched_any = false;
        for row in &run_summary.rules {
            if let Some(profile_patterns) = profile_patterns
                && !profile_patterns
                    .iter()
                    .any(|pattern| rule_id_matches(pattern, &row.rule_id))
            {
                continue;
            }
            if let Some(pattern) = only_rule
                && !rule_id_matches(pattern, &row.rule_id)
            {
                continue;
            }
            matched_any = true;
            let config = loaded.rule_config(&row.rule_id)?;
            if config.files.is_empty() {
                return None;
            }
            patterns.extend(config.files.iter().cloned());
        }
        return matched_any
            .then(|| crate::config::build_glob_set(&patterns).ok())
            .flatten();
    }

    let entries = loaded
        .config
        .rules
        .config
        .iter()
        .filter(|entry| {
            profile_patterns.is_none_or(|patterns| {
                patterns
                    .iter()
                    .any(|pattern| rule_id_matches(pattern, &entry.id))
            })
        })
        .filter(|entry| only_rule.is_none_or(|pattern| rule_id_matches(pattern, &entry.id)))
        .collect::<Vec<_>>();
    if entries.is_empty() {
        return None;
    }
    let mut patterns = Vec::new();
    for entry in entries {
        if entry.files.is_empty() {
            return None;
        }
        patterns.extend(entry.files.iter().cloned());
    }
    crate::config::build_glob_set(&patterns).ok()
}

impl BaselineConfig {
    pub(crate) fn from_diagnostics(diagnostics: &[Diagnostic]) -> Self {
        let baseline = diagnostic_identities(diagnostics)
            .iter()
            .map(BaselineEntry::from_identity)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        Self {
            baseline,
            ignore: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn updated_for_current_diagnostics(&self, diagnostics: &[Diagnostic]) -> Self {
        self.updated_for_current_diagnostics_in_scope(diagnostics, &BaselineScope::unscoped())
            .config
    }

    pub(crate) fn updated_for_current_diagnostics_in_scope(
        &self,
        diagnostics: &[Diagnostic],
        scope: &BaselineScope,
    ) -> BaselineUpdate {
        let identities = diagnostic_identities(diagnostics);
        let baseline_entries = active_baseline_entries(self);
        let in_scope_mask: Vec<bool> = baseline_entries
            .iter()
            .map(|entry| scope.contains_entry(entry))
            .collect();
        let ignore_matches =
            match_entries_to_diagnostics(&self.ignore, &identities, None, false, None);
        let baseline_matches = match_entries_to_diagnostics(
            baseline_entries.as_ref(),
            &identities,
            Some(&ignore_matches.matched_diagnostics),
            true,
            Some(&in_scope_mask),
        );
        let mut baseline = BTreeSet::new();
        let mut replacements = BTreeMap::new();
        for (entry_index, entry) in baseline_entries.iter().enumerate() {
            if let Some(diagnostic_index) = baseline_matches.entry_to_diagnostic[entry_index] {
                let refreshed = BaselineEntry::from_identity(&identities[diagnostic_index]);
                if refreshed != *entry {
                    replacements.insert(entry.clone(), refreshed.clone());
                }
                baseline.insert(refreshed);
            } else if !in_scope_mask[entry_index] {
                baseline.insert(entry.clone());
            }
        }
        let ignore = self
            .ignore
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        BaselineUpdate {
            config: Self {
                baseline: baseline.into_iter().collect(),
                ignore,
            },
            replacements,
        }
    }
}

#[derive(Debug, Clone)]
struct EntryMatches {
    matched_diagnostics: Vec<bool>,
    matched_count: usize,
    entry_to_diagnostic: Vec<Option<usize>>,
    stale_path_entries: BTreeSet<BaselineEntry>,
}

impl EntryMatches {
    fn new(entry_count: usize, diagnostic_count: usize) -> Self {
        Self {
            matched_diagnostics: vec![false; diagnostic_count],
            matched_count: 0,
            entry_to_diagnostic: vec![None; entry_count],
            stale_path_entries: BTreeSet::new(),
        }
    }

    fn insert(
        &mut self,
        entry_index: usize,
        identity: &DiagnosticIdentity<'_>,
        entry: &BaselineEntry,
    ) {
        if !self.matched_diagnostics[identity.index] {
            self.matched_diagnostics[identity.index] = true;
            self.matched_count += 1;
        }
        self.entry_to_diagnostic[entry_index] = Some(identity.index);
        if entry.file != identity.file {
            self.stale_path_entries.insert(entry.clone());
        }
    }
}

#[derive(Debug, Clone)]
struct DiagnosticIdentity<'a> {
    index: usize,
    rule_id: &'a str,
    file: &'a str,
    stable_fingerprint: &'a str,
    baseline_fingerprint: String,
}

impl<'a> DiagnosticIdentity<'a> {
    fn new(index: usize, diagnostic: &'a Diagnostic, baseline_fingerprint: String) -> Self {
        Self {
            index,
            rule_id: diagnostic.rule_id.as_str(),
            file: diagnostic.file.as_str(),
            stable_fingerprint: diagnostic.stable_fingerprint.as_str(),
            baseline_fingerprint,
        }
    }

    /// Returns the diagnostic's distinct fingerprint aliases: the stable
    /// fingerprint and, when different, the occurrence-qualified baseline
    /// fingerprint.
    fn distinct_fingerprints(&self) -> (&str, Option<&str>) {
        if self.baseline_fingerprint == self.stable_fingerprint {
            (self.stable_fingerprint, None)
        } else {
            (
                self.stable_fingerprint,
                Some(self.baseline_fingerprint.as_str()),
            )
        }
    }

    #[cfg(test)]
    fn matches_key(&self, rule_id: &str, fingerprint: &str) -> bool {
        self.rule_id == rule_id
            && (self.stable_fingerprint == fingerprint || self.baseline_fingerprint == fingerprint)
    }

    #[cfg(test)]
    fn matches_entry(&self, entry: &BaselineEntry) -> bool {
        self.matches_key(&entry.rule_id, &entry.fingerprint)
    }
}

#[derive(Debug, Clone)]
struct DiagnosticIdentitySeed<'a> {
    index: usize,
    rule_id: &'a str,
    file: &'a str,
    range: (u32, u32, u32, u32),
    stable_fingerprint: &'a str,
    baseline_base: BaselineFingerprint,
}

#[derive(Debug, Clone)]
struct BaselineFingerprint {
    value: String,
    is_custom: bool,
}

fn active_baseline_entries(config: &BaselineConfig) -> Cow<'_, [BaselineEntry]> {
    if config.ignore.is_empty() {
        return Cow::Borrowed(&config.baseline);
    }
    let ignored_entries = config.ignore.iter().collect::<HashSet<&BaselineEntry>>();
    Cow::Owned(
        config
            .baseline
            .iter()
            .filter(|entry| !ignored_entries.contains(*entry))
            .cloned()
            .collect(),
    )
}

fn diagnostic_identities(diagnostics: &[Diagnostic]) -> Vec<DiagnosticIdentity<'_>> {
    let seeds = diagnostics
        .iter()
        .enumerate()
        .map(|(index, diagnostic)| DiagnosticIdentitySeed {
            index,
            rule_id: diagnostic.rule_id.as_str(),
            file: diagnostic.file.as_str(),
            range: (
                diagnostic.range.start_line,
                diagnostic.range.start_col,
                diagnostic.range.end_line,
                diagnostic.range.end_col,
            ),
            stable_fingerprint: diagnostic.stable_fingerprint.as_str(),
            baseline_base: baseline_fingerprint_base(diagnostic),
        })
        .collect::<Vec<_>>();

    let mut baseline_fingerprints = vec![String::new(); seeds.len()];
    let mut ordered_seed_indices = (0..seeds.len()).collect::<Vec<_>>();
    ordered_seed_indices.sort_by(|left, right| {
        let left = &seeds[*left];
        let right = &seeds[*right];
        (
            left.rule_id,
            left.file,
            left.baseline_base.value.as_str(),
            left.range,
            left.stable_fingerprint,
            left.index,
        )
            .cmp(&(
                right.rule_id,
                right.file,
                right.baseline_base.value.as_str(),
                right.range,
                right.stable_fingerprint,
                right.index,
            ))
    });

    // `ordered_seed_indices` groups equal `(rule_id, file, baseline_base.value)`
    // runs contiguously, so occurrence numbering needs only the previous run key.
    let mut prev_scope: Option<(&str, &str, &str)> = None;
    let mut next_occurrence = 0usize;
    for seed_index in ordered_seed_indices {
        let seed = &seeds[seed_index];
        if seed.baseline_base.is_custom {
            baseline_fingerprints[seed_index] = seed.baseline_base.value.clone();
            continue;
        }
        let scope = (seed.rule_id, seed.file, seed.baseline_base.value.as_str());
        if prev_scope != Some(scope) {
            prev_scope = Some(scope);
            next_occurrence = 0;
        }
        baseline_fingerprints[seed_index] =
            baseline_fingerprint_for_occurrence(&seed.baseline_base.value, next_occurrence);
        next_occurrence += 1;
    }

    seeds
        .into_iter()
        .zip(baseline_fingerprints)
        .map(|(seed, baseline_fingerprint)| {
            DiagnosticIdentity::new(seed.index, &diagnostics[seed.index], baseline_fingerprint)
        })
        .collect()
}

#[derive(Default)]
struct FifoIndices {
    indices: Vec<usize>,
    head: usize,
}

impl FifoIndices {
    fn push(&mut self, index: usize) {
        self.indices.push(index);
    }

    fn pop_unconsumed(&mut self, consumed: &[bool]) -> Option<usize> {
        while self.head < self.indices.len() {
            let idx = self.indices[self.head];
            self.head += 1;
            if !consumed[idx] {
                return Some(idx);
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
enum UnmatchedEntrySlot {
    Single(usize),
    Ambiguous,
}

#[derive(Clone, Copy, Default)]
struct RelocationDiagSlot {
    available: usize,
    xor_indices: usize,
}

fn match_entries_to_diagnostics(
    entries: &[BaselineEntry],
    identities: &[DiagnosticIdentity<'_>],
    excluded_diagnostics: Option<&[bool]>,
    allow_relocation: bool,
    relocatable_entries: Option<&[bool]>,
) -> EntryMatches {
    let mut matches = EntryMatches::new(entries.len(), identities.len());
    if entries.is_empty() || identities.is_empty() {
        return matches;
    }

    let mut consumed = match excluded_diagnostics {
        Some(excluded) => {
            debug_assert_eq!(
                excluded.len(),
                identities.len(),
                "excluded_diagnostics length must match identities length",
            );
            excluded.to_vec()
        }
        None => vec![false; identities.len()],
    };
    if let Some(relocatable) = relocatable_entries {
        debug_assert_eq!(
            relocatable.len(),
            entries.len(),
            "relocatable_entries length must match entries length",
        );
    }

    // Stage 1: exact `(rule_id, fingerprint, file)` matching in entry order.
    // Index both distinct aliases in diagnostic order so FIFO pops select the
    // exact lowest-index unconsumed diagnostic.
    let mut exact_index: HashMap<(&str, &str, &str), FifoIndices> =
        HashMap::with_capacity(identities.len());
    for identity in identities {
        if consumed[identity.index] {
            continue;
        }
        let (fp0, fp1) = identity.distinct_fingerprints();
        exact_index
            .entry((identity.rule_id, fp0, identity.file))
            .or_default()
            .push(identity.index);
        if let Some(fp1) = fp1 {
            exact_index
                .entry((identity.rule_id, fp1, identity.file))
                .or_default()
                .push(identity.index);
        }
    }

    for (entry_index, entry) in entries.iter().enumerate() {
        let key = (
            entry.rule_id.as_str(),
            entry.fingerprint.as_str(),
            entry.file.as_str(),
        );
        let Some(queue) = exact_index.get_mut(&key) else {
            continue;
        };
        if let Some(diag_index) = queue.pop_unconsumed(&consumed) {
            consumed[diag_index] = true;
            matches.insert(entry_index, &identities[diag_index], entry);
        }
    }

    if !allow_relocation {
        return matches;
    }

    // Stage 2: unambiguous relocation over unmatched relocatable entries.
    // Keep only keys with a single unmatched entry, then traverse in sorted
    // `(rule_id, fingerprint)` order while updating both aliases whenever a
    // diagnostic is claimed so mid-traversal ambiguity resolution matches
    // sorted-key scanning identically.
    let mut unmatched_by_key: HashMap<(&str, &str), UnmatchedEntrySlot> = HashMap::new();
    for (entry_index, entry) in entries.iter().enumerate() {
        if matches.entry_to_diagnostic[entry_index].is_none()
            && relocatable_entries.is_none_or(|mask| mask[entry_index])
        {
            let key = (entry.rule_id.as_str(), entry.fingerprint.as_str());
            unmatched_by_key
                .entry(key)
                .and_modify(|slot| *slot = UnmatchedEntrySlot::Ambiguous)
                .or_insert(UnmatchedEntrySlot::Single(entry_index));
        }
    }

    let mut single_relocation_keys: Vec<((&str, &str), usize)> = unmatched_by_key
        .into_iter()
        .filter_map(|(key, slot)| match slot {
            UnmatchedEntrySlot::Single(entry_index) => Some((key, entry_index)),
            UnmatchedEntrySlot::Ambiguous => None,
        })
        .collect();
    if single_relocation_keys.is_empty() {
        return matches;
    }
    single_relocation_keys.sort_unstable_by_key(|(left, _)| *left);

    let mut reloc_diags: HashMap<(&str, &str), RelocationDiagSlot> =
        HashMap::with_capacity(single_relocation_keys.len());
    for &(key, _) in &single_relocation_keys {
        reloc_diags.insert(key, RelocationDiagSlot::default());
    }

    for identity in identities {
        if consumed[identity.index] {
            continue;
        }
        let (fp0, fp1) = identity.distinct_fingerprints();
        if let Some(slot) = reloc_diags.get_mut(&(identity.rule_id, fp0)) {
            slot.available += 1;
            slot.xor_indices ^= identity.index;
        }
        if let Some(fp1) = fp1
            && let Some(slot) = reloc_diags.get_mut(&(identity.rule_id, fp1))
        {
            slot.available += 1;
            slot.xor_indices ^= identity.index;
        }
    }

    for (key, entry_index) in single_relocation_keys {
        let Some(slot) = reloc_diags.get(&key) else {
            continue;
        };
        if slot.available != 1 {
            continue;
        }
        let diag_index = slot.xor_indices;
        debug_assert!(!consumed[diag_index]);
        consumed[diag_index] = true;

        let identity = &identities[diag_index];
        let (fp0, fp1) = identity.distinct_fingerprints();
        if let Some(alias_slot) = reloc_diags.get_mut(&(identity.rule_id, fp0)) {
            alias_slot.available -= 1;
            alias_slot.xor_indices ^= diag_index;
        }
        if let Some(fp1) = fp1
            && let Some(alias_slot) = reloc_diags.get_mut(&(identity.rule_id, fp1))
        {
            alias_slot.available -= 1;
            alias_slot.xor_indices ^= diag_index;
        }

        matches.insert(entry_index, identity, &entries[entry_index]);
    }

    matches
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct BaselineSummary {
    pub(crate) new: usize,
    pub(crate) existing: usize,
    pub(crate) fixed: usize,
    pub(crate) out_of_scope: usize,
    pub(crate) ignored: usize,
    pub(crate) stale_path: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct BaselineClassification {
    pub(crate) visible_diagnostics: Vec<Diagnostic>,
    pub(crate) new_diagnostics: Vec<Diagnostic>,
    pub(crate) summary: BaselineSummary,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct BaselineKey {
    rule_id: String,
    fingerprint: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BaselineWire {
    version: u32,
    #[serde(default)]
    baseline: Vec<String>,
    #[serde(default, rename = "ignore")]
    ignore: Vec<String>,
}

pub(crate) fn load_baseline(root: &Path) -> Result<BaselineConfig, BaselineError> {
    load_baseline_with_raw(root).map(|(config, _)| config)
}

pub(crate) fn load_baseline_with_raw(
    root: &Path,
) -> Result<(BaselineConfig, String), BaselineError> {
    let raw = read_repo_file_to_string_with_limit(root, DEFAULT_BASELINE_PATH, BASELINE_MAX_BYTES)
        .map_err(|error| BaselineError::Path {
            path: root.join(DEFAULT_BASELINE_PATH),
            reason: error.stable_reason(),
        })?;
    let config = parse_baseline(&raw)?;
    Ok((config, raw))
}

pub(crate) fn write_baseline(root: &Path, config: &BaselineConfig) -> Result<(), BaselineError> {
    let rendered = render_baseline(config)?;
    write_baseline_raw(root, rendered)
}

pub(crate) fn write_updated_baseline(
    root: &Path,
    raw: &str,
    update: &BaselineUpdate,
) -> Result<(), BaselineError> {
    let rendered = render_updated_baseline(raw, update)?;
    write_baseline_raw(root, rendered)
}

fn write_baseline_raw(root: &Path, rendered: String) -> Result<(), BaselineError> {
    write_repo_file_atomic(root, DEFAULT_BASELINE_PATH, rendered).map_err(|error| {
        BaselineError::Path {
            path: root.join(DEFAULT_BASELINE_PATH),
            reason: error.stable_reason(),
        }
    })
}

pub(crate) fn parse_baseline(raw: &str) -> Result<BaselineConfig, BaselineError> {
    let wire: BaselineWire = serde_norway::from_str(raw)?;
    if wire.version != BASELINE_VERSION {
        return Err(BaselineError::UnsupportedVersion(wire.version));
    }
    let baseline = parse_entries("baseline", &wire.baseline)?;
    let ignore = parse_entries("ignore", &wire.ignore)?;
    Ok(BaselineConfig { baseline, ignore })
}

pub(crate) fn render_baseline(config: &BaselineConfig) -> Result<String, BaselineError> {
    let mut out = String::from("version: 1\n\n");
    push_section(&mut out, "baseline", &config.baseline)?;
    push_section(&mut out, "ignore", &config.ignore)?;
    Ok(out)
}

/// Updates an existing baseline YAML document in place while preserving
/// comments, blank lines, quote style of untouched entries, and entry order.
///
/// The patched output is re-parsed and checked against `update.config`. If the
/// source YAML uses a layout this line-oriented patcher cannot safely preserve
/// (such as a flow sequence or multi-line scalar), it falls back to canonical
/// [`render_baseline`].
pub(crate) fn render_updated_baseline(
    raw: &str,
    update: &BaselineUpdate,
) -> Result<String, BaselineError> {
    if let Some(patched) = patch_baseline_yaml(raw, update)?
        && parse_baseline(&patched)
            .ok()
            .is_some_and(|parsed| parsed == update.config)
    {
        return Ok(patched);
    }
    render_baseline(&update.config)
}

fn patch_baseline_yaml(
    raw: &str,
    update: &BaselineUpdate,
) -> Result<Option<String>, BaselineError> {
    let kept = update.config.baseline.iter().collect::<BTreeSet<_>>();
    let mut emitted = BTreeSet::<BaselineEntry>::new();
    let mut in_baseline_section = false;
    let mut saw_baseline_header = false;
    let mut out = String::with_capacity(raw.len());

    for segment in raw.split_inclusive('\n') {
        let (line, ending) = if let Some(stripped) = segment.strip_suffix("\r\n") {
            (stripped, "\r\n")
        } else if let Some(stripped) = segment.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (segment, "")
        };

        if let Some(top_key) = top_level_yaml_key(line) {
            if top_key == "baseline" {
                saw_baseline_header = true;
                let rest = line
                    .split_once(':')
                    .map(|(_, rest)| rest)
                    .unwrap_or_default();
                let (value_part, comment_part) = split_yaml_comment_unquoted(rest);
                let trimmed_value = value_part.trim();
                if trimmed_value == "[]" {
                    in_baseline_section = false;
                    if !update.config.baseline.is_empty() {
                        return Ok(None);
                    }
                    out.push_str(line);
                    out.push_str(ending);
                } else if trimmed_value.is_empty() {
                    in_baseline_section = true;
                    if update.config.baseline.is_empty() {
                        out.push_str("baseline: []");
                        out.push_str(comment_part);
                        out.push_str(ending);
                    } else {
                        out.push_str(line);
                        out.push_str(ending);
                    }
                } else {
                    // Inline flow sequence or non-block layout: fall back to canonical render.
                    return Ok(None);
                }
                continue;
            }
            in_baseline_section = false;
            out.push_str(line);
            out.push_str(ending);
            continue;
        }

        if !in_baseline_section {
            out.push_str(line);
            out.push_str(ending);
            continue;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            out.push_str(line);
            out.push_str(ending);
            continue;
        }

        if !is_yaml_sequence_item_line(trimmed) {
            return Ok(None);
        }

        let Ok(parsed_items) = serde_norway::from_str::<Vec<String>>(trimmed) else {
            return Ok(None);
        };
        if parsed_items.len() != 1 {
            return Ok(None);
        }
        let Ok(entry) = parse_entry("baseline", 1, &parsed_items[0]) else {
            return Ok(None);
        };

        if let Some(replacement) = update.replacements.get(&entry) {
            if !kept.contains(replacement) {
                continue;
            }
            if !emitted.insert(replacement.clone()) {
                continue;
            }
            let protocol = replacement.as_protocol_string();
            if protocol.contains(['\n', '\r']) {
                return Err(BaselineError::MultilineEntry(protocol));
            }
            let Some(updated_line) =
                replace_yaml_list_item_scalar(line, &quote_yaml_string(&protocol))
            else {
                return Ok(None);
            };
            out.push_str(&updated_line);
            out.push_str(ending);
        } else if kept.contains(&entry) && emitted.insert(entry) {
            out.push_str(line);
            out.push_str(ending);
        }
    }

    if !saw_baseline_header && !update.config.baseline.is_empty() {
        return Ok(None);
    }

    Ok(Some(out))
}

fn top_level_yaml_key(line: &str) -> Option<&str> {
    if line.is_empty() || line.starts_with([' ', '\t', '#', '-']) {
        return None;
    }
    let (key, _) = line.split_once(':')?;
    let key = key.trim_end();
    (!key.is_empty() && !key.contains(char::is_whitespace)).then_some(key)
}

fn is_yaml_sequence_item_line(trimmed: &str) -> bool {
    trimmed
        .strip_prefix('-')
        .is_some_and(|rest| rest.starts_with(char::is_whitespace))
}

fn split_yaml_comment_unquoted(s: &str) -> (&str, &str) {
    let bytes = s.as_bytes();
    for (index, &byte) in bytes.iter().enumerate() {
        if byte == b'#' && (index == 0 || bytes[index - 1].is_ascii_whitespace()) {
            let mut comment_start = index;
            while comment_start > 0 && bytes[comment_start - 1].is_ascii_whitespace() {
                comment_start -= 1;
            }
            return (&s[..comment_start], &s[comment_start..]);
        }
    }
    (s, "")
}

fn replace_yaml_list_item_scalar(line: &str, new_scalar: &str) -> Option<String> {
    let dash_idx = line.find('-')?;
    let after_dash = &line[dash_idx + 1..];
    let ws_len = after_dash
        .char_indices()
        .find(|(_, ch)| !ch.is_whitespace())
        .map(|(idx, _)| idx)?;
    let scalar_start = dash_idx + 1 + ws_len;
    let prefix = &line[..scalar_start];
    let rest = &line[scalar_start..];

    let scalar_end = if rest.starts_with('\'') {
        find_single_quoted_yaml_end(rest)?
    } else if rest.starts_with('"') {
        find_double_quoted_yaml_end(rest)?
    } else {
        let (value_part, _) = split_yaml_comment_unquoted(rest);
        value_part.trim_end().len()
    };

    let suffix = &rest[scalar_end..];
    let suffix_trimmed = suffix.trim_start();
    if !suffix_trimmed.is_empty() && !suffix_trimmed.starts_with('#') {
        return None;
    }
    Some(format!("{prefix}{new_scalar}{suffix}"))
}

fn find_single_quoted_yaml_end(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut idx = 1;
    while idx < bytes.len() {
        if bytes[idx] == b'\'' {
            if idx + 1 < bytes.len() && bytes[idx + 1] == b'\'' {
                idx += 2;
                continue;
            }
            return Some(idx + 1);
        }
        idx += 1;
    }
    None
}

fn find_double_quoted_yaml_end(s: &str) -> Option<usize> {
    let mut chars = s.char_indices();
    chars.next()?;
    while let Some((idx, ch)) = chars.next() {
        if ch == '\\' {
            chars.next()?;
            continue;
        }
        if ch == '"' {
            return Some(idx + ch.len_utf8());
        }
    }
    None
}

#[cfg(test)]
pub(crate) fn classify_diagnostics(
    diagnostics: &[Diagnostic],
    config: &BaselineConfig,
) -> BaselineClassification {
    classify_diagnostics_in_scope(diagnostics, config, &BaselineScope::unscoped())
}

pub(crate) fn classify_diagnostics_in_scope(
    diagnostics: &[Diagnostic],
    config: &BaselineConfig,
    scope: &BaselineScope,
) -> BaselineClassification {
    let identities = diagnostic_identities(diagnostics);
    let baseline_entries = active_baseline_entries(config);
    let in_scope_mask: Vec<bool> = baseline_entries
        .iter()
        .map(|entry| scope.contains_entry(entry))
        .collect();
    let ignore_matches =
        match_entries_to_diagnostics(&config.ignore, &identities, None, false, None);
    let baseline_matches = match_entries_to_diagnostics(
        baseline_entries.as_ref(),
        &identities,
        Some(&ignore_matches.matched_diagnostics),
        true,
        Some(&in_scope_mask),
    );
    let mut visible_diagnostics = Vec::with_capacity(diagnostics.len());
    let mut new_diagnostics = Vec::new();
    let mut summary = BaselineSummary::default();

    for (index, diagnostic) in diagnostics.iter().enumerate() {
        if ignore_matches.matched_diagnostics[index] {
            continue;
        }
        if baseline_matches.matched_diagnostics[index] {
            visible_diagnostics.push(diagnostic.clone());
            continue;
        }
        summary.new += 1;
        visible_diagnostics.push(diagnostic.clone());
        new_diagnostics.push(diagnostic.clone());
    }

    summary.ignored = ignore_matches.matched_count;
    summary.existing = baseline_matches.matched_count;
    for (entry_index, &in_scope) in in_scope_mask.iter().enumerate() {
        if baseline_matches.entry_to_diagnostic[entry_index].is_some() {
            continue;
        }
        if in_scope {
            summary.fixed += 1;
        } else {
            summary.out_of_scope += 1;
        }
    }
    summary.stale_path = baseline_matches.stale_path_entries.len();

    BaselineClassification {
        visible_diagnostics,
        new_diagnostics,
        summary,
    }
}

pub(crate) fn render_baseline_summary(summary: &BaselineSummary) -> String {
    let mut out = String::new();
    out.push_str("\nBaseline summary\n");
    out.push_str(&format!("  new: {}\n", summary.new));
    out.push_str(&format!("  existing: {}\n", summary.existing));
    out.push_str(&format!("  fixed: {}\n", summary.fixed));
    if summary.out_of_scope > 0 {
        out.push_str(&format!("  out_of_scope: {}\n", summary.out_of_scope));
    }
    out.push_str(&format!("  ignored: {}\n", summary.ignored));
    if summary.stale_path > 0 {
        out.push_str(&format!("  stale_path: {}\n", summary.stale_path));
    }
    out
}

fn parse_entries(
    section: &'static str,
    raw_entries: &[String],
) -> Result<Vec<BaselineEntry>, BaselineError> {
    raw_entries
        .iter()
        .enumerate()
        .map(|(index, entry)| parse_entry(section, index + 1, entry))
        .collect::<Result<BTreeSet<_>, _>>()
        .map(|entries| entries.into_iter().collect())
}

fn parse_entry(
    section: &'static str,
    index: usize,
    raw: &str,
) -> Result<BaselineEntry, BaselineError> {
    let entry = raw.trim();
    if entry.is_empty() {
        return invalid_entry(section, index, raw, "entry must not be empty");
    }
    if entry.contains(['\n', '\r']) {
        return invalid_entry(section, index, raw, "entry must fit on one line");
    }

    let (rule_id, rest) = next_token(entry)
        .ok_or_else(|| invalid_entry_error(section, index, raw, "missing fingerprint and file"))?;
    let (fingerprint, file) = next_token(rest.trim_start())
        .ok_or_else(|| invalid_entry_error(section, index, raw, "missing file"))?;
    let file = file.trim();
    if file.is_empty() {
        return invalid_entry(section, index, raw, "file must not be empty");
    }
    Ok(BaselineEntry {
        rule_id: rule_id.to_string(),
        fingerprint: fingerprint.to_string(),
        file: file.to_string(),
    })
}

fn next_token(s: &str) -> Option<(&str, &str)> {
    let trimmed = s.trim_start();
    let split_at = trimmed.find(char::is_whitespace)?;
    let token = &trimmed[..split_at];
    if token.is_empty() {
        return None;
    }
    Some((token, &trimmed[split_at..]))
}

fn invalid_entry<T>(
    section: &'static str,
    index: usize,
    entry: &str,
    reason: &'static str,
) -> Result<T, BaselineError> {
    Err(invalid_entry_error(section, index, entry, reason))
}

fn invalid_entry_error(
    section: &'static str,
    index: usize,
    entry: &str,
    reason: &'static str,
) -> BaselineError {
    BaselineError::InvalidEntry {
        section,
        index,
        entry: entry.to_string(),
        reason,
    }
}

fn push_section(
    out: &mut String,
    name: &'static str,
    entries: &[BaselineEntry],
) -> Result<(), BaselineError> {
    if entries.is_empty() {
        out.push_str(&format!("{name}: []\n"));
        return Ok(());
    }
    out.push_str(&format!("{name}:\n"));
    for entry in entries {
        let value = entry.as_protocol_string();
        if value.contains(['\n', '\r']) {
            return Err(BaselineError::MultilineEntry(value));
        }
        out.push_str("  - ");
        out.push_str(&quote_yaml_string(&value));
        out.push('\n');
    }
    Ok(())
}

fn quote_yaml_string(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn baseline_fingerprint_base(diagnostic: &Diagnostic) -> BaselineFingerprint {
    let default_stable = diagnostic_fingerprint(
        &diagnostic.rule_id,
        &diagnostic.file,
        diagnostic.range,
        &diagnostic.message,
    );
    if diagnostic.stable_fingerprint != default_stable {
        return BaselineFingerprint {
            value: diagnostic.stable_fingerprint.clone(),
            is_custom: true,
        };
    }

    let severity = diagnostic.severity.to_string();
    let mut parts = vec![
        "baseline-v1",
        diagnostic.rule_id.as_str(),
        severity.as_str(),
        diagnostic.message.as_str(),
    ];
    for evidence in &diagnostic.evidence {
        parts.push("evidence");
        parts.push(evidence.label.as_str());
        parts.push(evidence.value.as_str());
    }
    for label in &diagnostic.labels {
        parts.push("label");
        parts.push(label.message.as_str());
    }
    if let Some(help) = &diagnostic.help {
        parts.push("help");
        parts.push(help.as_str());
    }
    for suggestion in &diagnostic.suggestions {
        parts.push("suggestion");
        parts.push(suggestion.message.as_str());
    }
    if let Some(fix) = &diagnostic.fix {
        parts.push("fix");
        parts.push(fix.message.as_str());
        if let Some(replacement) = &fix.replacement {
            parts.push(replacement.as_str());
        }
    }
    BaselineFingerprint {
        value: fingerprint(&parts),
        is_custom: false,
    }
}

fn baseline_fingerprint_for_occurrence(base: &str, occurrence: usize) -> String {
    if occurrence == 0 {
        return base.to_string();
    }
    let occurrence = occurrence.to_string();
    fingerprint(&["baseline-v1-occurrence", base, occurrence.as_str()])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::{Severity, TextRange};

    fn diagnostic(rule_id: &str, fingerprint: &str, file: &str) -> Diagnostic {
        Diagnostic::new(
            rule_id,
            Severity::Warn,
            file,
            TextRange::point(1, 1),
            "message",
        )
        .with_fingerprint(fingerprint)
    }

    fn default_diagnostic(rule_id: &str, file: &str, line: u32, message: &str) -> Diagnostic {
        Diagnostic::new(
            rule_id,
            Severity::Warn,
            file,
            TextRange::point(line, 1),
            message,
        )
    }

    #[test]
    fn parse_baseline_accepts_compact_string_arrays() {
        let config = parse_baseline(
            r#"
version: 1
baseline:
  - "local/a fp-a src/a.go"
ignore:
  - "local/b fp-b src/b.go"
"#,
        )
        .unwrap();

        assert_eq!(config.baseline[0].rule_id, "local/a");
        assert_eq!(config.baseline[0].fingerprint, "fp-a");
        assert_eq!(config.baseline[0].file, "src/a.go");
        assert_eq!(config.ignore[0].rule_id, "local/b");
    }

    #[test]
    fn parse_entry_keeps_spaces_in_file_path() {
        let config = parse_baseline(
            r#"
version: 1
baseline:
  - "local/a fp-a src/path with spaces.go"
"#,
        )
        .unwrap();

        assert_eq!(config.baseline[0].file, "src/path with spaces.go");
    }

    #[cfg(unix)]
    #[test]
    fn load_baseline_rejects_symlink_escape() {
        let repo = tempfile::tempdir().expect("repo");
        let outside = tempfile::tempdir().expect("outside");
        std::fs::create_dir_all(repo.path().join(".polint")).expect("repo .polint");
        std::fs::write(
            outside.path().join("baseline.yaml"),
            "version: 1\nbaseline: []\n",
        )
        .expect("write outside baseline");
        std::os::unix::fs::symlink(
            outside.path().join("baseline.yaml"),
            repo.path().join(DEFAULT_BASELINE_PATH),
        )
        .expect("symlink baseline");

        let error = load_baseline(repo.path()).expect_err("symlink escape should fail");

        assert!(error.to_string().contains("path escapes repository root"));
    }

    #[cfg(unix)]
    #[test]
    fn write_baseline_rejects_symlink_parent_escape() {
        let repo = tempfile::tempdir().expect("repo");
        let outside = tempfile::tempdir().expect("outside");
        std::os::unix::fs::symlink(outside.path(), repo.path().join(".polint"))
            .expect("symlink .polint");
        let config = BaselineConfig {
            baseline: Vec::new(),
            ignore: Vec::new(),
        };

        let error = write_baseline(repo.path(), &config).expect_err("symlink parent should fail");

        assert!(error.to_string().contains("path escapes repository root"));
        assert!(!outside.path().join("baseline.yaml").exists());
    }

    #[test]
    fn parse_baseline_rejects_malformed_entry() {
        let error = parse_baseline(
            r#"
version: 1
baseline:
  - "local/a"
"#,
        )
        .unwrap_err();

        assert!(
            error.to_string().contains("missing fingerprint and file"),
            "{error}"
        );
    }

    #[test]
    fn render_baseline_keeps_one_entry_per_yaml_line() {
        let config = BaselineConfig {
            baseline: vec![BaselineEntry {
                rule_id: "local/a".to_string(),
                fingerprint: "fp-a".to_string(),
                file: "src/a.go".to_string(),
            }],
            ignore: vec![BaselineEntry {
                rule_id: "local/b".to_string(),
                fingerprint: "fp-b".to_string(),
                file: "src/b.go".to_string(),
            }],
        };

        let rendered = render_baseline(&config).unwrap();

        assert!(rendered.contains("  - 'local/a fp-a src/a.go'\n"));
        assert!(rendered.contains("  - 'local/b fp-b src/b.go'\n"));
    }

    #[test]
    fn classify_diagnostics_separates_new_existing_ignored_and_fixed() {
        let config = BaselineConfig {
            baseline: vec![
                BaselineEntry {
                    rule_id: "local/existing".to_string(),
                    fingerprint: "fp-existing".to_string(),
                    file: "src/old.go".to_string(),
                },
                BaselineEntry {
                    rule_id: "local/fixed".to_string(),
                    fingerprint: "fp-fixed".to_string(),
                    file: "src/fixed.go".to_string(),
                },
            ],
            ignore: vec![BaselineEntry {
                rule_id: "local/ignored".to_string(),
                fingerprint: "fp-ignored".to_string(),
                file: "src/ignored.go".to_string(),
            }],
        };
        let diagnostics = vec![
            diagnostic("local/existing", "fp-existing", "src/new-path.go"),
            diagnostic("local/ignored", "fp-ignored", "src/ignored.go"),
            diagnostic("local/new", "fp-new", "src/new.go"),
        ];

        let classification = classify_diagnostics(&diagnostics, &config);

        assert_eq!(classification.summary.new, 1);
        assert_eq!(classification.summary.existing, 1);
        assert_eq!(classification.summary.ignored, 1);
        assert_eq!(classification.summary.fixed, 1);
        assert_eq!(classification.summary.stale_path, 1);
        assert_eq!(classification.visible_diagnostics.len(), 2);
        assert_eq!(classification.new_diagnostics.len(), 1);
    }

    #[test]
    fn updated_for_current_diagnostics_removes_fixed_and_refreshes_moved_paths() {
        let config = BaselineConfig {
            baseline: vec![
                BaselineEntry {
                    rule_id: "local/existing".to_string(),
                    fingerprint: "fp-existing".to_string(),
                    file: "src/old.go".to_string(),
                },
                BaselineEntry {
                    rule_id: "local/fixed".to_string(),
                    fingerprint: "fp-fixed".to_string(),
                    file: "src/fixed.go".to_string(),
                },
            ],
            ignore: Vec::new(),
        };
        let diagnostics = vec![diagnostic("local/existing", "fp-existing", "src/new.go")];

        let updated = config.updated_for_current_diagnostics(&diagnostics);

        assert_eq!(updated.baseline.len(), 1);
        assert_eq!(updated.baseline[0].file, "src/new.go");
    }

    #[test]
    fn classify_diagnostics_matches_unambiguous_default_fingerprint_relocations() {
        let original = default_diagnostic("local/moved", "src/old.ts", 3, "policy failed");
        let config = BaselineConfig::from_diagnostics(&[original]);
        let moved = default_diagnostic("local/moved", "src/new.ts", 10, "policy failed");

        let classification = classify_diagnostics(&[moved], &config);

        assert_eq!(classification.summary.new, 0);
        assert_eq!(classification.summary.existing, 1);
        assert_eq!(classification.summary.fixed, 0);
        assert_eq!(classification.summary.stale_path, 1);
        assert_eq!(classification.new_diagnostics.len(), 0);
    }

    #[test]
    fn classify_diagnostics_keeps_ambiguous_relocations_new() {
        let original = default_diagnostic("local/moved", "src/old.ts", 3, "policy failed");
        let config = BaselineConfig::from_diagnostics(&[original]);
        let diagnostics = vec![
            default_diagnostic("local/moved", "src/new.ts", 10, "policy failed"),
            default_diagnostic("local/moved", "src/other.ts", 12, "policy failed"),
        ];

        let classification = classify_diagnostics(&diagnostics, &config);

        assert_eq!(classification.summary.new, 2);
        assert_eq!(classification.summary.existing, 0);
        assert_eq!(classification.summary.fixed, 1);
        assert_eq!(classification.summary.stale_path, 0);
        assert_eq!(classification.new_diagnostics.len(), 2);
    }

    #[test]
    fn updated_for_current_diagnostics_refreshes_unambiguous_default_fingerprint_relocations() {
        let original = default_diagnostic("local/moved", "src/old.ts", 3, "policy failed");
        let config = BaselineConfig::from_diagnostics(&[original]);
        let moved = default_diagnostic("local/moved", "src/new.ts", 10, "policy failed");

        let updated = config.updated_for_current_diagnostics(&[moved]);

        assert_eq!(updated.baseline.len(), 1);
        assert_eq!(updated.baseline[0].file, "src/new.ts");
    }

    #[test]
    fn from_diagnostics_keeps_repeated_default_diagnostics_in_same_file_distinct() {
        let diagnostics = vec![
            default_diagnostic("local/repeated", "src/app.ts", 3, "policy failed"),
            default_diagnostic("local/repeated", "src/app.ts", 9, "policy failed"),
        ];

        let config = BaselineConfig::from_diagnostics(&diagnostics);

        assert_eq!(config.baseline.len(), 2);
        assert_eq!(config.baseline[0].file, "src/app.ts");
        assert_eq!(config.baseline[1].file, "src/app.ts");
        assert_ne!(
            config.baseline[0].fingerprint,
            config.baseline[1].fingerprint
        );
    }

    #[test]
    fn classify_diagnostics_matches_repeated_default_diagnostics_in_same_file() {
        let diagnostics = vec![
            default_diagnostic("local/repeated", "src/app.ts", 3, "policy failed"),
            default_diagnostic("local/repeated", "src/app.ts", 9, "policy failed"),
        ];
        let config = BaselineConfig::from_diagnostics(&diagnostics);

        let classification = classify_diagnostics(&diagnostics, &config);

        assert_eq!(classification.summary.new, 0);
        assert_eq!(classification.summary.existing, 2);
        assert_eq!(classification.summary.fixed, 0);
        assert_eq!(classification.new_diagnostics.len(), 0);
    }

    #[test]
    fn updated_for_current_diagnostics_refreshes_repeated_default_relocations() {
        let original = vec![
            default_diagnostic("local/repeated", "src/old.ts", 3, "policy failed"),
            default_diagnostic("local/repeated", "src/old.ts", 9, "policy failed"),
        ];
        let config = BaselineConfig::from_diagnostics(&original);
        let moved = vec![
            default_diagnostic("local/repeated", "src/new.ts", 10, "policy failed"),
            default_diagnostic("local/repeated", "src/new.ts", 20, "policy failed"),
        ];

        let classification = classify_diagnostics(&moved, &config);
        let updated = config.updated_for_current_diagnostics(&moved);

        assert_eq!(classification.summary.new, 0);
        assert_eq!(classification.summary.existing, 2);
        assert_eq!(classification.summary.stale_path, 2);
        assert_eq!(updated.baseline.len(), 2);
        assert!(
            updated
                .baseline
                .iter()
                .all(|entry| entry.file == "src/new.ts")
        );
    }

    #[test]
    fn baseline_ignore_entries_are_file_specific_for_default_fingerprints() {
        let active = default_diagnostic("local/repeated", "src/active.ts", 3, "policy failed");
        let ignored = default_diagnostic("local/repeated", "src/ignored.ts", 3, "policy failed");
        let active_entry = BaselineConfig::from_diagnostics(std::slice::from_ref(&active))
            .baseline
            .into_iter()
            .next()
            .unwrap();
        let ignored_entry = BaselineEntry {
            file: ignored.file.clone(),
            ..active_entry.clone()
        };
        let config = BaselineConfig {
            baseline: vec![active_entry],
            ignore: vec![ignored_entry],
        };

        let classification = classify_diagnostics(&[ignored.clone(), active.clone()], &config);
        let updated = config.updated_for_current_diagnostics(&[ignored, active]);

        assert_eq!(classification.summary.ignored, 1);
        assert_eq!(classification.summary.existing, 1);
        assert_eq!(classification.summary.fixed, 0);
        assert_eq!(classification.summary.new, 0);
        assert_eq!(updated.baseline.len(), 1);
        assert_eq!(updated.baseline[0].file, "src/active.ts");
    }

    fn loaded_config_with_include(
        include: &[&str],
        rule_files: &[(&str, &[&str])],
    ) -> LoadedConfig {
        let mut config = crate::config::PolintConfig::default();
        config.workspace.include = include.iter().map(|s| (*s).to_string()).collect();
        config.rules.config = rule_files
            .iter()
            .map(|(id, files)| crate::config::RuleConfig {
                id: (*id).to_string(),
                severity: None,
                files: files.iter().map(|s| (*s).to_string()).collect(),
                allow_files: Vec::new(),
                allow: Vec::new(),
                max: None,
                deny: Vec::new(),
                forbidden_imports: BTreeMap::new(),
                settings: BTreeMap::new(),
            })
            .collect();
        LoadedConfig {
            root: PathBuf::from("."),
            config,
            missing: false,
            respect_gitignore: true,
        }
    }

    fn analyzed_row(rule_id: &str) -> crate::diagnostics::RuleExecutionRow {
        crate::diagnostics::RuleExecutionRow {
            rule_id: rule_id.to_string(),
            planned: true,
            capabilities_ok: true,
            files_in_scope: 1,
            diagnostics_emitted: 0,
            skipped_reason: None,
            outcome: RULE_OUTCOME_ANALYZED.to_string(),
            blocking_providers: Vec::new(),
            observed_events: 0,
            elapsed_us: None,
        }
    }

    #[test]
    fn scoped_profile_counts_other_profile_entries_as_out_of_scope_and_preserves_them() {
        let core_keep = diagnostic("local/core-a", "fp-core-keep", "core/internal/keep.go");
        let core_fix = diagnostic("local/core-a", "fp-core-fix", "core/internal/fix.go");
        let fe_one = diagnostic("local/fe-a", "fp-fe-1", "apps/web/a.tsx");
        let fe_two = diagnostic("local/fe-b", "fp-fe-2", "apps/web/b.tsx");
        let config =
            BaselineConfig::from_diagnostics(&[core_keep.clone(), core_fix, fe_one, fe_two]);

        let loaded = loaded_config_with_include(
            &["core/internal/**"],
            &[
                ("local/core-a", &["core/**"]),
                ("local/fe-a", &["apps/**"]),
                ("local/fe-b", &["apps/**"]),
            ],
        );
        let profile_patterns = BTreeSet::from(["local/core-a".to_string()]);
        let run_summary = RunSummary {
            rules: vec![analyzed_row("local/core-a")],
            providers: Vec::new(),
            budgets: Vec::new(),
        };
        let scope = BaselineScope::from_run(
            &loaded,
            &[PathBuf::from("core/internal")],
            Some(&profile_patterns),
            None,
            &run_summary,
            std::slice::from_ref(&core_keep),
        )
        .unwrap();

        let classification =
            classify_diagnostics_in_scope(std::slice::from_ref(&core_keep), &config, &scope);
        assert_eq!(classification.summary.new, 0);
        assert_eq!(classification.summary.existing, 1);
        assert_eq!(classification.summary.fixed, 1);
        assert_eq!(classification.summary.out_of_scope, 2);

        let rendered_summary = render_baseline_summary(&classification.summary);
        assert!(
            rendered_summary.contains("  fixed: 1\n"),
            "{rendered_summary}"
        );
        assert!(
            rendered_summary.contains("  out_of_scope: 2\n"),
            "{rendered_summary}"
        );

        let update = config
            .updated_for_current_diagnostics_in_scope(std::slice::from_ref(&core_keep), &scope);
        let remaining_files: Vec<&str> = update
            .config
            .baseline
            .iter()
            .map(|entry| entry.file.as_str())
            .collect();
        assert_eq!(
            remaining_files,
            vec!["core/internal/keep.go", "apps/web/a.tsx", "apps/web/b.tsx"]
        );
    }

    #[test]
    fn scoped_path_prevents_out_of_scope_entry_from_masking_new_finding_via_relocation() {
        let out_of_scope =
            default_diagnostic("local/shared", "apps/web/existing.ts", 5, "policy failed");
        let config = BaselineConfig::from_diagnostics(&[out_of_scope]);

        let new_in_scope =
            default_diagnostic("local/shared", "core/internal/new.ts", 12, "policy failed");
        let loaded = loaded_config_with_include(&["core/internal/**"], &[]);
        let run_summary = RunSummary {
            rules: vec![analyzed_row("local/shared")],
            providers: Vec::new(),
            budgets: Vec::new(),
        };
        let scope = BaselineScope::from_run(
            &loaded,
            &[PathBuf::from("core/internal")],
            None,
            None,
            &run_summary,
            std::slice::from_ref(&new_in_scope),
        )
        .unwrap();

        let classification =
            classify_diagnostics_in_scope(std::slice::from_ref(&new_in_scope), &config, &scope);
        assert_eq!(classification.summary.new, 1);
        assert_eq!(classification.summary.existing, 0);
        assert_eq!(classification.summary.fixed, 0);
        assert_eq!(classification.summary.out_of_scope, 1);
        assert_eq!(classification.summary.stale_path, 0);

        let update = config
            .updated_for_current_diagnostics_in_scope(std::slice::from_ref(&new_in_scope), &scope);
        assert_eq!(update.config.baseline.len(), 1);
        assert_eq!(update.config.baseline[0].file, "apps/web/existing.ts");
    }

    #[test]
    fn capability_blocked_and_panicked_rules_stay_out_of_scope_on_unscoped_runs() {
        let blocked_entry = diagnostic("local/blocked", "fp-blocked", "core/a.go");
        let panicked_entry = diagnostic("local/panicked", "fp-panicked", "core/b.go");
        let fixed_entry = diagnostic("local/ok", "fp-ok", "core/c.go");
        let config =
            BaselineConfig::from_diagnostics(&[blocked_entry, panicked_entry, fixed_entry]);

        let loaded = loaded_config_with_include(&["**/*"], &[]);
        let run_summary = RunSummary {
            rules: vec![
                crate::diagnostics::RuleExecutionRow {
                    outcome: crate::diagnostics::RULE_OUTCOME_CAPABILITY_BLOCKED.to_string(),
                    capabilities_ok: false,
                    ..analyzed_row("local/blocked")
                },
                analyzed_row("local/panicked"),
                analyzed_row("local/ok"),
            ],
            providers: Vec::new(),
            budgets: Vec::new(),
        };
        let diagnostics = vec![Diagnostic::error(
            "internal/local/panicked",
            "core/b.go",
            TextRange::point(1, 1),
            "Rule `local/panicked` failed: rule panicked",
        )];
        let scope =
            BaselineScope::from_run(&loaded, &[], None, None, &run_summary, &diagnostics).unwrap();

        let classification = classify_diagnostics_in_scope(&diagnostics, &config, &scope);
        assert_eq!(classification.summary.fixed, 1);
        assert_eq!(classification.summary.out_of_scope, 2);

        let update = config.updated_for_current_diagnostics_in_scope(&diagnostics, &scope);
        let remaining_rules: Vec<&str> = update
            .config
            .baseline
            .iter()
            .map(|entry| entry.rule_id.as_str())
            .collect();
        assert_eq!(remaining_rules, vec!["local/blocked", "local/panicked"]);
    }

    #[test]
    fn render_updated_baseline_preserves_comments_order_and_inline_notes() {
        let raw = "\
# Shared baseline across profiles
version: 1

# Active technical debt
baseline:
  # Frontend entries (kept in author order)
  - \"local/fe-a fp-fe apps/web/a.tsx\" # legacy button

  # Core entries
  - 'local/core-moved fp-moved core/old.go' # track rename
  - 'local/core-fixed fp-fixed core/fixed.go' # resolved

# Central accepted suppressions
ignore:
  - \"local/ignored fp-ign apps/web/ign.tsx\" # intentional exception
";
        let config = parse_baseline(raw).unwrap();
        let loaded = loaded_config_with_include(&["core/**"], &[]);
        let profile = BTreeSet::from([
            "local/core-moved".to_string(),
            "local/core-fixed".to_string(),
        ]);
        let run_summary = RunSummary {
            rules: vec![
                analyzed_row("local/core-moved"),
                analyzed_row("local/core-fixed"),
            ],
            providers: Vec::new(),
            budgets: Vec::new(),
        };
        let moved = diagnostic("local/core-moved", "fp-moved", "core/new.go");
        let scope = BaselineScope::from_run(
            &loaded,
            &[PathBuf::from("core")],
            Some(&profile),
            None,
            &run_summary,
            std::slice::from_ref(&moved),
        )
        .unwrap();

        let update =
            config.updated_for_current_diagnostics_in_scope(std::slice::from_ref(&moved), &scope);
        let rendered = render_updated_baseline(raw, &update).unwrap();

        assert_eq!(
            rendered,
            "\
# Shared baseline across profiles
version: 1

# Active technical debt
baseline:
  # Frontend entries (kept in author order)
  - \"local/fe-a fp-fe apps/web/a.tsx\" # legacy button

  # Core entries
  - 'local/core-moved fp-moved core/new.go' # track rename

# Central accepted suppressions
ignore:
  - \"local/ignored fp-ign apps/web/ign.tsx\" # intentional exception
"
        );
        assert_eq!(parse_baseline(&rendered).unwrap(), update.config);
    }

    #[test]
    fn render_updated_baseline_empties_block_list_and_falls_back_for_flow_yaml() {
        let block_raw = "\
# Header comment
version: 1

baseline: # active debt
  - 'local/fixed fp-fixed src/a.go'

ignore:
  - 'local/ign fp-ign src/b.go' # keep
";
        let block_config = parse_baseline(block_raw).unwrap();
        let update =
            block_config.updated_for_current_diagnostics_in_scope(&[], &BaselineScope::unscoped());
        let rendered = render_updated_baseline(block_raw, &update).unwrap();
        assert!(rendered.contains("# Header comment\n"), "{rendered}");
        assert!(
            rendered.contains("baseline: [] # active debt\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("  - 'local/ign fp-ign src/b.go' # keep\n"),
            "{rendered}"
        );
        assert_eq!(parse_baseline(&rendered).unwrap(), update.config);

        let flow_raw = "version: 1\nbaseline: [\"local/keep fp-k src/a.go\", \"local/fix fp-f src/b.go\"]\nignore: []\n";
        let flow_config = parse_baseline(flow_raw).unwrap();
        let keep = diagnostic("local/keep", "fp-k", "src/a.go");
        let flow_update = flow_config.updated_for_current_diagnostics_in_scope(
            std::slice::from_ref(&keep),
            &BaselineScope::unscoped(),
        );
        let flow_rendered = render_updated_baseline(flow_raw, &flow_update).unwrap();
        assert_eq!(parse_baseline(&flow_rendered).unwrap(), flow_update.config);
        assert!(flow_rendered.contains("src/a.go"));
        assert!(!flow_rendered.contains("src/b.go"));
    }

    #[test]
    fn parser_and_capability_entries_follow_active_providers_and_profiles() {
        let ts_parse = diagnostic("parser/ts", "fp-ts-parse", "src/broken.ts");
        let go_parse = diagnostic("parser/go", "fp-go-parse", "src/broken.go");
        let cap_other = diagnostic("polint/capability", "fp-cap-other", "<workspace>");
        let cap_active = diagnostic("polint/capability", "fp-cap-active", "src/a.ts");
        let config =
            BaselineConfig::from_diagnostics(&[ts_parse, go_parse, cap_other, cap_active.clone()]);

        let loaded = loaded_config_with_include(&["**/*"], &[]);
        let source_profile = BTreeSet::from(["local/source-only".to_string()]);
        let source_only_summary = RunSummary {
            rules: vec![analyzed_row("local/source-only")],
            providers: Vec::new(),
            budgets: Vec::new(),
        };
        let source_scope = BaselineScope::from_run(
            &loaded,
            &[],
            Some(&source_profile),
            None,
            &source_only_summary,
            std::slice::from_ref(&cap_active),
        )
        .unwrap();

        // `cap_active` was emitted so pass-1 exact match still classifies it as
        // `existing`; `parser/ts`, `parser/go`, and unmatched `polint/capability`
        // stay `out_of_scope` because neither syntax provider ran and the
        // profile did not select `polint/capability`.
        let classified = classify_diagnostics_in_scope(
            std::slice::from_ref(&cap_active),
            &config,
            &source_scope,
        );
        assert_eq!(classified.summary.existing, 1);
        assert_eq!(classified.summary.fixed, 0);
        assert_eq!(classified.summary.out_of_scope, 3);

        // When `polint.ts.syntax` succeeded, `parser/ts` is in scope (fixed if
        // absent), while `parser/go` remains `out_of_scope`.
        let ts_syntax_summary = RunSummary {
            rules: vec![analyzed_row("local/ts-syntax")],
            providers: vec![crate::diagnostics::ProviderOutcomeRow {
                provider_id: "polint.ts.syntax".to_string(),
                status: "succeeded".to_string(),
                stage: None,
                reason: None,
                elapsed_ms: None,
                blockers: Vec::new(),
                cache: None,
                counts: BTreeMap::new(),
            }],
            budgets: Vec::new(),
        };
        let ts_profile = BTreeSet::from(["local/ts-syntax".to_string()]);
        let ts_scope = BaselineScope::from_run(
            &loaded,
            &[],
            Some(&ts_profile),
            None,
            &ts_syntax_summary,
            &[],
        )
        .unwrap();
        let ts_classified = classify_diagnostics_in_scope(&[], &config, &ts_scope);
        assert_eq!(ts_classified.summary.fixed, 1);
        assert_eq!(ts_classified.summary.out_of_scope, 3);
        let ts_update = config.updated_for_current_diagnostics_in_scope(&[], &ts_scope);
        assert!(
            ts_update
                .config
                .baseline
                .iter()
                .all(|entry| entry.rule_id != "parser/ts")
        );
        assert!(
            ts_update
                .config
                .baseline
                .iter()
                .any(|entry| entry.rule_id == "parser/go")
        );
    }

    #[test]
    fn unscoped_non_default_include_and_deleted_cli_dir_prune_as_expected() {
        let outside_include = diagnostic("local/r", "fp-outside", "legacy/old.ts");
        let workspace_entry = diagnostic("polint/capability", "fp-ws", "<workspace>");
        let deleted_child = diagnostic("local/r", "fp-del", "src/deleted/file.ts");
        let sibling_active = diagnostic("local/r", "fp-keep", "src/active/file.ts");
        let config = BaselineConfig::from_diagnostics(&[
            outside_include,
            workspace_entry,
            deleted_child,
            sibling_active,
        ]);

        // Unscoped run with non-default `workspace.include`: no CLI paths were
        // passed, so entries outside `include` and `<workspace>` entries are in
        // scope and can be pruned.
        let non_default_loaded = loaded_config_with_include(&["src/**"], &[]);
        let summary = RunSummary {
            rules: vec![analyzed_row("local/r")],
            providers: Vec::new(),
            budgets: Vec::new(),
        };
        let unscoped =
            BaselineScope::from_run(&non_default_loaded, &[], None, None, &summary, &[]).unwrap();
        let unscoped_class = classify_diagnostics_in_scope(&[], &config, &unscoped);
        assert_eq!(unscoped_class.summary.fixed, 4);
        assert_eq!(unscoped_class.summary.out_of_scope, 0);

        // Deleted directory passed on CLI without trailing slash:
        // `check_path_pattern` produces the literal `"src/deleted"`, and
        // `BaselineScope` still matches `"src/deleted/file.ts"` while keeping
        // `"src/active/file.ts"`, `"legacy/old.ts"`, and `"<workspace>"` out of
        // scope.
        let deleted_loaded = loaded_config_with_include(&["src/deleted"], &[]);
        let deleted_scope = BaselineScope::from_run(
            &deleted_loaded,
            &[PathBuf::from("src/deleted")],
            None,
            None,
            &summary,
            &[],
        )
        .unwrap();
        let deleted_class = classify_diagnostics_in_scope(&[], &config, &deleted_scope);
        assert_eq!(deleted_class.summary.fixed, 1);
        assert_eq!(deleted_class.summary.out_of_scope, 3);
        let deleted_update = config.updated_for_current_diagnostics_in_scope(&[], &deleted_scope);
        assert!(
            deleted_update
                .config
                .baseline
                .iter()
                .all(|entry| entry.file != "src/deleted/file.ts")
        );
        assert_eq!(deleted_update.config.baseline.len(), 3);
    }

    #[derive(Debug, PartialEq, Eq)]
    struct ReferenceMatches {
        matched_diagnostics: BTreeSet<usize>,
        entry_to_diagnostic: BTreeMap<usize, usize>,
        stale_path_entries: BTreeSet<BaselineEntry>,
    }

    fn match_entries_to_diagnostics_reference(
        entries: &[BaselineEntry],
        identities: &[DiagnosticIdentity<'_>],
        excluded_diagnostics: &BTreeSet<usize>,
        allow_relocation: bool,
        relocatable_entries: Option<&[bool]>,
    ) -> ReferenceMatches {
        let mut matched_diagnostics = BTreeSet::new();
        let mut entry_to_diagnostic = BTreeMap::new();
        let mut stale_path_entries = BTreeSet::new();

        for (entry_index, entry) in entries.iter().enumerate() {
            let Some(identity) = identities.iter().find(|identity| {
                !excluded_diagnostics.contains(&identity.index)
                    && !matched_diagnostics.contains(&identity.index)
                    && identity.matches_entry(entry)
                    && identity.file == entry.file
            }) else {
                continue;
            };
            matched_diagnostics.insert(identity.index);
            entry_to_diagnostic.insert(entry_index, identity.index);
            if entry.file != identity.file {
                stale_path_entries.insert(entry.clone());
            }
        }

        if !allow_relocation {
            return ReferenceMatches {
                matched_diagnostics,
                entry_to_diagnostic,
                stale_path_entries,
            };
        }

        let mut unmatched_entries_by_key = BTreeMap::<BaselineKey, Vec<usize>>::new();
        for (entry_index, entry) in entries.iter().enumerate() {
            if !entry_to_diagnostic.contains_key(&entry_index)
                && relocatable_entries.is_none_or(|mask| mask[entry_index])
            {
                unmatched_entries_by_key
                    .entry(entry.key())
                    .or_default()
                    .push(entry_index);
            }
        }

        for (key, entry_indices) in unmatched_entries_by_key {
            let diagnostic_indices = identities
                .iter()
                .enumerate()
                .filter(|(_, identity)| {
                    !excluded_diagnostics.contains(&identity.index)
                        && !matched_diagnostics.contains(&identity.index)
                        && identity.matches_key(&key.rule_id, &key.fingerprint)
                })
                .map(|(identity_index, _)| identity_index)
                .collect::<Vec<_>>();
            if entry_indices.len() == 1 && diagnostic_indices.len() == 1 {
                let entry_index = entry_indices[0];
                let identity_index = diagnostic_indices[0];
                let identity = &identities[identity_index];
                let entry = &entries[entry_index];
                matched_diagnostics.insert(identity.index);
                entry_to_diagnostic.insert(entry_index, identity.index);
                if entry.file != identity.file {
                    stale_path_entries.insert(entry.clone());
                }
            }
        }

        ReferenceMatches {
            matched_diagnostics,
            entry_to_diagnostic,
            stale_path_entries,
        }
    }

    fn normalize_indexed_matches(matches: &EntryMatches) -> ReferenceMatches {
        let matched_diagnostics = matches
            .matched_diagnostics
            .iter()
            .enumerate()
            .filter_map(|(idx, &matched)| matched.then_some(idx))
            .collect::<BTreeSet<_>>();
        let entry_to_diagnostic = matches
            .entry_to_diagnostic
            .iter()
            .enumerate()
            .filter_map(|(entry_idx, diag_idx)| diag_idx.map(|diag_idx| (entry_idx, diag_idx)))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(matched_diagnostics.len(), matches.matched_count);
        ReferenceMatches {
            matched_diagnostics,
            entry_to_diagnostic,
            stale_path_entries: matches.stale_path_entries.clone(),
        }
    }

    fn assert_indexed_matches_reference(
        entries: &[BaselineEntry],
        identities: &[DiagnosticIdentity<'_>],
        excluded: &BTreeSet<usize>,
        allow_relocation: bool,
        relocatable: Option<&[bool]>,
    ) -> ReferenceMatches {
        let mut excluded_bits = vec![false; identities.len()];
        for &idx in excluded {
            if idx < excluded_bits.len() {
                excluded_bits[idx] = true;
            }
        }
        let expected = match_entries_to_diagnostics_reference(
            entries,
            identities,
            excluded,
            allow_relocation,
            relocatable,
        );
        let actual = normalize_indexed_matches(&match_entries_to_diagnostics(
            entries,
            identities,
            Some(&excluded_bits),
            allow_relocation,
            relocatable,
        ));
        assert_eq!(actual, expected);
        actual
    }

    #[test]
    fn indexed_matcher_updates_alternate_aliases_when_ambiguity_resolves_mid_traversal() {
        // Construct two diagnostics whose alias keys intentionally interact in
        // sorted-key order:
        //   d0 has aliases ("local/r", "aaa-alias") and ("local/r", "mmm-shared")
        //   d1 has aliases ("local/r", "mmm-shared") and ("local/r", "zzz-other")
        // In sorted order, "aaa-alias" is visited before "mmm-shared".
        // Initially "mmm-shared" has 2 available diagnostics (ambiguous), but
        // matching "aaa-alias" -> d0 decrements "mmm-shared" to 1 (d1), allowing
        // "mmm-shared" to match d1 mid-traversal.
        let d0_diag = diagnostic("local/r", "aaa-alias", "src/new_a.ts");
        let d1_diag = diagnostic("local/r", "mmm-shared", "src/new_b.ts");
        let identities = vec![
            DiagnosticIdentity {
                index: 0,
                rule_id: d0_diag.rule_id.as_str(),
                file: d0_diag.file.as_str(),
                stable_fingerprint: "aaa-alias",
                baseline_fingerprint: "mmm-shared".to_string(),
            },
            DiagnosticIdentity {
                index: 1,
                rule_id: d1_diag.rule_id.as_str(),
                file: d1_diag.file.as_str(),
                stable_fingerprint: "mmm-shared",
                baseline_fingerprint: "zzz-other".to_string(),
            },
        ];
        let entries = vec![
            BaselineEntry {
                rule_id: "local/r".to_string(),
                fingerprint: "mmm-shared".to_string(),
                file: "src/old_b.ts".to_string(),
            },
            BaselineEntry {
                rule_id: "local/r".to_string(),
                fingerprint: "aaa-alias".to_string(),
                file: "src/old_a.ts".to_string(),
            },
        ];

        let matched =
            assert_indexed_matches_reference(&entries, &identities, &BTreeSet::new(), true, None);
        assert_eq!(matched.entry_to_diagnostic.get(&1), Some(&0));
        assert_eq!(matched.entry_to_diagnostic.get(&0), Some(&1));
        assert_eq!(matched.stale_path_entries.len(), 2);

        // Reverse key ordering: "zzz-alias" sorts AFTER "mmm-shared", so when
        // "mmm-shared" is visited it still sees 2 diagnostics and stays unmatched,
        // while "zzz-alias" then matches d0.
        let identities_rev = vec![
            DiagnosticIdentity {
                index: 0,
                rule_id: d0_diag.rule_id.as_str(),
                file: d0_diag.file.as_str(),
                stable_fingerprint: "zzz-alias",
                baseline_fingerprint: "mmm-shared".to_string(),
            },
            DiagnosticIdentity {
                index: 1,
                rule_id: d1_diag.rule_id.as_str(),
                file: d1_diag.file.as_str(),
                stable_fingerprint: "mmm-shared",
                baseline_fingerprint: "yyy-other".to_string(),
            },
        ];
        let entries_rev = vec![
            BaselineEntry {
                rule_id: "local/r".to_string(),
                fingerprint: "mmm-shared".to_string(),
                file: "src/old_b.ts".to_string(),
            },
            BaselineEntry {
                rule_id: "local/r".to_string(),
                fingerprint: "zzz-alias".to_string(),
                file: "src/old_a.ts".to_string(),
            },
        ];
        let matched_rev = assert_indexed_matches_reference(
            &entries_rev,
            &identities_rev,
            &BTreeSet::new(),
            true,
            None,
        );
        assert_eq!(matched_rev.entry_to_diagnostic.get(&0), None);
        assert_eq!(matched_rev.entry_to_diagnostic.get(&1), Some(&0));
    }

    #[test]
    fn indexed_matcher_handles_duplicates_alternate_aliases_and_exclusions() {
        // Two identical default diagnostics in the same file + one moved + one ignored.
        let d0 = default_diagnostic("local/dup", "src/a.ts", 2, "same message");
        let d1 = default_diagnostic("local/dup", "src/a.ts", 8, "same message");
        let d2 = default_diagnostic("local/dup", "src/moved.ts", 4, "unique message");
        let d3 = diagnostic("local/custom", "fp-1", "src/a.ts");
        let d4 = diagnostic("local/custom", "fp-1", "src/a.ts");
        let diagnostics = vec![d0.clone(), d1.clone(), d2.clone(), d3, d4];
        let identities = diagnostic_identities(&diagnostics);

        // Mix stable_fingerprint and occurrence-qualified baseline_fingerprint aliases,
        // plus duplicate entries and excluded indices.
        let entries = vec![
            BaselineEntry {
                rule_id: d0.rule_id.clone(),
                fingerprint: d0.stable_fingerprint.clone(),
                file: d0.file.clone(),
            },
            BaselineEntry {
                rule_id: d0.rule_id,
                fingerprint: identities[0].baseline_fingerprint.clone(),
                file: d0.file,
            },
            BaselineEntry {
                rule_id: d1.rule_id,
                fingerprint: identities[1].baseline_fingerprint.clone(),
                file: d1.file,
            },
            BaselineEntry {
                rule_id: d2.rule_id,
                fingerprint: identities[2].baseline_fingerprint.clone(),
                file: "src/original.ts".to_string(),
            },
            BaselineEntry {
                rule_id: "local/custom".to_string(),
                fingerprint: "fp-1".to_string(),
                file: "src/a.ts".to_string(),
            },
            BaselineEntry {
                rule_id: "local/custom".to_string(),
                fingerprint: "fp-1".to_string(),
                file: "src/a.ts".to_string(),
            },
        ];

        for excluded in [
            BTreeSet::new(),
            BTreeSet::from([0usize]),
            BTreeSet::from([3usize]),
        ] {
            let _ = assert_indexed_matches_reference(&entries, &identities, &excluded, false, None);
            let _ = assert_indexed_matches_reference(&entries, &identities, &excluded, true, None);
            let mask = vec![true, false, true, true, false, true];
            let _ = assert_indexed_matches_reference(
                &entries,
                &identities,
                &excluded,
                true,
                Some(&mask),
            );
        }
    }

    #[test]
    fn indexed_matcher_matches_reference_across_randomized_reports() {
        use proptest::prelude::*;

        let arb_rule = prop_oneof![Just("local/a"), Just("local/b"), Just("local/c")];
        let arb_file = prop_oneof![
            Just("src/one.ts"),
            Just("src/two.ts"),
            Just("src/three.ts"),
            Just("core/four.go"),
        ];
        let arb_msg = prop_oneof![Just("msg-1"), Just("msg-2"), Just("msg-3")];
        let arb_custom_fp = prop::option::of(prop_oneof![
            Just("fp-0"),
            Just("fp-1"),
            Just("fp-2"),
            Just("fp-3"),
        ]);

        let diag_spec = (arb_rule, arb_file, 1u32..8u32, arb_msg, arb_custom_fp);
        let config_strat = (
            prop::collection::vec(diag_spec.clone(), 0..24),
            prop::collection::vec(diag_spec, 0..24),
            prop::collection::vec(any::<bool>(), 0..32),
            any::<bool>(),
        );

        let mut runner =
            proptest::test_runner::TestRunner::new(proptest::test_runner::Config::with_cases(128));
        runner
            .run(
                &config_strat,
                |(old_specs, new_specs, reloc_bits, use_stable_alias)| {
                    let build_diags = |specs: Vec<(&str, &str, u32, &str, Option<&str>)>| {
                        specs
                            .into_iter()
                            .map(|(rule, file, line, msg, custom_fp)| {
                                let d = default_diagnostic(rule, file, line, msg);
                                if let Some(fp) = custom_fp {
                                    d.with_fingerprint(fp)
                                } else {
                                    d
                                }
                            })
                            .collect::<Vec<_>>()
                    };

                    let old_diags = build_diags(old_specs);
                    let new_diags = build_diags(new_specs);
                    let old_ids = diagnostic_identities(&old_diags);
                    let new_ids = diagnostic_identities(&new_diags);

                    let mut entries = Vec::with_capacity(old_ids.len());
                    for (idx, id) in old_ids.iter().enumerate() {
                        let fp = if use_stable_alias && idx % 2 == 0 {
                            id.stable_fingerprint.to_string()
                        } else {
                            id.baseline_fingerprint.clone()
                        };
                        entries.push(BaselineEntry {
                            rule_id: id.rule_id.to_string(),
                            fingerprint: fp,
                            file: id.file.to_string(),
                        });
                    }

                    let excluded = new_ids
                        .iter()
                        .enumerate()
                        .filter(|(idx, _)| idx % 5 == 0)
                        .map(|(idx, _)| idx)
                        .collect::<BTreeSet<_>>();
                    let mask: Vec<bool> = (0..entries.len())
                        .map(|idx| reloc_bits.get(idx).copied().unwrap_or(true))
                        .collect();

                    let _ = assert_indexed_matches_reference(
                        &entries, &new_ids, &excluded, false, None,
                    );
                    let _ = assert_indexed_matches_reference(
                        &entries,
                        &new_ids,
                        &excluded,
                        true,
                        Some(&mask),
                    );
                    Ok(())
                },
            )
            .unwrap();
    }

    #[test]
    fn indexed_baseline_handles_large_exact_match_sets_cleanly() {
        let count = 5_000usize;
        let diagnostics: Vec<Diagnostic> = (0..count)
            .map(|idx| {
                diagnostic(
                    "local/scale",
                    &format!("fp-{idx:06}"),
                    &format!("src/pkg_{:03}/file_{idx:05}.ts", idx % 64),
                )
            })
            .collect();
        let config = BaselineConfig::from_diagnostics(&diagnostics);
        let classified = classify_diagnostics(&diagnostics, &config);
        assert_eq!(classified.summary.existing, count);
        assert_eq!(classified.summary.new, 0);
        assert_eq!(classified.summary.fixed, 0);
        assert_eq!(classified.summary.stale_path, 0);
    }
}
