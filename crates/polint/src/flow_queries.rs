//! Answers data-flow questions with the taint solver over each language's flow
//! program and data-flow models.

#[cfg(all(test, feature = "lang-go"))]
mod go_tests;
#[cfg(all(test, feature = "lang-typescript"))]
mod package_tests;
#[cfg(all(test, feature = "lang-typescript"))]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use crate::analysis_neutral::taint::ir::{FlowProgram, FnId, Pos, ValueKinds};
use crate::analysis_neutral::taint::models::Models;
use crate::analysis_neutral::taint::solver::{
    self, Arguments, ExternalModels, Matcher, Precision, Query, SinkSpec, Solver, SourceSpec,
    Unknown,
};
use crate::core::{AnalysisDb, FileId, Language};
use crate::sdk::dataflow::{
    Flow, FlowAnswer, FlowPrecision, FlowSinkKind, FlowSourceKind, FlowSpec, FlowStep, FlowUnknown,
    FlowValueKind,
};

/// The steps one package may take answering one question.
const UNIT_BUDGET: u64 = 2_000_000;

/// How long one question may take.
const DEADLINE: Duration = Duration::from_secs(120);

/// The Go flows and then the TypeScript ones. Each scanned language without a
/// program is recorded, even if the question matches none of its models.
pub(crate) fn flows(db: &AnalysisDb, spec: &FlowSpec) -> FlowAnswer {
    let mut answer = go_flows(db, spec);
    if db.files().iter().any(|file| file.language.is_ts_family()) {
        ts_flows(db, spec, &mut answer);
    }
    answer
}

/// The part of an answer the Go program gives.
pub(crate) fn go_flows(db: &AnalysisDb, spec: &FlowSpec) -> FlowAnswer {
    let mut answer = FlowAnswer::default();
    let Some(program) = db.go_flow_program() else {
        if db.files().iter().any(|file| file.language == Language::Go) {
            answer.unknowns.push(FlowUnknown::NoProgram);
        }
        return answer;
    };
    let models = db.go_flow_models().map(|loaded| &loaded.models);
    let query = query(spec, models, Instant::now() + DEADLINE);
    if query.sources.is_empty() || query.sinks.is_empty() {
        return answer;
    }
    let external = models.map(Models::external).unwrap_or_default();
    let output = solve(program.program(), program.index(), &external, &query);
    add_output(db, program.program(), &output, &mut answer);
    answer
}

#[cfg(not(feature = "lang-typescript"))]
fn ts_flows(_: &AnalysisDb, _: &FlowSpec, answer: &mut FlowAnswer) {
    if !answer.unknowns.contains(&FlowUnknown::NoProgram) {
        answer.unknowns.push(FlowUnknown::NoProgram);
    }
}

/// Adds the TypeScript and JavaScript part of an answer. It asks twice: which
/// sinks the question's sources reach, and which other sinks get a value whose
/// origin the program does not show. A sink of the second kind can hide a flow,
/// also when the program has no source the question names.
#[cfg(feature = "lang-typescript")]
fn ts_flows(db: &AnalysisDb, spec: &FlowSpec, answer: &mut FlowAnswer) {
    let models = db.ts_flow_models().map(|loaded| &loaded.models);
    let missing = unmodelled_kinds(spec, models);
    let missing = missing.map(|kind| FlowUnknown::NoModel { kind });
    answer.unknowns.extend(missing);
    let external = models.map(Models::external).unwrap_or_default();
    let query = Query {
        unnamed_calls: unnamed_calls(db),
        ..query(spec, models, Instant::now() + DEADLINE)
    };
    if query.sinks.is_empty() {
        return;
    }
    let lowered = db.ts_flow_program();
    let program = lowered.program();
    let output = solve(program, lowered.index(), &external, &query);
    add_output(db, program, &output, answer);

    let origins = Query {
        sources: vec![SourceSpec::UnknownOrigin],
        uncertain: BTreeSet::new(),
        parts: BTreeMap::new(),
        // What the question calls a returned value is one its source's own
        // body returns, so it has no sink without a source.
        sinks: query
            .sinks
            .iter()
            .filter(|sink| **sink != SinkSpec::Return)
            .cloned()
            .collect(),
        ..query
    };
    let unknown = lowered.unknown_origins(&origins, || {
        let found = solve(program, lowered.index(), &external, &origins);
        let sinks = found.flows.iter();
        crate::ts::flow::UnknownOrigins {
            sinks: sinks
                .map(|flow| (flow.sink_function, flow.sink_pos))
                .collect(),
            // An origin the search did not get to is not shown either.
            cut: found.unknowns.into_iter().filter(cuts_short).collect(),
        }
    });
    let reached: BTreeSet<(FnId, Pos)> = output
        .flows
        .iter()
        .map(|flow| (flow.sink_function, flow.sink_pos))
        .collect();
    let mut unknowns: BTreeSet<FlowUnknown> = unknown
        .sinks
        .iter()
        .filter(|sink| !reached.contains(sink))
        .map(|(function, pos)| FlowUnknown::UnknownOrigin {
            function: program.function(*function).name.clone(),
            line: pos.line,
        })
        .collect();
    unknowns.extend(unknown.cut.iter().map(sdk_unknown));
    unknowns.extend(
        lowered
            .unread()
            .iter()
            .map(|unread| FlowUnknown::UntrackedValue {
                function: unread.file.clone(),
                line: unread.line,
                construct: unread.construct.clone(),
            }),
    );
    unknowns.extend(corrected_calls(db));
    let said = answer.unknowns.iter().collect::<BTreeSet<_>>();
    let new = unknowns
        .into_iter()
        .filter(|unknown| !said.contains(unknown))
        .collect::<Vec<_>>();
    answer.unknowns.extend(new);
}

/// Whether an unknown says that a search ended before it saw everything.
#[cfg(feature = "lang-typescript")]
fn cuts_short(unknown: &Unknown) -> bool {
    match unknown {
        Unknown::UnitBudget(_) | Unknown::Deadline | Unknown::CallDepth(_) => true,
        Unknown::UntrackedValue { construct, .. } => construct == solver::NO_PATH,
        _ => false,
    }
}

/// The calls written with the name of a function that a correction rejected
/// there, when no other target has that name.
#[cfg(feature = "lang-typescript")]
fn unnamed_calls(db: &AnalysisDb) -> BTreeMap<String, BTreeSet<(u32, u32)>> {
    let mut calls = BTreeMap::<_, BTreeSet<_>>::new();
    let Some(corrected) = db.corrected_calls() else {
        return calls;
    };
    let rejected = db
        .refined_call_edges()
        .iter()
        .filter(|row| corrected.sites.contains(&row.site) && row.rejects_written_name())
        .map(|row| row.site)
        .collect::<BTreeSet<_>>();
    for site in db.call_sites() {
        if rejected.contains(&site.id) {
            calls
                .entry(db.path_for(site.file))
                .or_default()
                .insert((site.span.start_byte, site.span.end_byte));
        }
    }
    calls
}

/// The calls a correction changed. A correction says who is called, not what
/// happens to the values, so a value can be lost at each of them.
#[cfg(feature = "lang-typescript")]
fn corrected_calls(db: &AnalysisDb) -> Vec<FlowUnknown> {
    let Some(corrected) = db.corrected_calls() else {
        return Vec::new();
    };
    let sites = db
        .call_sites()
        .iter()
        .filter(|site| corrected.sites.contains(&site.id))
        .collect::<Vec<_>>();
    let callers = sites.iter().map(|site| site.caller);
    let callers = callers.collect::<BTreeSet<_>>();
    let names = db
        .functions()
        .iter()
        .filter(|function| callers.contains(&function.id))
        .map(|function| {
            let name = match function.name.as_str() {
                crate::analysis_api::TS_JS_MODULE_FUNCTION_NAME => "<module>",
                name => name,
            };
            (
                function.id,
                format!("{}#{name}", db.path_for(function.file)),
            )
        })
        .collect::<BTreeMap<_, _>>();
    sites
        .iter()
        .filter_map(|site| {
            Some(FlowUnknown::UntrackedValue {
                function: names.get(&site.caller)?.clone(),
                line: site.span.start_line,
                construct: "a call changed by a correction".to_string(),
            })
        })
        .collect()
}

/// The kinds a question names that the models have no source or sink of.
#[cfg(feature = "lang-typescript")]
fn unmodelled_kinds<'a>(
    spec: &'a FlowSpec,
    models: Option<&'a Models>,
) -> impl Iterator<Item = String> + 'a {
    let sources = spec.sources.iter().filter_map(move |source| {
        let FlowSourceKind::Model(kind) = &source.kind else {
            return None;
        };
        models
            .is_none_or(|models| models.sources_of_kind(kind).is_empty())
            .then_some(kind)
    });
    let sinks = spec.sinks.iter().filter_map(move |sink| {
        let FlowSinkKind::Model(kind) = &sink.kind else {
            return None;
        };
        models
            .is_none_or(|models| models.sinks_of_kind(kind).is_empty())
            .then_some(kind)
    });
    sources
        .chain(sinks)
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
}

/// Adds one program's flows and what limited the search for them.
fn add_output(
    db: &AnalysisDb,
    program: &FlowProgram,
    output: &solver::QueryOutput,
    answer: &mut FlowAnswer,
) {
    let files: BTreeMap<&str, FileId> = db
        .files()
        .iter()
        .map(|file| (file.relative_path.as_str(), file.id))
        .collect();
    answer.flows.extend(
        output
            .flows
            .iter()
            .map(|flow| sdk_flow(program, &files, flow)),
    );
    answer
        .unknowns
        .extend(output.unknowns.iter().map(sdk_unknown));
}

fn solve(
    program: &FlowProgram,
    index: &crate::analysis_neutral::taint::index::ProgramIndex,
    external: &ExternalModels,
    query: &Query,
) -> solver::QueryOutput {
    let started = Instant::now();
    let output = Solver::new(program, index, external, query).run();
    tracing::debug!(
        target: "polint::dataflow",
        elapsed_ms = started.elapsed().as_millis() as u64,
        flows = output.flows.len(),
        summaries = output.summaries_computed,
        recomputed = output.summaries_recomputed,
        steps = output.steps,
        visits = output.visits,
        "data-flow question answered"
    );
    output
}

/// The solver's query for a question.
fn query(spec: &FlowSpec, models: Option<&Models>, deadline: Instant) -> Query {
    let mut sources = Vec::new();
    let mut uncertain = BTreeSet::new();
    let mut parts = BTreeMap::new();
    for source in &spec.sources {
        match &source.kind {
            FlowSourceKind::Model(kind) => {
                let found = models.map(|models| models.sources_of_kind(kind));
                for (source, model) in found.into_iter().flatten() {
                    if model.certain == Some(false) {
                        uncertain.insert(sources.len());
                    }
                    if !model.fields.is_empty() {
                        parts.insert(sources.len(), model.fields.clone());
                    }
                    sources.push(source);
                }
            }
            FlowSourceKind::CallResult(function) => sources.push(SourceSpec::CallResult {
                callee: Matcher::name(function),
                result: None,
            }),
            FlowSourceKind::CallArgumentPointee(function, argument) => {
                sources.push(SourceSpec::CallArgumentPointee {
                    callee: Matcher::name(function),
                    argument: *argument,
                });
            }
            FlowSourceKind::ParameterOfType(type_name) => sources.push(SourceSpec::Parameter {
                function: None,
                index: None,
                type_name: Some(type_name.clone()),
                fields: Vec::new(),
            }),
            FlowSourceKind::Named(names) => sources.push(SourceSpec::Named {
                names: names.clone(),
            }),
            FlowSourceKind::CallbackParameter(function, argument, parameter) => {
                sources.push(SourceSpec::CallbackParameter {
                    callee: Matcher::name(function),
                    argument: *argument,
                    parameter: *parameter,
                });
            }
        }
    }
    let mut sinks = Vec::new();
    for sink in &spec.sinks {
        match &sink.kind {
            FlowSinkKind::Model(kind) => {
                if let Some(models) = models {
                    sinks.extend(models.sinks_of_kind(kind));
                }
            }
            FlowSinkKind::Call(function) => sinks.push(SinkSpec::CallArgument {
                callee: Matcher::name(function),
                arguments: Arguments::All,
                receiver: true,
            }),
            FlowSinkKind::CallArgument(function, position) => sinks.push(SinkSpec::CallArgument {
                callee: Matcher::name(function),
                arguments: Arguments::Only(vec![*position]),
                receiver: false,
            }),
            FlowSinkKind::Returned => sinks.push(SinkSpec::Return),
        }
    }
    let untracked = spec.untracked.iter().fold(ValueKinds::NONE, |kinds, kind| {
        kinds.union(match kind {
            FlowValueKind::Context => ValueKinds::CONTEXT,
            FlowValueKind::Boolean => ValueKinds::BOOLEAN,
            FlowValueKind::Number => ValueKinds::NUMBER,
        })
    });
    Query {
        sources,
        uncertain,
        parts,
        sinks,
        sanitizers: spec
            .sanitizers
            .iter()
            .map(|name| Matcher::name(name))
            .collect(),
        k: if spec.deeper_paths { 3 } else { 2 },
        unit_budget: UNIT_BUDGET,
        deadline: Some(deadline),
        untracked,
        ..Query::default()
    }
}

fn sdk_flow(program: &FlowProgram, files: &BTreeMap<&str, FileId>, flow: &solver::Flow) -> Flow {
    let step = |function: FnId, pos: Pos| {
        let body = program.function(function);
        FlowStep {
            file: files.get(body.file.as_str()).copied(),
            path: body.file.clone(),
            line: pos.line,
            column: pos.col,
            function: body.name.clone(),
        }
    };
    Flow {
        source: step(flow.source_function, flow.source_pos),
        sink: step(flow.sink_function, flow.sink_pos),
        sink_argument: flow.sink_argument.map(usize::from),
        // A body without a file is one the analysis or the compiler added. It has no
        // line to show.
        steps: flow
            .steps
            .iter()
            .filter(|(id, _)| !program.function(*id).file.is_empty())
            .map(|(function, pos)| step(*function, *pos))
            .collect(),
        precision: match flow.precision {
            Precision::Exact => FlowPrecision::Exact,
            Precision::SetupAware => FlowPrecision::SetupAware,
            Precision::Conservative => FlowPrecision::Conservative,
            Precision::Heuristic => FlowPrecision::Heuristic,
        },
        unknowns: flow.unknowns.iter().map(sdk_unknown).collect(),
    }
}

fn sdk_unknown(unknown: &Unknown) -> FlowUnknown {
    match unknown {
        Unknown::UnitBudget(unit) => FlowUnknown::UnitBudget { unit: unit.clone() },
        Unknown::Deadline => FlowUnknown::Deadline,
        Unknown::CallDepth(function) => FlowUnknown::CallDepth {
            function: function.clone(),
        },
        Unknown::UnresolvedCall { function, line } => FlowUnknown::UnresolvedCall {
            function: function.clone(),
            line: *line,
        },
        Unknown::LeavesProgram {
            function,
            line,
            callee,
        } => FlowUnknown::LeavesProgram {
            function: function.clone(),
            line: *line,
            callee: callee.clone(),
        },
        Unknown::UntrackedValue {
            function,
            line,
            construct,
        } => FlowUnknown::UntrackedValue {
            function: function.clone(),
            line: *line,
            construct: construct.clone(),
        },
    }
}
