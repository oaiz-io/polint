//! What a run says about the corrections it read.

use serde::Serialize;

use super::format::{CorrectionsFile, Edge, MadeBy, printable};
use super::join::{FileReport, InstallReport, Outcome, Report, State};
use crate::analysis_neutral::calls::facts::{CallPrecision, ClaimTier};
use crate::diagnostics::{Diagnostic, TextRange};

pub(crate) const STATUS_SCHEMA_URL: &str = "https://raw.githubusercontent.com/oaiz-io/polint/main/docs/schemas/polint-corrections-status-v1.json";
/// The most out-of-date edges the human report lists for one installed copy.
const LISTED: usize = 20;
/// The longest text of a file, a package or a driver printed on one line.
const PRINTED: usize = 120;

/// One count for each state of an edge.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct Counts {
    pub(crate) applied: usize,
    pub(crate) already_found: usize,
    pub(crate) out_of_date: usize,
}

impl InstallReport {
    /// The counts of the added and of the rejected edges, and how many edges are
    /// in code this run did not analyse.
    fn counts(&self, file: &CorrectionsFile) -> (Counts, Counts, usize) {
        let mut counts = [Counts::default(); 2];
        let mut not_analysed = 0;
        for (at, outcome) in self.outcomes.iter().enumerate() {
            let counts = &mut counts[usize::from(at >= file.added.len())];
            match outcome.state {
                State::Applied => counts.applied += 1,
                State::AlreadyFound => counts.already_found += 1,
                State::OutOfDate => counts.out_of_date += 1,
                State::NotAnalysed => not_analysed += 1,
            }
        }
        (counts[0], counts[1], not_analysed)
    }

    fn edges<'a>(
        &'a self,
        file: &'a CorrectionsFile,
    ) -> impl Iterator<Item = (bool, usize, &'a Edge, Outcome)> {
        let added = file.added.iter().enumerate().map(|edge| (true, edge));
        let rejected = file.rejected.iter().enumerate().map(|edge| (false, edge));
        added
            .chain(rejected)
            .zip(&self.outcomes)
            .map(|((added, (index, edge)), outcome)| (added, index, edge, *outcome))
    }
}

impl Report {
    /// Whether a file could not be used.
    pub(crate) fn has_problem(&self) -> bool {
        self.refused.is_some() || self.files.iter().any(|file| file.file.content.is_err())
    }

    /// What `check` says: nothing when every edge is applied or already found,
    /// else one line for each file.
    pub(crate) fn diagnostics(&self) -> Vec<Diagnostic> {
        let at = |make: fn(String, String, TextRange, String) -> Diagnostic, file: &str, text| {
            make(
                "polint/corrections".to_string(),
                printable(file, PRINTED),
                TextRange::point(1, 1),
                text,
            )
        };
        let warning = |rule, file, range, text| Diagnostic::warning(rule, file, range, text);
        let info = |rule, file, range, text| Diagnostic::info(rule, file, range, text);
        if let Some(refused) = &self.refused {
            return vec![at(
                warning,
                super::format::CORRECTIONS_DIRECTORY,
                format!("no correction is used: {}", printable(refused, PRINTED)),
            )];
        }
        let mut diagnostics = Vec::new();
        for report in &self.files {
            let name = &report.file.name;
            let content = match &report.file.content {
                Ok(content) => content,
                Err(problem) => {
                    diagnostics.push(at(
                        warning,
                        name,
                        format!("this file is not used: {}", printable(problem, PRINTED)),
                    ));
                    continue;
                }
            };
            let mut said = Vec::new();
            if report.installs.is_empty() {
                said.push(format!(
                    "{} is not in this check, so no correction for it is used",
                    printable(&content.package.name, PRINTED)
                ));
            }
            let mut out_of_date = 0;
            for install in &report.installs {
                let (added, rejected, _) = install.counts(content);
                out_of_date += added.out_of_date + rejected.out_of_date;
            }
            if out_of_date > 0 {
                said.push(format!(
                    "{out_of_date} corrections are out of date and not used"
                ));
            }
            if !said.is_empty() {
                diagnostics.push(at(
                    info,
                    name,
                    format!("{}; see `polint corrections status`", said.join("; ")),
                ));
            }
        }
        diagnostics
    }

    pub(crate) fn human(&self) -> String {
        if let Some(refused) = &self.refused {
            return format!("No correction is used: {}\n", printable(refused, PRINTED));
        }
        if self.files.is_empty() {
            return format!(
                "No corrections files in {}\n",
                super::format::CORRECTIONS_DIRECTORY
            );
        }
        self.files.iter().map(FileReport::human).collect()
    }

    pub(crate) fn json(&self) -> serde_json::Result<String> {
        serde_json::to_string_pretty(&StatusWire {
            version: 1,
            schema: STATUS_SCHEMA_URL,
            problem: self.refused.as_deref(),
            files: self.files.iter().map(FileWire::new).collect(),
        })
    }
}

impl FileReport {
    fn human(&self) -> String {
        let name = printable(&self.file.name, PRINTED);
        let content = match &self.file.content {
            Ok(content) => content,
            Err(problem) => return format!("{name}\n  not used: {}\n", printable(problem, 400)),
        };
        let maker = match &content.made_by {
            MadeBy::Recording { .. } => "recorded".to_string(),
            MadeBy::Review { who } => format!("reviewed by {}", printable(who, PRINTED)),
        };
        let package = &content.package;
        if self.installs.is_empty() {
            return format!(
                "{name}  ({maker})\n  {}@{}: not in this check. Is it installed, and does \
                 `[languages.ts]` in .polint.toml have `package_graphs = true` or `entries`?\n",
                package.name, package.version
            );
        }
        let mut out = String::new();
        for install in &self.installs {
            let installed = format!(
                "{}@{} in {}",
                package.name,
                printable(&install.version, PRINTED),
                printable(&install.root, PRINTED)
            );
            out.push_str(&format!("{name}  ({maker}; installed: {installed})\n"));
            if !install.digest_matches && install.version == package.version {
                out.push_str("  the installed sources differ from the ones it was made for\n");
            }
            let (added, rejected, not_analysed) = install.counts(content);
            for (label, counts, any) in [
                ("added", added, !content.added.is_empty()),
                ("rejected", rejected, !content.rejected.is_empty()),
            ] {
                if any {
                    out.push_str(&format!(
                        "  {label}: {} applied, {} already found, {} out of date\n",
                        counts.applied, counts.already_found, counts.out_of_date
                    ));
                }
            }
            if not_analysed > 0 {
                out.push_str(&format!(
                    "  not in this check: {not_analysed} edges in files that were not analysed\n"
                ));
            }
            let refuted = |(added, _, _, outcome): &(bool, usize, &Edge, Outcome)| {
                !added
                    && outcome.state == State::Applied
                    && outcome
                        .engine
                        .is_some_and(|precision| precision.tier() == ClaimTier::Exact)
            };
            let exact = install.edges(content).filter(refuted).collect::<Vec<_>>();
            if !exact.is_empty() {
                out.push_str(
                    "  rejected, but the engine claims it as exact; one of them is wrong:\n",
                );
                push_edges(&mut out, &exact);
            }
            let late = install
                .edges(content)
                .filter(|(_, _, _, outcome)| outcome.state == State::OutOfDate)
                .collect::<Vec<_>>();
            if !late.is_empty() {
                out.push_str("  out of date:\n");
                push_edges(&mut out, &late);
            }
        }
        out
    }
}

fn push_edges(out: &mut String, edges: &[(bool, usize, &Edge, Outcome)]) {
    for (added, _, edge, outcome) in edges.iter().take(LISTED) {
        out.push_str(&format!(
            "    {} {}:{}  {} -> {}\n",
            if *added { "added" } else { "rejected" },
            printable(&edge.call.within.file, PRINTED),
            edge.call.line,
            printable(&edge.call.text, 60),
            printable(&edge.target.function, PRINTED),
        ));
        if let Some(reason) = reason(outcome) {
            out.push_str(&format!("      {reason}\n"));
        }
    }
    if edges.len() > LISTED {
        out.push_str(&format!(
            "    … ({} more; use --format json)\n",
            edges.len() - LISTED
        ));
    }
}

fn reason(outcome: &Outcome) -> Option<String> {
    let reason = outcome.reason?;
    Some(match outcome.part {
        Some(part) => format!("{part}: {reason}"),
        None => reason.to_string(),
    })
}

#[derive(Serialize)]
struct StatusWire<'a> {
    version: u32,
    schema: &'static str,
    /// Why no correction is used at all.
    problem: Option<&'a str>,
    files: Vec<FileWire<'a>>,
}

#[derive(Serialize)]
struct FileWire<'a> {
    file: &'a str,
    /// Why the file is not used.
    problem: Option<&'a str>,
    made_by: Option<&'static str>,
    package: Option<PackageWire<'a>>,
    installs: Vec<InstallWire<'a>>,
}

#[derive(Serialize)]
struct PackageWire<'a> {
    name: &'a str,
    version: &'a str,
}

#[derive(Serialize)]
struct InstallWire<'a> {
    root: &'a str,
    version: &'a str,
    digest_matches: bool,
    /// Whether the file was made for another version or other sources.
    carried: bool,
    added: Counts,
    rejected: Counts,
    /// Edges in files that the check did not analyse. They are not listed.
    not_in_this_check: usize,
    edges: Vec<EdgeWire<'a>>,
}

#[derive(Serialize)]
struct EdgeWire<'a> {
    kind: &'static str,
    /// The position in the file's list of that kind, from 0.
    index: usize,
    state: &'static str,
    reason: Option<String>,
    engine_precision: Option<&'static str>,
    call: PlaceWire<'a>,
    target: PlaceWire<'a>,
}

#[derive(Serialize)]
struct PlaceWire<'a> {
    file: &'a str,
    line: u32,
    text: &'a str,
}

impl<'a> FileWire<'a> {
    fn new(report: &'a FileReport) -> Self {
        let content = report.file.content.as_ref();
        Self {
            file: &report.file.name,
            problem: content.err().map(String::as_str),
            made_by: content.ok().map(|content| match &content.made_by {
                MadeBy::Recording { .. } => "recording",
                MadeBy::Review { .. } => "review",
            }),
            package: content.ok().map(|content| PackageWire {
                name: &content.package.name,
                version: &content.package.version,
            }),
            installs: content
                .map(|content| {
                    report
                        .installs
                        .iter()
                        .map(|install| InstallWire::new(install, content))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
}

impl<'a> InstallWire<'a> {
    fn new(install: &'a InstallReport, content: &'a CorrectionsFile) -> Self {
        let (added, rejected, not_in_this_check) = install.counts(content);
        Self {
            root: &install.root,
            version: &install.version,
            digest_matches: install.digest_matches,
            carried: !install.current,
            added,
            rejected,
            not_in_this_check,
            edges: install
                .edges(content)
                .filter_map(|(added, index, edge, outcome)| {
                    let state = match outcome.state {
                        State::Applied => "applied",
                        State::AlreadyFound => "already_found",
                        State::OutOfDate => "out_of_date",
                        State::NotAnalysed => return None,
                    };
                    Some(EdgeWire {
                        kind: if added { "added" } else { "rejected" },
                        index,
                        state,
                        reason: reason(&outcome),
                        engine_precision: outcome.engine.map(precision_label),
                        call: PlaceWire {
                            file: &edge.call.within.file,
                            line: edge.call.line,
                            text: &edge.call.text,
                        },
                        target: PlaceWire {
                            file: &edge.target.file,
                            line: edge.target.line,
                            text: &edge.target.function,
                        },
                    })
                })
                .collect(),
        }
    }
}

/// The precision as the call-graph view gives it.
fn precision_label(precision: CallPrecision) -> &'static str {
    match precision {
        CallPrecision::Exact => "exact",
        CallPrecision::SetupAware => "setup_aware",
        CallPrecision::Conservative | CallPrecision::Ambiguous => "conservative",
        CallPrecision::Heuristic | CallPrecision::Unknown | CallPrecision::Unsupported => {
            "heuristic"
        }
    }
}
