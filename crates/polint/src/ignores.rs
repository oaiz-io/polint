use crate::config::IgnoreConfig;
use crate::core::{AnalysisDb, SourceFile, rule_id_matches};
use crate::diagnostics::{Diagnostic, TextRange};
use rayon::prelude::*;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};

const PARALLEL_IGNORE_MIN_FILES: usize = 16;
const SELECTOR_BUCKET_INDEX_THRESHOLD: usize = 8;
const RANGE_LEAF_SIZE: usize = 8;

pub(crate) const POLINT_IGNORES_JSON_SCHEMA_V1_URL: &str =
    "https://raw.githubusercontent.com/oaiz-io/polint/main/docs/schemas/polint-ignores-v1.json";

const DIRECTIVE_PREFIX: &str = "polint-ignore-";
const UNUSED_IGNORE_RULE_ID: &str = "polint/unused-ignore";
const MALFORMED_IGNORE_RULE_ID: &str = "polint/malformed-ignore";
const MISSING_REASON_RULE_ID: &str = "polint/ignore-missing-reason";

#[derive(Debug, Clone)]
pub(crate) struct IgnoreApplication {
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) report: IgnoreReport,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct IgnoreReport {
    pub(crate) version: u32,
    pub(crate) schema: &'static str,
    pub(crate) summary: IgnoreSummary,
    pub(crate) directives: Vec<IgnoreDirectiveReport>,
    pub(crate) by_rule: Vec<IgnoreRuleSummary>,
    pub(crate) by_file: Vec<IgnoreFileSummary>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct IgnoreSummary {
    pub(crate) directives: usize,
    pub(crate) active: usize,
    pub(crate) unused: usize,
    pub(crate) malformed: usize,
    pub(crate) missing_reasons: usize,
    pub(crate) suppressed_diagnostics: usize,
    pub(crate) rules: usize,
    pub(crate) files: usize,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct IgnoreDirectiveReport {
    pub(crate) file: String,
    pub(crate) line: u32,
    pub(crate) column: u32,
    pub(crate) kind: String,
    pub(crate) selectors: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    pub(crate) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) problem: Option<String>,
    pub(crate) suppressed: Vec<IgnoredDiagnostic>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct IgnoredDiagnostic {
    pub(crate) rule_id: String,
    pub(crate) fingerprint: String,
    pub(crate) file: String,
    pub(crate) range: TextRange,
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct IgnoreRuleSummary {
    pub(crate) rule_id: String,
    pub(crate) directives: usize,
    pub(crate) active_directives: usize,
    pub(crate) unused_directives: usize,
    pub(crate) suppressed_diagnostics: usize,
    pub(crate) files: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct IgnoreFileSummary {
    pub(crate) file: String,
    pub(crate) directives: usize,
    pub(crate) active: usize,
    pub(crate) unused: usize,
    pub(crate) malformed: usize,
    pub(crate) missing_reasons: usize,
    pub(crate) suppressed_diagnostics: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IgnoreKind {
    Line,
    NextLine,
    Start,
    End,
    File,
}

impl IgnoreKind {
    fn parse(suffix: &str) -> Option<Self> {
        match suffix {
            "line" => Some(Self::Line),
            "next-line" => Some(Self::NextLine),
            "start" => Some(Self::Start),
            "end" => Some(Self::End),
            "file" => Some(Self::File),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Line => "line",
            Self::NextLine => "next-line",
            Self::Start => "start",
            Self::End => "end",
            Self::File => "file",
        }
    }

    fn is_suppressing(self) -> bool {
        matches!(self, Self::Line | Self::NextLine | Self::Start | Self::File)
    }
}

#[derive(Debug, Clone)]
enum IgnoreTarget {
    Line(u32),
    File,
    Range { start: u32, end: u32 },
}

#[derive(Debug, Clone)]
struct IgnoreDirective {
    file: String,
    line: u32,
    column: u32,
    kind: IgnoreKind,
    selectors: Vec<String>,
    reason: Option<String>,
    target: Option<IgnoreTarget>,
    problem: Option<String>,
    missing_reason: bool,
    suppressed: Vec<IgnoredDiagnostic>,
}

impl IgnoreDirective {
    #[cfg(test)]
    fn suppresses(&self, diagnostic: &Diagnostic) -> bool {
        if self.problem.is_some() || !self.kind.is_suppressing() {
            return false;
        }
        if diagnostic.file != self.file || !is_policy_diagnostic(&diagnostic.rule_id) {
            return false;
        }
        if !self.matches_rule(&diagnostic.rule_id) {
            return false;
        }
        match self.target {
            Some(IgnoreTarget::Line(line)) => diagnostic.range.start_line == line,
            Some(IgnoreTarget::File) => true,
            Some(IgnoreTarget::Range { start, end }) => {
                start <= end
                    && diagnostic.range.start_line >= start
                    && diagnostic.range.start_line <= end
            }
            None => false,
        }
    }

    fn matches_rule(&self, rule_id: &str) -> bool {
        self.selectors
            .iter()
            .any(|selector| selector_matches_rule(selector, rule_id))
    }

    fn status(&self) -> Option<&'static str> {
        if self.problem.is_some() {
            return Some("malformed");
        }
        if self.kind == IgnoreKind::End {
            return None;
        }
        if self.missing_reason {
            return Some("missing_reason");
        }
        if self.suppressed.is_empty() {
            return Some("unused");
        }
        Some("active")
    }
}

fn selector_matches_rule(selector: &str, rule_id: &str) -> bool {
    if selector == "*" {
        return true;
    }
    if let Some(prefix) = selector.strip_suffix("/*") {
        return rule_id
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'));
    }
    selector == rule_id
}

struct CommentSpan<'a> {
    line: u32,
    column: u32,
    text: &'a str,
}

enum SelectorBucket<'a> {
    Small(Vec<usize>),
    Indexed {
        exact: HashMap<&'a str, usize>,
        wildcards: Vec<usize>,
        first_match_all: Option<usize>,
    },
}

impl<'a> Default for SelectorBucket<'a> {
    fn default() -> Self {
        Self::Small(Vec::new())
    }
}

impl<'a> SelectorBucket<'a> {
    fn push(&mut self, directive_idx: usize, directives: &'a [IgnoreDirective]) {
        match self {
            Self::Small(indices) => {
                indices.push(directive_idx);
                if indices.len() > SELECTOR_BUCKET_INDEX_THRESHOLD {
                    let existing = std::mem::take(indices);
                    let mut promoted = Self::Indexed {
                        exact: HashMap::with_capacity(existing.len()),
                        wildcards: Vec::new(),
                        first_match_all: None,
                    };
                    for idx in existing {
                        promoted.push(idx, directives);
                    }
                    *self = promoted;
                }
            }
            Self::Indexed {
                exact,
                wildcards,
                first_match_all,
            } => {
                if first_match_all.is_some() {
                    return;
                }
                let mut pushed_wildcard = false;
                for selector in &directives[directive_idx].selectors {
                    if selector == "*" {
                        *first_match_all = Some(directive_idx);
                        return;
                    }
                    if selector.ends_with("/*") {
                        if !pushed_wildcard {
                            wildcards.push(directive_idx);
                            pushed_wildcard = true;
                        }
                    } else {
                        exact.entry(selector.as_str()).or_insert(directive_idx);
                    }
                }
            }
        }
    }

    fn first_match(
        &self,
        directives: &[IgnoreDirective],
        rule_id: &str,
        limit: Option<usize>,
    ) -> Option<usize> {
        match self {
            Self::Small(indices) => {
                for &idx in indices {
                    if limit.is_some_and(|lim| idx >= lim) {
                        break;
                    }
                    if directives[idx].matches_rule(rule_id) {
                        return Some(idx);
                    }
                }
                None
            }
            Self::Indexed {
                exact,
                wildcards,
                first_match_all,
            } => {
                let mut best = (*first_match_all).filter(|&idx| limit.is_none_or(|lim| idx < lim));
                if let Some(&exact_idx) = exact.get(rule_id)
                    && limit.is_none_or(|lim| exact_idx < lim)
                    && best.is_none_or(|b| exact_idx < b)
                {
                    best = Some(exact_idx);
                }
                let cutoff = match (best, limit) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                for &idx in wildcards {
                    if cutoff.is_some_and(|lim| idx >= lim) {
                        break;
                    }
                    if directives[idx].matches_rule(rule_id) {
                        return Some(idx);
                    }
                }
                best
            }
        }
    }
}

#[derive(Clone, Copy)]
struct RangeEntry {
    start: u32,
    end: u32,
    directive_idx: usize,
}

#[derive(Default)]
struct RangeIndex {
    entries: Vec<RangeEntry>,
    tree_max_end: Vec<u32>,
}

impl RangeIndex {
    fn build(&mut self) {
        if self.entries.len() <= RANGE_LEAF_SIZE {
            return;
        }
        debug_assert!(
            self.entries
                .windows(2)
                .all(|pair| pair[0].start <= pair[1].start
                    && pair[0].directive_idx < pair[1].directive_idx)
        );
        self.tree_max_end.resize(self.entries.len() * 4, 0);
        build_range_tree(
            &self.entries,
            &mut self.tree_max_end,
            0,
            0,
            self.entries.len(),
        );
    }

    fn first_match(
        &self,
        directives: &[IgnoreDirective],
        line: u32,
        rule_id: &str,
        limit: Option<usize>,
    ) -> Option<usize> {
        if self.entries.is_empty() {
            return None;
        }
        if self.entries.len() <= RANGE_LEAF_SIZE {
            for entry in &self.entries {
                if entry.start > line || limit.is_some_and(|lim| entry.directive_idx >= lim) {
                    break;
                }
                if line <= entry.end && directives[entry.directive_idx].matches_rule(rule_id) {
                    return Some(entry.directive_idx);
                }
            }
            return None;
        }

        let mut stack = [(0usize, 0usize, 0usize); 64];
        let mut top = 1usize;
        stack[0] = (0, 0, self.entries.len());
        while top > 0 {
            top -= 1;
            let (node, lo, hi) = stack[top];
            if self.entries[lo].start > line
                || self.tree_max_end[node] < line
                || limit.is_some_and(|lim| self.entries[lo].directive_idx >= lim)
            {
                continue;
            }
            if hi - lo <= RANGE_LEAF_SIZE {
                for entry in &self.entries[lo..hi] {
                    if entry.start > line || limit.is_some_and(|lim| entry.directive_idx >= lim) {
                        break;
                    }
                    if line <= entry.end && directives[entry.directive_idx].matches_rule(rule_id) {
                        // Left-to-right DFS visits leaves in strictly ascending
                        // `directive_idx` order, so the first match is minimal.
                        return Some(entry.directive_idx);
                    }
                }
                continue;
            }
            let mid = lo + (hi - lo) / 2;
            stack[top] = (node * 2 + 2, mid, hi);
            top += 1;
            stack[top] = (node * 2 + 1, lo, mid);
            top += 1;
        }
        None
    }
}

fn build_range_tree(
    entries: &[RangeEntry],
    tree_max_end: &mut [u32],
    node: usize,
    lo: usize,
    hi: usize,
) -> u32 {
    let max_end = if hi - lo <= RANGE_LEAF_SIZE {
        entries[lo..hi]
            .iter()
            .map(|entry| entry.end)
            .max()
            .unwrap_or(0)
    } else {
        let mid = lo + (hi - lo) / 2;
        let left_max = build_range_tree(entries, tree_max_end, node * 2 + 1, lo, mid);
        let right_max = build_range_tree(entries, tree_max_end, node * 2 + 2, mid, hi);
        left_max.max(right_max)
    };
    tree_max_end[node] = max_end;
    max_end
}

#[derive(Default)]
struct FileDirectiveIndex<'a> {
    file_scope: SelectorBucket<'a>,
    by_line: HashMap<u32, SelectorBucket<'a>>,
    ranges: RangeIndex,
}

impl<'a> FileDirectiveIndex<'a> {
    fn first_match(
        &self,
        directives: &[IgnoreDirective],
        line: u32,
        rule_id: &str,
    ) -> Option<usize> {
        let mut best = self.file_scope.first_match(directives, rule_id, None);
        if let Some(line_bucket) = self.by_line.get(&line)
            && let Some(idx) = line_bucket.first_match(directives, rule_id, best)
        {
            best = Some(idx);
        }
        if let Some(idx) = self.ranges.first_match(directives, line, rule_id, best) {
            best = Some(idx);
        }
        best
    }
}

struct DirectiveIndex<'a> {
    by_file: HashMap<&'a str, FileDirectiveIndex<'a>>,
}

impl<'a> DirectiveIndex<'a> {
    fn build(directives: &'a [IgnoreDirective]) -> Self {
        let mut by_file: HashMap<&'a str, FileDirectiveIndex<'a>> = HashMap::new();
        for (idx, directive) in directives.iter().enumerate() {
            if directive.problem.is_some() || !directive.kind.is_suppressing() {
                continue;
            }
            let Some(target) = &directive.target else {
                continue;
            };
            match *target {
                IgnoreTarget::File => {
                    by_file
                        .entry(directive.file.as_str())
                        .or_default()
                        .file_scope
                        .push(idx, directives);
                }
                IgnoreTarget::Line(line) => {
                    by_file
                        .entry(directive.file.as_str())
                        .or_default()
                        .by_line
                        .entry(line)
                        .or_default()
                        .push(idx, directives);
                }
                IgnoreTarget::Range { start, end } if start <= end => {
                    by_file
                        .entry(directive.file.as_str())
                        .or_default()
                        .ranges
                        .entries
                        .push(RangeEntry {
                            start,
                            end,
                            directive_idx: idx,
                        });
                }
                IgnoreTarget::Range { .. } => {}
            }
        }
        for file_index in by_file.values_mut() {
            file_index.ranges.build();
        }
        Self { by_file }
    }

    fn first_suppressing_directive(
        &self,
        directives: &[IgnoreDirective],
        diagnostic: &Diagnostic,
    ) -> Option<usize> {
        if !is_policy_diagnostic(&diagnostic.rule_id) {
            return None;
        }
        let file_index = self.by_file.get(diagnostic.file.as_str())?;
        file_index.first_match(directives, diagnostic.range.start_line, &diagnostic.rule_id)
    }
}

pub(crate) fn apply_ignores(
    db: &AnalysisDb,
    diagnostics: Vec<Diagnostic>,
    config: &IgnoreConfig,
) -> IgnoreApplication {
    apply_ignores_with_jobs(db, diagnostics, config, crate::jobs::resolved_job_count())
}

/// Applies ignore directives and emits ignore health diagnostics without
/// materializing the full [`IgnoreReport`] when the caller discards it.
pub(crate) fn apply_ignores_diagnostics(
    db: &AnalysisDb,
    diagnostics: Vec<Diagnostic>,
    config: &IgnoreConfig,
) -> Vec<Diagnostic> {
    let (kept, _) = apply_ignores_core(
        db,
        diagnostics,
        config,
        crate::jobs::resolved_job_count(),
        false,
    );
    kept
}

fn apply_ignores_with_jobs(
    db: &AnalysisDb,
    diagnostics: Vec<Diagnostic>,
    config: &IgnoreConfig,
    jobs: usize,
) -> IgnoreApplication {
    let (diagnostics, report) = apply_ignores_core(db, diagnostics, config, jobs, true);
    IgnoreApplication {
        diagnostics,
        report: report.unwrap_or_else(|| build_report(&[])),
    }
}

fn apply_ignores_core(
    db: &AnalysisDb,
    diagnostics: Vec<Diagnostic>,
    config: &IgnoreConfig,
    jobs: usize,
    include_report: bool,
) -> (Vec<Diagnostic>, Option<IgnoreReport>) {
    let mut directives = collect_directives_with_jobs(db, config, jobs);
    let diagnostics = crate::diagnostics::dedupe_diagnostics(diagnostics);
    if directives.is_empty() {
        let report = include_report.then(|| build_report(&directives));
        return (diagnostics, report);
    }

    let mut suppressed_matches: Vec<(usize, IgnoredDiagnostic)> = Vec::new();
    let mut kept = Vec::with_capacity(diagnostics.len());
    {
        let index = DirectiveIndex::build(&directives);
        for diagnostic in diagnostics {
            if let Some(directive_idx) = index.first_suppressing_directive(&directives, &diagnostic)
            {
                suppressed_matches.push((
                    directive_idx,
                    IgnoredDiagnostic {
                        rule_id: diagnostic.rule_id,
                        fingerprint: diagnostic.stable_fingerprint,
                        file: diagnostic.file,
                        range: diagnostic.range,
                    },
                ));
            } else {
                kept.push(diagnostic);
            }
        }
    }
    for (directive_idx, suppressed) in suppressed_matches {
        directives[directive_idx].suppressed.push(suppressed);
    }

    kept.extend(ignore_health_diagnostics(&directives));
    let report = include_report.then(|| build_report(&directives));
    (kept, report)
}

pub(crate) fn filter_report(report: &IgnoreReport, filters: &[String]) -> IgnoreReport {
    if filters.is_empty() {
        return report.clone();
    }
    let directives = report
        .directives
        .iter()
        .filter(|directive| directive_matches_filters(directive, filters))
        .map(|directive| {
            let mut directive = directive.clone();
            directive.suppressed.retain(|suppressed| {
                filters
                    .iter()
                    .any(|filter| rule_id_matches(filter, &suppressed.rule_id))
            });
            directive
        })
        .collect::<Vec<_>>();
    build_public_report(directives)
}

pub(crate) fn render_ignore_report_human(
    report: &IgnoreReport,
    stat: bool,
    shortstat: bool,
) -> String {
    let mut out = String::new();
    if shortstat {
        out.push_str(&format_shortstat(report));
        out.push('\n');
    }
    if stat {
        if !shortstat {
            out.push_str(&format_shortstat(report));
            out.push('\n');
        }
        out.push_str(&format_stat_tables(report));
        return out;
    }
    if shortstat {
        return out;
    }
    if report.directives.is_empty() {
        out.push_str("No polint ignore directives found.\n");
        return out;
    }
    for directive in &report.directives {
        let selectors = if directive.selectors.is_empty() {
            "<none>".to_string()
        } else {
            directive.selectors.join(",")
        };
        let reason = directive
            .reason
            .as_deref()
            .map(|reason| format!(" reason=\"{reason}\""))
            .unwrap_or_default();
        let problem = directive
            .problem
            .as_deref()
            .map(|problem| format!(" problem=\"{problem}\""))
            .unwrap_or_default();
        out.push_str(&format!(
            "{}:{}:{} {} {} {} suppressed={}{}{}\n",
            directive.file,
            directive.line,
            directive.column,
            directive.kind,
            selectors,
            directive.status,
            directive.suppressed.len(),
            reason,
            problem
        ));
    }
    out
}

fn format_shortstat(report: &IgnoreReport) -> String {
    format!(
        "{} directives, {} active, {} unused, {} malformed, {} missing reasons, {} suppressed diagnostics across {} files and {} rules",
        report.summary.directives,
        report.summary.active,
        report.summary.unused,
        report.summary.malformed,
        report.summary.missing_reasons,
        report.summary.suppressed_diagnostics,
        report.summary.files,
        report.summary.rules
    )
}

fn format_stat_tables(report: &IgnoreReport) -> String {
    let mut out = String::new();
    if !report.by_rule.is_empty() {
        out.push_str("\nBy rule\n");
        for rule in &report.by_rule {
            out.push_str(&format!(
                "  {}: directives={}, active={}, unused={}, suppressed={}, files={}\n",
                rule.rule_id,
                rule.directives,
                rule.active_directives,
                rule.unused_directives,
                rule.suppressed_diagnostics,
                rule.files.join(",")
            ));
        }
    }
    if !report.by_file.is_empty() {
        out.push_str("\nBy file\n");
        for file in &report.by_file {
            out.push_str(&format!(
                "  {}: directives={}, active={}, unused={}, malformed={}, missing_reasons={}, suppressed={}\n",
                file.file,
                file.directives,
                file.active,
                file.unused,
                file.malformed,
                file.missing_reasons,
                file.suppressed_diagnostics
            ));
        }
    }
    out
}

#[cfg(test)]
fn collect_directives(db: &AnalysisDb, config: &IgnoreConfig) -> Vec<IgnoreDirective> {
    collect_directives_with_jobs(db, config, crate::jobs::resolved_job_count())
}

fn collect_directives_with_jobs(
    db: &AnalysisDb,
    config: &IgnoreConfig,
    jobs: usize,
) -> Vec<IgnoreDirective> {
    let files = db.files();
    let mut directives = if jobs <= 1 || files.len() < PARALLEL_IGNORE_MIN_FILES {
        let mut out = Vec::new();
        for file in files {
            out.extend(collect_file_directives(file, config));
        }
        out
    } else {
        // Indexed parallel collection preserves each file's slot in `db.files()`
        // so merging and stable-sorting match serial order deterministically.
        let per_file: Vec<Vec<IgnoreDirective>> = files
            .par_iter()
            .map(|file| collect_file_directives(file, config))
            .collect();
        let total: usize = per_file.iter().map(Vec::len).sum();
        let mut out = Vec::with_capacity(total);
        for bucket in per_file {
            out.extend(bucket);
        }
        out
    };
    directives.sort_by(|a, b| {
        (a.file.as_str(), a.line, a.column).cmp(&(b.file.as_str(), b.line, b.column))
    });
    pair_block_directives(&mut directives);
    directives
}

fn collect_file_directives(file: &SourceFile, config: &IgnoreConfig) -> Vec<IgnoreDirective> {
    if !file.source.contains(DIRECTIVE_PREFIX) {
        return Vec::new();
    }
    let mut cached_first_code_line: Option<Option<u32>> = None;
    let mut directives = Vec::new();
    for_each_comment(&file.source, |comment| {
        parse_comment_directives(
            file,
            comment,
            config,
            &mut cached_first_code_line,
            &mut directives,
        );
    });
    directives
}

fn pair_block_directives(directives: &mut [IgnoreDirective]) {
    let mut stack: BTreeMap<(String, Vec<String>), Vec<usize>> = BTreeMap::new();
    for idx in 0..directives.len() {
        if directives[idx].problem.is_some() {
            continue;
        }
        match directives[idx].kind {
            IgnoreKind::Start => {
                let key = (
                    directives[idx].file.clone(),
                    directives[idx].selectors.clone(),
                );
                stack.entry(key).or_default().push(idx);
            }
            IgnoreKind::End => {
                let key = (
                    directives[idx].file.clone(),
                    directives[idx].selectors.clone(),
                );
                if let Some(start_idx) = stack.get_mut(&key).and_then(Vec::pop) {
                    let start_line = directives[start_idx].line + 1;
                    let end_line = directives[idx].line.saturating_sub(1);
                    directives[start_idx].target = Some(IgnoreTarget::Range {
                        start: start_line,
                        end: end_line,
                    });
                } else {
                    directives[idx].problem = Some(
                        "ignore end has no matching ignore start with the same selectors"
                            .to_string(),
                    );
                }
            }
            IgnoreKind::Line | IgnoreKind::NextLine | IgnoreKind::File => {}
        }
    }

    for indices in stack.into_values() {
        for idx in indices {
            directives[idx].target = None;
            directives[idx].problem = Some("ignore start has no matching ignore end".to_string());
        }
    }
}

fn parse_comment_directives(
    file: &SourceFile,
    comment: CommentSpan<'_>,
    config: &IgnoreConfig,
    cached_first_code_line: &mut Option<Option<u32>>,
    directives: &mut Vec<IgnoreDirective>,
) {
    for (line_offset, line_text) in comment.text.lines().enumerate() {
        let mut search_start = 0usize;
        while let Some(relative_pos) = line_text[search_start..].find(DIRECTIVE_PREFIX) {
            let prefix_start = search_start + relative_pos;
            if prefix_start > 0
                && !line_text[..prefix_start]
                    .chars()
                    .next_back()
                    .is_some_and(|ch| ch.is_whitespace())
            {
                search_start = prefix_start + DIRECTIVE_PREFIX.len();
                continue;
            }
            let suffix_start = prefix_start + DIRECTIVE_PREFIX.len();
            let suffix = &line_text[suffix_start..];
            let Some((kind, suffix_len)) = parse_kind_prefix(suffix) else {
                search_start = suffix_start;
                continue;
            };
            let after_kind = &suffix[suffix_len..];
            if !after_kind.is_empty()
                && !after_kind
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_whitespace())
            {
                search_start = suffix_start;
                continue;
            }
            let directive_line = comment.line + line_offset as u32;
            let directive_col = if line_offset == 0 {
                comment.column + prefix_start as u32
            } else {
                prefix_start as u32 + 1
            };
            let mut directive = parse_directive_tail(
                file.relative_path.clone(),
                directive_line,
                directive_col,
                kind,
                after_kind,
            );
            if directive.problem.is_none()
                && config.require_reason
                && directive.kind.is_suppressing()
                && directive.reason.is_none()
            {
                directive.missing_reason = true;
            }
            if directive.problem.is_none() {
                directive.target = match directive.kind {
                    IgnoreKind::Line => Some(IgnoreTarget::Line(directive.line)),
                    IgnoreKind::NextLine => Some(IgnoreTarget::Line(directive.line + 1)),
                    IgnoreKind::File => {
                        let first_code = *cached_first_code_line
                            .get_or_insert_with(|| first_code_line(&file.source));
                        if first_code.map(|line| directive.line < line).unwrap_or(true) {
                            Some(IgnoreTarget::File)
                        } else {
                            directive.problem = Some(
                                "file ignores must appear before the first code line".to_string(),
                            );
                            None
                        }
                    }
                    IgnoreKind::Start | IgnoreKind::End => None,
                };
            }
            directives.push(directive);
            search_start = suffix_start;
        }
    }
}

fn parse_kind_prefix(suffix: &str) -> Option<(IgnoreKind, usize)> {
    ["next-line", "line", "start", "end", "file"]
        .iter()
        .find_map(|name| {
            suffix
                .starts_with(name)
                .then(|| IgnoreKind::parse(name).map(|kind| (kind, name.len())))
                .flatten()
        })
}

fn parse_directive_tail(
    file: String,
    line: u32,
    column: u32,
    kind: IgnoreKind,
    tail: &str,
) -> IgnoreDirective {
    let tail = tail.trim();
    let (selector_part, reason) = match tail.split_once("--") {
        Some((selectors, reason)) => {
            let reason = reason.trim();
            (
                selectors.trim(),
                (!reason.is_empty()).then(|| reason.to_string()),
            )
        }
        None => (tail, None),
    };
    let mut selectors = selector_part
        .split(',')
        .map(str::trim)
        .filter(|selector| !selector.is_empty())
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    selectors.sort();
    selectors.dedup();
    let problem = selectors.is_empty().then(|| {
        "ignore directives must name at least one rule selector, for example local/no-todo"
            .to_string()
    });
    IgnoreDirective {
        file,
        line,
        column,
        kind,
        selectors,
        reason,
        target: None,
        problem,
        missing_reason: false,
        suppressed: Vec::new(),
    }
}

fn for_each_comment<'a>(source: &'a str, mut on_comment: impl FnMut(CommentSpan<'a>)) {
    let bytes = source.as_bytes();
    let mut i = 0usize;
    let mut line = 1u32;
    let mut col = 1u32;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                let start_line = line;
                let start_col = col + 2;
                i += 2;
                col += 2;
                let text_start = i;
                while i < bytes.len() && bytes[i] != b'\n' {
                    advance_char(source, &mut i, &mut line, &mut col);
                }
                let text = &source[text_start..i];
                if text.contains(DIRECTIVE_PREFIX) {
                    on_comment(CommentSpan {
                        line: start_line,
                        column: start_col,
                        text,
                    });
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                let start_line = line;
                let start_col = col + 2;
                i += 2;
                col += 2;
                let text_start = i;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    advance_char(source, &mut i, &mut line, &mut col);
                }
                let text_end = i.min(bytes.len());
                if i + 1 < bytes.len() {
                    i += 2;
                    col += 2;
                }
                let text = &source[text_start..text_end];
                if text.contains(DIRECTIVE_PREFIX) {
                    on_comment(CommentSpan {
                        line: start_line,
                        column: start_col,
                        text,
                    });
                }
            }
            b'"' | b'\'' => {
                let quote = bytes[i];
                skip_quoted_string(source, &mut i, &mut line, &mut col, quote);
            }
            b'`' => skip_backtick_string(source, &mut i, &mut line, &mut col),
            _ => advance_char(source, &mut i, &mut line, &mut col),
        }
    }
}

fn first_code_line(source: &str) -> Option<u32> {
    let bytes = source.as_bytes();
    let mut i = 0usize;
    let mut line = 1u32;
    let mut col = 1u32;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                i += 2;
                col += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    advance_char(source, &mut i, &mut line, &mut col);
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                col += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    advance_char(source, &mut i, &mut line, &mut col);
                }
                if i + 1 < bytes.len() {
                    i += 2;
                    col += 2;
                }
            }
            byte if byte.is_ascii_whitespace() => advance_char(source, &mut i, &mut line, &mut col),
            _ => return Some(line),
        }
    }
    None
}

fn skip_quoted_string(source: &str, i: &mut usize, line: &mut u32, col: &mut u32, quote: u8) {
    advance_char(source, i, line, col);
    while *i < source.len() {
        let byte = source.as_bytes()[*i];
        if byte == b'\\' {
            advance_char(source, i, line, col);
            if *i < source.len() {
                advance_char(source, i, line, col);
            }
        } else if byte == quote {
            advance_char(source, i, line, col);
            break;
        } else {
            advance_char(source, i, line, col);
        }
    }
}

fn skip_backtick_string(source: &str, i: &mut usize, line: &mut u32, col: &mut u32) {
    advance_char(source, i, line, col);
    while *i < source.len() {
        let byte = source.as_bytes()[*i];
        advance_char(source, i, line, col);
        if byte == b'`' {
            break;
        }
    }
}

fn advance_char(source: &str, i: &mut usize, line: &mut u32, col: &mut u32) {
    let byte = source.as_bytes()[*i];
    if byte < 0x80 {
        *i += 1;
        if byte == b'\n' {
            *line += 1;
            *col = 1;
        } else {
            *col += 1;
        }
        return;
    }
    let ch = source[*i..].chars().next().unwrap_or('\0');
    *i += ch.len_utf8();
    *col += 1;
}

fn ignore_health_diagnostics(directives: &[IgnoreDirective]) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for directive in directives {
        if let Some(problem) = &directive.problem {
            diagnostics.push(
                Diagnostic::error(
                    MALFORMED_IGNORE_RULE_ID,
                    directive.file.clone(),
                    TextRange::point(directive.line, directive.column),
                    format!("Malformed polint ignore directive: {problem}"),
                )
                .with_evidence("kind", directive.kind.as_str())
                .with_evidence("selectors", directive.selectors.join(",")),
            );
            continue;
        }
        if directive.missing_reason {
            diagnostics.push(
                Diagnostic::error(
                    MISSING_REASON_RULE_ID,
                    directive.file.clone(),
                    TextRange::point(directive.line, directive.column),
                    "polint ignore directive requires a reason after `--`",
                )
                .with_evidence("kind", directive.kind.as_str())
                .with_evidence("selectors", directive.selectors.join(",")),
            );
            continue;
        }
        if directive.kind.is_suppressing() && directive.suppressed.is_empty() {
            diagnostics.push(
                Diagnostic::warning(
                    UNUSED_IGNORE_RULE_ID,
                    directive.file.clone(),
                    TextRange::point(directive.line, directive.column),
                    "Unused polint ignore directive.",
                )
                .with_evidence("kind", directive.kind.as_str())
                .with_evidence("selectors", directive.selectors.join(",")),
            );
        }
    }
    diagnostics
}

fn build_report(directives: &[IgnoreDirective]) -> IgnoreReport {
    let public = directives
        .iter()
        .filter_map(|directive| {
            let status = directive.status()?;
            Some(IgnoreDirectiveReport {
                file: directive.file.clone(),
                line: directive.line,
                column: directive.column,
                kind: directive.kind.as_str().to_string(),
                selectors: directive.selectors.clone(),
                reason: directive.reason.clone(),
                status: status.to_string(),
                problem: directive.problem.clone(),
                suppressed: directive.suppressed.clone(),
            })
        })
        .collect::<Vec<_>>();
    build_public_report(public)
}

fn build_public_report(directives: Vec<IgnoreDirectiveReport>) -> IgnoreReport {
    let mut summary = IgnoreSummary {
        directives: directives.len(),
        ..IgnoreSummary::default()
    };
    let mut rules = BTreeSet::new();
    let mut files = BTreeSet::new();
    for directive in &directives {
        files.insert(directive.file.clone());
        match directive.status.as_str() {
            "active" => summary.active += 1,
            "unused" => summary.unused += 1,
            "malformed" => summary.malformed += 1,
            "missing_reason" => summary.missing_reasons += 1,
            _ => {}
        }
        summary.suppressed_diagnostics += directive.suppressed.len();
        for selector in &directive.selectors {
            rules.insert(selector.clone());
        }
        for suppressed in &directive.suppressed {
            rules.insert(suppressed.rule_id.clone());
        }
    }
    summary.rules = rules.len();
    summary.files = files.len();

    let by_rule = build_rule_summary(&directives);
    let by_file = build_file_summary(&directives);
    IgnoreReport {
        version: 1,
        schema: POLINT_IGNORES_JSON_SCHEMA_V1_URL,
        summary,
        directives,
        by_rule,
        by_file,
    }
}

fn build_rule_summary(directives: &[IgnoreDirectiveReport]) -> Vec<IgnoreRuleSummary> {
    #[derive(Default)]
    struct Acc {
        directives: usize,
        active_directives: usize,
        unused_directives: usize,
        suppressed_diagnostics: usize,
        files: BTreeSet<String>,
    }
    let mut by_rule = BTreeMap::<String, Acc>::new();
    for directive in directives {
        for selector in &directive.selectors {
            let entry = by_rule.entry(selector.clone()).or_default();
            entry.directives += 1;
            if directive.status == "active" || directive.status == "missing_reason" {
                entry.active_directives += 1;
            }
            if directive.status == "unused" {
                entry.unused_directives += 1;
            }
            entry.files.insert(directive.file.clone());
        }
        for suppressed in &directive.suppressed {
            let entry = by_rule.entry(suppressed.rule_id.clone()).or_default();
            entry.suppressed_diagnostics += 1;
            entry.files.insert(suppressed.file.clone());
        }
    }
    by_rule
        .into_iter()
        .map(|(rule_id, acc)| IgnoreRuleSummary {
            rule_id,
            directives: acc.directives,
            active_directives: acc.active_directives,
            unused_directives: acc.unused_directives,
            suppressed_diagnostics: acc.suppressed_diagnostics,
            files: acc.files.into_iter().collect(),
        })
        .collect()
}

fn build_file_summary(directives: &[IgnoreDirectiveReport]) -> Vec<IgnoreFileSummary> {
    let mut by_file = BTreeMap::<String, IgnoreFileSummary>::new();
    for directive in directives {
        let entry = by_file
            .entry(directive.file.clone())
            .or_insert_with(|| IgnoreFileSummary {
                file: directive.file.clone(),
                ..IgnoreFileSummary::default()
            });
        entry.directives += 1;
        match directive.status.as_str() {
            "active" => entry.active += 1,
            "unused" => entry.unused += 1,
            "malformed" => entry.malformed += 1,
            "missing_reason" => entry.missing_reasons += 1,
            _ => {}
        }
        entry.suppressed_diagnostics += directive.suppressed.len();
    }
    by_file.into_values().collect()
}

fn directive_matches_filters(directive: &IgnoreDirectiveReport, filters: &[String]) -> bool {
    directive.selectors.iter().any(|selector| {
        filters
            .iter()
            .any(|filter| selectors_overlap(selector, filter.as_str()))
    }) || directive.suppressed.iter().any(|suppressed| {
        filters
            .iter()
            .any(|filter| rule_id_matches(filter, &suppressed.rule_id))
    })
}

fn selectors_overlap(left: &str, right: &str) -> bool {
    left == "*" || right == "*" || rule_id_matches(left, right) || rule_id_matches(right, left)
}

fn is_policy_diagnostic(rule_id: &str) -> bool {
    !rule_id.starts_with("parser/")
        && !rule_id.starts_with("internal/")
        && !rule_id.starts_with("polint/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::IgnoreConfig;
    use crate::core::AnalysisDb;
    use crate::diagnostics::Severity;

    fn db_with_source(path: &str, source: &str) -> AnalysisDb {
        let mut db = AnalysisDb::new();
        db.add_file(path.into(), path.to_string(), source.to_string());
        db
    }

    fn diagnostic(rule_id: &str, file: &str, line: u32) -> Diagnostic {
        Diagnostic::new(
            rule_id,
            Severity::Warn,
            file,
            TextRange::point(line, 1),
            "finding",
        )
    }

    #[test]
    fn next_line_ignore_suppresses_matching_policy_diagnostic() {
        let db = db_with_source(
            "src/a.ts",
            "// polint-ignore-next-line local/no-todo -- tracked cleanup\nconst x = 'TODO';\n",
        );
        let result = apply_ignores(
            &db,
            vec![diagnostic("local/no-todo", "src/a.ts", 2)],
            &IgnoreConfig::default(),
        );
        assert!(result.diagnostics.is_empty());
        assert_eq!(result.report.summary.active, 1);
        assert_eq!(result.report.summary.suppressed_diagnostics, 1);
    }

    #[test]
    fn comments_inside_strings_do_not_create_ignores() {
        let db = db_with_source(
            "src/a.ts",
            r#"const s = "// polint-ignore-next-line local/no-todo";
const x = "TODO";
"#,
        );
        let result = apply_ignores(
            &db,
            vec![diagnostic("local/no-todo", "src/a.ts", 2)],
            &IgnoreConfig::default(),
        );
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.rule_id == "local/no-todo")
                .count(),
            1
        );
        assert_eq!(result.report.summary.directives, 0);
    }

    #[test]
    fn directive_names_require_a_leading_boundary() {
        let db = db_with_source(
            "src/a.ts",
            "// notpolint-ignore-next-line local/no-todo\nconst x = \"TODO\";\n",
        );
        let result = apply_ignores(
            &db,
            vec![diagnostic("local/no-todo", "src/a.ts", 2)],
            &IgnoreConfig::default(),
        );
        assert_eq!(result.report.summary.directives, 0);
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.rule_id == "local/no-todo")
                .count(),
            1
        );
    }

    #[test]
    fn inline_ignore_after_code_is_detected() {
        let db = db_with_source(
            "src/a.ts",
            "const x = \"TODO\"; // polint-ignore-line local/no-todo -- fixture\n",
        );
        let result = apply_ignores(
            &db,
            vec![diagnostic("local/no-todo", "src/a.ts", 1)],
            &IgnoreConfig::default(),
        );
        assert!(result.diagnostics.is_empty());
        assert_eq!(result.report.summary.active, 1);
    }

    #[test]
    fn parser_and_polint_diagnostics_are_not_suppressed() {
        let db = db_with_source(
            "src/a.ts",
            "// polint-ignore-next-line * -- only policy diagnostics\nconst x =\n",
        );
        let result = apply_ignores(
            &db,
            vec![
                diagnostic("parser/ts", "src/a.ts", 2),
                diagnostic("polint/capability", "src/a.ts", 2),
                diagnostic("internal/local/rule", "src/a.ts", 2),
            ],
            &IgnoreConfig::default(),
        );
        assert_eq!(result.diagnostics.len(), 4);
        assert_eq!(result.report.summary.unused, 1);
    }

    #[test]
    fn require_reason_reports_missing_reason_but_still_suppresses() {
        let db = db_with_source(
            "src/a.ts",
            "// polint-ignore-next-line local/no-todo\nconst x = 'TODO';\n",
        );
        let result = apply_ignores(
            &db,
            vec![diagnostic("local/no-todo", "src/a.ts", 2)],
            &IgnoreConfig {
                require_reason: true,
            },
        );
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.rule_id == MISSING_REASON_RULE_ID)
                .count(),
            1
        );
        assert_eq!(result.report.summary.missing_reasons, 1);
        assert_eq!(result.report.summary.suppressed_diagnostics, 1);
    }

    #[test]
    fn block_ignore_suppresses_only_between_matching_directives() {
        let db = db_with_source(
            "src/a.ts",
            "// polint-ignore-start local/no-todo -- generated block\nconst a = 'TODO';\n// polint-ignore-end local/no-todo\nconst b = 'TODO';\n",
        );
        let result = apply_ignores(
            &db,
            vec![
                diagnostic("local/no-todo", "src/a.ts", 2),
                diagnostic("local/no-todo", "src/a.ts", 4),
            ],
            &IgnoreConfig::default(),
        );
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.rule_id == "local/no-todo")
                .count(),
            1
        );
        assert_eq!(result.report.summary.active, 1);
    }

    #[test]
    fn file_ignore_must_be_before_code() {
        let db = db_with_source(
            "src/a.ts",
            "const x = 1;\n// polint-ignore-file local/no-todo -- too late\n",
        );
        let result = apply_ignores(&db, Vec::new(), &IgnoreConfig::default());
        assert_eq!(result.report.summary.malformed, 1);
        assert_eq!(
            result.diagnostics[0].rule_id,
            "polint/malformed-ignore".to_string()
        );
    }

    #[test]
    fn filter_report_matches_broad_selectors() {
        let report = IgnoreReport {
            version: 1,
            schema: POLINT_IGNORES_JSON_SCHEMA_V1_URL,
            summary: IgnoreSummary::default(),
            directives: vec![IgnoreDirectiveReport {
                file: "src/a.ts".to_string(),
                line: 1,
                column: 1,
                kind: "next-line".to_string(),
                selectors: vec!["local/*".to_string()],
                reason: Some("legacy".to_string()),
                status: "unused".to_string(),
                problem: None,
                suppressed: Vec::new(),
            }],
            by_rule: Vec::new(),
            by_file: Vec::new(),
        };
        let filtered = filter_report(&report, &["local/no-todo".to_string()]);
        assert_eq!(filtered.summary.directives, 1);
    }

    #[test]
    fn filter_report_keeps_only_relevant_suppressed_diagnostics() {
        let report = IgnoreReport {
            version: 1,
            schema: POLINT_IGNORES_JSON_SCHEMA_V1_URL,
            summary: IgnoreSummary::default(),
            directives: vec![IgnoreDirectiveReport {
                file: "src/a.ts".to_string(),
                line: 1,
                column: 1,
                kind: "file".to_string(),
                selectors: vec!["local/*".to_string()],
                reason: Some("legacy".to_string()),
                status: "active".to_string(),
                problem: None,
                suppressed: vec![
                    IgnoredDiagnostic {
                        rule_id: "local/a".to_string(),
                        fingerprint: "a".to_string(),
                        file: "src/a.ts".to_string(),
                        range: TextRange::point(1, 1),
                    },
                    IgnoredDiagnostic {
                        rule_id: "local/b".to_string(),
                        fingerprint: "b".to_string(),
                        file: "src/a.ts".to_string(),
                        range: TextRange::point(2, 1),
                    },
                ],
            }],
            by_rule: Vec::new(),
            by_file: Vec::new(),
        };

        let filtered = filter_report(&report, &["local/a".to_string()]);
        assert_eq!(filtered.summary.suppressed_diagnostics, 1);
        assert_eq!(filtered.directives[0].suppressed[0].rule_id, "local/a");
    }

    #[test]
    fn stat_and_shortstat_human_output_prints_one_summary_line() {
        let report = IgnoreReport {
            version: 1,
            schema: POLINT_IGNORES_JSON_SCHEMA_V1_URL,
            summary: IgnoreSummary {
                directives: 1,
                active: 1,
                files: 1,
                rules: 1,
                ..IgnoreSummary::default()
            },
            directives: Vec::new(),
            by_rule: vec![IgnoreRuleSummary {
                rule_id: "local/a".to_string(),
                directives: 1,
                active_directives: 1,
                unused_directives: 0,
                suppressed_diagnostics: 0,
                files: vec!["src/a.ts".to_string()],
            }],
            by_file: Vec::new(),
        };

        let rendered = render_ignore_report_human(&report, true, true);
        assert_eq!(rendered.matches("1 directives, 1 active").count(), 1);
        assert!(rendered.contains("By rule"));
    }

    #[test]
    fn files_without_directive_prefix_skip_comment_scanning_without_changing_directives() {
        let mut db = AnalysisDb::new();
        db.add_file(
            "src/plain.go".into(),
            "src/plain.go".to_string(),
            "// regular comment mentioning polint-ignore without a kind\npackage p\nfunc f() {}\n"
                .to_string(),
        );
        db.add_file(
            "src/has_file_ignore.go".into(),
            "src/has_file_ignore.go".to_string(),
            "package p\n// polint-ignore-file local/test -- after code\nfunc f() {}\n".to_string(),
        );
        let directives = collect_directives(&db, &IgnoreConfig::default());
        assert_eq!(directives.len(), 1);
        assert_eq!(directives[0].file, "src/has_file_ignore.go");
        assert!(
            directives[0]
                .problem
                .as_deref()
                .is_some_and(|p| p.contains("before the first code line"))
        );
    }

    #[test]
    fn ignores_json_schema_file_tracks_repo() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/schemas/polint-ignores-v1.json");
        let raw = std::fs::read_to_string(&path).expect("polint ignores schema should exist");
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            value["$id"].as_str().unwrap(),
            POLINT_IGNORES_JSON_SCHEMA_V1_URL
        );
    }

    fn apply_ignores_reference(
        db: &AnalysisDb,
        diagnostics: Vec<Diagnostic>,
        config: &IgnoreConfig,
    ) -> IgnoreApplication {
        let mut directives = collect_directives_with_jobs(db, config, 1);
        let diagnostics = crate::diagnostics::dedupe_diagnostics(diagnostics);
        let mut kept = Vec::new();
        'diagnostics: for diagnostic in diagnostics {
            for directive in &mut directives {
                if directive.suppresses(&diagnostic) {
                    directive.suppressed.push(IgnoredDiagnostic {
                        rule_id: diagnostic.rule_id.clone(),
                        fingerprint: diagnostic.stable_fingerprint.clone(),
                        file: diagnostic.file.clone(),
                        range: diagnostic.range,
                    });
                    continue 'diagnostics;
                }
            }
            kept.push(diagnostic);
        }
        kept.extend(ignore_health_diagnostics(&directives));
        let report = build_report(&directives);
        IgnoreApplication {
            diagnostics: kept,
            report,
        }
    }

    fn assert_ignore_applications_identical(
        actual: &IgnoreApplication,
        expected: &IgnoreApplication,
    ) {
        assert_eq!(
            serde_json::to_string(&actual.diagnostics).unwrap(),
            serde_json::to_string(&expected.diagnostics).unwrap()
        );
        assert_eq!(
            serde_json::to_string(&actual.report).unwrap(),
            serde_json::to_string(&expected.report).unwrap()
        );
    }

    #[test]
    fn dense_single_file_and_overlapping_ranges_match_reference_matcher() {
        let mut source = String::new();
        let mut diagnostics = Vec::new();
        let mut line = 1u32;

        // Top-of-file directives: > 8 to exercise `SelectorBucket::Indexed`,
        // mixing exact selectors and wildcards.
        for idx in 0..12 {
            source.push_str(&format!(
                "// polint-ignore-file local/file-rule-{idx:02} -- file level\n"
            ));
            line += 1;
        }
        source.push_str("// polint-ignore-file team/* -- team wildcard\n");
        line += 1;

        // Outer long-lived range wrapping many small inner ranges + nested/overlapping blocks.
        source.push_str("// polint-ignore-start local/outer-only -- outer range\n");
        line += 1;
        source.push_str("// polint-ignore-start local/shared -- first shared block\n");
        line += 1;

        for block in 0..120u32 {
            let rule = format!("local/r-{}", block % 17);
            source.push_str(&format!("// polint-ignore-start {rule} -- block {block}\n"));
            line += 1;
            // Line directive inside the block that competes with the block for first-match wins.
            source.push_str(&format!(
                "// polint-ignore-next-line {rule}, local/shared -- line override test\n"
            ));
            line += 1;
            source.push_str("const item = 'TODO';\n");
            diagnostics.push(diagnostic(&rule, "src/dense.ts", line));
            diagnostics.push(diagnostic("local/shared", "src/dense.ts", line));
            diagnostics.push(diagnostic("local/outer-only", "src/dense.ts", line));
            diagnostics.push(diagnostic("team/alpha", "src/dense.ts", line));
            diagnostics.push(diagnostic("local/unmatched", "src/dense.ts", line));
            diagnostics.push(diagnostic("parser/ts", "src/dense.ts", line));
            line += 1;

            // Inline ignore on same line.
            source.push_str(&format!(
                "const inlineVal = 1; // polint-ignore-line local/inline-{block} -- inline\n"
            ));
            diagnostics.push(diagnostic(
                &format!("local/inline-{block}"),
                "src/dense.ts",
                line,
            ));
            line += 1;

            source.push_str(&format!("// polint-ignore-end {rule}\n"));
            line += 1;

            // Unpaired/malformed and unused directives mixed in.
            if block % 30 == 0 {
                source.push_str("// polint-ignore-next-line local/unused-rule -- unused\n");
                line += 1;
                source.push_str("const clean = 0;\n");
                line += 1;
            }
            if block == 50 {
                source.push_str("// polint-ignore-end local/shared\n");
                line += 1;
            }
        }
        source.push_str("// polint-ignore-end local/outer-only\n");
        let _ = line;

        let db = db_with_source("src/dense.ts", &source);
        let config = IgnoreConfig {
            require_reason: true,
        };
        let reference = apply_ignores_reference(&db, diagnostics.clone(), &config);
        let indexed_1 = apply_ignores_with_jobs(&db, diagnostics.clone(), &config, 1);
        let indexed_4 = apply_ignores_with_jobs(&db, diagnostics, &config, 4);

        assert_ignore_applications_identical(&indexed_1, &reference);
        assert_ignore_applications_identical(&indexed_4, &reference);
        assert!(indexed_1.report.summary.suppressed_diagnostics > 400);
        assert!(indexed_1.report.summary.unused > 0);
    }

    #[test]
    fn unicode_comments_and_block_directives_preserve_exact_columns_and_matching() {
        let source = "\
/* héllo 🌍\n  polint-ignore-file local/file-u -- utf8 block header */\n\
const greeting = \"café // polint-ignore-next-line local/fake\";\n\
const 日本語 = 1; // café polint-ignore-line local/unicode-inline -- non-ascii prefix\n\
// 日本語\n\
/* 🦀 polint-ignore-next-line local/unicode-next -- rustacean */\n\
const target = 2;\n";

        let db = db_with_source("src/café/unicode.ts", source);
        let diagnostics = vec![
            diagnostic("local/file-u", "src/café/unicode.ts", 4),
            diagnostic("local/unicode-inline", "src/café/unicode.ts", 4),
            diagnostic("local/unicode-next", "src/café/unicode.ts", 7),
            diagnostic("local/fake", "src/café/unicode.ts", 4),
        ];

        let config = IgnoreConfig::default();
        let reference = apply_ignores_reference(&db, diagnostics.clone(), &config);
        let indexed = apply_ignores_with_jobs(&db, diagnostics, &config, 4);

        assert_ignore_applications_identical(&indexed, &reference);
        assert_eq!(indexed.report.summary.suppressed_diagnostics, 3);
        assert_eq!(indexed.diagnostics.len(), 1);
        assert_eq!(indexed.diagnostics[0].rule_id, "local/fake");
    }

    #[test]
    fn parallel_ignore_collection_matches_serial_across_many_files() {
        let mut db = AnalysisDb::new();
        let mut diagnostics = Vec::new();
        for idx in 0..48usize {
            let path = format!("src/mod_{:02}/file_{:02}.ts", idx % 6, idx);
            let source = if idx % 3 == 0 {
                format!(
                    "// polint-ignore-next-line local/rule-{}\nconst a = 1;\n// polint-ignore-start local/block\nconst b = 2;\n// polint-ignore-end local/block\n/* regular comment without directive */\n",
                    idx % 5
                )
            } else if idx % 3 == 1 {
                "// regular comment only\nconst ok = true;\n".to_string()
            } else {
                "// polint-ignore-next-line\n// polint-ignore-start local/unclosed -- missing end\nconst c = 3;\n".to_string()
            };
            db.add_file(path.clone().into(), path.clone(), source);
            diagnostics.push(diagnostic(&format!("local/rule-{}", idx % 5), &path, 2));
            diagnostics.push(diagnostic("local/block", &path, 4));
            diagnostics.push(diagnostic("polint/capability", &path, 2));
        }

        let config = IgnoreConfig {
            require_reason: true,
        };
        let reference = apply_ignores_reference(&db, diagnostics.clone(), &config);
        let serial = apply_ignores_with_jobs(&db, diagnostics.clone(), &config, 1);
        let parallel = apply_ignores_with_jobs(&db, diagnostics, &config, 4);

        assert_ignore_applications_identical(&serial, &reference);
        assert_ignore_applications_identical(&parallel, &reference);
    }
}
