//! Entry-driven TS/JS file selection over the module resolver.
//!
//! Starting from explicit application files or public package-entry requests,
//! walks reachable modules deterministically using [`DiskResolver`] and
//! [`crate::ts::visit_ts_module_requests`]. Keeps TS/JS sources separate from
//! JSON/data resolution inputs, enforces root and symlink containment, and
//! partitions selected files by package install owner via [`install_of`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use globset::GlobSet;
use oxc_allocator::Allocator;
use sha2::{Digest as _, Sha256};

use crate::analysis_api::ImportSyntax;
use crate::analysis_neutral::package_graph::{install_of, is_loose_node_modules_file};
use crate::internal_core::Language;
use crate::ts::DYNAMIC_IMPORT_SPECIFIER;
use crate::ts::constraints::platform;
use crate::ts::module_graph::{
    DiskResolution, DiskResolver, TsLoaderProfile, TsResolverConfig, package_and_subpath,
};
use crate::ts::parse::parse_ts_source;
use crate::ts::repo_fs::{TOPOLOGY_MANIFEST_MAX_BYTES, normalize_path};
use crate::ts::visit_ts_module_requests;

/// Entry-driven TS/JS selection and loader configuration parsed from
/// `[languages.ts]`.
///
/// When no entry or loader keys are configured, selection stays inactive and
/// `AnalysisKernel` uses ordinary repository discovery with
/// [`TsResolverConfig::Conservative`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TsSelectionConfig {
    pub(crate) package_graphs: bool,
    /// The packages whose code is analysed, with what they need. Without a list, all
    /// that are reachable.
    pub(crate) packages: Option<BTreeSet<String>>,
    pub(crate) seeds: Vec<SelectionRoot>,
    pub(crate) resolver: TsResolverConfig,
}

impl TsSelectionConfig {
    pub(crate) fn is_entry_driven(&self) -> bool {
        !self.seeds.is_empty()
    }

    /// Parses optional `[languages.ts]` selection settings:
    /// - `package_graphs = true | false | ["package", ...]` (default `false`)
    /// - `entries = ["src/main.ts", ...]` -> [`SelectionRoot::File`]
    /// - `package_entries = [".", "require:.", "./sub", ...]` -> [`SelectionRoot::PackageEntry`]
    /// - `loader = "conservative" | "node" | "without_node"`
    /// - `conditions = ["node", "default"]` (mutually exclusive with `loader`)
    pub(crate) fn from_settings(settings: &BTreeMap<String, toml::Value>) -> Result<Self> {
        let packages = match settings.get("package_graphs") {
            Some(value) if value.is_array() => Some(parse_package_names(value)?),
            _ => None,
        };
        let package_graphs = match (&packages, settings.get("package_graphs")) {
            (Some(names), _) => !names.is_empty(),
            (None, None) => false,
            (None, Some(value)) => value.as_bool().ok_or_else(|| {
                anyhow::anyhow!(
                    "`[languages.ts] package_graphs` must be `true`, `false` or a list of package names."
                )
            })?,
        };
        let mut seeds = Vec::new();
        if let Some(value) = settings.get("entries") {
            let items = parse_non_empty_string_list(value, "entries")?;
            for entry in items {
                seeds.push(SelectionRoot::File(entry));
            }
        }
        if let Some(value) = settings.get("package_entries") {
            let items = parse_non_empty_string_list(value, "package_entries")?;
            for entry in items {
                seeds.push(parse_package_entry_seed(&entry)?);
            }
        }
        let loader = settings.get("loader");
        let conditions = settings.get("conditions");
        if loader.is_some() && conditions.is_some() {
            bail!(
                "`[languages.ts] loader` and `[languages.ts] conditions` cannot both be set; choose one."
            );
        }
        let resolver = if let Some(value) = loader {
            let name = value
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("`[languages.ts] loader` must be a string."))?;
            match name {
                "conservative" => TsResolverConfig::Conservative,
                "node" => TsResolverConfig::Configured(TsLoaderProfile::node()),
                "without_node" => TsResolverConfig::Configured(TsLoaderProfile::without_node()),
                other => bail!(
                    "`[languages.ts] loader` must be one of `conservative`, `node`, or `without_node`; got `{other}`."
                ),
            }
        } else if let Some(value) = conditions {
            let items = parse_non_empty_string_list(value, "conditions")?;
            let refs = items.iter().map(String::as_str).collect::<Vec<_>>();
            TsResolverConfig::Configured(TsLoaderProfile::with_conditions(&refs))
        } else {
            TsResolverConfig::Conservative
        };
        Ok(Self {
            package_graphs,
            packages,
            seeds,
            resolver,
        })
    }
}

fn parse_non_empty_string_list(value: &toml::Value, key: &str) -> Result<Vec<String>> {
    let Some(array) = value.as_array() else {
        bail!("`[languages.ts] {key}` must be an array of strings.");
    };
    let mut out = Vec::with_capacity(array.len());
    for item in array {
        let Some(text) = item.as_str() else {
            bail!("`[languages.ts] {key}` must be an array of strings.");
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            bail!("`[languages.ts] {key}` entries must be non-empty strings.");
        }
        out.push(trimmed.to_string());
    }
    Ok(out)
}

fn parse_package_names(value: &toml::Value) -> Result<BTreeSet<String>> {
    let names = parse_non_empty_string_list(value, "package_graphs")?;
    for name in &names {
        match package_and_subpath(name) {
            Some((package, _))
                if package == name
                    && !name.starts_with('.')
                    && !name.contains('*')
                    && name.starts_with('@') == name.contains('/') => {}
            Some((package, _)) if package != name && !name.starts_with('.') => bail!(
                "`[languages.ts] package_graphs` takes the names of packages: write `{package}` for `{name}`."
            ),
            _ => bail!(
                "`[languages.ts] package_graphs` takes the names of packages, and `{name}` is not one."
            ),
        }
    }
    Ok(names.into_iter().collect())
}

fn parse_package_entry_seed(raw: &str) -> Result<SelectionRoot> {
    let (syntax, spec) = if let Some(rest) = raw.strip_prefix("import:") {
        (ImportSyntax::Import, rest.trim())
    } else if let Some(rest) = raw.strip_prefix("require:") {
        (ImportSyntax::Require, rest.trim())
    } else {
        (ImportSyntax::Import, raw.trim())
    };
    if spec.is_empty() {
        bail!("`[languages.ts] package_entries` item `{raw}` has an empty subpath.");
    }
    let subpath = if spec == "." {
        None
    } else {
        Some(spec.to_string())
    };
    Ok(SelectionRoot::PackageEntry { subpath, syntax })
}

/// A starting point for entry-driven file selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SelectionRoot {
    /// An explicit application file path relative to the tree root.
    File(String),
    /// A public entry of the root package (`subpath: None` selects `"."`),
    /// resolved in the given syntax mode (`Import` / `DynamicImport` -> import
    /// mode, `Require` -> require mode), respecting `exports` before `main`.
    PackageEntry {
        subpath: Option<String>,
        syntax: ImportSyntax,
    },
}

/// Why a request or file encountered during selection could not be followed
/// as a single TS/JS source inside the tree root.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SelectionOpenReason {
    Builtin(String),
    DynamicExpression,
    Unresolved,
    UnsupportedFile(String),
    OutsideRoot,
    WorkspaceExcluded(String),
    /// A file of a package that is not named, and that no named one brings.
    PackageNotNamed(String),
    LooseNodeModulesFile(String),
    Refused(String),
    ResolverError(String),
    PartialParse,
    TooLarge,
}

/// Optional workspace and package-graph filtering rules applied during entry
/// selection so excluded or packageless files are rejected before opening or
/// descending into their imports.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SelectionOptions<'a> {
    pub(crate) workspace_excludes: Option<&'a GlobSet>,
    pub(crate) packages: Option<NamedPackages<'a>>,
    pub(crate) implicit_app_include: Option<&'a GlobSet>,
    pub(crate) implicit_app_scope: Option<&'a GlobSet>,
    pub(crate) implicit_app_allowed_files: Option<&'a BTreeSet<String>>,
    pub(crate) omit_loose_node_modules: bool,
    pub(crate) collect_fingerprints: bool,
}

/// The packages whose code the configuration asks for.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NamedPackages<'a> {
    pub(crate) names: &'a BTreeSet<String>,
    /// The patterns of `[workspace] exclude` that count for files of packages.
    pub(crate) excludes: Option<&'a GlobSet>,
    /// Where the packages are installed that could not be analyzed, with the reason.
    pub(crate) left_out: &'a BTreeMap<String, String>,
}

impl NamedPackages<'_> {
    /// Whether an import written in a file leads into the package installed at a place.
    /// A named package brings those it needs, but for the ones polint has a model of. A
    /// package can be installed under another name than its folder has.
    fn enters(&self, importer: &str, specifier: &str, install: &str) -> bool {
        let name = package_of_install(install);
        let needed = install_of(importer).0 != "." && !platform::describes_package(name);
        let written = package_and_subpath(specifier).map_or(name, |(written, _)| written);
        let named = self.names.contains(name) || self.names.contains(written);
        !self.left_out.contains_key(install) && (needed || named)
    }
}

impl SelectionOptions<'_> {
    /// Whether an exclude pattern matches a path of a file. The patterns of an app are
    /// about its own folders, so one like `**/dist/**` leaves out nothing of a package
    /// that is named.
    fn excludes(&self, file: &str, path: &str) -> bool {
        let patterns = match self.packages {
            Some(packages) if install_of(file).0 != "." => packages.excludes,
            _ => self.workspace_excludes,
        };
        patterns.is_some_and(|set| crate::fs::glob_matches_relative_path(set, path))
    }
}

/// Whether some file of the package a file is of was read.
fn holds_install(files: &BTreeSet<String>, file: &str) -> bool {
    let folder = format!("{}/", install_of(file).0);
    let first = files.range(folder.clone()..).next();
    first.is_some_and(|first| first.starts_with(&folder))
}

/// The named packages of which no file was read, with the reason.
fn unread_packages(
    named: Option<NamedPackages<'_>>,
    packages: &[SelectedPackage],
    requests: &BTreeMap<(String, String, ImportSyntax), SelectedRequestTarget>,
    issues: &[SelectionIssue],
) -> Vec<(String, String)> {
    let read: BTreeSet<&str> = packages
        .iter()
        .filter(|package| !package.source_files.is_empty())
        .map(|package| package_of_install(&package.name))
        .collect();
    let Some(named) = named else {
        return Vec::new();
    };
    let left_out = named.left_out.keys();
    let left_out: BTreeSet<&str> = left_out
        .map(|install| package_of_install(install))
        .collect();
    let names = named.names.iter().map(String::as_str);
    let unread = names.filter(|name| !read.contains(name) && !left_out.contains(name));
    unread
        .filter_map(|name| {
            let of_package = |specifier: &str| {
                package_and_subpath(specifier).is_some_and(|(package, _)| package == name)
            };
            let mut imports = requests.iter().filter(|((_, it, _), _)| of_package(it));
            // One that leads to a file was read under another name.
            let leads = |target: &SelectedRequestTarget| match target {
                SelectedRequestTarget::File(_) => true,
                SelectedRequestTarget::Alternatives(files) => !files.is_empty(),
                SelectedRequestTarget::Open(_) => false,
            };
            if imports.clone().any(|(_, target)| leads(target)) {
                return None;
            }
            let Some(((importer, ..), _)) = imports.next() else {
                return Some((name.to_string(), "no analyzed file imports it".to_string()));
            };
            let issue = issues.iter().find(|issue| of_package(&issue.specifier));
            let why = match issue.map(|issue| &issue.reason) {
                Some(SelectionOpenReason::OutsideRoot) => {
                    "it is installed outside of the repository".to_string()
                }
                Some(SelectionOpenReason::Unresolved) => {
                    "it is not installed, or has no entry for this loader".to_string()
                }
                Some(SelectionOpenReason::WorkspaceExcluded(_)) => {
                    "an exclude pattern leaves it out".to_string()
                }
                Some(SelectionOpenReason::UnsupportedFile(file)) => {
                    format!("`{file}` is not a file polint reads")
                }
                _ => "no file of it could be read".to_string(),
            };
            Some((
                name.to_string(),
                format!("`{importer}` imports it, but {why}"),
            ))
        })
        .collect()
}

/// The name of the package installed at a place.
pub(crate) fn package_of_install(install: &str) -> &str {
    install.rsplit("node_modules/").next().unwrap_or(install)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AcceptOutcome {
    Accepted(String),
    Excluded,
    Rejected,
}

/// One open or diagnostic item recorded during entry-driven selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SelectionIssue {
    pub(crate) importer: String,
    pub(crate) specifier: String,
    pub(crate) syntax: ImportSyntax,
    pub(crate) reason: SelectionOpenReason,
}

/// Resolved target of a single `(importer, specifier, syntax)` request from
/// selection, with paths normalized relative to the tree root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SelectedRequestTarget {
    File(String),
    Alternatives(Vec<String>),
    Open(SelectionOpenReason),
}

/// Files selected for one package install inside the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SelectedPackage {
    /// Package install key (`"."` for the tree root, `"node_modules/a"`, etc.).
    pub(crate) name: String,
    /// Normalized root directory of this package install on disk.
    pub(crate) root: PathBuf,
    /// Sorted TS/JS source paths relative to `self.root`.
    pub(crate) source_files: Vec<String>,
    /// Sorted JSON data files reached inside this package, relative to `self.root`.
    pub(crate) data_files: Vec<String>,
}

/// Result of walking reachable TS/JS modules from one or more [`SelectionRoot`]s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SelectionOutput {
    /// Normalized tree root directory.
    pub(crate) root: PathBuf,
    /// Resolver configuration used for the walk.
    pub(crate) resolver_config: TsResolverConfig,
    /// Sorted TS/JS source paths relative to `self.root` (whole-program union).
    pub(crate) whole_source_files: Vec<String>,
    /// Sorted JSON data files reached relative to `self.root`.
    pub(crate) whole_data_files: Vec<String>,
    /// Selected files partitioned by install owner (`install_of`), sorted by name.
    pub(crate) packages: Vec<SelectedPackage>,
    /// Pre-resolved request targets keyed by `(importer_rel, specifier, syntax)`.
    pub(crate) resolved_requests: BTreeMap<(String, String, ImportSyntax), SelectedRequestTarget>,
    /// Split requests encountered during selection.
    pub(crate) split_requests: Vec<(String, String, ImportSyntax, Vec<String>)>,
    /// Open, unresolved, builtin, unsupported, refused, or partially-parsed inputs.
    pub(crate) issues: Vec<SelectionIssue>,
    /// Sorted deduplicated repo-relative paths omitted by `[workspace] exclude`
    /// during the walk.
    pub(crate) excluded_files: Vec<String>,
    /// The named packages of which no file was read, with the reason.
    pub(crate) unread_packages: Vec<(String, String)>,
    /// Where packages are installed that have a file which cannot be read, with the reason.
    pub(crate) unreadable_packages: BTreeMap<String, String>,
    /// Lowercase SHA-256 hex digest of every accepted TS/JS source file read
    /// during selection, keyed by root-relative path.
    pub(crate) source_sha256: BTreeMap<String, String>,
    /// Lowercase SHA-256 hex digest of every accepted JSON data file read during
    /// selection, keyed by root-relative path.
    pub(crate) data_sha256: BTreeMap<String, String>,
    /// Total bytes of TS/JS source files read during selection.
    pub(crate) bytes_read: u64,
}

/// Selects reachable TS/JS files starting from `seeds` inside `root` under
/// `config`.
pub(crate) fn select_from_entries(
    root: &Path,
    seeds: &[SelectionRoot],
    config: &TsResolverConfig,
) -> Result<SelectionOutput> {
    select_from_entries_with_options(root, seeds, config, &SelectionOptions::default())
}

/// Selects reachable TS/JS files starting from `seeds` inside `root` under
/// `config` while enforcing workspace exclusions, implicit-root app bounds, and
/// optional packageless `node_modules` omission during the walk itself.
pub(crate) fn select_from_entries_with_options(
    root: &Path,
    seeds: &[SelectionRoot],
    config: &TsResolverConfig,
    options: &SelectionOptions<'_>,
) -> Result<SelectionOutput> {
    if seeds.is_empty() {
        bail!("entry selection requires at least one seed");
    }
    let norm_root = normalize_path(root)
        .with_context(|| format!("failed to normalize selection root {}", root.display()))?;
    let canonical_root = std::fs::canonicalize(&norm_root)
        .with_context(|| format!("failed to canonicalize selection root {}", root.display()))?;
    let resolver = DiskResolver::with_config(config);

    let mut visited_sources = BTreeSet::<String>::new();
    let mut data_files = BTreeSet::<String>::new();
    let mut failed_data_files = BTreeSet::<String>::new();
    let mut excluded_files = BTreeSet::<String>::new();
    let mut source_sha256 = BTreeMap::<String, String>::new();
    let mut data_sha256 = BTreeMap::<String, String>::new();
    let mut queue = VecDeque::<String>::new();
    let mut resolved_requests =
        BTreeMap::<(String, String, ImportSyntax), SelectedRequestTarget>::new();
    let mut split_requests = Vec::<(String, String, ImportSyntax, Vec<String>)>::new();
    let mut issues = Vec::<SelectionIssue>::new();
    let mut bytes_read = 0_u64;
    let mut unreadable = BTreeMap::<String, String>::new();

    // Enqueue initial seeds.
    for seed in seeds {
        match seed {
            SelectionRoot::File(rel) => {
                let cleaned = normalize_seed_relative(rel)?;
                let abs = normalize_path(&norm_root.join(&cleaned))
                    .ok_or_else(|| anyhow::anyhow!("invalid selection seed path `{rel}`"))?;
                if !abs.starts_with(&norm_root) {
                    bail!("selection seed `{rel}` escapes root");
                }
                let Some(rel_path) = relative_string(&norm_root, &abs) else {
                    bail!("selection seed `{rel}` is not relative to root");
                };
                if options.excludes(&rel_path, &rel_path) {
                    excluded_files.insert(rel_path);
                    continue;
                }
                let canonical = std::fs::canonicalize(&abs).with_context(|| {
                    format!(
                        "selection seed `{cleaned}` does not exist under {}",
                        norm_root.display()
                    )
                })?;
                if !canonical.starts_with(&canonical_root) {
                    bail!("selection seed `{cleaned}` escapes root through symlink");
                }
                if !canonical.is_file() {
                    bail!("selection seed `{cleaned}` is not a regular file");
                }
                if let Some(canonical_rel) = relative_string(&canonical_root, &canonical)
                    && options.excludes(&rel_path, &canonical_rel)
                {
                    excluded_files.insert(rel_path);
                    continue;
                }
                if !Language::from_path(&abs).is_ts_family() {
                    bail!("selection seed `{rel_path}` is not a TS/JS source file");
                }
                if options.omit_loose_node_modules && is_loose_node_modules_file(&rel_path) {
                    issues.push(SelectionIssue {
                        importer: rel_path.clone(),
                        specifier: String::new(),
                        syntax: ImportSyntax::Import,
                        reason: SelectionOpenReason::LooseNodeModulesFile(rel_path),
                    });
                    continue;
                }
                if visited_sources.insert(rel_path.clone()) {
                    queue.push_back(rel_path);
                }
            }
            SelectionRoot::PackageEntry { subpath, syntax } => {
                let resolution =
                    resolve_package_entry(&norm_root, subpath.as_deref(), *syntax, &resolver)?;
                let spec_label = subpath.as_deref().unwrap_or(".").to_string();
                match resolution {
                    DiskResolution::File(path) => match accept_target(
                        &norm_root,
                        &canonical_root,
                        &path,
                        "package.json",
                        &spec_label,
                        *syntax,
                        options,
                        &mut visited_sources,
                        &mut data_files,
                        &mut failed_data_files,
                        &mut data_sha256,
                        &mut excluded_files,
                        &mut queue,
                        &mut issues,
                    ) {
                        AcceptOutcome::Accepted(rel_path) => {
                            if !Language::from_path(&norm_root.join(&rel_path)).is_ts_family() {
                                bail!(
                                    "package entry `{spec_label}` resolved to non-TS/JS `{rel_path}`"
                                );
                            }
                        }
                        AcceptOutcome::Excluded => continue,
                        AcceptOutcome::Rejected => {
                            bail!(
                                "package entry `{spec_label}` resolved to an unusable target {}",
                                path.display()
                            );
                        }
                    },
                    DiskResolution::Alternatives { paths, refusal } => {
                        if let Some(detail) = refusal {
                            issues.push(SelectionIssue {
                                importer: "package.json".to_string(),
                                specifier: spec_label.clone(),
                                syntax: *syntax,
                                reason: SelectionOpenReason::Refused(detail),
                            });
                        }
                        let mut saw_excluded = false;
                        let mut accepted = Vec::new();
                        for path in paths {
                            match accept_target(
                                &norm_root,
                                &canonical_root,
                                &path,
                                "package.json",
                                &spec_label,
                                *syntax,
                                options,
                                &mut visited_sources,
                                &mut data_files,
                                &mut failed_data_files,
                                &mut data_sha256,
                                &mut excluded_files,
                                &mut queue,
                                &mut issues,
                            ) {
                                AcceptOutcome::Accepted(rel_path) => accepted.push(rel_path),
                                AcceptOutcome::Excluded => saw_excluded = true,
                                AcceptOutcome::Rejected => {}
                            }
                        }
                        if accepted.is_empty() {
                            if saw_excluded {
                                continue;
                            }
                            bail!("package entry `{spec_label}` resolved to no usable target");
                        }
                        split_requests.push((
                            "package.json".to_string(),
                            spec_label,
                            *syntax,
                            accepted,
                        ));
                    }
                    DiskResolution::Builtin(name) => {
                        bail!("package entry `{spec_label}` resolved to builtin `{name}`");
                    }
                    DiskResolution::NotFound => {
                        bail!(
                            "package entry `{spec_label}` not found in {}",
                            norm_root.display()
                        );
                    }
                    DiskResolution::Refused(detail) => {
                        bail!("package entry `{spec_label}` refused: {detail}");
                    }
                    DiskResolution::Error(detail) => {
                        bail!("package entry `{spec_label}` failed to resolve: {detail}");
                    }
                }
            }
        }
    }

    // BFS walk over reachable TS/JS files.
    loop {
        let Some(importer_rel) = queue.pop_front() else {
            // An import of a package that a named one brought leads there from every
            // file, also from one read before it was brought.
            let brought = |issue: &mut SelectionIssue| match &issue.reason {
                SelectionOpenReason::PackageNotNamed(file) => holds_install(&visited_sources, file),
                _ => false,
            };
            let imports: Vec<SelectionIssue> = issues.extract_if(.., brought).collect();
            for import in imports {
                let SelectionOpenReason::PackageNotNamed(file) = &import.reason else {
                    continue;
                };
                let accepted = accept_target(
                    &norm_root,
                    &canonical_root,
                    &norm_root.join(file),
                    &import.importer,
                    &import.specifier,
                    import.syntax,
                    options,
                    &mut visited_sources,
                    &mut data_files,
                    &mut failed_data_files,
                    &mut data_sha256,
                    &mut excluded_files,
                    &mut queue,
                    &mut issues,
                );
                if let AcceptOutcome::Accepted(target) = accepted {
                    let key = (import.importer, import.specifier, import.syntax);
                    match resolved_requests.get_mut(&key) {
                        Some(SelectedRequestTarget::Alternatives(files)) => {
                            files.push(target);
                            files.sort();
                            files.dedup();
                        }
                        _ => {
                            resolved_requests.insert(key, SelectedRequestTarget::File(target));
                        }
                    }
                }
            }
            if queue.is_empty() {
                break;
            }
            continue;
        };
        if options.excludes(&importer_rel, &importer_rel) {
            visited_sources.remove(&importer_rel);
            excluded_files.insert(importer_rel);
            continue;
        }
        let importer_abs = norm_root.join(&importer_rel);
        let source = match crate::repo_fs::read_file_to_string_with_limit(
            &importer_abs,
            crate::fs::SOURCE_FILE_MAX_BYTES,
        ) {
            Ok(source) => source,
            Err(crate::repo_fs::RepoFileReadError::TooLarge { .. }) => {
                // Keep `importer_rel` in `visited_sources` so the normal source
                // loader emits its oversize `polint/capability` error; omitting
                // its SHA-256 refuses stored package-graph reuse/publication.
                issues.push(SelectionIssue {
                    importer: importer_rel,
                    specifier: String::new(),
                    syntax: ImportSyntax::Import,
                    reason: SelectionOpenReason::TooLarge,
                });
                continue;
            }
            Err(error) => {
                let install = install_of(&importer_rel).0;
                if options.packages.is_some() && install != "." {
                    let why = format!("`{importer_rel}` could not be read ({error})");
                    unreadable.entry(install.to_string()).or_insert(why);
                }
                // Keep `importer_rel` in `visited_sources` so the normal source
                // loader surfaces UTF-8 / read failures instead of silently
                // passing; omitting its SHA-256 refuses stored reuse.
                issues.push(SelectionIssue {
                    importer: importer_rel,
                    specifier: String::new(),
                    syntax: ImportSyntax::Import,
                    reason: SelectionOpenReason::Refused(error.to_string()),
                });
                continue;
            }
        };
        bytes_read = bytes_read.saturating_add(source.len() as u64);
        if options.collect_fingerprints {
            source_sha256.insert(importer_rel.clone(), sha256_hex(source.as_bytes()));
        }

        let allocator = Allocator::default();
        let parsed = parse_ts_source(&allocator, &importer_abs, &source);
        if !parsed.errors.is_empty() || parsed.is_catastrophic() {
            issues.push(SelectionIssue {
                importer: importer_rel.clone(),
                specifier: String::new(),
                syntax: ImportSyntax::Import,
                reason: SelectionOpenReason::PartialParse,
            });
        }

        let mut requests = Vec::<(String, ImportSyntax)>::new();
        visit_ts_module_requests(parsed.program(), |specifier, _span, syntax| {
            requests.push((specifier.to_string(), syntax));
        });
        if requests.is_empty() {
            let mut fallback = parsed
                .raw
                .module_record
                .requested_modules
                .iter()
                .flat_map(|(path, entries)| {
                    entries
                        .iter()
                        .map(move |entry| (entry.span.start, path.as_str()))
                })
                .collect::<Vec<_>>();
            fallback.sort_by_key(|(start, _)| *start);
            for (_, path) in fallback {
                requests.push((path.to_string(), ImportSyntax::Import));
            }
        }

        // Deduplicate within this importer while preserving deterministic first-seen order.
        let mut seen_in_file = BTreeSet::<(String, ImportSyntax)>::new();
        for (specifier, syntax) in requests {
            if !seen_in_file.insert((specifier.clone(), syntax)) {
                continue;
            }
            let request_key = (importer_rel.clone(), specifier.clone(), syntax);
            if specifier == DYNAMIC_IMPORT_SPECIFIER {
                issues.push(SelectionIssue {
                    importer: importer_rel.clone(),
                    specifier,
                    syntax,
                    reason: SelectionOpenReason::DynamicExpression,
                });
                resolved_requests.insert(
                    request_key,
                    SelectedRequestTarget::Open(SelectionOpenReason::DynamicExpression),
                );
                continue;
            }

            match resolver.resolve_detailed(&importer_abs, &specifier, syntax) {
                DiskResolution::File(path) => {
                    if let AcceptOutcome::Accepted(target_rel) = accept_target(
                        &norm_root,
                        &canonical_root,
                        &path,
                        &importer_rel,
                        &specifier,
                        syntax,
                        options,
                        &mut visited_sources,
                        &mut data_files,
                        &mut failed_data_files,
                        &mut data_sha256,
                        &mut excluded_files,
                        &mut queue,
                        &mut issues,
                    ) {
                        resolved_requests
                            .insert(request_key, SelectedRequestTarget::File(target_rel));
                    } else {
                        let reason = issues
                            .last()
                            .map(|issue| issue.reason.clone())
                            .unwrap_or(SelectionOpenReason::Unresolved);
                        resolved_requests.insert(request_key, SelectedRequestTarget::Open(reason));
                    }
                }
                DiskResolution::Alternatives { paths, refusal } => {
                    if let Some(detail) = refusal {
                        issues.push(SelectionIssue {
                            importer: importer_rel.clone(),
                            specifier: specifier.clone(),
                            syntax,
                            reason: SelectionOpenReason::Refused(detail),
                        });
                    }
                    let mut accepted = Vec::new();
                    for path in paths {
                        if let AcceptOutcome::Accepted(target_rel) = accept_target(
                            &norm_root,
                            &canonical_root,
                            &path,
                            &importer_rel,
                            &specifier,
                            syntax,
                            options,
                            &mut visited_sources,
                            &mut data_files,
                            &mut failed_data_files,
                            &mut data_sha256,
                            &mut excluded_files,
                            &mut queue,
                            &mut issues,
                        ) {
                            accepted.push(target_rel);
                        }
                    }
                    accepted.sort();
                    accepted.dedup();
                    split_requests.push((
                        importer_rel.clone(),
                        specifier.clone(),
                        syntax,
                        accepted.clone(),
                    ));
                    resolved_requests
                        .insert(request_key, SelectedRequestTarget::Alternatives(accepted));
                }
                DiskResolution::Builtin(name) => {
                    let reason = SelectionOpenReason::Builtin(name);
                    issues.push(SelectionIssue {
                        importer: importer_rel.clone(),
                        specifier,
                        syntax,
                        reason: reason.clone(),
                    });
                    resolved_requests.insert(request_key, SelectedRequestTarget::Open(reason));
                }
                DiskResolution::NotFound => {
                    issues.push(SelectionIssue {
                        importer: importer_rel.clone(),
                        specifier,
                        syntax,
                        reason: SelectionOpenReason::Unresolved,
                    });
                    resolved_requests.insert(
                        request_key,
                        SelectedRequestTarget::Open(SelectionOpenReason::Unresolved),
                    );
                }
                DiskResolution::Refused(detail) => {
                    let reason = SelectionOpenReason::Refused(detail);
                    issues.push(SelectionIssue {
                        importer: importer_rel.clone(),
                        specifier,
                        syntax,
                        reason: reason.clone(),
                    });
                    resolved_requests.insert(request_key, SelectedRequestTarget::Open(reason));
                }
                DiskResolution::Error(detail) => {
                    let reason = SelectionOpenReason::ResolverError(detail);
                    issues.push(SelectionIssue {
                        importer: importer_rel.clone(),
                        specifier,
                        syntax,
                        reason: reason.clone(),
                    });
                    resolved_requests.insert(request_key, SelectedRequestTarget::Open(reason));
                }
            }
        }
    }

    // Partition selected files by package install owner.
    let whole_source_files: Vec<String> = visited_sources.into_iter().collect();
    let whole_data_files: Vec<String> = data_files.into_iter().collect();
    let mut by_package = BTreeMap::<String, (Vec<String>, Vec<String>)>::new();
    for rel in &whole_source_files {
        let (pkg, pkg_rel) = split_package_path(rel);
        by_package.entry(pkg).or_default().0.push(pkg_rel);
    }
    for rel in &whole_data_files {
        let (pkg, pkg_rel) = split_package_path(rel);
        by_package.entry(pkg).or_default().1.push(pkg_rel);
    }
    let packages: Vec<SelectedPackage> = by_package
        .into_iter()
        .map(|(name, (mut source_files, mut data_files))| {
            source_files.sort();
            data_files.sort();
            let pkg_root = if name == "." {
                norm_root.clone()
            } else {
                norm_root.join(&name)
            };
            SelectedPackage {
                name,
                root: pkg_root,
                source_files,
                data_files,
            }
        })
        .collect();

    let unread_packages = unread_packages(options.packages, &packages, &resolved_requests, &issues);
    Ok(SelectionOutput {
        root: norm_root,
        resolver_config: config.clone(),
        whole_source_files,
        whole_data_files,
        packages,
        resolved_requests,
        split_requests,
        issues,
        excluded_files: excluded_files.into_iter().collect(),
        unread_packages,
        unreadable_packages: unreadable,
        source_sha256,
        data_sha256,
        bytes_read,
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[expect(
    clippy::too_many_arguments,
    reason = "Internal selection helper updating the walk state in one place."
)]
fn accept_target(
    norm_root: &Path,
    canonical_root: &Path,
    resolved_abs: &Path,
    importer_rel: &str,
    specifier: &str,
    syntax: ImportSyntax,
    options: &SelectionOptions<'_>,
    visited_sources: &mut BTreeSet<String>,
    data_files: &mut BTreeSet<String>,
    failed_data_files: &mut BTreeSet<String>,
    data_sha256: &mut BTreeMap<String, String>,
    excluded_files: &mut BTreeSet<String>,
    queue: &mut VecDeque<String>,
    issues: &mut Vec<SelectionIssue>,
) -> AcceptOutcome {
    let Some(norm_target) = normalize_path(resolved_abs) else {
        issues.push(SelectionIssue {
            importer: importer_rel.to_string(),
            specifier: specifier.to_string(),
            syntax,
            reason: SelectionOpenReason::OutsideRoot,
        });
        return AcceptOutcome::Rejected;
    };
    let Some(rel_path) = relative_string(norm_root, &norm_target) else {
        issues.push(SelectionIssue {
            importer: importer_rel.to_string(),
            specifier: specifier.to_string(),
            syntax,
            reason: SelectionOpenReason::OutsideRoot,
        });
        return AcceptOutcome::Rejected;
    };
    if let Some(packages) = options.packages
        && let install = install_of(&rel_path).0
        && install != "."
        && !packages.enters(importer_rel, specifier, install)
        && !holds_install(visited_sources, &rel_path)
    {
        issues.push(SelectionIssue {
            importer: importer_rel.to_string(),
            specifier: specifier.to_string(),
            syntax,
            reason: SelectionOpenReason::PackageNotNamed(rel_path),
        });
        return AcceptOutcome::Rejected;
    }
    if options.excludes(&rel_path, &rel_path) {
        excluded_files.insert(rel_path.clone());
        issues.push(SelectionIssue {
            importer: importer_rel.to_string(),
            specifier: specifier.to_string(),
            syntax,
            reason: SelectionOpenReason::WorkspaceExcluded(rel_path),
        });
        return AcceptOutcome::Excluded;
    }
    let Ok(canonical_target) = std::fs::canonicalize(&norm_target) else {
        issues.push(SelectionIssue {
            importer: importer_rel.to_string(),
            specifier: specifier.to_string(),
            syntax,
            reason: SelectionOpenReason::Unresolved,
        });
        return AcceptOutcome::Rejected;
    };
    if !canonical_target.starts_with(canonical_root) {
        issues.push(SelectionIssue {
            importer: importer_rel.to_string(),
            specifier: specifier.to_string(),
            syntax,
            reason: SelectionOpenReason::OutsideRoot,
        });
        return AcceptOutcome::Rejected;
    }
    if let Some(canonical_rel) = relative_string(canonical_root, &canonical_target)
        && options.excludes(&rel_path, &canonical_rel)
    {
        excluded_files.insert(rel_path.clone());
        issues.push(SelectionIssue {
            importer: importer_rel.to_string(),
            specifier: specifier.to_string(),
            syntax,
            reason: SelectionOpenReason::WorkspaceExcluded(rel_path),
        });
        return AcceptOutcome::Excluded;
    }
    if !canonical_target.is_file() {
        issues.push(SelectionIssue {
            importer: importer_rel.to_string(),
            specifier: specifier.to_string(),
            syntax,
            reason: SelectionOpenReason::Unresolved,
        });
        return AcceptOutcome::Rejected;
    }

    let is_ts = Language::from_path(&norm_target).is_ts_family();
    if install_of(&rel_path).0 == "." {
        if is_ts
            && let Some(allowed) = options.implicit_app_allowed_files
            && !allowed.contains(&rel_path)
        {
            issues.push(SelectionIssue {
                importer: importer_rel.to_string(),
                specifier: specifier.to_string(),
                syntax,
                reason: SelectionOpenReason::WorkspaceExcluded(rel_path),
            });
            return AcceptOutcome::Excluded;
        }
        if let Some(include) = options.implicit_app_include
            && !crate::fs::glob_matches_relative_path(include, &rel_path)
        {
            issues.push(SelectionIssue {
                importer: importer_rel.to_string(),
                specifier: specifier.to_string(),
                syntax,
                reason: SelectionOpenReason::WorkspaceExcluded(rel_path),
            });
            return AcceptOutcome::Excluded;
        }
        if let Some(scope) = options.implicit_app_scope
            && !crate::fs::glob_matches_relative_path(scope, &rel_path)
        {
            issues.push(SelectionIssue {
                importer: importer_rel.to_string(),
                specifier: specifier.to_string(),
                syntax,
                reason: SelectionOpenReason::WorkspaceExcluded(rel_path),
            });
            return AcceptOutcome::Excluded;
        }
    }

    if options.omit_loose_node_modules && is_loose_node_modules_file(&rel_path) {
        issues.push(SelectionIssue {
            importer: importer_rel.to_string(),
            specifier: specifier.to_string(),
            syntax,
            reason: SelectionOpenReason::LooseNodeModulesFile(rel_path),
        });
        return AcceptOutcome::Rejected;
    }

    if is_ts {
        if visited_sources.insert(rel_path.clone()) {
            queue.push_back(rel_path.clone());
        }
        return AcceptOutcome::Accepted(rel_path);
    }
    if norm_target
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
    {
        if !options.collect_fingerprints {
            data_files.insert(rel_path.clone());
            return AcceptOutcome::Accepted(rel_path);
        }
        if data_files.contains(&rel_path) {
            return AcceptOutcome::Accepted(rel_path);
        }
        if failed_data_files.contains(&rel_path) {
            return AcceptOutcome::Rejected;
        }
        match crate::repo_fs::read_file_with_limit(
            &canonical_target,
            crate::fs::SOURCE_FILE_MAX_BYTES,
        ) {
            Ok(bytes) => {
                data_sha256.insert(rel_path.clone(), sha256_hex(&bytes));
                data_files.insert(rel_path.clone());
                return AcceptOutcome::Accepted(rel_path);
            }
            Err(crate::repo_fs::RepoFileReadError::TooLarge { .. }) => {
                failed_data_files.insert(rel_path);
                issues.push(SelectionIssue {
                    importer: importer_rel.to_string(),
                    specifier: specifier.to_string(),
                    syntax,
                    reason: SelectionOpenReason::TooLarge,
                });
                return AcceptOutcome::Rejected;
            }
            Err(error) => {
                failed_data_files.insert(rel_path);
                issues.push(SelectionIssue {
                    importer: importer_rel.to_string(),
                    specifier: specifier.to_string(),
                    syntax,
                    reason: SelectionOpenReason::Refused(error.to_string()),
                });
                return AcceptOutcome::Rejected;
            }
        }
    }

    issues.push(SelectionIssue {
        importer: importer_rel.to_string(),
        specifier: specifier.to_string(),
        syntax,
        reason: SelectionOpenReason::UnsupportedFile(rel_path),
    });
    AcceptOutcome::Rejected
}

fn resolve_package_entry(
    norm_root: &Path,
    subpath: Option<&str>,
    syntax: ImportSyntax,
    resolver: &DiskResolver,
) -> Result<DiskResolution> {
    let manifest_path = norm_root.join("package.json");
    let manifest =
        crate::repo_fs::read_file_with_limit(&manifest_path, TOPOLOGY_MANIFEST_MAX_BYTES)
            .ok()
            .and_then(|bytes| {
                crate::bounded_json::from_slice::<serde_json::Value>(
                    &bytes,
                    TOPOLOGY_MANIFEST_MAX_BYTES,
                )
                .ok()
            });
    let clean_subpath = subpath
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != ".");
    let has_exports = manifest
        .as_ref()
        .and_then(|m| m.get("exports"))
        .is_some_and(|v| !v.is_null());
    let pkg_name = manifest
        .as_ref()
        .and_then(|m| m.get("name"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());

    if has_exports && let Some(name) = pkg_name {
        let specifier = match clean_subpath {
            None => name.to_string(),
            Some(sub) => {
                let trimmed = sub.strip_prefix("./").unwrap_or(sub);
                format!("{name}/{trimmed}")
            }
        };
        return Ok(resolver.resolve_explicit_mode(&manifest_path, &specifier, syntax));
    }

    let specifier = match clean_subpath {
        None => ".".to_string(),
        Some(sub) => {
            if sub.starts_with("./") {
                sub.to_string()
            } else {
                format!("./{sub}")
            }
        }
    };
    Ok(resolver.resolve_explicit_mode(&manifest_path, &specifier, syntax))
}

fn normalize_seed_relative(rel: &str) -> Result<String> {
    let trimmed = rel.trim().trim_start_matches("./");
    if trimmed.is_empty() || Path::new(trimmed).is_absolute() {
        bail!("selection seed `{rel}` must be a non-empty relative path");
    }
    Ok(trimmed.replace('\\', "/"))
}

fn relative_string(root: &Path, path: &Path) -> Option<String> {
    let stripped = path.strip_prefix(root).ok()?;
    let parts = stripped
        .components()
        .map(|c| c.as_os_str().to_str())
        .collect::<Option<Vec<_>>>()?;
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn split_package_path(tree_rel: &str) -> (String, String) {
    let (pkg, pkg_rel) = install_of(tree_rel);
    (pkg.to_string(), pkg_rel.to_string())
}
