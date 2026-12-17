use crate::config::LoadedConfig;
use crate::core::{AnalysisDb, Language};
use crate::diagnostics::{Diagnostic, TextRange, fingerprint};
use crate::path_context::PathContextIndex;
use crate::repo_fs::{self, RepoFileReadError};
use anyhow::{Result, anyhow};
use globset::GlobSet;
use ignore::{
    DirEntry, Error as IgnoreError, ParallelVisitor, ParallelVisitorBuilder, WalkBuilder, WalkState,
};
use rayon::prelude::*;
use std::borrow::Cow;
use std::path::{Path, PathBuf};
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

#[cfg(test)]
pub(crate) fn discover_files(config: &LoadedConfig) -> Result<Vec<DiscoveredFile>> {
    discover_files_scoped(config, None)
}

/// Discover files, optionally narrowed to an extra `scope` glob set.
///
/// `scope` is applied on top of the workspace include/exclude. The kernel passes
/// the union of enabled rules' file scopes when no whole-repo capability is
/// requested, so a syntactic rule set never loads (or parses) files that no rule
/// could ever match. When `scope` is `None` the behavior is identical to the
/// plain workspace discovery.
pub(crate) fn discover_files_scoped(
    config: &LoadedConfig,
    scope: Option<&GlobSet>,
) -> Result<Vec<DiscoveredFile>> {
    discover_files_scoped_with_jobs(config, scope, crate::jobs::resolved_job_count())
}

fn discover_files_scoped_with_jobs(
    config: &LoadedConfig,
    scope: Option<&GlobSet>,
    jobs: usize,
) -> Result<Vec<DiscoveredFile>> {
    let include = config.include_set()?;
    let exclude = config.exclude_set()?;

    // A repo's tree is the first thing every run touches, and on a large
    // checkout the directory walk dominates the time before any analysis
    // starts. Walking it in parallel is pure wall-clock: the traversal order
    // it gives up is already discarded by the sort below, so the discovered
    // set — and everything downstream of it — is unchanged. The thread count
    // is the resolved job budget, so the walk stays inside the same CPU cap
    // as every other parallel stage. Each worker accumulates surviving files
    // in its own buffer and hands the buffer off once on exit, avoiding
    // per-file lock contention across workers.
    let walker = WalkBuilder::new(&config.root)
        .hidden(false)
        .ignore(config.respect_gitignore)
        .git_ignore(config.respect_gitignore)
        .git_exclude(config.respect_gitignore)
        .require_git(false)
        .parents(config.respect_gitignore)
        .threads(jobs.max(1))
        .build_parallel();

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
    Ok(files)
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

/// Load files narrowed to an extra `scope` glob set (see [`discover_files_scoped`]).
///
/// Oversized sources are omitted from the DB and reported as `polint/capability`
/// diagnostics instead of being read into memory.
pub(crate) fn load_analysis_files_scoped(
    config: &LoadedConfig,
    scope: Option<&GlobSet>,
) -> Result<(AnalysisDb, Vec<Diagnostic>)> {
    load_analysis_files_scoped_with_deferred_metadata(config, scope, false)
}

/// Load files narrowed to an extra `scope` glob set, optionally deferring
/// `SourceFile` metadata before pushing files into the database.
pub(crate) fn load_analysis_files_scoped_with_deferred_metadata(
    config: &LoadedConfig,
    scope: Option<&GlobSet>,
    defer_metadata: bool,
) -> Result<(AnalysisDb, Vec<Diagnostic>)> {
    let (db, _, diagnostics) =
        load_analysis_files_with_timings_scoped(config, scope, defer_metadata)?;
    Ok((db, diagnostics))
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
    scope: Option<&GlobSet>,
    defer_metadata: bool,
) -> Result<(AnalysisDb, LoadSourcesTimings, Vec<Diagnostic>)> {
    let mut timings = LoadSourcesTimings::default();

    let t0 = Instant::now();
    let discovered = discover_files_scoped(config, scope)?;
    timings.discover = t0.elapsed();

    let t1 = Instant::now();
    let outcomes = discovered
        .into_par_iter()
        .map(read_discovered_source)
        .collect::<Result<Vec<_>>>()?;
    timings.read_parallel = t1.elapsed();

    let t2 = Instant::now();
    let mut db = AnalysisDb::new();
    if defer_metadata {
        db.defer_syntax_fact_metadata();
    }
    db.reserve_files(outcomes.len());
    let mut diagnostics = Vec::new();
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
    timings.fingerprint_and_push = t2.elapsed();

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
        let scope = crate::config::build_glob_set(&[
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
}
