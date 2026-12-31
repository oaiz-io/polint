use crate::config::{DiscoveryScope, LoadedConfig};
use crate::core::{AnalysisDb, ChangeStatus, Language, ReviewChangeset};
use crate::diagnostics::{Diagnostic, TextRange, fingerprint};
use crate::path_context::PathContextIndex;
use crate::repo_fs::{self, RepoFileReadError};
use anyhow::{Result, anyhow};
use globset::GlobSet;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::{
    DirEntry, Error as IgnoreError, ParallelVisitor, ParallelVisitorBuilder, WalkBuilder, WalkState,
};
use rayon::prelude::*;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;

/// Hard ceiling for a single source file loaded into the analysis DB.
///
/// Oversized files are skipped with a `polint/capability` diagnostic instead of
/// being read whole. Matches other bounded repo reads (cache / baseline / lockfiles).
pub(crate) const SOURCE_FILE_MAX_BYTES: u64 = 16 * 1_048_576;

#[derive(Debug, Error)]
pub(crate) enum FsError {
    #[error("failed to strip root prefix for {path}")]
    StripPrefix { path: PathBuf },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PrefixConstraint {
    Subtree(Vec<String>),
    Exact(Vec<String>),
}

impl PrefixConstraint {
    fn components(&self) -> &[String] {
        match self {
            Self::Subtree(components) | Self::Exact(components) => components,
        }
    }

    fn is_subtree(&self) -> bool {
        matches!(self, Self::Subtree(_))
    }

    fn subsumes(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Subtree(prefix), Self::Subtree(target))
            | (Self::Subtree(prefix), Self::Exact(target)) => target.starts_with(prefix),
            (Self::Exact(left), Self::Exact(right)) => left == right,
            (Self::Exact(_), Self::Subtree(_)) => false,
        }
    }

    fn allows_dir(&self, dir_rel: &str) -> bool {
        match self {
            Self::Subtree(prefix) => dir_matches_subtree(dir_rel, prefix),
            Self::Exact(exact) => dir_is_strict_ancestor(dir_rel, exact),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExcludeSubtree {
    Anchored(Vec<String>),
    Floating(Vec<String>),
}

/// Conservative directory-pruning plan derived from effective workspace
/// include/exclude patterns and any active rule scope patterns.
///
/// Prunes a directory only when every possible regular file strictly beneath it
/// is proven unable to match the effective include ∩ scope predicate or proven
/// matched by an exclude subtree pattern. All file predicates remain enforced
/// by the original `GlobSet` filters in `DiscoveryVisitor`.
///
/// Because `WalkBuilder::filter_entry` skips descending into pruned directories
/// before reading them, walk errors (such as unreadable permissions) located
/// strictly inside pruned subtrees do not abort discovery. Walk errors on the
/// repository root, unpruned ancestors, or in-scope subtrees still fail
/// discovery deterministically.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DiscoveryPrunePlan {
    /// `None` means unconstrained (repository root). `Some(vec)` is a collapsed
    /// union of constraints; an empty `vec` proves no path can match.
    include_prefixes: Option<Vec<PrefixConstraint>>,
    anchored_excludes: Vec<Vec<String>>,
    floating_excludes: Vec<Vec<String>>,
}

impl DiscoveryPrunePlan {
    fn build(
        include_patterns: Option<&[String]>,
        scope_patterns: Option<&[String]>,
        exclude_patterns: &[String],
    ) -> Self {
        let include_set = include_patterns.and_then(prefix_union);
        let scope_set = scope_patterns.and_then(prefix_union);
        let include_prefixes = intersect_prefix_sets(include_set, scope_set);

        let mut anchored_excludes = Vec::new();
        let mut floating_excludes = Vec::new();
        for pattern in exclude_patterns {
            if let Some(subtree) = extract_exclude_subtree(pattern) {
                match subtree {
                    ExcludeSubtree::Anchored(comps) => anchored_excludes.push(comps),
                    ExcludeSubtree::Floating(comps) => floating_excludes.push(comps),
                }
            }
        }
        collapse_exclude_prefixes(&mut anchored_excludes);
        floating_excludes.sort();
        floating_excludes.dedup();

        Self {
            include_prefixes,
            anchored_excludes,
            floating_excludes,
        }
    }

    fn is_noop(&self) -> bool {
        self.include_prefixes.is_none()
            && self.anchored_excludes.is_empty()
            && self.floating_excludes.is_empty()
    }

    fn should_enter_dir(&self, dir_rel: &str) -> bool {
        if dir_rel.is_empty() {
            return true;
        }
        if let Some(constraints) = &self.include_prefixes
            && !constraints
                .iter()
                .any(|constraint| constraint.allows_dir(dir_rel))
        {
            return false;
        }
        if self
            .anchored_excludes
            .iter()
            .any(|prefix| dir_has_prefix(dir_rel, prefix))
        {
            return false;
        }
        if self
            .floating_excludes
            .iter()
            .any(|comps| dir_contains_components(dir_rel, comps))
        {
            return false;
        }
        true
    }
}

fn has_glob_meta_or_escape(component: &str) -> bool {
    component
        .bytes()
        .any(|b| matches!(b, b'*' | b'?' | b'[' | b']' | b'{' | b'}' | b'\\'))
}

fn extract_include_prefix(pattern: &str) -> Option<PrefixConstraint> {
    if pattern.is_empty() || pattern.starts_with('/') || pattern.starts_with('\\') {
        return None;
    }
    // `matches_any_with_scratch` tests `relative_path` and `./relative_path`,
    // so at most a single leading `./` anchors at the repository root.
    let stripped = pattern.strip_prefix("./").unwrap_or(pattern);
    if stripped.is_empty() || stripped.starts_with('/') || stripped.starts_with('\\') {
        return None;
    }
    let mut components = Vec::new();
    let mut hit_ambiguous = false;
    for part in stripped.split('/') {
        if part.is_empty() || part == "." || part == ".." || has_glob_meta_or_escape(part) {
            hit_ambiguous = true;
            break;
        }
        components.push(part.to_string());
    }
    if components.is_empty() {
        return None;
    }
    if hit_ambiguous {
        Some(PrefixConstraint::Subtree(components))
    } else {
        Some(PrefixConstraint::Exact(components))
    }
}

/// Union of conservative prefix constraints for a list of glob patterns.
///
/// Returns `None` when any pattern is unconstrained (widening the union to the
/// whole repository) or when `patterns` is empty for an unconstrained caller.
fn prefix_union(patterns: &[String]) -> Option<Vec<PrefixConstraint>> {
    if patterns.is_empty() {
        return Some(Vec::new());
    }
    let mut constraints = Vec::with_capacity(patterns.len());
    for pattern in patterns {
        let constraint = extract_include_prefix(pattern)?;
        constraints.push(constraint);
    }
    collapse_constraints(&mut constraints);
    Some(constraints)
}

fn collapse_constraints(constraints: &mut Vec<PrefixConstraint>) {
    constraints.sort_by(|left, right| {
        left.components()
            .len()
            .cmp(&right.components().len())
            .then_with(|| match (left.is_subtree(), right.is_subtree()) {
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                _ => Ordering::Equal,
            })
            .then_with(|| left.components().cmp(right.components()))
    });
    let mut collapsed: Vec<PrefixConstraint> = Vec::with_capacity(constraints.len());
    for candidate in constraints.drain(..) {
        if collapsed.iter().any(|kept| kept.subsumes(&candidate)) {
            continue;
        }
        collapsed.push(candidate);
    }
    *constraints = collapsed;
}

fn intersect_prefix_sets(
    left: Option<Vec<PrefixConstraint>>,
    right: Option<Vec<PrefixConstraint>>,
) -> Option<Vec<PrefixConstraint>> {
    match (left, right) {
        (None, other) | (other, None) => other,
        (Some(left), Some(right)) => {
            let mut out = Vec::new();
            for l in &left {
                for r in &right {
                    if let Some(combined) = intersect_constraint(l, r) {
                        out.push(combined);
                    }
                }
            }
            collapse_constraints(&mut out);
            Some(out)
        }
    }
}

fn intersect_constraint(
    left: &PrefixConstraint,
    right: &PrefixConstraint,
) -> Option<PrefixConstraint> {
    match (left, right) {
        (PrefixConstraint::Subtree(a), PrefixConstraint::Subtree(b)) => {
            if a.starts_with(b) {
                Some(PrefixConstraint::Subtree(a.clone()))
            } else if b.starts_with(a) {
                Some(PrefixConstraint::Subtree(b.clone()))
            } else {
                None
            }
        }
        (PrefixConstraint::Subtree(prefix), PrefixConstraint::Exact(exact))
        | (PrefixConstraint::Exact(exact), PrefixConstraint::Subtree(prefix)) => {
            if exact.starts_with(prefix) {
                Some(PrefixConstraint::Exact(exact.clone()))
            } else {
                None
            }
        }
        (PrefixConstraint::Exact(a), PrefixConstraint::Exact(b)) => {
            (a == b).then(|| PrefixConstraint::Exact(a.clone()))
        }
    }
}

fn extract_exclude_subtree(pattern: &str) -> Option<ExcludeSubtree> {
    // Only patterns ending in `/**` or `/**/*` prove that every descendant file
    // beneath a matching directory is excluded. A file exclusion (`**/*.pb.go`)
    // or a bare directory name (`vendor`) does not prove subtree exclusion.
    let stem = pattern
        .strip_suffix("/**/*")
        .or_else(|| pattern.strip_suffix("/**"))?;
    let stem = stem.strip_prefix("./").unwrap_or(stem);
    let (is_floating, body) = match stem.strip_prefix("**/") {
        Some(rest) => (true, rest),
        None => (false, stem),
    };
    if body.is_empty() || body.starts_with('/') || body.ends_with('/') || body.contains('\\') {
        return None;
    }
    let mut components = Vec::new();
    for part in body.split('/') {
        if part.is_empty() || part == "." || part == ".." || has_glob_meta_or_escape(part) {
            return None;
        }
        components.push(part.to_string());
    }
    if components.is_empty() {
        return None;
    }
    if is_floating {
        Some(ExcludeSubtree::Floating(components))
    } else {
        Some(ExcludeSubtree::Anchored(components))
    }
}

fn collapse_exclude_prefixes(prefixes: &mut Vec<Vec<String>>) {
    prefixes.sort_by(|left, right| left.len().cmp(&right.len()).then_with(|| left.cmp(right)));
    let mut collapsed: Vec<Vec<String>> = Vec::with_capacity(prefixes.len());
    for candidate in prefixes.drain(..) {
        if collapsed.iter().any(|kept| candidate.starts_with(kept)) {
            continue;
        }
        collapsed.push(candidate);
    }
    *prefixes = collapsed;
}

fn dir_matches_subtree(dir_rel: &str, prefix: &[String]) -> bool {
    dir_rel
        .split('/')
        .zip(prefix.iter().map(String::as_str))
        .all(|(actual, expected)| actual == expected)
}

fn dir_is_strict_ancestor(dir_rel: &str, exact: &[String]) -> bool {
    let mut parts = dir_rel.split('/');
    let mut matched = 0usize;
    for expected in exact {
        match parts.next() {
            Some(actual) if actual == expected => matched += 1,
            Some(_) => return false,
            None => return matched < exact.len(),
        }
    }
    false
}

fn dir_has_prefix(dir_rel: &str, prefix: &[String]) -> bool {
    let mut parts = dir_rel.split('/');
    for expected in prefix {
        match parts.next() {
            Some(actual) if actual == expected => {}
            _ => return false,
        }
    }
    true
}

fn dir_contains_components(dir_rel: &str, comps: &[String]) -> bool {
    match comps {
        [] => false,
        [single] => dir_rel.split('/').any(|part| part == single),
        [first, rest @ ..] => {
            let mut parts = dir_rel.split('/');
            while let Some(part) = parts.next() {
                if part == first {
                    let mut lookahead = parts.clone();
                    if rest
                        .iter()
                        .all(|expected| lookahead.next() == Some(expected.as_str()))
                    {
                        return true;
                    }
                }
            }
            false
        }
    }
}

fn normalize_dir_rel_for_pruning<'a>(root: &Path, path: &'a Path) -> Option<Cow<'a, str>> {
    let relative = path.strip_prefix(root).ok()?;
    let text = relative.to_str()?;
    #[cfg(windows)]
    {
        if text.contains('\\') {
            return Some(Cow::Owned(text.replace('\\', "/")));
        }
        Some(Cow::Borrowed(text))
    }
    #[cfg(not(windows))]
    {
        if text.contains('\\') {
            return None;
        }
        Some(Cow::Borrowed(text))
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct DiscoveryWalkStats {
    visited_entries: usize,
    pruned_dirs: usize,
}

/// Discovers eligible workspace files once under `config` and optional `scope`.
#[cfg_attr(not(feature = "lang-typescript"), allow(dead_code))]
pub(crate) fn discover_workspace_files(
    config: &LoadedConfig,
    scope: Option<&DiscoveryScope>,
) -> Result<Vec<DiscoveredFile>> {
    let jobs = crate::jobs::resolved_job_count();
    let (files, _) = discover_files_scoped_with_jobs_and_stats(config, scope, jobs)?;
    Ok(files)
}

/// Checks whether a normalized repo-relative path matches a compiled [`GlobSet`],
/// using the same `./`-prefixed fallback as workspace discovery.
#[cfg(feature = "lang-typescript")]
pub(crate) fn glob_matches_relative_path(set: &GlobSet, relative_path: &str) -> bool {
    let mut scratch = String::new();
    matches_any_with_scratch(set, relative_path, &mut scratch)
}

#[cfg(test)]
pub(crate) fn discover_files(config: &LoadedConfig) -> Result<Vec<DiscoveredFile>> {
    discover_files_scoped(config, None)
}

/// Discover files, optionally narrowed to an extra [`DiscoveryScope`].
///
/// `scope` is applied on top of the workspace include/exclude. The kernel passes
/// the union of enabled rules' file scopes when no whole-repo capability is
/// requested, so a syntactic rule set never loads (or parses) files that no rule
/// could ever match. Its source patterns also inform [`DiscoveryPrunePlan`] so
/// disjoint subtrees are pruned deterministically on any worker thread. When
/// `scope` is `None` the behavior is identical to plain workspace discovery.
#[cfg(test)]
pub(crate) fn discover_files_scoped(
    config: &LoadedConfig,
    scope: Option<&DiscoveryScope>,
) -> Result<Vec<DiscoveredFile>> {
    let (files, _) = discover_files_scoped_with_jobs_and_stats(
        config,
        scope,
        crate::jobs::resolved_job_count(),
    )?;
    Ok(files)
}

#[cfg(test)]
fn discover_files_scoped_with_jobs(
    config: &LoadedConfig,
    scope: Option<&DiscoveryScope>,
    jobs: usize,
) -> Result<Vec<DiscoveredFile>> {
    let (files, _) = discover_files_scoped_with_jobs_and_stats(config, scope, jobs)?;
    Ok(files)
}

fn discover_files_scoped_with_jobs_and_stats(
    config: &LoadedConfig,
    scope: Option<&DiscoveryScope>,
    jobs: usize,
) -> Result<(Vec<DiscoveredFile>, DiscoveryWalkStats)> {
    let include = config.include_set()?;
    let exclude = config.exclude_set()?;

    let prune_plan = DiscoveryPrunePlan::build(
        config.effective_include_patterns(),
        scope.map(|scope| scope.patterns.as_slice()),
        &config.config.workspace.exclude,
    );

    // Keep a single root `WalkBuilder` so parent `.ignore`, `.gitignore`,
    // global Git ignores, negations, ignored ancestors, symlink handling,
    // `require_git(false)`, and root errors stay equivalent, while rejecting
    // only directories proven to contain no matching files via `filter_entry`.
    let mut walk_builder = WalkBuilder::new(&config.root);
    walk_builder
        .hidden(false)
        .ignore(config.respect_gitignore)
        .git_ignore(config.respect_gitignore)
        .git_exclude(config.respect_gitignore)
        .require_git(false)
        .parents(config.respect_gitignore)
        .threads(jobs.max(1));

    let track_stats = cfg!(test) || tracing::enabled!(target: "polint::fs", tracing::Level::DEBUG);
    let visited_counter = Arc::new(AtomicUsize::new(0));
    let pruned_counter = Arc::new(AtomicUsize::new(0));

    if !prune_plan.is_noop() || track_stats {
        let filter_root = config.root.clone();
        let visited_for_filter = Arc::clone(&visited_counter);
        let pruned_for_filter = Arc::clone(&pruned_counter);
        walk_builder.filter_entry(move |entry| {
            if track_stats {
                visited_for_filter.fetch_add(1, AtomicOrdering::Relaxed);
            }
            if entry.depth() == 0 {
                return true;
            }
            if !entry
                .file_type()
                .is_some_and(|file_type| file_type.is_dir())
            {
                return true;
            }
            let Some(dir_rel) = normalize_dir_rel_for_pruning(&filter_root, entry.path()) else {
                return true;
            };
            let keep = prune_plan.should_enter_dir(dir_rel.as_ref());
            if !keep && track_stats {
                pruned_for_filter.fetch_add(1, AtomicOrdering::Relaxed);
            }
            keep
        });
    }

    let buckets = Mutex::new(Vec::<Vec<DiscoveredFile>>::new());
    let failure = Mutex::new(None::<String>);

    let mut builder = DiscoveryVisitorBuilder {
        root: config.root.as_path(),
        include: &include,
        exclude: &exclude,
        scope: scope.map(|scope| &scope.glob_set),
        buckets: &buckets,
        failure: &failure,
    };
    // Starting a directory walker per worker can cost more than walking
    // a small tree. Keep the same filters and visitor on both paths. If
    // the sample overflows, count and visit the parallel walk alone.
    const WALK_SAMPLE: usize = 64;
    let sample = walk_builder
        .build()
        .take(WALK_SAMPLE + 1)
        .collect::<Vec<_>>();
    if sample.len() <= WALK_SAMPLE {
        let mut visitor = builder.build();
        for entry in sample {
            if visitor.visit(entry) == WalkState::Quit {
                break;
            }
        }
    } else {
        visited_counter.store(0, AtomicOrdering::Relaxed);
        pruned_counter.store(0, AtomicOrdering::Relaxed);
        walk_builder.build_parallel().visit(&mut builder);
    }

    let failure = failure
        .into_inner()
        .map_err(|_| anyhow!(DISCOVERY_WORKER_PANICKED))?;
    if let Some(message) = failure {
        return Err(anyhow!(message));
    }

    let buckets = buckets
        .into_inner()
        .map_err(|_| anyhow!(DISCOVERY_WORKER_PANICKED))?;
    let mut files = merge_worker_buckets(buckets);
    files.sort_by(|a, b| {
        a.relative_path
            .cmp(&b.relative_path)
            .then_with(|| a.path.cmp(&b.path))
    });
    let stats = DiscoveryWalkStats {
        visited_entries: visited_counter.load(AtomicOrdering::Relaxed),
        pruned_dirs: pruned_counter.load(AtomicOrdering::Relaxed),
    };
    Ok((files, stats))
}

const DISCOVERY_WORKER_PANICKED: &str = "file discovery worker panicked";

struct DiscoveryVisitorBuilder<'a> {
    root: &'a Path,
    include: &'a GlobSet,
    exclude: &'a GlobSet,
    scope: Option<&'a GlobSet>,
    buckets: &'a Mutex<Vec<Vec<DiscoveredFile>>>,
    failure: &'a Mutex<Option<String>>,
}

impl<'s> ParallelVisitorBuilder<'s> for DiscoveryVisitorBuilder<'s> {
    fn build(&mut self) -> Box<dyn ParallelVisitor + 's> {
        Box::new(DiscoveryVisitor {
            root: self.root,
            include: self.include,
            exclude: self.exclude,
            scope: self.scope,
            buckets: self.buckets,
            failure: self.failure,
            local_files: Vec::new(),
            local_failure: None,
            dot_slash_scratch: String::new(),
        })
    }
}

struct DiscoveryVisitor<'a> {
    root: &'a Path,
    include: &'a GlobSet,
    exclude: &'a GlobSet,
    scope: Option<&'a GlobSet>,
    buckets: &'a Mutex<Vec<Vec<DiscoveredFile>>>,
    failure: &'a Mutex<Option<String>>,
    local_files: Vec<DiscoveredFile>,
    local_failure: Option<String>,
    dot_slash_scratch: String,
}

impl ParallelVisitor for DiscoveryVisitor<'_> {
    fn visit(&mut self, entry: std::result::Result<DirEntry, IgnoreError>) -> WalkState {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                keep_lexicographically_smallest(&mut self.local_failure, error.to_string());
                return WalkState::Quit;
            }
        };
        if !entry
            .file_type()
            .is_some_and(|file_type| file_type.is_file())
        {
            return WalkState::Continue;
        }
        let path = entry.path();
        if Language::from_path(path) == Language::Unknown {
            return WalkState::Continue;
        }
        let relative = match relative_path_cow(self.root, path) {
            Ok(relative) => relative,
            Err(error) => {
                keep_lexicographically_smallest(&mut self.local_failure, error.to_string());
                return WalkState::Quit;
            }
        };
        if !should_include_relative_path_with_scratch(
            self.include,
            self.exclude,
            relative.as_ref(),
            &mut self.dot_slash_scratch,
        ) {
            return WalkState::Continue;
        }
        if let Some(scope) = self.scope
            && !matches_any_with_scratch(scope, relative.as_ref(), &mut self.dot_slash_scratch)
        {
            return WalkState::Continue;
        }
        let relative_path = relative.into_owned();
        self.local_files.push(DiscoveredFile {
            path: entry.into_path(),
            relative_path,
        });
        WalkState::Continue
    }
}

impl Drop for DiscoveryVisitor<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        if let Some(message) = self.local_failure.take() {
            record_walk_failure(self.failure, message);
            return;
        }
        if !self.local_files.is_empty()
            && let Ok(mut buckets) = self.buckets.lock()
        {
            buckets.push(std::mem::take(&mut self.local_files));
        }
    }
}

fn merge_worker_buckets(mut buckets: Vec<Vec<DiscoveredFile>>) -> Vec<DiscoveredFile> {
    let Some(largest_idx) = buckets
        .iter()
        .enumerate()
        .max_by_key(|(_, bucket)| bucket.len())
        .map(|(idx, _)| idx)
    else {
        return Vec::new();
    };
    let total: usize = buckets.iter().map(Vec::len).sum();
    let mut merged = buckets.swap_remove(largest_idx);
    if total > merged.len() {
        merged.reserve(total - merged.len());
        for bucket in buckets {
            merged.extend(bucket);
        }
    }
    merged
}

fn keep_lexicographically_smallest(slot: &mut Option<String>, message: String) {
    match slot.as_ref() {
        Some(existing) if *existing <= message => {}
        _ => *slot = Some(message),
    }
}

/// Keeps the lexicographically smallest failure so a parallel walk reports the
/// same message on every run; the serial walk reported whichever error it
/// reached first, which parallel traversal no longer defines.
fn record_walk_failure(slot: &Mutex<Option<String>>, message: String) {
    if let Ok(mut slot) = slot.lock() {
        keep_lexicographically_smallest(&mut slot, message);
    }
}

/// Fine-grained timings for [`load_analysis_files_with_timings`] (`polint::_bench::fs` / `polint-bench`).
#[allow(unreachable_pub)]
#[derive(Debug, Clone, Copy, Default)]
pub struct LoadSourcesTimings {
    /// `ignore` walk, language filter, glob include/exclude, stable sort.
    pub discover: Duration,
    /// Parallel bounded source reads for all discovered paths.
    pub read_parallel: Duration,
    /// Sequential `AnalysisDb::add_file` (content hash + file records).
    pub fingerprint_and_push: Duration,
}

impl LoadSourcesTimings {
    /// Sum of all sub-stage durations for `polint-bench`.
    #[cfg(feature = "bench")]
    pub fn total(&self) -> Duration {
        self.discover + self.read_parallel + self.fingerprint_and_push
    }
}

#[cfg(test)]
pub(crate) fn load_analysis_files(config: &LoadedConfig) -> Result<AnalysisDb> {
    let (db, _) = load_analysis_files_with_timings(config)?;
    Ok(db)
}

/// Load files narrowed to an extra [`DiscoveryScope`] (see [`discover_files_scoped`]).
///
/// Oversized sources are omitted from the DB and reported as `polint/capability`
/// diagnostics instead of being read into memory.
#[cfg(test)]
pub(crate) fn load_analysis_files_scoped(
    config: &LoadedConfig,
    scope: Option<&DiscoveryScope>,
) -> Result<(AnalysisDb, Vec<Diagnostic>)> {
    load_analysis_files_scoped_with_deferred_metadata(config, scope, false)
}

/// Load files narrowed to a [`DiscoveryScope`] whose raw patterns enable
/// conservative directory pruning in addition to the compiled glob filter.
pub(crate) fn load_analysis_files_with_scope(
    config: &LoadedConfig,
    scope: Option<&DiscoveryScope>,
) -> Result<(AnalysisDb, Vec<Diagnostic>)> {
    load_analysis_files_scoped_with_deferred_metadata(config, scope, false)
}

/// Load files narrowed to an extra [`DiscoveryScope`], optionally deferring
/// `SourceFile` metadata before pushing files into the database.
///
/// Passing `scope` directly ensures conservative directory pruning runs
/// identically regardless of whether discovery executes on the caller thread or
/// on a `rayon::join` worker thread. Walk errors inside provably pruned
/// subtrees are skipped by `WalkBuilder::filter_entry`, while errors on the
/// repository root or any unpruned subtree surface deterministically.
pub(crate) fn load_analysis_files_scoped_with_deferred_metadata(
    config: &LoadedConfig,
    scope: Option<&DiscoveryScope>,
    defer_metadata: bool,
) -> Result<(AnalysisDb, Vec<Diagnostic>)> {
    let (db, _, diagnostics) =
        load_analysis_files_with_timings_scoped(config, scope, defer_metadata)?;
    Ok((db, diagnostics))
}

/// Loads an explicit set of repository-relative file paths into an [`AnalysisDb`]
/// without walking the repository, preserving normal root containment, symlink
/// checks, language classification, file-size limits, UTF-8 validation, and
/// deterministic path ordering.
pub(crate) fn load_explicit_analysis_files(
    config: &LoadedConfig,
    relative_paths: &[String],
    defer_metadata: bool,
) -> Result<(AnalysisDb, Vec<Diagnostic>)> {
    let jobs = crate::jobs::resolved_job_count();
    let canonical_root = config.root.canonicalize().map_err(|error| {
        anyhow!(
            "failed to canonicalize root {} for explicit file load: {error}",
            config.root.display()
        )
    })?;
    let mut unique = BTreeSet::<&str>::new();
    for path in relative_paths {
        unique.insert(path.as_str());
    }

    let mut validated = Vec::with_capacity(unique.len());
    let mut diagnostics = Vec::new();
    for relative_path in unique {
        if !is_strict_repo_relative_path(relative_path) {
            return Err(anyhow!(
                "explicit analysis path `{relative_path}` is not a strict relative path"
            ));
        }
        let logical = config.root.join(relative_path);
        let canonical = fs::canonicalize(&logical).map_err(|error| {
            anyhow!(
                "explicit analysis path `{relative_path}` could not be resolved under {}: {error}",
                config.root.display()
            )
        })?;
        if !canonical.starts_with(&canonical_root) {
            return Err(anyhow!(
                "explicit analysis path `{relative_path}` escapes root {}",
                config.root.display()
            ));
        }
        if !canonical.is_file() {
            return Err(anyhow!(
                "explicit analysis path `{relative_path}` is not a regular file"
            ));
        }
        if Language::from_path(Path::new(relative_path)) == Language::Unknown {
            continue;
        }
        validated.push(ValidatedChangedFile {
            file: DiscoveredFile {
                path: logical,
                relative_path: relative_path.to_string(),
            },
            read_path: canonical,
        });
    }

    let outcomes = if validated.len() <= 1 || jobs <= 1 {
        validated
            .into_iter()
            .map(read_validated_changed_source)
            .collect::<Result<Vec<_>>>()?
    } else {
        validated
            .into_par_iter()
            .map(read_validated_changed_source)
            .collect::<Result<Vec<_>>>()?
    };

    let mut db = AnalysisDb::new();
    if defer_metadata {
        db.defer_syntax_fact_metadata();
    }
    db.reserve_files(outcomes.len());
    for outcome in outcomes {
        match outcome {
            SourceReadOutcome::Loaded {
                file,
                language,
                source,
                content_hash,
            } => {
                db.add_source_file(
                    file.path,
                    file.relative_path,
                    language,
                    source,
                    content_hash,
                );
            }
            SourceReadOutcome::Skipped(diagnostic) => diagnostics.push(*diagnostic),
        }
    }
    if !config.config.path_contexts.pairs.is_empty() {
        let rel_paths: Vec<String> = db.files().iter().map(|f| f.relative_path.clone()).collect();
        let path_ix = PathContextIndex::build(&config.config.path_contexts, &rel_paths);
        db.set_path_contexts(path_ix);
    }

    Ok((db, diagnostics))
}

#[cfg(feature = "lang-typescript")]
pub(crate) fn is_ts_js_language(language: Language) -> bool {
    matches!(
        language,
        Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx
    )
}

#[cfg(feature = "lang-typescript")]
fn is_generic_node_modules_exclude_pattern(pattern: &str) -> bool {
    let trimmed = pattern.trim().trim_start_matches("./");
    matches!(
        trimmed,
        "node_modules" | "node_modules/**" | "**/node_modules" | "**/node_modules/**"
    )
}

/// Compiles the non-generic `[workspace] exclude` patterns enforced during TS/JS
/// entry selection, carving out only the four generic `node_modules` patterns.
#[cfg(feature = "lang-typescript")]
pub(crate) fn build_ts_selection_exclude_set(config: &LoadedConfig) -> Result<Option<GlobSet>> {
    let non_node_modules_excludes: Vec<String> = config
        .config
        .workspace
        .exclude
        .iter()
        .filter(|pattern| !is_generic_node_modules_exclude_pattern(pattern))
        .cloned()
        .collect();
    if non_node_modules_excludes.is_empty() {
        Ok(None)
    } else {
        Ok(Some(crate::config::build_glob_set(
            &non_node_modules_excludes,
        )?))
    }
}

/// The `[workspace] exclude` patterns that count for the files of packages the
/// configuration names: those that say `node_modules` themselves. The generic ones,
/// which leave out all packages, do not.
#[cfg(feature = "lang-typescript")]
pub(crate) fn build_named_package_exclude_set(config: &LoadedConfig) -> Result<Option<GlobSet>> {
    let patterns = config.config.workspace.exclude.iter();
    let patterns: Vec<String> = patterns
        .filter(|it| it.contains("node_modules") && !is_generic_node_modules_exclude_pattern(it))
        .cloned()
        .collect();
    if patterns.is_empty() {
        return Ok(None);
    }
    crate::config::build_glob_set(&patterns).map(Some)
}

/// Loads normally discovered non-TS/JS files alongside explicitly entry-selected
/// TS/JS files into one deterministic [`AnalysisDb`].
///
/// Non-TS/JS languages keep ordinary repository discovery, `.gitignore`,
/// `[workspace] include`/`exclude`, and `scope` filtering. Entry-selected TS/JS
/// files are validated for strict repo-relative paths, root/symlink containment,
/// file-size limits, optional rule `scope`, and any non-`node_modules`
/// `[workspace] exclude` patterns (omitted selected files emit `polint/scope`
/// diagnostics).
#[cfg(feature = "lang-typescript")]
pub(crate) fn load_analysis_files_with_ts_selection(
    config: &LoadedConfig,
    scope: Option<&DiscoveryScope>,
    selected_ts_paths: &[String],
    ts_exclude_set: Option<&GlobSet>,
    defer_metadata: bool,
) -> Result<(AnalysisDb, Vec<Diagnostic>)> {
    let discovered = discover_workspace_files(config, scope)?;
    let non_ts = discovered
        .into_iter()
        .filter(|file| !is_ts_js_language(Language::from_path(&file.path)))
        .collect::<Vec<_>>();
    load_analysis_files_from_discovered_and_ts_selection(
        config,
        non_ts,
        selected_ts_paths,
        ts_exclude_set,
        scope,
        defer_metadata,
    )
}

/// Loads already-discovered non-TS/JS files alongside entry-selected TS/JS paths
/// using a pre-compiled `ts_exclude_set`, avoiding a second workspace walk.
#[cfg(feature = "lang-typescript")]
pub(crate) fn load_analysis_files_from_discovered_and_ts_selection(
    config: &LoadedConfig,
    discovered_non_ts: Vec<DiscoveredFile>,
    selected_ts_paths: &[String],
    ts_exclude_set: Option<&GlobSet>,
    scope: Option<&DiscoveryScope>,
    defer_metadata: bool,
) -> Result<(AnalysisDb, Vec<Diagnostic>)> {
    let jobs = crate::jobs::resolved_job_count();

    let canonical_root = config.root.canonicalize().map_err(|error| {
        anyhow!(
            "failed to canonicalize root {} for entry-selected file load: {error}",
            config.root.display()
        )
    })?;

    let mut unique_ts = BTreeSet::<&str>::new();
    for path in selected_ts_paths {
        unique_ts.insert(path.as_str());
    }

    let mut entries = Vec::with_capacity(discovered_non_ts.len() + unique_ts.len());
    for file in discovered_non_ts {
        if !is_ts_js_language(Language::from_path(&file.path)) {
            let read_path = file.path.clone();
            entries.push(ValidatedChangedFile { file, read_path });
        }
    }

    let mut diagnostics = Vec::new();
    let mut dot_slash_scratch = String::new();
    for relative_path in unique_ts {
        if !is_strict_repo_relative_path(relative_path) {
            return Err(anyhow!(
                "selected TS/JS analysis path `{relative_path}` is not a strict relative path"
            ));
        }
        if !is_ts_js_language(Language::from_path(Path::new(relative_path))) {
            continue;
        }
        if let Some(exclude) = ts_exclude_set
            && matches_any_with_scratch(exclude, relative_path, &mut dot_slash_scratch)
        {
            diagnostics.push(
                Diagnostic::info(
                    "polint/scope".to_string(),
                    relative_path.to_string(),
                    TextRange::point(1, 1),
                    format!(
                        "Entry-selected TS/JS file `{relative_path}` was omitted by `[workspace] exclude`."
                    ),
                )
                .with_evidence("selection_filter", "workspace_exclude"),
            );
            continue;
        }
        if let Some(scope) = scope
            && !matches_any_with_scratch(&scope.glob_set, relative_path, &mut dot_slash_scratch)
        {
            continue;
        }
        let logical = config.root.join(relative_path);
        let canonical = fs::canonicalize(&logical).map_err(|error| {
            anyhow!(
                "selected TS/JS analysis path `{relative_path}` could not be resolved under {}: {error}",
                config.root.display()
            )
        })?;
        if !canonical.starts_with(&canonical_root) {
            return Err(anyhow!(
                "selected TS/JS analysis path `{relative_path}` escapes root {}",
                config.root.display()
            ));
        }
        if let Some(exclude) = ts_exclude_set
            && let Ok(canonical_rel) = relative_path_cow(&canonical_root, &canonical)
            && matches_any_with_scratch(exclude, canonical_rel.as_ref(), &mut dot_slash_scratch)
        {
            diagnostics.push(
                Diagnostic::info(
                    "polint/scope".to_string(),
                    relative_path.to_string(),
                    TextRange::point(1, 1),
                    format!(
                        "Entry-selected TS/JS file `{relative_path}` was omitted by `[workspace] exclude`."
                    ),
                )
                .with_evidence("selection_filter", "workspace_exclude"),
            );
            continue;
        }
        if !canonical.is_file() {
            return Err(anyhow!(
                "selected TS/JS analysis path `{relative_path}` is not a regular file"
            ));
        }
        entries.push(ValidatedChangedFile {
            file: DiscoveredFile {
                path: logical,
                relative_path: relative_path.to_string(),
            },
            read_path: canonical,
        });
    }

    entries.sort_by(|left, right| left.file.relative_path.cmp(&right.file.relative_path));

    let outcomes = if entries.len() <= 1 || jobs <= 1 {
        entries
            .into_iter()
            .map(read_validated_changed_source)
            .collect::<Result<Vec<_>>>()?
    } else {
        entries
            .into_par_iter()
            .map(read_validated_changed_source)
            .collect::<Result<Vec<_>>>()?
    };

    let mut db = AnalysisDb::new();
    if defer_metadata {
        db.defer_syntax_fact_metadata();
    }
    db.reserve_files(outcomes.len());
    for outcome in outcomes {
        match outcome {
            SourceReadOutcome::Loaded {
                file,
                language,
                source,
                content_hash,
            } => {
                db.add_source_file(
                    file.path,
                    file.relative_path,
                    language,
                    source,
                    content_hash,
                );
            }
            SourceReadOutcome::Skipped(diagnostic) => diagnostics.push(*diagnostic),
        }
    }
    if !config.config.path_contexts.pairs.is_empty() {
        let rel_paths: Vec<String> = db.files().iter().map(|f| f.relative_path.clone()).collect();
        let path_ix = PathContextIndex::build(&config.config.path_contexts, &rel_paths);
        db.set_path_contexts(path_ix);
    }

    Ok((db, diagnostics))
}

/// Result of attempting the zero-discovery changed-only source load for
/// eligible `ChangedFiles`-only `polint review` runs.
pub(crate) enum ChangedOnlyLoadResult {
    Loaded {
        db: Box<AnalysisDb>,
        diagnostics: Vec<Diagnostic>,
        #[cfg(test)]
        stats: ChangedOnlyLoadStats,
    },
    /// Ignore rules or repository root state could not be proved equivalent to
    /// full discovery without walking; fall back to ordinary full discovery.
    FallbackToFullDiscovery,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ChangedOnlyLoadStats {
    pub(crate) candidate_paths: usize,
    pub(crate) validated_paths: usize,
    pub(crate) source_reads: usize,
}

/// Validates and loads only eligible non-deleted changed files from `changeset`
/// without walking the repository.
///
/// Honors the exact same language extension, workspace include/exclude, rule
/// scope, regular-file, symlink-escape, ancestor `.ignore`/`.gitignore`/
/// `.git/info/exclude`/global ignore, UTF-8, and file-size rules as full
/// discovery. Returns [`ChangedOnlyLoadResult::FallbackToFullDiscovery`] on any
/// ambiguous ignore file or root/directory metadata error so callers fall back
/// cleanly to full discovery.
pub(crate) fn load_changed_analysis_files_scoped_with_deferred_metadata(
    config: &LoadedConfig,
    changeset: &ReviewChangeset,
    scope: Option<&DiscoveryScope>,
    defer_metadata: bool,
) -> Result<ChangedOnlyLoadResult> {
    load_changed_analysis_files_with_jobs(
        config,
        changeset,
        scope,
        defer_metadata,
        crate::jobs::resolved_job_count(),
    )
}

fn load_changed_analysis_files_with_jobs(
    config: &LoadedConfig,
    changeset: &ReviewChangeset,
    scope: Option<&DiscoveryScope>,
    defer_metadata: bool,
    jobs: usize,
) -> Result<ChangedOnlyLoadResult> {
    let t0 = Instant::now();
    let include = config.include_set()?;
    let exclude = config.exclude_set()?;
    let mut dot_slash_scratch = String::new();
    let mut candidates = BTreeSet::<&str>::new();

    for entry in &changeset.files {
        if entry.status == ChangeStatus::Deleted {
            continue;
        }
        let relative_path = entry.path.as_str();
        if !is_strict_repo_relative_path(relative_path) {
            continue;
        }
        if Language::from_path(Path::new(relative_path)) == Language::Unknown {
            continue;
        }
        if !should_include_relative_path_with_scratch(
            &include,
            &exclude,
            relative_path,
            &mut dot_slash_scratch,
        ) {
            continue;
        }
        if let Some(scope) = scope
            && !matches_any_with_scratch(&scope.glob_set, relative_path, &mut dot_slash_scratch)
        {
            continue;
        }
        candidates.insert(relative_path);
    }

    let candidate_paths = candidates.len();
    if candidates.is_empty() {
        let mut db = AnalysisDb::new();
        if defer_metadata {
            db.defer_syntax_fact_metadata();
        }
        tracing::debug!(
            target: "polint::fs",
            changed_only = true,
            candidate_paths = 0usize,
            validated_paths = 0usize,
            loaded_files = 0usize,
            read_bytes = 0usize,
            elapsed_us = t0.elapsed().as_micros() as u64,
            "changed-only source load complete"
        );
        return Ok(ChangedOnlyLoadResult::Loaded {
            db: Box::new(db),
            diagnostics: Vec::new(),
            #[cfg(test)]
            stats: ChangedOnlyLoadStats::default(),
        });
    }

    let Ok(canonical_root) = config.root.canonicalize() else {
        return Ok(ChangedOnlyLoadResult::FallbackToFullDiscovery);
    };
    let Some(mut ignore_eval) =
        ChangedPathIgnoreEvaluator::new(&canonical_root, config.respect_gitignore)
    else {
        return Ok(ChangedOnlyLoadResult::FallbackToFullDiscovery);
    };

    let mut validated = Vec::with_capacity(candidates.len());
    for relative_path in candidates {
        match validate_changed_regular_file(
            &config.root,
            &canonical_root,
            relative_path,
            &mut ignore_eval,
        ) {
            ChangedPathValidation::Eligible(file) => validated.push(file),
            ChangedPathValidation::Skip => {}
            ChangedPathValidation::Fallback => {
                return Ok(ChangedOnlyLoadResult::FallbackToFullDiscovery);
            }
        }
    }

    let validated_paths = validated.len();
    if validated.is_empty() {
        let mut db = AnalysisDb::new();
        if defer_metadata {
            db.defer_syntax_fact_metadata();
        }
        tracing::debug!(
            target: "polint::fs",
            changed_only = true,
            candidate_paths,
            validated_paths = 0usize,
            loaded_files = 0usize,
            read_bytes = 0usize,
            elapsed_us = t0.elapsed().as_micros() as u64,
            "changed-only source load complete"
        );
        return Ok(ChangedOnlyLoadResult::Loaded {
            db: Box::new(db),
            diagnostics: Vec::new(),
            #[cfg(test)]
            stats: ChangedOnlyLoadStats {
                candidate_paths,
                validated_paths: 0,
                source_reads: 0,
            },
        });
    }

    let t1 = Instant::now();
    let outcomes = if validated.len() == 1 || jobs <= 1 {
        validated
            .into_iter()
            .map(read_validated_changed_source)
            .collect::<Result<Vec<_>>>()?
    } else {
        validated
            .into_par_iter()
            .map(read_validated_changed_source)
            .collect::<Result<Vec<_>>>()?
    };
    let read_us = t1.elapsed().as_micros() as u64;

    let mut db = AnalysisDb::new();
    if defer_metadata {
        db.defer_syntax_fact_metadata();
    }
    db.reserve_files(outcomes.len());
    let mut diagnostics = Vec::new();
    let mut read_bytes = 0usize;
    for outcome in outcomes {
        match outcome {
            SourceReadOutcome::Loaded {
                file,
                language,
                source,
                content_hash,
            } => {
                read_bytes += source.len();
                db.add_source_file(
                    file.path,
                    file.relative_path,
                    language,
                    source,
                    content_hash,
                );
            }
            SourceReadOutcome::Skipped(diagnostic) => diagnostics.push(*diagnostic),
        }
    }

    tracing::debug!(
        target: "polint::fs",
        changed_only = true,
        candidate_paths,
        validated_paths,
        loaded_files = db.files().len(),
        read_bytes,
        read_us,
        elapsed_us = t0.elapsed().as_micros() as u64,
        "changed-only source load complete"
    );

    Ok(ChangedOnlyLoadResult::Loaded {
        db: Box::new(db),
        diagnostics,
        #[cfg(test)]
        stats: ChangedOnlyLoadStats {
            candidate_paths,
            validated_paths,
            source_reads: validated_paths,
        },
    })
}

struct ValidatedChangedFile {
    file: DiscoveredFile,
    read_path: PathBuf,
}

enum ChangedPathValidation {
    Eligible(ValidatedChangedFile),
    Skip,
    Fallback,
}

fn is_strict_repo_relative_path(relative_path: &str) -> bool {
    if relative_path.is_empty()
        || relative_path.starts_with('/')
        || relative_path.ends_with('/')
        || relative_path.contains('\\')
        || relative_path.contains('\0')
    {
        return false;
    }
    for segment in relative_path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return false;
        }
    }
    let mut saw_normal = false;
    for component in Path::new(relative_path).components() {
        match component {
            Component::Normal(_) => saw_normal = true,
            _ => return false,
        }
    }
    saw_normal
}

struct DirIgnoreMatchers {
    ignore: Gitignore,
    gitignore: Gitignore,
    git_exclude: Gitignore,
}

struct ChangedPathIgnoreEvaluator {
    respect_gitignore: bool,
    abs_parents: Vec<PathBuf>,
    dir_cache: HashMap<PathBuf, DirIgnoreMatchers>,
    git_global: Gitignore,
}

impl ChangedPathIgnoreEvaluator {
    fn new(canonical_root: &Path, respect_gitignore: bool) -> Option<Self> {
        let git_global = match std::env::current_dir() {
            Ok(cwd) => {
                let (gi, err) = GitignoreBuilder::new(cwd).build_global();
                if err.is_some() {
                    return None;
                }
                gi
            }
            Err(_) => Gitignore::empty(),
        };

        let mut abs_parents = Vec::new();
        if respect_gitignore {
            let mut current = canonical_root.parent();
            while let Some(parent) = current {
                abs_parents.push(parent.to_path_buf());
                current = parent.parent();
            }
        }

        let mut evaluator = Self {
            respect_gitignore,
            abs_parents,
            dir_cache: HashMap::new(),
            git_global,
        };
        if respect_gitignore {
            // Preload outer ancestor ignore files once so any unreadable or
            // malformed ignore file triggers full-discovery fallback immediately.
            let parents: Vec<PathBuf> = evaluator.abs_parents.clone();
            for parent in parents {
                evaluator.ensure_dir_loaded(&parent, false)?;
            }
            evaluator.ensure_dir_loaded(canonical_root, true)?;
        }
        Some(evaluator)
    }

    fn ensure_dir_loaded(&mut self, dir: &Path, reject_symlink_ignore_files: bool) -> Option<()> {
        if !self.respect_gitignore || self.dir_cache.contains_key(dir) {
            return Some(());
        }
        let matchers = load_dir_ignore_matchers(dir, reject_symlink_ignore_files)?;
        self.dir_cache.insert(dir.to_path_buf(), matchers);
        Some(())
    }

    /// Evaluates ignore precedence identically to `WalkBuilder`:
    /// `.ignore` > `.gitignore` > `.git/info/exclude` > global gitignore,
    /// searching each layer from the innermost directory outward through
    /// `canonical_root` and parent directories above `canonical_root`.
    fn is_ignored(
        &mut self,
        ancestors_outer_to_inner: &[PathBuf],
        canonical_candidate: &Path,
        logical_candidate: &Path,
        is_dir: bool,
    ) -> Option<bool> {
        let mut m_ignore = ignore::Match::None;
        let mut m_gi = ignore::Match::None;
        let mut m_gi_exclude = ignore::Match::None;

        if self.respect_gitignore {
            for dir in ancestors_outer_to_inner.iter().rev() {
                self.ensure_dir_loaded(dir, true)?;
            }
            for dir in ancestors_outer_to_inner
                .iter()
                .rev()
                .chain(self.abs_parents.iter())
            {
                let Some(matchers) = self.dir_cache.get(dir) else {
                    continue;
                };
                if m_ignore.is_none() {
                    m_ignore = matchers.ignore.matched(canonical_candidate, is_dir);
                }
                if m_gi.is_none() {
                    m_gi = matchers.gitignore.matched(canonical_candidate, is_dir);
                }
                if m_gi_exclude.is_none() {
                    m_gi_exclude = matchers.git_exclude.matched(canonical_candidate, is_dir);
                }
            }
        }

        let m_global = self.git_global.matched(logical_candidate, is_dir);
        let matched = m_ignore.or(m_gi).or(m_gi_exclude).or(m_global);
        Some(matched.is_ignore())
    }
}

fn load_dir_ignore_matchers(
    dir: &Path,
    reject_symlink_ignore_files: bool,
) -> Option<DirIgnoreMatchers> {
    let ignore = load_single_ignore_file(dir, &dir.join(".ignore"), reject_symlink_ignore_files)?;
    let gitignore =
        load_single_ignore_file(dir, &dir.join(".gitignore"), reject_symlink_ignore_files)?;
    let git_exclude = load_git_exclude_matcher(dir, reject_symlink_ignore_files)?;
    Some(DirIgnoreMatchers {
        ignore,
        gitignore,
        git_exclude,
    })
}

fn load_git_exclude_matcher(dir: &Path, reject_symlink_ignore_files: bool) -> Option<Gitignore> {
    let dot_git = dir.join(".git");
    let metadata = match fs::symlink_metadata(&dot_git) {
        Ok(metadata) => metadata,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Some(Gitignore::empty());
        }
        Err(_) => return None,
    };
    if metadata.file_type().is_symlink() {
        return if reject_symlink_ignore_files {
            None
        } else {
            Some(Gitignore::empty())
        };
    }
    if metadata.is_dir() {
        return load_single_ignore_file(
            dir,
            &dot_git.join("info").join("exclude"),
            reject_symlink_ignore_files,
        );
    }
    // Full discovery configures `WalkBuilder::require_git(false)`, so `ignore`
    // never follows a `.git` regular file (`gitdir:`/`commondir`) in a git
    // worktree and applies no common-dir `info/exclude` rules there.
    Some(Gitignore::empty())
}

fn load_single_ignore_file(
    base_dir: &Path,
    file_path: &Path,
    reject_symlink: bool,
) -> Option<Gitignore> {
    if reject_symlink {
        match fs::symlink_metadata(file_path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_file() {
                    return None;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Some(Gitignore::empty());
            }
            Err(_) => return None,
        }
    } else {
        match fs::metadata(file_path) {
            Ok(metadata) => {
                if !metadata.is_file() {
                    return Some(Gitignore::empty());
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Some(Gitignore::empty());
            }
            Err(_) => return None,
        }
    }
    let mut builder = GitignoreBuilder::new(base_dir);
    if builder.add(file_path).is_some() {
        return None;
    }
    builder.build().ok()
}

fn validate_changed_regular_file(
    logical_root: &Path,
    canonical_root: &Path,
    relative_path: &str,
    ignore_eval: &mut ChangedPathIgnoreEvaluator,
) -> ChangedPathValidation {
    let segments: Vec<&str> = relative_path.split('/').collect();
    let Some((file_segment, dir_segments)) = segments.split_last() else {
        return ChangedPathValidation::Skip;
    };

    let mut current_canonical = canonical_root.to_path_buf();
    let mut current_logical = logical_root.to_path_buf();
    let mut ancestors = Vec::with_capacity(dir_segments.len() + 1);
    ancestors.push(canonical_root.to_path_buf());

    for segment in dir_segments {
        current_canonical.push(segment);
        current_logical.push(segment);
        match fs::symlink_metadata(&current_canonical) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return ChangedPathValidation::Skip;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return ChangedPathValidation::Skip;
            }
            Err(_) => return ChangedPathValidation::Fallback,
        }
        let Some(ignored) =
            ignore_eval.is_ignored(&ancestors, &current_canonical, &current_logical, true)
        else {
            return ChangedPathValidation::Fallback;
        };
        if ignored {
            return ChangedPathValidation::Skip;
        }
        ancestors.push(current_canonical.clone());
    }

    current_canonical.push(file_segment);
    current_logical.push(file_segment);
    match fs::symlink_metadata(&current_canonical) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return ChangedPathValidation::Skip;
            }
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return ChangedPathValidation::Skip;
        }
        Err(_) => return ChangedPathValidation::Fallback,
    }

    let Ok(resolved) = current_canonical.canonicalize() else {
        return ChangedPathValidation::Fallback;
    };
    let Ok(resolved_rel) = resolved.strip_prefix(canonical_root) else {
        return ChangedPathValidation::Skip;
    };
    // Verify exact on-disk casing (in addition to root containment) so a
    // mismatched-case changeset path on a case-insensitive filesystem (e.g.
    // macOS APFS or Windows) is skipped just as full directory walking skips it.
    if resolved_rel.to_string_lossy().replace('\\', "/") != relative_path {
        return ChangedPathValidation::Skip;
    }

    let Some(ignored) =
        ignore_eval.is_ignored(&ancestors, &current_canonical, &current_logical, false)
    else {
        return ChangedPathValidation::Fallback;
    };
    if ignored {
        return ChangedPathValidation::Skip;
    }

    ChangedPathValidation::Eligible(ValidatedChangedFile {
        file: DiscoveredFile {
            path: current_logical,
            relative_path: relative_path.to_string(),
        },
        read_path: resolved,
    })
}

fn read_validated_changed_source(entry: ValidatedChangedFile) -> Result<SourceReadOutcome> {
    match repo_fs::read_file_to_string_with_limit(&entry.read_path, SOURCE_FILE_MAX_BYTES) {
        Ok(source) => {
            let language = Language::from_path(&entry.file.path);
            let content_hash = fingerprint(&[&source]);
            let source: Arc<str> = Arc::from(source);
            Ok(SourceReadOutcome::Loaded {
                file: entry.file,
                language,
                source,
                content_hash,
            })
        }
        Err(RepoFileReadError::TooLarge { max_bytes }) => Ok(SourceReadOutcome::Skipped(Box::new(
            oversized_source_diagnostic(&entry.file.relative_path, max_bytes),
        ))),
        Err(error) => Err(anyhow!(
            "failed to read {}: {error}",
            entry.file.path.display()
        )),
    }
}

/// Same as in-module `load_analysis_files`, plus per-subphase timings (for profiling).
#[cfg(any(test, feature = "bench"))]
#[allow(unreachable_pub)]
pub fn load_analysis_files_with_timings(
    config: &LoadedConfig,
) -> Result<(AnalysisDb, LoadSourcesTimings)> {
    let (db, timings, _) = load_analysis_files_with_timings_scoped(config, None, false)?;
    Ok((db, timings))
}

fn load_analysis_files_with_timings_scoped(
    config: &LoadedConfig,
    scope: Option<&DiscoveryScope>,
    defer_metadata: bool,
) -> Result<(AnalysisDb, LoadSourcesTimings, Vec<Diagnostic>)> {
    let mut timings = LoadSourcesTimings::default();

    let t0 = Instant::now();
    let (discovered, walk_stats) = discover_files_scoped_with_jobs_and_stats(
        config,
        scope,
        crate::jobs::resolved_job_count(),
    )?;
    timings.discover = t0.elapsed();

    let t1 = Instant::now();
    let outcomes = if discovered.len() < 16 {
        discovered
            .into_iter()
            .map(read_discovered_source)
            .collect::<Result<Vec<_>>>()?
    } else {
        discovered
            .into_par_iter()
            .map(read_discovered_source)
            .collect::<Result<Vec<_>>>()?
    };
    timings.read_parallel = t1.elapsed();

    let t2 = Instant::now();
    let mut db = AnalysisDb::new();
    if defer_metadata {
        db.defer_syntax_fact_metadata();
    }
    db.reserve_files(outcomes.len());
    let mut diagnostics = Vec::new();
    let mut read_bytes = 0usize;
    for outcome in outcomes {
        match outcome {
            SourceReadOutcome::Loaded {
                file,
                language,
                source,
                content_hash,
            } => {
                read_bytes += source.len();
                db.add_source_file(
                    file.path,
                    file.relative_path,
                    language,
                    source,
                    content_hash,
                );
            }
            SourceReadOutcome::Skipped(diagnostic) => diagnostics.push(*diagnostic),
        }
    }
    if !config.config.path_contexts.pairs.is_empty() {
        let rel_paths: Vec<String> = db.files().iter().map(|f| f.relative_path.clone()).collect();
        let path_ix = PathContextIndex::build(&config.config.path_contexts, &rel_paths);
        db.set_path_contexts(path_ix);
    }
    timings.fingerprint_and_push = t2.elapsed();

    tracing::debug!(
        target: "polint::fs",
        visited_entries = walk_stats.visited_entries,
        pruned_dirs = walk_stats.pruned_dirs,
        discovered_files = db.files().len(),
        read_bytes = read_bytes,
        discover_us = timings.discover.as_micros() as u64,
        read_us = timings.read_parallel.as_micros() as u64,
        push_us = timings.fingerprint_and_push.as_micros() as u64,
        "source discovery and load complete"
    );

    Ok((db, timings, diagnostics))
}

enum SourceReadOutcome {
    Loaded {
        file: DiscoveredFile,
        language: Language,
        source: Arc<str>,
        content_hash: String,
    },
    Skipped(Box<Diagnostic>),
}

fn read_discovered_source(file: DiscoveredFile) -> Result<SourceReadOutcome> {
    match repo_fs::read_file_to_string_with_limit(&file.path, SOURCE_FILE_MAX_BYTES) {
        Ok(source) => {
            let language = Language::from_path(&file.path);
            let content_hash = fingerprint(&[&source]);
            let source: Arc<str> = Arc::from(source);
            Ok(SourceReadOutcome::Loaded {
                file,
                language,
                source,
                content_hash,
            })
        }
        Err(RepoFileReadError::TooLarge { max_bytes }) => Ok(SourceReadOutcome::Skipped(Box::new(
            oversized_source_diagnostic(&file.relative_path, max_bytes),
        ))),
        Err(error) => Err(anyhow!("failed to read {}: {error}", file.path.display())),
    }
}

fn oversized_source_diagnostic(relative_path: &str, max_bytes: u64) -> Diagnostic {
    Diagnostic::error(
        "polint/capability",
        relative_path,
        TextRange::point(1, 1),
        format!(
            "Source file `{relative_path}` exceeds the {max_bytes}-byte read limit and was skipped."
        ),
    )
    .with_evidence("capability", "source")
    .with_evidence("status", "unsupported")
    .with_evidence("reason", "file-exceeds-source-read-size-limit")
    .with_evidence("max_bytes", max_bytes.to_string())
    .with_help(format!(
        "Exclude oversized generated files from workspace include patterns, or split the file; polint refuses to load sources larger than {max_bytes} bytes."
    ))
}

#[cfg(test)]
fn load_analysis_files_sequential(config: &LoadedConfig) -> Result<(AnalysisDb, Vec<Diagnostic>)> {
    let mut db = AnalysisDb::new();
    let mut diagnostics = Vec::new();
    for file in discover_files(config)? {
        match read_discovered_source(file)? {
            SourceReadOutcome::Loaded {
                file,
                language,
                source,
                content_hash,
            } => {
                db.add_source_file(
                    file.path,
                    file.relative_path,
                    language,
                    source,
                    content_hash,
                );
            }
            SourceReadOutcome::Skipped(diagnostic) => diagnostics.push(*diagnostic),
        }
    }
    Ok((db, diagnostics))
}

#[derive(Debug, Clone)]
pub(crate) struct DiscoveredFile {
    pub(crate) path: PathBuf,
    pub(crate) relative_path: String,
}

fn fill_dot_slash<'a>(scratch: &'a mut String, relative_path: &str) -> &'a str {
    if scratch.starts_with("./") {
        scratch.truncate(2);
    } else {
        scratch.clear();
        scratch.push_str("./");
    }
    scratch.push_str(relative_path);
    scratch.as_str()
}

fn matches_any_with_scratch(
    globs: &GlobSet,
    relative_path: &str,
    dot_slash_scratch: &mut String,
) -> bool {
    if globs.is_empty() {
        return false;
    }
    if globs.is_match(relative_path) {
        return true;
    }
    let dot_slash = fill_dot_slash(dot_slash_scratch, relative_path);
    globs.is_match(dot_slash)
}

fn should_include_relative_path_with_scratch(
    include: &GlobSet,
    exclude: &GlobSet,
    relative_path: &str,
    dot_slash_scratch: &mut String,
) -> bool {
    matches_any_with_scratch(include, relative_path, dot_slash_scratch)
        && !matches_any_with_scratch(exclude, relative_path, dot_slash_scratch)
}

#[cfg(test)]
fn should_include_relative_path(include: &GlobSet, exclude: &GlobSet, relative_path: &str) -> bool {
    let mut dot_slash_scratch = String::new();
    should_include_relative_path_with_scratch(
        include,
        exclude,
        relative_path,
        &mut dot_slash_scratch,
    )
}

fn relative_path_cow<'a>(root: &Path, path: &'a Path) -> Result<Cow<'a, str>> {
    let relative = path.strip_prefix(root).map_err(|_| FsError::StripPrefix {
        path: path.to_path_buf(),
    })?;
    match relative.to_string_lossy() {
        Cow::Borrowed(text) if !text.contains('\\') => Ok(Cow::Borrowed(text)),
        Cow::Borrowed(text) => Ok(Cow::Owned(text.replace('\\', "/"))),
        Cow::Owned(text) if !text.contains('\\') => Ok(Cow::Owned(text)),
        Cow::Owned(text) => Ok(Cow::Owned(text.replace('\\', "/"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::load_config;
    use proptest::prelude::*;
    use std::fs;

    #[test]
    fn detects_language_from_path() {
        assert_eq!(Language::from_path(Path::new("a.go")), Language::Go);
        assert_eq!(Language::from_path(Path::new("a.tsx")), Language::Tsx);
    }

    #[test]
    fn discovery_is_deterministic() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("b.go"), "package main").unwrap();
        fs::write(temp.path().join("a.go"), "package main").unwrap();
        let config = load_config(temp.path()).unwrap();
        let files = discover_files(&config).unwrap();
        assert_eq!(files[0].relative_path, "a.go");
        assert_eq!(files[1].relative_path, "b.go");
    }

    #[test]
    fn discovery_order_is_root_relative_and_stable_with_nested_files() {
        let temp = tempfile::tempdir().unwrap();
        write_file(temp.path().join("src/z.tsx"), "export const z = 1;");
        write_file(temp.path().join("cmd/main.go"), "package main\n");
        write_file(temp.path().join("src/a.ts"), "export const a = 1;");
        write_file(temp.path().join("lib/b.js"), "export const b = 1;");

        let config = load_config(temp.path()).unwrap();
        let files = discover_files(&config).unwrap();

        assert_eq!(
            relative_paths(&files),
            ["cmd/main.go", "lib/b.js", "src/a.ts", "src/z.tsx"]
        );
    }

    #[test]
    fn discovery_filters_before_sorting() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join(".gitignore"), "src/ignored.tsx\n").unwrap();
        fs::write(
            temp.path().join(".polint.toml"),
            r#"
[workspace]
include = ["src/**"]
exclude = ["src/excluded.tsx", "src/vendor/**"]
"#,
        )
        .unwrap();

        write_file(
            temp.path().join("src/nested/component.tsx"),
            "export const z = '#fff';",
        );
        write_file(
            temp.path().join("src/included.js"),
            "export const a = '#fff';",
        );
        write_file(
            temp.path().join("src/excluded.tsx"),
            "export const excluded = '#fff';",
        );
        write_file(
            temp.path().join("src/vendor/generated.ts"),
            "export const vendor = '#fff';",
        );
        write_file(
            temp.path().join("src/ignored.tsx"),
            "export const ignored = '#fff';",
        );
        write_file(temp.path().join("src/notes.txt"), "#fff\n");
        write_file(
            temp.path().join("outside.ts"),
            "export const outside = '#fff';",
        );

        let config = load_config(temp.path()).unwrap();
        let files = discover_files(&config).unwrap();

        assert_eq!(
            relative_paths(&files),
            ["src/included.js", "src/nested/component.tsx"]
        );
    }

    #[test]
    fn discovery_can_bypass_gitignore_for_explicit_internal_target_files() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join(".gitignore"), "node_modules/\n").unwrap();
        write_file(
            temp.path().join("node_modules/pkg/index.js"),
            "module.exports = function pkg() {};",
        );
        let mut config = load_config(temp.path()).unwrap();
        config.config.workspace.include = vec!["node_modules/pkg/index.js".to_string()];
        config.config.workspace.exclude.clear();
        config.respect_gitignore = false;

        let files = discover_files(&config).unwrap();

        assert_eq!(relative_paths(&files), ["node_modules/pkg/index.js"]);
    }

    proptest! {
        #[test]
        fn discovery_include_exclude_decision_is_stable(
            dir in "[a-z]{1,8}",
            name in "[a-z]{1,8}",
            ext in "(go|ts|tsx|js|jsx)",
        ) {
            let relative_path = format!("{dir}/{name}.{ext}");
            let include = crate::config::build_glob_set(&[format!("{dir}/**")]).unwrap();
            let exclude = crate::config::build_glob_set(std::slice::from_ref(&relative_path)).unwrap();
            let empty_exclude = crate::config::build_glob_set(&[]).unwrap();

            prop_assert!(!should_include_relative_path(&include, &exclude, &relative_path));
            let first = should_include_relative_path(&include, &empty_exclude, &relative_path);
            let second = should_include_relative_path(&include, &empty_exclude, &relative_path);
            prop_assert_eq!(first, second);
            prop_assert!(first);
        }
    }

    #[test]
    fn load_analysis_files_preserves_discovery_order_in_file_ids() {
        let temp = tempfile::tempdir().unwrap();
        write_file(temp.path().join("src/z.tsx"), "export const z = 1;");
        write_file(temp.path().join("src/a.ts"), "export const a = 1;");
        write_file(temp.path().join("cmd/main.go"), "package main\n");

        let config = load_config(temp.path()).unwrap();
        let db = load_analysis_files(&config).unwrap();
        let files = db.files();

        assert_eq!(files.len(), 3);
        assert_eq!(files[0].relative_path, "cmd/main.go");
        assert_eq!(files[0].id.0, 0);
        assert_eq!(files[1].relative_path, "src/a.ts");
        assert_eq!(files[1].id.0, 1);
        assert_eq!(files[2].relative_path, "src/z.tsx");
        assert_eq!(files[2].id.0, 2);
    }

    #[test]
    fn load_analysis_files_parallel_preserves_file_ids() {
        let temp = tempfile::tempdir().unwrap();
        write_file(temp.path().join("src/z.tsx"), "export const z = 1;");
        write_file(temp.path().join("src/a.ts"), "export const a = 1;");
        write_file(temp.path().join("cmd/main.go"), "package main\n");

        let config = load_config(temp.path()).unwrap();
        let db = load_analysis_files(&config).unwrap();
        let ids = db
            .files()
            .iter()
            .map(|file| (file.relative_path.as_str(), file.id.0))
            .collect::<Vec<_>>();

        assert_eq!(
            ids,
            vec![("cmd/main.go", 0), ("src/a.ts", 1), ("src/z.tsx", 2)]
        );
    }

    #[test]
    fn load_analysis_files_parallel_matches_sequential_order() {
        let temp = tempfile::tempdir().unwrap();
        write_file(temp.path().join("b/view.tsx"), "export const b = 1;");
        write_file(temp.path().join("a/main.go"), "package main\n");
        write_file(temp.path().join("c/util.js"), "export const c = 1;");

        let config = load_config(temp.path()).unwrap();
        let parallel = load_analysis_files(&config).unwrap();
        let (sequential, _) = load_analysis_files_sequential(&config).unwrap();
        let parallel_paths = parallel
            .files()
            .iter()
            .map(|file| (file.relative_path.as_str(), file.id))
            .collect::<Vec<_>>();
        let sequential_paths = sequential
            .files()
            .iter()
            .map(|file| (file.relative_path.as_str(), file.id))
            .collect::<Vec<_>>();

        assert_eq!(parallel_paths, sequential_paths);
    }

    #[test]
    fn oversized_source_file_is_skipped_with_capability_diagnostic() {
        let temp = tempfile::tempdir().unwrap();
        write_file(temp.path().join("ok.go"), "package main\n");
        let oversized = temp.path().join("huge.go");
        {
            let file = fs::File::create(&oversized).unwrap();
            file.set_len(SOURCE_FILE_MAX_BYTES + 1).unwrap();
        }

        let config = load_config(temp.path()).unwrap();
        let (db, diagnostics) = load_analysis_files_scoped(&config, None).unwrap();

        assert_eq!(
            db.files()
                .iter()
                .map(|file| file.relative_path.as_str())
                .collect::<Vec<_>>(),
            ["ok.go"]
        );
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].rule_id, "polint/capability");
        assert_eq!(diagnostics[0].file, "huge.go");
        assert!(
            diagnostics[0]
                .evidence
                .iter()
                .any(|evidence| evidence.label == "reason"
                    && evidence.value == "file-exceeds-source-read-size-limit")
        );
        assert!(
            !diagnostics[0].message.contains("topology"),
            "source-skip message must not reuse topology wording: {}",
            diagnostics[0].message
        );
    }

    fn write_file(path: impl AsRef<Path>, contents: &str) {
        if let Some(parent) = path.as_ref().parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    fn relative_paths(files: &[DiscoveredFile]) -> Vec<&str> {
        files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect()
    }

    fn path_pairs(files: &[DiscoveredFile]) -> Vec<(&str, &Path)> {
        files
            .iter()
            .map(|file| (file.relative_path.as_str(), file.path.as_path()))
            .collect()
    }

    #[test]
    fn discovery_parallel_matches_single_job_with_custom_excludes_and_nested_tree() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join(".gitignore"),
            "ignored_dir/\n**/*.ignored.ts\n",
        )
        .unwrap();
        fs::write(
            temp.path().join(".polint.toml"),
            r#"
[workspace]
include = ["./src/**", "cmd/**"]
exclude = ["src/excluded_dir/**", "./cmd/skip_*.go", "**/generated/**"]
"#,
        )
        .unwrap();

        for dir_idx in 0..12 {
            write_file(
                temp.path().join(format!("src/pkg_{dir_idx:02}/index.ts")),
                "export const ok = 1;",
            );
            write_file(
                temp.path().join(format!("src/pkg_{dir_idx:02}/view.tsx")),
                "export const view = () => null;",
            );
            write_file(
                temp.path()
                    .join(format!("src/pkg_{dir_idx:02}/skip.ignored.ts")),
                "export const ignored = 1;",
            );
            write_file(
                temp.path()
                    .join(format!("src/pkg_{dir_idx:02}/generated/gen.ts")),
                "export const gen = 1;",
            );
            write_file(
                temp.path().join(format!("src/pkg_{dir_idx:02}/notes.md")),
                "# docs",
            );
            write_file(
                temp.path().join(format!("cmd/svc_{dir_idx:02}/main.go")),
                "package main\n",
            );
            write_file(
                temp.path().join(format!("cmd/skip_{dir_idx:02}.go")),
                "package main\n",
            );
        }
        write_file(
            temp.path().join("src/excluded_dir/a.ts"),
            "export const ex = 1;",
        );
        write_file(
            temp.path().join("ignored_dir/secret.ts"),
            "export const secret = 1;",
        );
        write_file(
            temp.path().join("outside/other.js"),
            "export const other = 1;",
        );

        let config = load_config(temp.path()).unwrap();
        let single_job = discover_files_scoped_with_jobs(&config, None, 1).unwrap();
        assert_eq!(single_job.len(), 36);
        assert!(
            single_job
                .windows(2)
                .all(|pair| pair[0].relative_path < pair[1].relative_path)
        );
        assert!(
            single_job
                .iter()
                .all(|file| !file.relative_path.contains("ignored")
                    && !file.relative_path.contains("excluded_dir")
                    && !file.relative_path.contains("generated")
                    && !file.relative_path.starts_with("cmd/skip_"))
        );

        for _ in 0..5 {
            let parallel = discover_files_scoped_with_jobs(&config, None, 4).unwrap();
            assert_eq!(path_pairs(&parallel), path_pairs(&single_job));
        }
    }

    #[test]
    fn discovery_parallel_matches_single_job_with_gitignore_toggled() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join(".gitignore"), "ignored_pkg/\n").unwrap();
        for idx in 0..8 {
            write_file(
                temp.path().join(format!("src/m_{idx:02}.ts")),
                "export const a = 1;",
            );
            write_file(
                temp.path().join(format!("ignored_pkg/i_{idx:02}.ts")),
                "export const b = 1;",
            );
        }

        let mut config = load_config(temp.path()).unwrap();
        let respected_1 = discover_files_scoped_with_jobs(&config, None, 1).unwrap();
        let respected_4 = discover_files_scoped_with_jobs(&config, None, 4).unwrap();
        assert_eq!(path_pairs(&respected_4), path_pairs(&respected_1));
        assert_eq!(respected_1.len(), 8);

        config.respect_gitignore = false;
        let bypassed_1 = discover_files_scoped_with_jobs(&config, None, 1).unwrap();
        let bypassed_4 = discover_files_scoped_with_jobs(&config, None, 4).unwrap();
        assert_eq!(path_pairs(&bypassed_4), path_pairs(&bypassed_1));
        assert_eq!(bypassed_1.len(), 16);
    }

    #[test]
    fn discovery_parallel_matches_single_job_with_narrow_scope_and_dot_slash_patterns() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join(".polint.toml"),
            r#"
[workspace]
include = ["**/*"]
exclude = ["./src/api/excluded.ts"]
"#,
        )
        .unwrap();

        write_file(temp.path().join("src/api/keep.ts"), "export const k = 1;");
        write_file(
            temp.path().join("src/api/excluded.ts"),
            "export const e = 1;",
        );
        write_file(temp.path().join("src/web/app.tsx"), "export const w = 1;");
        write_file(temp.path().join("cmd/tool/main.go"), "package main\n");
        write_file(temp.path().join("pkg/lib/util.go"), "package lib\n");

        let config = load_config(temp.path()).unwrap();
        let scope = DiscoveryScope::from_patterns(vec![
            "./src/api/**/*.ts".to_string(),
            "cmd/**/*.go".to_string(),
        ])
        .unwrap();

        let single_job = discover_files_scoped_with_jobs(&config, Some(&scope), 1).unwrap();
        let parallel = discover_files_scoped_with_jobs(&config, Some(&scope), 4).unwrap();

        assert_eq!(path_pairs(&parallel), path_pairs(&single_job));
        assert_eq!(
            relative_paths(&single_job),
            ["cmd/tool/main.go", "src/api/keep.ts"]
        );
    }

    #[test]
    fn matches_any_with_scratch_reuses_buffer_and_matches_reference() {
        let sets = [
            crate::config::build_glob_set(&[]).unwrap(),
            crate::config::build_glob_set(&["src/**/*.ts".to_string()]).unwrap(),
            crate::config::build_glob_set(&[
                "./cmd/**/*.go".to_string(),
                "./a.ts".to_string(),
                "./src/é/*.ts".to_string(),
            ])
            .unwrap(),
        ];
        let paths = [
            "",
            "a.ts",
            "./a.ts",
            "src/a.ts",
            "src/é/file.ts",
            "src/deeply/nested/directory/structure/component_file.ts",
            "cmd/service/main.go",
            "other/unmatched.js",
        ];

        let mut scratch = String::new();
        for globs in &sets {
            for path in &paths {
                let expected = globs.is_match(path) || globs.is_match(format!("./{path}"));
                let actual = matches_any_with_scratch(globs, path, &mut scratch);
                assert_eq!(actual, expected, "path={path}");
            }
        }

        // After filling with the longest candidate, shorter candidates reuse
        // the existing allocation without growing the scratch capacity.
        let dot_slash_set = &sets[2];
        let long_path = "unmatched/very/deep/path/segment/for/capacity/warmup/file.ts";
        assert!(!matches_any_with_scratch(
            dot_slash_set,
            long_path,
            &mut scratch
        ));
        let warmed_capacity = scratch.capacity();
        assert!(warmed_capacity >= long_path.len() + 2);
        for short_path in ["a.ts", "cmd/a.go", "src/é/x.ts", "other.js"] {
            let expected = dot_slash_set.is_match(short_path)
                || dot_slash_set.is_match(format!("./{short_path}"));
            assert_eq!(
                matches_any_with_scratch(dot_slash_set, short_path, &mut scratch),
                expected
            );
            assert_eq!(scratch.capacity(), warmed_capacity);
        }
    }

    #[test]
    fn discovery_reports_walk_errors_deterministically_for_serial_and_parallel() {
        let temp = tempfile::tempdir().unwrap();
        let missing_root = temp.path().join("does-not-exist");
        let mut config = load_config(temp.path()).unwrap();
        config.root = missing_root;

        let serial_err = discover_files_scoped_with_jobs(&config, None, 1)
            .unwrap_err()
            .to_string();
        let parallel_err = discover_files_scoped_with_jobs(&config, None, 4)
            .unwrap_err()
            .to_string();
        assert_eq!(parallel_err, serial_err);
        assert!(!serial_err.is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            struct RestorePermissions(PathBuf);
            impl Drop for RestorePermissions {
                fn drop(&mut self) {
                    let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
                }
            }

            let unreadable_root = tempfile::tempdir().unwrap();
            let restricted = unreadable_root.path().join("restricted");
            write_file(restricted.join("hidden.go"), "package hidden\n");
            write_file(unreadable_root.path().join("ok.go"), "package ok\n");
            fs::set_permissions(&restricted, fs::Permissions::from_mode(0o000)).unwrap();
            let _guard = RestorePermissions(restricted.clone());

            if fs::read_dir(&restricted).is_err() {
                let restricted_config = load_config(unreadable_root.path()).unwrap();
                let serial_walk_err =
                    discover_files_scoped_with_jobs(&restricted_config, None, 1).unwrap_err();
                let parallel_walk_err =
                    discover_files_scoped_with_jobs(&restricted_config, None, 4).unwrap_err();
                assert_eq!(parallel_walk_err.to_string(), serial_walk_err.to_string());
            }
        }
    }

    #[test]
    fn merge_worker_buckets_combines_zero_one_and_many_buckets() {
        assert!(merge_worker_buckets(Vec::new()).is_empty());

        let file = |name: &str| DiscoveredFile {
            path: PathBuf::from(name),
            relative_path: name.to_string(),
        };

        let single = merge_worker_buckets(vec![vec![file("a.go"), file("b.go")]]);
        assert_eq!(relative_paths(&single), ["a.go", "b.go"]);

        let mut many = merge_worker_buckets(vec![
            vec![file("c.go")],
            vec![file("a.go"), file("d.go"), file("e.go")],
            vec![file("b.go")],
        ]);
        many.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        assert_eq!(
            relative_paths(&many),
            ["a.go", "b.go", "c.go", "d.go", "e.go"]
        );
    }

    #[test]
    fn discovery_tiny_repo_serial_and_parallel_produce_identical_results() {
        let temp = tempfile::tempdir().unwrap();
        write_file(temp.path().join("b.ts"), "export const b = 1;");
        write_file(temp.path().join("a.go"), "package main\n");
        let config = load_config(temp.path()).unwrap();

        let serial = discover_files_scoped_with_jobs(&config, None, 1).unwrap();
        let parallel = discover_files_scoped_with_jobs(&config, None, 4).unwrap();
        assert_eq!(path_pairs(&parallel), path_pairs(&serial));
        assert_eq!(relative_paths(&serial), ["a.go", "b.ts"]);
    }

    #[test]
    fn small_walk_and_parallel_fallback_match_unsampled_discovery() {
        let temp = tempfile::tempdir().unwrap();
        let config = load_config(temp.path()).unwrap();
        for index in 0..70 {
            write_file(temp.path().join(format!("f{index}.ts")), "export {};");
            if matches!(index, 0 | 62 | 63 | 69) {
                let (files, stats) =
                    discover_files_scoped_with_jobs_and_stats(&config, None, 4).unwrap();
                let (expected, visited) =
                    discover_files_unpruned_for_test(&config, None, 4).unwrap();
                assert_eq!(path_pairs(&files), path_pairs(&expected));
                assert_eq!(stats.visited_entries, visited);
            }
        }
    }

    fn discover_files_unpruned_for_test(
        config: &LoadedConfig,
        scope: Option<&GlobSet>,
        jobs: usize,
    ) -> Result<(Vec<DiscoveredFile>, usize)> {
        let include = config.include_set()?;
        let exclude = config.exclude_set()?;
        let visited = Arc::new(AtomicUsize::new(0));
        let visited_for_filter = Arc::clone(&visited);
        let mut walk_builder = WalkBuilder::new(&config.root);
        walk_builder
            .hidden(false)
            .ignore(config.respect_gitignore)
            .git_ignore(config.respect_gitignore)
            .git_exclude(config.respect_gitignore)
            .require_git(false)
            .parents(config.respect_gitignore)
            .threads(jobs.max(1))
            .filter_entry(move |_| {
                visited_for_filter.fetch_add(1, AtomicOrdering::Relaxed);
                true
            });
        let walker = walk_builder.build_parallel();
        let buckets = Mutex::new(Vec::<Vec<DiscoveredFile>>::new());
        let failure = Mutex::new(None::<String>);
        let mut builder = DiscoveryVisitorBuilder {
            root: config.root.as_path(),
            include: &include,
            exclude: &exclude,
            scope,
            buckets: &buckets,
            failure: &failure,
        };
        walker.visit(&mut builder);
        if let Some(message) = failure.into_inner().unwrap() {
            return Err(anyhow!(message));
        }
        let mut files = merge_worker_buckets(buckets.into_inner().unwrap());
        files.sort_by(|a, b| {
            a.relative_path
                .cmp(&b.relative_path)
                .then_with(|| a.path.cmp(&b.path))
        });
        Ok((files, visited.load(AtomicOrdering::Relaxed)))
    }

    fn assert_pruned_matches_unpruned(
        config: &LoadedConfig,
        scope: Option<&DiscoveryScope>,
    ) -> (Vec<DiscoveredFile>, DiscoveryWalkStats, usize) {
        let glob_set = scope.map(|s| &s.glob_set);
        let (unpruned, unpruned_visited) =
            discover_files_unpruned_for_test(config, glob_set, 1).unwrap();
        let (pruned_1, stats_1) =
            discover_files_scoped_with_jobs_and_stats(config, scope, 1).unwrap();
        let (pruned_4, _) = discover_files_scoped_with_jobs_and_stats(config, scope, 4).unwrap();
        assert_eq!(path_pairs(&pruned_1), path_pairs(&unpruned));
        assert_eq!(path_pairs(&pruned_4), path_pairs(&unpruned));
        (pruned_1, stats_1, unpruned_visited)
    }

    #[test]
    fn prune_plan_handles_unions_intersections_overlaps_and_ambiguous_syntax() {
        let plan = DiscoveryPrunePlan::build(
            Some(&[
                "core/composition/**".to_string(),
                "core/**".to_string(),
                "core/composition/main.go".to_string(),
            ]),
            None,
            &[],
        );
        assert_eq!(
            plan.include_prefixes,
            Some(vec![PrefixConstraint::Subtree(vec!["core".to_string()])])
        );

        // An unconstrained union arm widens the set to the repository root.
        let widened = DiscoveryPrunePlan::build(
            Some(&["core/**".to_string(), "*.go".to_string()]),
            None,
            &[],
        );
        assert_eq!(widened.include_prefixes, None);

        // Intersection narrows overlapping subtrees and drops disjoint arms.
        let intersected = DiscoveryPrunePlan::build(
            Some(&["core/**".to_string()]),
            Some(&["core/internal/**/*.go".to_string(), "apps/**".to_string()]),
            &[],
        );
        assert_eq!(
            intersected.include_prefixes,
            Some(vec![PrefixConstraint::Subtree(vec![
                "core".to_string(),
                "internal".to_string(),
            ])])
        );

        // Disjoint include and scope yields an empty prefix set.
        let disjoint = DiscoveryPrunePlan::build(
            Some(&["core/**".to_string()]),
            Some(&["apps/**".to_string()]),
            &[],
        );
        assert_eq!(disjoint.include_prefixes, Some(Vec::new()));
        assert!(!disjoint.should_enter_dir("core"));
        assert!(!disjoint.should_enter_dir("apps"));

        // Prefix extraction stops conservatively at braces, classes, escapes,
        // wildcards, and recursive globs.
        assert_eq!(
            extract_include_prefix("src/{a,b}/**/*.ts"),
            Some(PrefixConstraint::Subtree(vec!["src".to_string()]))
        );
        assert_eq!(extract_include_prefix("{src,cmd}/**/*.go"), None);
        assert_eq!(
            extract_include_prefix("src/[a-z]/file.ts"),
            Some(PrefixConstraint::Subtree(vec!["src".to_string()]))
        );
        assert_eq!(
            extract_include_prefix("src/foo*/bar.ts"),
            Some(PrefixConstraint::Subtree(vec!["src".to_string()]))
        );
        assert_eq!(
            extract_include_prefix("src/a\\?b/c.ts"),
            Some(PrefixConstraint::Subtree(vec!["src".to_string()]))
        );
        assert_eq!(extract_include_prefix("src\\sub\\file.ts"), None);
        assert_eq!(extract_include_prefix("./**"), None);
        assert_eq!(extract_include_prefix("/**"), None);

        // Exact file patterns only allow strict ancestors, never the file name
        // itself as a directory.
        let exact = DiscoveryPrunePlan::build(Some(&["./src/deep/only.ts".to_string()]), None, &[]);
        assert!(exact.should_enter_dir("src"));
        assert!(exact.should_enter_dir("src/deep"));
        assert!(!exact.should_enter_dir("src/deep/only.ts"));
        assert!(!exact.should_enter_dir("src_other"));
        assert!(!exact.should_enter_dir("apps"));

        // File exclusions and bare directory names never become subtree excludes.
        let excl = DiscoveryPrunePlan::build(
            None,
            None,
            &[
                "src/vendor".to_string(),
                "**/*.pb.go".to_string(),
                "**/vendor/**".to_string(),
                "./src/gen/**/*".to_string(),
            ],
        );
        assert!(excl.should_enter_dir("src"));
        assert!(excl.should_enter_dir("src/vendor_ext"));
        assert!(!excl.should_enter_dir("src/vendor"));
        assert!(!excl.should_enter_dir("src/gen"));
        assert!(!excl.should_enter_dir("a/b/vendor"));
    }

    #[test]
    fn discovery_pruning_matches_unpruned_across_complex_repo_and_reduces_visited_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();

        // Target subtree + sibling subtrees + hidden folders + .git + vendor + component boundaries.
        write_file(root.join("root_file.go"), "package root\n");
        write_file(root.join("core/composition/app.go"), "package comp\n");
        write_file(root.join("core/composition/sub/wire.go"), "package sub\n");
        write_file(
            root.join("core/composition_extra/other.go"),
            "package extra\n",
        );
        write_file(root.join("core/internal/a.go"), "package internal\n");
        write_file(root.join("core/internal/b.go"), "package internal\n");
        write_file(root.join("apps/web/index.ts"), "export const x = 1;\n");
        write_file(
            root.join("apps/web/node_modules/dep/index.js"),
            "export {};\n",
        );
        write_file(root.join(".hidden/cfg.ts"), "export const h = 1;\n");
        write_file(root.join(".git/hooks/sample.go"), "package hooks\n");
        write_file(root.join("src/vendor/v.go"), "package vendor\n");
        write_file(root.join("src/vendor_ext/ok.go"), "package ext\n");
        for idx in 0..25 {
            write_file(
                root.join(format!("unrelated/pkg_{idx:02}/file.ts")),
                "export const u = 1;\n",
            );
            write_file(
                root.join(format!(".git/objects/pack_{idx:02}/obj.txt")),
                "blob\n",
            );
        }

        // 1. Narrowed subtree include prunes unrelated trees and .git.
        let mut narrowed = load_config(root).unwrap();
        narrowed.config.workspace.include = vec!["core/composition/**".to_string()];
        let (files, stats, unpruned_visited) = assert_pruned_matches_unpruned(&narrowed, None);
        assert_eq!(
            relative_paths(&files),
            ["core/composition/app.go", "core/composition/sub/wire.go"]
        );
        assert!(
            stats.visited_entries < unpruned_visited / 3,
            "expected substantial traversal pruning: pruned={} unpruned={}",
            stats.visited_entries,
            unpruned_visited
        );

        // 2. Active rule scope narrows an unconstrained workspace include.
        let full = load_config(root).unwrap();
        let scope =
            DiscoveryScope::from_patterns(vec!["core/composition/**/*.go".to_string()]).unwrap();
        let (scoped_files, scoped_stats, scoped_unpruned) =
            assert_pruned_matches_unpruned(&full, Some(&scope));
        assert_eq!(
            relative_paths(&scoped_files),
            ["core/composition/app.go", "core/composition/sub/wire.go"]
        );
        assert!(scoped_stats.visited_entries < scoped_unpruned / 3);

        // 3. Literal root file and literal nested file.
        let mut root_file_cfg = load_config(root).unwrap();
        root_file_cfg.config.workspace.include = vec!["root_file.go".to_string()];
        let (root_files, _, _) = assert_pruned_matches_unpruned(&root_file_cfg, None);
        assert_eq!(relative_paths(&root_files), ["root_file.go"]);

        let mut nested_file_cfg = load_config(root).unwrap();
        nested_file_cfg.config.workspace.include = vec!["core/composition/sub/wire.go".to_string()];
        let (nested_files, _, _) = assert_pruned_matches_unpruned(&nested_file_cfg, None);
        assert_eq!(
            relative_paths(&nested_files),
            ["core/composition/sub/wire.go"]
        );

        // 4. Missing path and disjoint scope yield empty matches cleanly.
        let mut missing_cfg = load_config(root).unwrap();
        missing_cfg.config.workspace.include = vec!["missing/path/file.go".to_string()];
        let (missing_files, _, _) = assert_pruned_matches_unpruned(&missing_cfg, None);
        assert!(missing_files.is_empty());

        let disjoint_scope = DiscoveryScope::from_patterns(vec!["apps/**".to_string()]).unwrap();
        let (disjoint_files, _, _) =
            assert_pruned_matches_unpruned(&narrowed, Some(&disjoint_scope));
        assert!(disjoint_files.is_empty());

        // 5. Clearing exclude keeps `.git` and hidden files discoverable (no blanket exclusion).
        let mut no_exclude = load_config(root).unwrap();
        no_exclude.config.workspace.exclude.clear();
        let (all_files, _, _) = assert_pruned_matches_unpruned(&no_exclude, None);
        assert!(
            all_files
                .iter()
                .any(|file| file.relative_path == ".git/hooks/sample.go")
        );
        assert!(
            all_files
                .iter()
                .any(|file| file.relative_path == ".hidden/cfg.ts")
        );

        // 6. Bare directory name in exclude does NOT exclude files underneath it.
        let mut bare_exclude = load_config(root).unwrap();
        bare_exclude.config.workspace.exclude = vec!["src/vendor".to_string()];
        let (bare_files, _, _) = assert_pruned_matches_unpruned(&bare_exclude, None);
        assert!(
            bare_files
                .iter()
                .any(|file| file.relative_path == "src/vendor/v.go")
        );

        // 7. Ambiguous globs (braces, classes, escapes, `./**`) match unpruned.
        for patterns in [
            vec!["./**".to_string()],
            vec!["core/{composition,internal}/**/*.go".to_string()],
            vec!["{core,apps}/**/*.ts".to_string()],
            vec!["core/composition*/**/*.go".to_string()],
            vec!["core/[a-z]*/**/*.go".to_string()],
            vec!["src/vendor/**/*".to_string()],
        ] {
            let mut cfg = load_config(root).unwrap();
            cfg.config.workspace.include = patterns;
            let _ = assert_pruned_matches_unpruned(&cfg, None);
        }
    }

    #[test]
    fn discovery_pruning_preserves_ignored_parents_and_nested_whitelists() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(
            root.join(".gitignore"),
            "fully_ignored/\npartially_ignored/*\n!partially_ignored/kept/\n!partially_ignored/kept/**\n",
        )
        .unwrap();
        write_file(
            root.join("fully_ignored/sub/secret.ts"),
            "export const s = 1;\n",
        );
        write_file(
            root.join("partially_ignored/drop/a.ts"),
            "export const a = 1;\n",
        );
        write_file(
            root.join("partially_ignored/kept/b.ts"),
            "export const b = 1;\n",
        );

        // Targeting inside an ignored ancestor must still respect the ancestor ignore.
        let mut ignored_cfg = load_config(root).unwrap();
        ignored_cfg.config.workspace.include = vec!["fully_ignored/sub/**".to_string()];
        let (ignored_files, _, _) = assert_pruned_matches_unpruned(&ignored_cfg, None);
        assert!(ignored_files.is_empty());

        // Targeting inside a whitelisted child of a partially ignored parent finds the file.
        let mut kept_cfg = load_config(root).unwrap();
        kept_cfg.config.workspace.include = vec!["partially_ignored/kept/**".to_string()];
        let (kept_files, _, _) = assert_pruned_matches_unpruned(&kept_cfg, None);
        assert_eq!(relative_paths(&kept_files), ["partially_ignored/kept/b.ts"]);
    }

    #[cfg(unix)]
    #[test]
    fn discovery_pruning_matches_unpruned_for_symlink_roots_symlink_dirs_and_non_utf8() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        // Non-UTF8 directory paths must never be pruned by `normalize_dir_rel_for_pruning`.
        let raw_root = Path::new("/tmp/repo");
        let non_utf8_path = raw_root.join(OsString::from_vec(b"non_utf8_\xff".to_vec()));
        assert!(normalize_dir_rel_for_pruning(raw_root, &non_utf8_path).is_none());
        let backslash_path = raw_root.join("dir\\with\\backslash");
        assert!(normalize_dir_rel_for_pruning(raw_root, &backslash_path).is_none());

        let temp = tempfile::tempdir().unwrap();
        let real_root = temp.path().join("real_repo");
        let external = temp.path().join("external");
        write_file(real_root.join("src/a.go"), "package a\n");
        write_file(real_root.join("src/café/über.ts"), "export const u = 1;\n");
        write_file(real_root.join("other/b.go"), "package b\n");
        write_file(external.join("escaped.go"), "package ext\n");
        std::os::unix::fs::symlink(&external, real_root.join("src/link_dir")).unwrap();

        // Filesystems such as ext4 allow arbitrary non-UTF8 bytes while APFS rejects them.
        let non_utf8_dir = real_root.join(OsString::from_vec(b"non_utf8_\xff".to_vec()));
        if fs::create_dir_all(&non_utf8_dir).is_ok() {
            let _ = fs::write(non_utf8_dir.join("weird.go"), "package weird\n");
        }

        let symlink_root = temp.path().join("symlink_repo");
        std::os::unix::fs::symlink(&real_root, &symlink_root).unwrap();

        let mut cfg = load_config(&symlink_root).unwrap();
        cfg.config.workspace.include = vec!["src/**".to_string()];
        let (files, _, _) = assert_pruned_matches_unpruned(&cfg, None);
        assert_eq!(relative_paths(&files), ["src/a.go", "src/café/über.ts"]);

        let full_cfg = load_config(&real_root).unwrap();
        let _ = assert_pruned_matches_unpruned(&full_cfg, None);
    }

    #[cfg(unix)]
    #[test]
    fn discovery_pruning_skips_unreadable_entries_inside_pruned_subtrees_and_preserves_in_scope_errors()
     {
        use std::os::unix::fs::PermissionsExt;

        struct RestorePermissions(PathBuf);
        impl Drop for RestorePermissions {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write_file(root.join("target/in_scope.go"), "package target\n");
        write_file(root.join("target/blocked/inside.go"), "package blocked\n");
        let restricted = root.join("unrelated/restricted");
        write_file(restricted.join("secret.go"), "package secret\n");
        fs::set_permissions(&restricted, fs::Permissions::from_mode(0o000)).unwrap();
        let _restricted_guard = RestorePermissions(restricted.clone());

        if fs::read_dir(&restricted).is_ok() {
            // Skip permission assertions when running as a privileged user.
            return;
        }

        let mut full_cfg = load_config(root).unwrap();
        full_cfg.config.workspace.exclude.clear();
        assert!(
            discover_files(&full_cfg).is_err(),
            "unconstrained walk must surface unreadable directory errors"
        );

        // Narrowed workspace include prunes `unrelated` before entering `restricted`.
        let mut include_cfg = full_cfg.clone();
        include_cfg.config.workspace.include = vec!["target/**".to_string()];
        let (include_1, stats_1) =
            discover_files_scoped_with_jobs_and_stats(&include_cfg, None, 1).unwrap();
        let (include_4, _) =
            discover_files_scoped_with_jobs_and_stats(&include_cfg, None, 4).unwrap();
        assert_eq!(path_pairs(&include_1), path_pairs(&include_4));
        assert_eq!(
            relative_paths(&include_1),
            ["target/blocked/inside.go", "target/in_scope.go"]
        );
        assert!(stats_1.pruned_dirs >= 1);

        // Active rule scope also prunes `unrelated` before entering `restricted`.
        let scope = DiscoveryScope::from_patterns(vec!["target/**".to_string()]).unwrap();
        let (scoped_1, scoped_stats_1) =
            discover_files_scoped_with_jobs_and_stats(&full_cfg, Some(&scope), 1).unwrap();
        let (scoped_4, _) =
            discover_files_scoped_with_jobs_and_stats(&full_cfg, Some(&scope), 4).unwrap();
        assert_eq!(path_pairs(&scoped_1), path_pairs(&scoped_4));
        assert_eq!(path_pairs(&scoped_1), path_pairs(&include_1));
        assert!(scoped_stats_1.pruned_dirs >= 1);

        // An unreadable directory inside the active subtree still fails deterministically.
        let in_scope_blocked = root.join("target/blocked");
        fs::set_permissions(&in_scope_blocked, fs::Permissions::from_mode(0o000)).unwrap();
        let _blocked_guard = RestorePermissions(in_scope_blocked);
        let serial_err = discover_files_scoped_with_jobs(&full_cfg, Some(&scope), 1)
            .unwrap_err()
            .to_string();
        let parallel_err = discover_files_scoped_with_jobs(&full_cfg, Some(&scope), 4)
            .unwrap_err()
            .to_string();
        assert_eq!(parallel_err, serial_err);
    }

    #[test]
    fn analysis_kernel_rule_scope_pruning_matches_with_cache_on_and_off() {
        use crate::analysis_kernel::AnalysisKernel;
        use crate::analysis_plan::{AnalysisPlan, RulePlanInputs};
        use crate::core::{Capabilities, RuleKind, RuleMeta};
        use crate::diagnostics::Severity;
        use crate::snapshot_protocol::HostRuleEntry;
        use std::collections::BTreeSet;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write_file(
            root.join(".polint.toml"),
            r#"
[workspace]
include = ["**/*"]
exclude = []

[[rules.config]]
id = "local/scoped-rule"
severity = "warn"
files = ["target/**/*.ts"]

[[rules.config]]
id = "local/unscoped-rule"
severity = "warn"
"#,
        );
        write_file(root.join("target/in_scope.ts"), "export const ok = 1;\n");
        write_file(root.join("unrelated/out.ts"), "export const no = 2;\n");

        let loaded = load_config(root).unwrap();
        let make_plan = |entries: Vec<HostRuleEntry>| {
            let inputs = RulePlanInputs::collect_host_rules(&entries, None);
            let options = inputs.rule_options_from_config(&loaded);
            AnalysisPlan::from_inputs(&inputs, &options)
        };

        // Empty rules -> None.
        assert!(AnalysisKernel::rule_discovery_scope(&make_plan(Vec::new())).is_none());

        // Shallow rule with explicit `files` -> Some(DiscoveryScope).
        let scoped_entry = HostRuleEntry::Rule {
            meta: RuleMeta {
                id: "local/scoped-rule".to_string(),
                description: "Scoped syntax check.".to_string(),
                severity: Severity::Warn,
                kind: RuleKind::Check,
            },
            capabilities: Capabilities::new().syntax().string_literals(),
            fact_views: Vec::new(),
        };
        let scoped_plan = make_plan(vec![scoped_entry.clone()]);
        let scope = AnalysisKernel::rule_discovery_scope(&scoped_plan)
            .expect("shallow rule with explicit files should yield DiscoveryScope");
        assert_eq!(
            scope.pattern_set(),
            BTreeSet::from(["target/**/*.ts".to_string()])
        );

        // Any rule without `files` widens the union to None.
        let unscoped_entry = HostRuleEntry::Rule {
            meta: RuleMeta {
                id: "local/unscoped-rule".to_string(),
                description: "Unscoped syntax check.".to_string(),
                severity: Severity::Warn,
                kind: RuleKind::Check,
            },
            capabilities: Capabilities::new().syntax().string_literals(),
            fact_views: Vec::new(),
        };
        let mixed_plan = make_plan(vec![scoped_entry, unscoped_entry.clone()]);
        assert!(AnalysisKernel::rule_discovery_scope(&mixed_plan).is_none());
        let _ = &unscoped_entry;

        // Cross-file demand forces whole-repo discovery (None) even with explicit `files`.
        let cross_file_entry = HostRuleEntry::Rule {
            meta: RuleMeta {
                id: "local/scoped-rule".to_string(),
                description: "Cross-file check.".to_string(),
                severity: Severity::Warn,
                kind: RuleKind::Check,
            },
            capabilities: Capabilities::new().call_graph(),
            fact_views: Vec::new(),
        };
        let cross_file_plan = make_plan(vec![cross_file_entry]);
        assert!(AnalysisKernel::rule_discovery_scope(&cross_file_plan).is_none());

        // End-to-end kernel run with `parallel: true`: cache ON takes `rayon::join(load, open_cache)`
        // and cache OFF takes sequential `(load(), open_cache())`. Both must prune identically.
        #[cfg(feature = "lang-typescript")]
        {
            use crate::analysis_kernel::KernelInput;
            use crate::cache::Cache;

            #[cfg(unix)]
            struct RestorePermissions(PathBuf);
            #[cfg(unix)]
            impl Drop for RestorePermissions {
                fn drop(&mut self) {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
                }
            }

            let cache_dir = tempfile::tempdir().unwrap();
            let cache_on = Cache::new(cache_dir.path(), true);
            let cache_off = Cache::new(cache_dir.path(), false);

            #[cfg(unix)]
            let _restricted_guard = {
                use std::os::unix::fs::PermissionsExt;
                let restricted = root.join("unrelated/restricted");
                write_file(restricted.join("secret.ts"), "export const secret = 1;\n");
                fs::set_permissions(&restricted, fs::Permissions::from_mode(0o000)).unwrap();
                let guard = RestorePermissions(restricted.clone());
                if fs::read_dir(&restricted).is_err() {
                    // Without pruning (unscoped plan), kernel discovery must fail on `restricted`.
                    let unscoped_plan = make_plan(vec![unscoped_entry]);
                    let unscoped_err = AnalysisKernel::run_for_rule_check(KernelInput {
                        loaded: &loaded,
                        cache: &cache_on,
                        config_digest: "cfg",
                        rule_digest: "rules-unscoped",
                        plan: &unscoped_plan,
                        parallel: true,
                    });
                    assert!(
                        unscoped_err.is_err(),
                        "unscoped kernel run must surface unreadable directory error"
                    );
                }
                guard
            };

            let out_cached = AnalysisKernel::run_for_rule_check(KernelInput {
                loaded: &loaded,
                cache: &cache_on,
                config_digest: "cfg",
                rule_digest: "rules-scoped",
                plan: &scoped_plan,
                parallel: true,
            })
            .expect(
                "rule-scoped kernel run with cache enabled (rayon::join) must prune unrelated dir",
            );
            let out_no_cache = AnalysisKernel::run_for_rule_check(KernelInput {
                loaded: &loaded,
                cache: &cache_off,
                config_digest: "cfg",
                rule_digest: "rules-scoped",
                plan: &scoped_plan,
                parallel: true,
            })
            .expect("rule-scoped kernel run with --no-cache must prune unrelated dir");

            let cached_files = out_cached
                .db
                .files()
                .iter()
                .map(|file| (file.id, file.relative_path.as_str()))
                .collect::<Vec<_>>();
            let no_cache_files = out_no_cache
                .db
                .files()
                .iter()
                .map(|file| (file.id, file.relative_path.as_str()))
                .collect::<Vec<_>>();
            assert_eq!(cached_files, no_cache_files);
            assert_eq!(
                cached_files
                    .iter()
                    .map(|(_, path)| *path)
                    .collect::<Vec<_>>(),
                vec!["target/in_scope.ts"]
            );
        }
    }

    #[test]
    fn changed_only_loader_matches_full_discovery_intersection_across_ignore_and_scope_rules() {
        let outer = tempfile::tempdir().unwrap();
        write_file(outer.path().join(".gitignore"), "*.outer_ignored.ts\n");

        let repo = outer.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        write_file(
            repo.join(".polint.toml"),
            r#"
[workspace]
include = ["src/**"]
exclude = ["src/excluded/**", "**/*.gen.ts"]
"#,
        );
        write_file(
            repo.join(".gitignore"),
            "src/ignored_dir/\nsrc/whitelisted_dir/*\n!src/whitelisted_dir/keep.ts\nsrc/overridden.ts\n",
        );
        write_file(repo.join(".ignore"), "!src/overridden.ts\n");
        write_file(repo.join(".git/info/exclude"), "src/git_excluded.go\n");
        write_file(repo.join("src/nested/.gitignore"), "local_ignored.go\n");
        // Negation inside an ignored parent dir must NOT resurrect files.
        write_file(repo.join("src/ignored_dir/.gitignore"), "!resurrect.go\n");

        write_file(repo.join("src/a.go"), "package a\n");
        write_file(repo.join("src/empty.ts"), "");
        write_file(repo.join("src/renamed_new.go"), "package renamed\n");
        write_file(repo.join("src/overridden.ts"), "export const ok = 1;\n");
        write_file(
            repo.join("src/whitelisted_dir/keep.ts"),
            "export const k = 1;\n",
        );
        write_file(
            repo.join("src/whitelisted_dir/drop.ts"),
            "export const d = 1;\n",
        );
        write_file(repo.join("src/ignored_dir/resurrect.go"), "package nope\n");
        write_file(repo.join("src/nested/local_ignored.go"), "package nope\n");
        write_file(repo.join("src/nested/kept.go"), "package kept\n");
        write_file(repo.join("src/git_excluded.go"), "package nope\n");
        write_file(
            repo.join("src/parent.outer_ignored.ts"),
            "export const x = 1;\n",
        );
        write_file(repo.join("src/excluded/skip.go"), "package skip\n");
        write_file(repo.join("src/auto.gen.ts"), "export const g = 1;\n");
        write_file(repo.join("src/notes.md"), "# docs\n");
        write_file(repo.join("other/outside_include.go"), "package out\n");
        write_file(repo.join("src/unchanged.go"), "package unchanged\n");
        fs::create_dir_all(repo.join("src/dir_not_file.go")).unwrap();

        let outside = tempfile::tempdir().unwrap();
        write_file(outside.path().join("secret.go"), "package secret\n");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                outside.path().join("secret.go"),
                repo.join("src/symlink_escape.go"),
            )
            .unwrap();
            std::os::unix::fs::symlink(outside.path(), repo.join("src/symlink_dir")).unwrap();
            std::os::unix::fs::symlink(repo.join("src/a.go"), repo.join("src/in_repo_symlink.go"))
                .unwrap();
        }

        let changeset = ReviewChangeset {
            files: vec![
                crate::core::ChangedFile {
                    path: "src/renamed_new.go".to_string(),
                    status: ChangeStatus::Renamed,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/a.go".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(1, 1)],
                },
                // Duplicate path should be read once.
                crate::core::ChangedFile {
                    path: "src/a.go".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/empty.ts".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![],
                },
                crate::core::ChangedFile {
                    path: "src/overridden.ts".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/whitelisted_dir/keep.ts".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/whitelisted_dir/drop.ts".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/ignored_dir/resurrect.go".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/nested/local_ignored.go".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/nested/kept.go".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/git_excluded.go".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/parent.outer_ignored.ts".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/excluded/skip.go".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/auto.gen.ts".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/notes.md".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "other/outside_include.go".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/deleted.go".to_string(),
                    status: ChangeStatus::Deleted,
                    new_line_ranges: vec![],
                },
                crate::core::ChangedFile {
                    path: "src/absent_in_worktree.go".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/dir_not_file.go".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/symlink_escape.go".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/symlink_dir/secret.go".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/in_repo_symlink.go".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/A.go".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "../outside.go".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "/etc/passwd.go".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
            ],
        };

        let config = load_config(&repo).unwrap();
        let (full_db, full_diags) = load_analysis_files_scoped(&config, None).unwrap();
        assert!(full_diags.is_empty());

        let non_deleted_changed: BTreeSet<&str> = changeset
            .files
            .iter()
            .filter(|entry| entry.status != ChangeStatus::Deleted)
            .map(|entry| entry.path.as_str())
            .collect();
        let expected: Vec<(String, String, String)> = full_db
            .files()
            .iter()
            .filter(|file| non_deleted_changed.contains(file.relative_path.as_str()))
            .map(|file| {
                (
                    file.relative_path.clone(),
                    file.source.to_string(),
                    file.content_hash.clone(),
                )
            })
            .collect();

        for jobs in [1usize, 4] {
            let ChangedOnlyLoadResult::Loaded {
                db,
                diagnostics,
                stats,
            } = load_changed_analysis_files_with_jobs(&config, &changeset, None, true, jobs)
                .unwrap()
            else {
                panic!("expected changed-only load without fallback");
            };
            assert!(diagnostics.is_empty());
            assert_eq!(stats.source_reads, expected.len());
            let actual: Vec<(String, String, String)> = db
                .files()
                .iter()
                .map(|file| {
                    (
                        file.relative_path.clone(),
                        file.source.to_string(),
                        file.content_hash.clone(),
                    )
                })
                .collect();
            assert_eq!(actual, expected);
            assert_eq!(
                actual
                    .iter()
                    .map(|(path, _, _)| path.as_str())
                    .collect::<Vec<_>>(),
                vec![
                    "src/a.go",
                    "src/empty.ts",
                    "src/nested/kept.go",
                    "src/overridden.ts",
                    "src/renamed_new.go",
                    "src/whitelisted_dir/keep.ts",
                ]
            );
        }

        // Git worktree parity: `.git` is a regular file pointing to a common
        // git dir whose `info/exclude` ignores `*.go`. Because full discovery
        // runs `WalkBuilder` with `.require_git(false)`, it ignores the `.git`
        // file pointer and keeps `src/tracked.go`; changed-only must match
        // identically without falling back.
        let wt_outer = tempfile::tempdir().unwrap();
        let common_git = wt_outer.path().join("common.git");
        let worktree_git_dir = common_git.join("worktrees/wt");
        let worktree_root = wt_outer.path().join("wt");
        write_file(common_git.join("info/exclude"), "*.go\n");
        write_file(worktree_git_dir.join("commondir"), "../..\n");
        write_file(
            worktree_root.join(".git"),
            &format!("gitdir: {}\n", worktree_git_dir.display()),
        );
        write_file(worktree_root.join("src/tracked.go"), "package wt\n");

        let wt_config = load_config(&worktree_root).unwrap();
        let (wt_full_db, wt_full_diags) = load_analysis_files_scoped(&wt_config, None).unwrap();
        assert!(wt_full_diags.is_empty());
        assert_eq!(
            wt_full_db
                .files()
                .iter()
                .map(|file| file.relative_path.as_str())
                .collect::<Vec<_>>(),
            vec!["src/tracked.go"]
        );

        let wt_cs = ReviewChangeset {
            files: vec![
                crate::core::ChangedFile {
                    path: "src/tracked.go".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/TRACKED.go".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(1, 1)],
                },
            ],
        };
        let ChangedOnlyLoadResult::Loaded {
            db: wt_changed_db,
            diagnostics: wt_changed_diags,
            stats: wt_stats,
        } = load_changed_analysis_files_with_jobs(&wt_config, &wt_cs, None, true, 2).unwrap()
        else {
            panic!("git worktree changed-only load must not fall back");
        };
        assert!(wt_changed_diags.is_empty());
        assert_eq!(wt_stats.source_reads, 1);
        assert_eq!(
            wt_changed_db
                .files()
                .iter()
                .map(|file| file.relative_path.as_str())
                .collect::<Vec<_>>(),
            vec!["src/tracked.go"]
        );
    }

    #[test]
    fn changed_only_loader_handles_empty_diff_oversized_invalid_utf8_and_ambiguous_ignore() {
        let temp = tempfile::tempdir().unwrap();
        write_file(temp.path().join("src/ok.go"), "package ok\n");
        let config = load_config(temp.path()).unwrap();

        // Empty diff performs zero source reads.
        let empty_cs = ReviewChangeset::default();
        let ChangedOnlyLoadResult::Loaded {
            db,
            diagnostics,
            stats,
        } = load_changed_analysis_files_with_jobs(&config, &empty_cs, None, true, 2).unwrap()
        else {
            panic!("empty diff should not fall back");
        };
        assert!(db.files().is_empty());
        assert!(diagnostics.is_empty());
        assert_eq!(stats, ChangedOnlyLoadStats::default());

        // Oversized changed file emits the same polint/capability diagnostic and is skipped.
        let huge = temp.path().join("src/huge.go");
        {
            let file = fs::File::create(&huge).unwrap();
            file.set_len(SOURCE_FILE_MAX_BYTES + 1).unwrap();
        }
        let huge_cs = ReviewChangeset {
            files: vec![
                crate::core::ChangedFile {
                    path: "src/huge.go".to_string(),
                    status: ChangeStatus::Added,
                    new_line_ranges: vec![(1, 1)],
                },
                crate::core::ChangedFile {
                    path: "src/ok.go".to_string(),
                    status: ChangeStatus::Modified,
                    new_line_ranges: vec![(1, 1)],
                },
            ],
        };
        let ChangedOnlyLoadResult::Loaded {
            db, diagnostics, ..
        } = load_changed_analysis_files_with_jobs(&config, &huge_cs, None, true, 2).unwrap()
        else {
            panic!("oversized changed file should load with diagnostic");
        };
        assert_eq!(db.files().len(), 1);
        assert_eq!(db.files()[0].relative_path, "src/ok.go");
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].rule_id, "polint/capability");
        assert_eq!(diagnostics[0].file, "src/huge.go");

        // Invalid UTF-8 file errors identically to full discovery.
        fs::write(temp.path().join("src/bad_utf8.go"), [0xffu8, 0xfeu8]).unwrap();
        let bad_utf8_cs = ReviewChangeset {
            files: vec![crate::core::ChangedFile {
                path: "src/bad_utf8.go".to_string(),
                status: ChangeStatus::Added,
                new_line_ranges: vec![(1, 1)],
            }],
        };
        assert!(
            load_changed_analysis_files_with_jobs(&config, &bad_utf8_cs, None, true, 1).is_err()
        );

        // Malformed `.gitignore` triggers fallback to full discovery.
        write_file(temp.path().join(".gitignore"), "{unclosed\n");
        let ok_cs = ReviewChangeset {
            files: vec![crate::core::ChangedFile {
                path: "src/ok.go".to_string(),
                status: ChangeStatus::Modified,
                new_line_ranges: vec![(1, 1)],
            }],
        };
        assert!(matches!(
            load_changed_analysis_files_with_jobs(&config, &ok_cs, None, true, 1).unwrap(),
            ChangedOnlyLoadResult::FallbackToFullDiscovery
        ));

        // Symlinked in-repo `.gitignore` also triggers fallback to full discovery.
        #[cfg(unix)]
        {
            fs::remove_file(temp.path().join(".gitignore")).unwrap();
            let external = tempfile::tempdir().unwrap();
            let external_gi = external.path().join("ext.gitignore");
            write_file(&external_gi, "*.go\n");
            std::os::unix::fs::symlink(&external_gi, temp.path().join(".gitignore")).unwrap();
            assert!(matches!(
                load_changed_analysis_files_with_jobs(&config, &ok_cs, None, true, 1).unwrap(),
                ChangedOnlyLoadResult::FallbackToFullDiscovery
            ));
        }
    }
}
