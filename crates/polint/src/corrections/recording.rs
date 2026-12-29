//! The recorder's raw output, and the calls and functions its spans mean.
//!
//! The output comes from the process that ran the package, so it is untrusted:
//! a span counts only if it names a call and a function of the package as polint
//! reads it.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::Deserialize;

use super::anchors::Anchors;
use super::format::{Edge, EdgeKind};
use crate::analysis_api::TS_JS_MODULE_FUNCTION_NAME;

const RAW_SCHEMA: &str = "polint-js-bench-observed-calls-2";
/// The largest output of a recorded run, its diagnostics included.
pub(crate) const RAW_MAX_BYTES: u64 = 64 * 1_048_576;

#[derive(Debug, Deserialize)]
pub(crate) struct RawRecording {
    schema: String,
    pub(crate) node: String,
    instrumented_functions: usize,
    transformed_not_instrumented: Vec<String>,
    pub(crate) failures: Vec<Failure>,
    entered_functions: Vec<serde::de::IgnoredAny>,
    edges: Vec<RawEdge>,
}

/// Something that kept the run from recording everything it did.
#[derive(Debug, Deserialize)]
pub(crate) struct Failure {
    pub(crate) file: String,
    pub(crate) stage: String,
    pub(crate) error: String,
    pub(crate) line: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct RawEdge {
    kind: String,
    site: String,
    callee: String,
    callee_name: Option<String>,
}

impl RawRecording {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, String> {
        let raw: Self = crate::bounded_json::from_slice(bytes, RAW_MAX_BYTES)
            .map_err(|error| error.to_string())?;
        if raw.schema != RAW_SCHEMA {
            return Err(format!("unknown recorder schema {:?}", raw.schema));
        }
        Ok(raw)
    }

    /// How many functions the run entered, of how many in the files it loaded.
    pub(crate) fn entered(&self) -> (usize, usize) {
        (self.entered_functions.len(), self.instrumented_functions)
    }

    /// Every path the recorded edges name, whether or not there is such a file.
    pub(crate) fn files(&self) -> BTreeSet<String> {
        self.edges
            .iter()
            .flat_map(|edge| [&edge.site, &edge.callee])
            .filter_map(|key| Some(parse_key(key)?.0.to_string()))
            .collect()
    }

    /// The files that ran but could not be recorded.
    pub(crate) fn unrecorded_files(&self) -> &[String] {
        &self.transformed_not_instrumented
    }

    /// The recorded edges between calls and functions in `anchors`.
    pub(crate) fn place(&self, anchors: &Anchors) -> Placed {
        let spans = Spans::new(anchors);
        let mut placed = Placed::default();
        let mut seen = BTreeSet::new();
        for edge in &self.edges {
            let kind = match edge.kind.as_str() {
                "call" => EdgeKind::Call,
                "callback" => EdgeKind::Callback,
                _ => {
                    placed.implicit += 1;
                    continue;
                }
            };
            let call = parse_key(&edge.site).and_then(|key| spans.call_for(key));
            let target = parse_key(&edge.callee)
                .and_then(|key| spans.function_for(key, edge.callee_name.as_deref()));
            let (Some(call), Some(target)) = (call, target) else {
                placed.unplaced.push(edge.site.clone());
                continue;
            };
            if seen.insert((call, target, kind)) {
                placed.edges.push(Edge {
                    call: anchors.describe_call(call),
                    target: anchors.describe_function(target),
                    kind: (kind == EdgeKind::Callback).then_some(kind),
                    evidence: None,
                });
            }
        }
        placed
    }
}

#[derive(Debug, Default)]
pub(crate) struct Placed {
    pub(crate) edges: Vec<Edge>,
    /// Calls without a call expression, such as a getter or a conversion.
    pub(crate) implicit: usize,
    /// The recorded places of calls that polint has no call or function for.
    pub(crate) unplaced: Vec<String>,
}

/// A path and a byte span, as `path@start..end`.
type Key<'a> = (&'a str, u32, u32);

fn parse_key(key: &str) -> Option<Key<'_>> {
    let (path, span) = key.rsplit_once('@')?;
    let (start, end) = span.split_once("..")?;
    Some((path, start.parse().ok()?, end.parse().ok()?))
}

/// The calls and functions of a package by span, with the matching rules of the
/// benchmark (`Spans` in `tests/js-analysis-bench/report.py`).
struct Spans<'a> {
    anchors: &'a Anchors,
    calls_by_end: HashMap<(&'a str, u32), Vec<usize>>,
    functions_by_end: HashMap<(&'a str, u32), Vec<usize>>,
    functions_by_file: BTreeMap<&'a str, Vec<usize>>,
}

impl<'a> Spans<'a> {
    fn new(anchors: &'a Anchors) -> Self {
        let mut spans = Self {
            anchors,
            calls_by_end: HashMap::new(),
            functions_by_end: HashMap::new(),
            functions_by_file: BTreeMap::new(),
        };
        for (at, call) in anchors.calls.iter().enumerate() {
            spans
                .calls_by_end
                .entry((anchors.path(call.caller), call.span.end_byte))
                .or_default()
                .push(at);
        }
        for (at, function) in anchors.functions.iter().enumerate() {
            if function.name == TS_JS_MODULE_FUNCTION_NAME {
                continue;
            }
            let path = anchors.path(at);
            spans
                .functions_by_end
                .entry((path, function.span.end_byte))
                .or_default()
                .push(at);
            spans.functions_by_file.entry(path).or_default().push(at);
        }
        spans
    }

    /// The call with the same span, else the smallest one in the same file
    /// ending at the same byte.
    fn call_for(&self, (path, start, end): Key<'_>) -> Option<usize> {
        let candidates = self.calls_by_end.get(&(path, end))?;
        let span = |at: &usize| &self.anchors.calls[*at].span;
        candidates
            .iter()
            .find(|at| span(at).start_byte == start)
            .or_else(|| {
                candidates
                    .iter()
                    .min_by_key(|at| span(at).end_byte - span(at).start_byte)
            })
            .copied()
    }

    /// The function with the same span, else the innermost one in the same
    /// file ending at the same byte. A recorded class `constructor` with no
    /// function ending where it does maps to the innermost function enclosing
    /// it: the class. A recorded TypeScript arrow ends before a trailing type
    /// assertion its stripped text lacks; with no function ending where it
    /// does, the function in the same file starting where it starts and
    /// ending nearest after it is the one called.
    fn function_for(&self, (path, start, end): Key<'_>, name: Option<&str>) -> Option<usize> {
        let span = |at: &usize| &self.anchors.functions[*at].span;
        if let Some(candidates) = self.functions_by_end.get(&(path, end)) {
            let exact = candidates.iter().find(|at| span(at).start_byte == start);
            return exact
                .or_else(|| {
                    candidates
                        .iter()
                        .filter(|at| span(at).start_byte <= start)
                        .max_by_key(|at| span(at).start_byte)
                })
                .or_else(|| {
                    candidates
                        .iter()
                        .min_by_key(|at| span(at).end_byte - span(at).start_byte)
                })
                .copied();
        }
        let in_file = self.functions_by_file.get(path)?;
        if is_typescript(path) {
            let stripped = in_file
                .iter()
                .filter(|at| span(at).start_byte == start && span(at).end_byte > end)
                .min_by_key(|at| span(at).end_byte);
            if stripped.is_some() {
                return stripped.copied();
            }
        }
        if name != Some("constructor") {
            return None;
        }
        in_file
            .iter()
            .filter(|at| span(at).start_byte <= start && end <= span(at).end_byte)
            .min_by_key(|at| span(at).end_byte - span(at).start_byte)
            .copied()
    }
}

fn is_typescript(path: &str) -> bool {
    [".ts", ".tsx", ".mts", ".cts"]
        .iter()
        .any(|suffix| path.ends_with(suffix))
}
