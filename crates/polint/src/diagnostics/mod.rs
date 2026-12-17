use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, IsTerminal};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

#[cfg(feature = "engine")]
mod engine;
#[cfg(feature = "engine")]
pub(crate) use engine::*;

#[cfg(feature = "engine")]
pub(crate) use crate::internal_core::diagnostic_fingerprint;
#[cfg(feature = "engine")]
pub(crate) use crate::internal_core::fingerprint;
pub use crate::internal_core::{
    Diagnostic, DiagnosticRange as TextRange, Evidence, Fix, Label, Severity, StructuredEvidenceV1,
    Suggestion,
};

/// Public URL of [`PolintReport`] JSON Schema (v1); embedded in `--format json` when present.
pub const POLINT_REPORT_JSON_SCHEMA_V1_URL: &str =
    "https://raw.githubusercontent.com/oaiz-io/polint/main/docs/schemas/polint-report-v1.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OutputFormat {
    Human,
    Github,
    Json,
    Sarif,
    AiFriendly,
}

/// Metadata embedded in `--format json` output (`PolintReport.tool`).
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct JsonReportMeta<'a> {
    pub tool_name: &'a str,
    pub tool_version: &'a str,
}

/// When to emit ANSI colors for `--format human` (honors `NO_COLOR` when [`ColorChoice::Auto`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ColorChoice {
    #[default]
    Auto,
    Always,
    Never,
}

impl ColorChoice {
    pub fn use_ansi_colors(self) -> bool {
        match self {
            ColorChoice::Never => false,
            ColorChoice::Always => true,
            ColorChoice::Auto => {
                io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct RenderOpts<'a> {
    pub json: JsonReportMeta<'a>,
    pub color: ColorChoice,
    /// Indexed by `Diagnostic.file`-style relative paths for human code snippets.
    pub sources: Option<&'a BTreeMap<String, Arc<str>>>,
    /// Per-rule execution telemetry embedded in `--format json` summary.
    #[cfg(feature = "engine")]
    pub(crate) rule_execution: &'a [RuleExecutionRow],
    /// Per-provider outcomes and per-budget trips for the same summary.
    #[cfg(feature = "engine")]
    pub(crate) run_summary: &'a RunSummary,
    /// When `true`, `--format json` retains opt-in per-rule timing fields
    /// (`elapsed_us`). Defaults to `false` so plain `--format json` remains
    /// byte-stable across runs.
    #[cfg(feature = "engine")]
    pub(crate) include_timings: bool,
}

/// Tool identity in a [`PolintReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PolintToolInfo {
    pub name: String,
    pub version: String,
}

/// Versioned JSON report for `--format json` and repo-local rule host subprocesses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PolintReport {
    pub version: u32,
    pub tool: PolintToolInfo,
    pub diagnostics: Vec<Diagnostic>,
}

/// Parse stdout from a `polint-local-rules check --format json` process.
pub fn diagnostics_from_json_report(s: &str) -> Result<Vec<Diagnostic>, serde_json::Error> {
    let report: PolintReport = serde_json::from_str(s)?;
    Ok(report.diagnostics)
}

pub(crate) fn sort_diagnostics(diagnostics: &mut [Diagnostic]) {
    crate::internal_core::sort_by_dyn(diagnostics, |a, b| {
        (
            a.file.as_str(),
            a.range.start_line,
            a.range.start_col,
            diagnostic_sort_priority(a),
            a.rule_id.as_str(),
            a.message.as_str(),
            a.stable_fingerprint.as_str(),
        )
            .cmp(&(
                b.file.as_str(),
                b.range.start_line,
                b.range.start_col,
                diagnostic_sort_priority(b),
                b.rule_id.as_str(),
                b.message.as_str(),
                b.stable_fingerprint.as_str(),
            ))
    });
}

fn diagnostic_sort_priority(diagnostic: &Diagnostic) -> u8 {
    if diagnostic.rule_id == "polint/capability" {
        0
    } else {
        1
    }
}

pub(crate) fn dedupe_diagnostics(diagnostics: Vec<Diagnostic>) -> Vec<Diagnostic> {
    let mut diagnostics = diagnostics;
    sort_diagnostics(&mut diagnostics);
    let mut seen = BTreeSet::new();
    diagnostics
        .into_iter()
        .filter(|diagnostic| seen.insert(diagnostic.stable_fingerprint.clone()))
        .collect()
}
