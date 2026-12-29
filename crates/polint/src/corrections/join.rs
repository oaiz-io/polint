//! Joins corrections to the finished call rows of a run.
//!
//! Every edge of every file is decided in three steps: whether the code it
//! names is still there, what the files say together about that call and that
//! function, and what the engine already says. The order of the files never
//! decides anything but which one a corrected edge names.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use super::anchors::Anchors;
use super::format::{CorrectionsFile, Edge, EdgeKind, Loaded, LoadedFile};
use super::install::Install;
use crate::analysis_api::{FactFamily, stable_key_from_parts};
use crate::analysis_neutral::calls::facts::{
    CallAlgorithm, CallCallee, CallEdgeKind, CallPrecision, CallProvenance, CallSiteFact,
    CallTargetStatus, ClaimTier, UnresolvedCallReason,
};
use crate::analysis_neutral::error::AnalysisError;
use crate::analysis_neutral::ids::{CallSiteId, RefinedCallEdgeId};
use crate::analysis_neutral::package_graph::install_of;
use crate::analysis_neutral::refined_calls::facts::{
    CORRECTION_CALLBACK, CORRECTION_FILE, REJECTED_NAME, REJECTION, RefinedCallConfidence,
    RefinedCallEdgeFact, RefinedCallTier, RefinedCallValidation,
};
use crate::analysis_neutral::refined_calls::provider::finalized_output;
use crate::analysis_neutral::refined_calls::store::RefinedCallOutput;
use crate::core::view_index::{CorrectedCalls, claim_rank, claimed_precision};
use crate::core::{AnalysisDb, FileId, FunctionId, ReferenceKind, SymbolId};

/// The most edges a run matches, counted once for each installed copy.
const MAX_EDGES: usize = 200_000;

/// What became of the corrections of a repository.
#[derive(Debug, Default)]
pub(crate) struct Report {
    pub(crate) files: Vec<FileReport>,
    /// Why no correction was used at all.
    pub(crate) refused: Option<String>,
}

impl Report {
    /// Everything outside the analysed sources that decided the outcome.
    pub(crate) fn inputs(&self) -> Vec<String> {
        let mut inputs = Vec::new();
        for report in &self.files {
            inputs.push(report.file.name.clone());
            inputs.push(report.file.sha256.clone());
            for install in &report.installs {
                inputs.push(format!(
                    "{}@{}:{}",
                    install.root, install.version, install.digest_matches
                ));
            }
        }
        inputs.extend(self.refused.clone());
        inputs
    }
}

#[derive(Debug)]
pub(crate) struct FileReport {
    pub(crate) file: LoadedFile,
    /// The installed copies of the package that the run analysed.
    pub(crate) installs: Vec<InstallReport>,
}

#[derive(Debug)]
pub(crate) struct InstallReport {
    /// The directory of the copy, relative to the repository root.
    pub(crate) root: String,
    pub(crate) version: String,
    pub(crate) digest_matches: bool,
    /// Whether the file is for exactly this copy: same version, same sources.
    pub(crate) current: bool,
    /// One for each added and then each rejected edge of the file.
    pub(crate) outcomes: Vec<Outcome>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub(crate) state: State,
    /// Which part of the edge the reason is about.
    pub(crate) part: Option<&'static str>,
    pub(crate) reason: Option<&'static str>,
    /// The precision the engine claims this edge with, if it does.
    pub(crate) engine: Option<CallPrecision>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    /// It changed the call graph.
    Applied,
    /// The engine already says the same.
    AlreadyFound,
    /// It says nothing about the code as it is now.
    OutOfDate,
    /// Its code is installed, but this run did not analyse it.
    NotAnalysed,
}

impl Outcome {
    fn new(state: State) -> Self {
        Self {
            state,
            part: None,
            reason: None,
            engine: None,
        }
    }

    fn out_of_date(part: Option<&'static str>, reason: &'static str) -> Self {
        Self {
            part,
            reason: Some(reason),
            ..Self::new(State::OutOfDate)
        }
    }
}

/// An edge whose code is still there.
#[derive(Debug, Clone, Copy)]
struct Candidate {
    file: usize,
    /// Position in [`InstallReport::outcomes`].
    edge: usize,
    /// Position in [`FileReport::installs`].
    install: usize,
    added: bool,
    kind: EdgeKind,
    current: bool,
    recording: bool,
}

/// One analysed copy of a package that has a corrections file.
struct Copy {
    install: Install,
    digest: Option<String>,
    files: BTreeMap<String, FileId>,
    /// The corrections files for this package.
    corrections: Vec<usize>,
}

/// Joins `loaded` to the call rows in `db`. Rows change only where a correction
/// is applied; the rows the engine had there are kept beside them.
pub(crate) fn join(
    db: &mut AnalysisDb,
    root: &Path,
    loaded: Loaded,
) -> Result<Report, AnalysisError> {
    if loaded.refused.is_some() {
        return Ok(Report {
            files: Vec::new(),
            refused: loaded.refused,
        });
    }
    let mut files = loaded
        .files
        .into_iter()
        .map(|file| FileReport {
            file,
            installs: Vec::new(),
        })
        .collect::<Vec<_>>();
    let copies = copies(db, root, &files);
    let edges = copies
        .values()
        .flat_map(|copy| &copy.corrections)
        .filter_map(|file| files[*file].file.content.as_ref().ok())
        .map(|content| content.added.len() + content.rejected.len())
        .sum::<usize>();
    if edges > MAX_EDGES {
        return Ok(Report {
            files: Vec::new(),
            refused: Some(format!(
                "there are {edges} edges for the installed packages, more than {MAX_EDGES}"
            )),
        });
    }
    let mut changes = Changes::default();
    let rows = RowsBySite::new(db);
    for (root, copy) in copies {
        join_copy(db, &rows, &root, copy, &mut files, &mut changes);
    }
    changes.write(db)?;
    Ok(Report {
        files,
        refused: None,
    })
}

/// The analysed copies of the packages the corrections files are for.
fn copies(db: &AnalysisDb, root: &Path, files: &[FileReport]) -> BTreeMap<String, Copy> {
    let mut by_package = HashMap::<&str, Vec<usize>>::new();
    for (at, report) in files.iter().enumerate() {
        if let Ok(content) = &report.file.content {
            by_package
                .entry(&content.package.name)
                .or_default()
                .push(at);
        }
    }
    let mut installs = BTreeMap::<&str, BTreeMap<String, FileId>>::new();
    if !by_package.is_empty() {
        for file in db
            .files()
            .iter()
            .filter(|file| file.language.is_ts_family())
        {
            let (install, inner) = install_of(&file.relative_path);
            if install != "." && !inner.is_empty() {
                installs
                    .entry(install)
                    .or_default()
                    .insert(inner.to_string(), file.id);
            }
        }
    }
    installs
        .into_iter()
        .filter_map(|(name, files)| {
            let install = Install::read(&root.join(name))?;
            let corrections = by_package.get(install.name.as_str())?.clone();
            let digest = install.digest().ok();
            let copy = Copy {
                install,
                digest,
                files,
                corrections,
            };
            Some((name.to_string(), copy))
        })
        .collect()
}

fn join_copy(
    db: &AnalysisDb,
    rows: &RowsBySite,
    root: &str,
    copy: Copy,
    files: &mut [FileReport],
    changes: &mut Changes,
) {
    let mut wanted = BTreeMap::new();
    for content in copy
        .corrections
        .iter()
        .filter_map(|file| files[*file].file.content.as_ref().ok())
    {
        for (_, edge) in edges(content) {
            for path in [&edge.call.within.file, &edge.target.file] {
                if let Some(file) = copy.files.get(path) {
                    wanted.entry(*file).or_insert_with(|| path.clone());
                }
            }
        }
    }
    let anchors = Anchors::build(db, &wanted);

    let mut candidates = BTreeMap::<(usize, usize), Vec<Candidate>>::new();
    for file in &copy.corrections {
        let report = &mut files[*file];
        let Ok(content) = &report.file.content else {
            continue;
        };
        let digest_matches = copy.digest.as_deref() == Some(content.package.digest.as_str());
        let current = digest_matches && copy.install.version == content.package.version;
        let mut outcomes = Vec::with_capacity(content.added.len() + content.rejected.len());
        for (at, (added, edge)) in edges(content).enumerate() {
            let located = locate(&anchors, &copy, edge)
                .and_then(|place| still_rejected(&anchors, place, edge, added || current));
            let (call, target) = match located {
                Ok(place) => place,
                Err(outcome) => {
                    outcomes.push(outcome);
                    continue;
                }
            };
            // Decided below, once every file has spoken.
            outcomes.push(Outcome::new(State::OutOfDate));
            candidates
                .entry((call, target))
                .or_default()
                .push(Candidate {
                    file: *file,
                    edge: at,
                    install: report.installs.len(),
                    added,
                    kind: edge.kind.unwrap_or(EdgeKind::Call),
                    current,
                    recording: content.is_recording(),
                });
        }
        report.installs.push(InstallReport {
            root: root.to_string(),
            version: copy.install.version.clone(),
            digest_matches,
            current,
            outcomes,
        });
    }

    for ((call, target), candidates) in candidates {
        let site = anchors.calls[call].id;
        let function = &anchors.functions[target];
        let engine = rows.claim(db, site, function.id);
        let decided = decide(&candidates, engine);
        for (candidate, outcome) in candidates.iter().zip(&decided) {
            files[candidate.file].installs[candidate.install].outcomes[candidate.edge] =
                Outcome { engine, ..*outcome };
        }
        let mut applied = candidates
            .iter()
            .zip(&decided)
            .filter(|(_, outcome)| outcome.state == State::Applied)
            .map(|(candidate, _)| candidate)
            .collect::<Vec<_>>();
        applied.sort_by_key(|candidate| (candidate.kind, !candidate.recording, candidate.file));
        applied.dedup_by_key(|candidate| candidate.kind);
        for candidate in applied {
            let file = files[candidate.file].file.name.clone();
            if candidate.added {
                changes.added.push(Added {
                    site,
                    target: function.id,
                    target_key: format!(
                        "{root}/{}@{}..{}",
                        anchors.path(target),
                        function.span.start_byte,
                        function.span.end_byte
                    ),
                    kind: candidate.kind,
                    recording: candidate.recording,
                    file,
                });
            } else {
                changes.rejected.entry(site).or_default().push(Rejected {
                    target: function.id,
                    declared_in: function.span.file,
                    name: function.name.clone(),
                    file,
                });
            }
        }
    }
}

/// The added and then the rejected edges of a file.
fn edges(file: &CorrectionsFile) -> impl Iterator<Item = (bool, &Edge)> {
    let added = file.added.iter().map(|edge| (true, edge));
    added.chain(file.rejected.iter().map(|edge| (false, edge)))
}

/// The call and the function an edge names, as positions in `anchors`.
fn locate(anchors: &Anchors, copy: &Copy, edge: &Edge) -> Result<(usize, usize), Outcome> {
    let analysed = |part: &'static str, path: &str| {
        if copy.files.contains_key(path) {
            Ok(())
        } else if copy.install.directory.join(path).is_file() {
            Err(Outcome::new(State::NotAnalysed))
        } else {
            Err(Outcome::out_of_date(Some(part), "file not found"))
        }
    };
    let changed = |part: &'static str| move |reason| Outcome::out_of_date(Some(part), reason);
    analysed("call", &edge.call.within.file)?;
    analysed("target", &edge.target.file)?;
    let call = anchors.call(&edge.call).map_err(changed("call"))?;
    let target = anchors.function(&edge.target).map_err(changed("target"))?;
    Ok((call, target))
}

/// A rejection made for other sources holds only while the bindings around the
/// call are the same text. An added edge needs no such proof: it is
/// conservative, and a wrong one hides nothing.
fn still_rejected(
    anchors: &Anchors,
    place: (usize, usize),
    edge: &Edge,
    holds: bool,
) -> Result<(usize, usize), Outcome> {
    if holds || anchors.around(place.0) == edge.call.around {
        Ok(place)
    } else {
        Err(Outcome::out_of_date(
            Some("call"),
            "code around the call changed",
        ))
    }
}

/// What the corrections of one call and one function come to together, given
/// the engine's claim for that edge.
fn decide(candidates: &[Candidate], engine: Option<CallPrecision>) -> Vec<Outcome> {
    let lost = |reason| Outcome::out_of_date(None, reason);
    let tier = engine.map(CallPrecision::tier);
    // A carried rejection of an edge the engine now proves is no evidence.
    let refuted = |candidate: &Candidate| {
        !candidate.added && !candidate.current && tier == Some(ClaimTier::Exact)
    };
    let current = candidates.iter().any(|candidate| candidate.current);
    let speaks = |candidate: &Candidate| candidate.current == current && !refuted(candidate);
    let speaking = || candidates.iter().filter(|candidate| speaks(candidate));
    let recorded = speaking().any(|candidate| candidate.recording);
    let added = speaking().any(|candidate| candidate.added);
    let rejected = speaking().any(|candidate| !candidate.added);
    let disputed = added && rejected && !recorded;

    candidates
        .iter()
        .map(|candidate| {
            // Also when it says the same: the newer file is the one to name.
            if current && !candidate.current {
                return lost("newer evidence for this version");
            }
            if refuted(candidate) {
                return lost("the engine proves this call");
            }
            if disputed || candidate.added != added {
                return lost(if disputed {
                    "two reviews disagree"
                } else {
                    "a recording saw this call"
                });
            }
            match (candidate.added, tier) {
                (true, Some(tier)) if tier <= ClaimTier::Conservative => {
                    Outcome::new(State::AlreadyFound)
                }
                (true, _) | (false, Some(_)) => Outcome::new(State::Applied),
                (false, None) => Outcome {
                    reason: Some("the engine does not find this call"),
                    ..Outcome::new(State::AlreadyFound)
                },
            }
        })
        .collect()
}

/// The call rows by their site.
struct RowsBySite(HashMap<CallSiteId, Vec<usize>>);

impl RowsBySite {
    fn new(db: &AnalysisDb) -> Self {
        let mut rows = HashMap::<_, Vec<_>>::new();
        for (at, row) in db.refined_call_edges().iter().enumerate() {
            rows.entry(row.site).or_default().push(at);
        }
        Self(rows)
    }

    /// The strongest claim the engine makes for an edge.
    fn claim(
        &self,
        db: &AnalysisDb,
        site: CallSiteId,
        target: FunctionId,
    ) -> Option<CallPrecision> {
        self.0
            .get(&site)?
            .iter()
            .map(|at| &db.refined_call_edges()[*at])
            .filter(|row| row.target_function == Some(target))
            .filter_map(claimed_precision)
            .min_by_key(|precision| claim_rank(*precision))
    }
}

struct Added {
    site: CallSiteId,
    target: FunctionId,
    /// The target in the stable key of the row.
    target_key: String,
    kind: EdgeKind,
    recording: bool,
    file: String,
}

struct Rejected {
    target: FunctionId,
    declared_in: FileId,
    name: String,
    /// The corrections file.
    file: String,
}

#[derive(Default)]
struct Changes {
    added: Vec<Added>,
    rejected: BTreeMap<CallSiteId, Vec<Rejected>>,
}

impl Changes {
    fn write(self, db: &mut AnalysisDb) -> Result<(), AnalysisError> {
        let changed = self
            .added
            .iter()
            .map(|added| added.site)
            .chain(self.rejected.keys().copied())
            .collect::<BTreeSet<_>>();
        if changed.is_empty() {
            return Ok(());
        }
        let interner = db.stable_key_interner();
        let sites = db
            .call_sites()
            .iter()
            .filter(|site| changed.contains(&site.id))
            .map(|site| (site.id, site))
            .collect::<HashMap<_, _>>();
        let files = self
            .rejected
            .keys()
            .filter_map(|site| Some(sites.get(site)?.file))
            .collect::<BTreeSet<_>>();
        let imports = db
            .references()
            .iter()
            .filter(|reference| reference.kind == ReferenceKind::Import)
            .filter_map(|reference| {
                let file = reference.file.filter(|file| files.contains(file))?;
                Some(((file, reference.name.as_str()), reference.target?))
            })
            .collect::<Imports<'_>>();
        let rejected_names = self.rejected_names(db, &sites, &imports);
        let mut engine_rows = Vec::new();
        let mut edges = Vec::with_capacity(db.refined_call_edges().len() + self.added.len());
        for (at, row) in db.refined_call_edges().iter().enumerate() {
            if changed.contains(&row.site) {
                engine_rows.push((at, row.clone()));
            }
            let Some(rejected) = self.rejected.get(&row.site) else {
                edges.push(row.clone());
                continue;
            };
            if rejected
                .iter()
                .any(|rejected| names_function(db, &imports, row, rejected))
            {
                continue;
            }
            let mut row = row.clone();
            if row.target_function.is_none() && rejected_names.contains(&row.site) {
                row.evidence.push(REJECTED_NAME.to_string());
            }
            edges.push(row);
        }
        let row = |site: &CallSiteFact, algorithm, part: &str, evidence: Vec<String>| {
            let site_key = interner.resolve(site.stable_key).to_string();
            RefinedCallEdgeFact {
                id: RefinedCallEdgeId(0),
                site: site.id,
                base_target: None,
                caller: site.caller,
                target_function: None,
                target_symbol: None,
                synthetic_target: None,
                language: site.language,
                edge_kind: CallEdgeKind::Unknown,
                algorithm,
                tier: RefinedCallTier::ExtensionModel,
                status: CallTargetStatus::Rejected,
                reason: Some(UnresolvedCallReason::Corrected),
                provenance: CallProvenance::Extension,
                precision: CallPrecision::Unknown,
                assumptions: Vec::new(),
                validation: RefinedCallValidation::ExtensionValidated,
                confidence: RefinedCallConfidence::Medium,
                evidence,
                stable_key: stable_key_from_parts(
                    &interner,
                    FactFamily::RefinedCallEdge,
                    &[("correction", part.to_string()), ("site", site_key.clone())],
                ),
                input_stable_keys: vec![site_key],
            }
        };
        for (site, rejected) in &self.rejected {
            let Some(site) = sites.get(site) else {
                continue;
            };
            let mut evidence = vec![REJECTION.to_string()];
            if rejected_names.contains(&site.id) {
                evidence.push(REJECTED_NAME.to_string());
            }
            evidence.extend(
                rejected
                    .iter()
                    .map(|rejected| format!("{CORRECTION_FILE}{}", rejected.file)),
            );
            edges.push(row(site, CallAlgorithm::Reviewed, "rejected", evidence));
        }
        for added in &self.added {
            let Some(site) = sites.get(&added.site) else {
                continue;
            };
            let algorithm = if added.recording {
                CallAlgorithm::Recorded
            } else {
                CallAlgorithm::Reviewed
            };
            let mut evidence = vec![format!("{CORRECTION_FILE}{}", added.file)];
            if added.kind == EdgeKind::Callback {
                evidence.push(CORRECTION_CALLBACK.to_string());
            }
            let kind = match added.kind {
                EdgeKind::Call => "call",
                EdgeKind::Callback => "callback",
            };
            let part = format!("{kind}:{}", added.target_key);
            edges.push(RefinedCallEdgeFact {
                target_function: Some(added.target),
                status: CallTargetStatus::Ambiguous,
                precision: CallPrecision::Conservative,
                ..row(site, algorithm, &part, evidence)
            });
        }
        let output = finalized_output(&interner, RefinedCallOutput { edges });
        db.replace_refined_call_facts(output)?;
        db.set_corrected_calls(CorrectedCalls {
            sites: changed,
            engine_rows,
        });
        Ok(())
    }
}

impl Changes {
    /// The sites written with the name of a function rejected there, when no
    /// other target of the site has that name too.
    fn rejected_names(
        &self,
        db: &AnalysisDb,
        sites: &HashMap<CallSiteId, &CallSiteFact>,
        imports: &Imports<'_>,
    ) -> BTreeSet<CallSiteId> {
        let written = self
            .rejected
            .iter()
            .filter_map(|(site, rejected)| {
                let written = written_name(sites.get(site)?)?;
                let by_name = rejected
                    .iter()
                    .any(|rejected| bare(&rejected.name) == written);
                by_name.then_some((*site, written))
            })
            .collect::<HashMap<_, _>>();
        let left = db
            .refined_call_edges()
            .iter()
            .filter(|row| written.contains_key(&row.site))
            .filter(|row| {
                let rejected = &self.rejected[&row.site];
                !rejected
                    .iter()
                    .any(|rejected| names_function(db, imports, row, rejected))
            })
            .filter_map(|row| Some((row.site, row.target_function?)))
            .chain(self.added.iter().map(|added| (added.site, added.target)))
            .collect::<Vec<_>>();
        let wanted = left
            .iter()
            .map(|(_, target)| *target)
            .collect::<BTreeSet<_>>();
        let names = db
            .functions()
            .iter()
            .filter(|function| wanted.contains(&function.id))
            .map(|function| (function.id, bare(&function.name)))
            .collect::<HashMap<_, _>>();
        let mut hidden = written.keys().copied().collect::<BTreeSet<_>>();
        for (site, target) in left {
            if written.get(&site) == names.get(&target) {
                hidden.remove(&site);
            }
        }
        hidden
    }
}

/// What the imported names of the files with a rejected call stand for.
type Imports<'a> = HashMap<(FileId, &'a str), SymbolId>;

/// Whether a row claims the rejected function, by its id, by its symbol or by
/// the symbol of an import of it.
fn names_function(
    db: &AnalysisDb,
    imports: &Imports<'_>,
    row: &RefinedCallEdgeFact,
    rejected: &Rejected,
) -> bool {
    if row.target_function.is_some() {
        return row.target_function == Some(rejected.target);
    }
    let Some(symbol) = row.target_symbol.and_then(|id| db.symbol_by_id(id)) else {
        return false;
    };
    let imported = symbol
        .file
        .and_then(|file| imports.get(&(file, symbol.name.as_str())))
        .and_then(|id| db.symbol_by_id(*id));
    [Some(symbol), imported]
        .into_iter()
        .flatten()
        .any(|symbol| {
            symbol.file == Some(rejected.declared_in) && bare(&symbol.name) == bare(&rejected.name)
        })
}

/// The last part of a dotted name, which is what a call writes.
fn bare(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

fn written_name(site: &CallSiteFact) -> Option<&str> {
    match &site.callee {
        CallCallee::Identifier { name, .. } => Some(name),
        CallCallee::Member { property, .. } => Some(property),
        CallCallee::Constructor { name, .. } => name.as_deref(),
        _ => None,
    }
}

#[cfg(all(test, feature = "lang-typescript"))]
mod tests;
