//! Data-flow models of one language: the built-in ones and a repository's
//! source, sink, sanitizer, opaque and propagator tables of
//! `.polint/models/*.toml` (`[[go_flow_sink]]`, `[[ts_flow_sink]]`), which
//! apply alongside them. See `docs/facts/data-flow.md`.

use std::path::Path;

use crate::analysis_neutral::taint::models::{
    Models, OpaqueModel, PropagatorModel, SinkModel, SourceModel, Target,
};
use crate::analysis_neutral::taint::solver::Given;
use crate::diagnostics::{Diagnostic, TextRange};
use crate::go::model_files::{ModelFile, model_files};

/// The keys a table of each kind may have.
const TARGET_KEYS: &[&str] = &["function", "functions", "receivers", "methods", "packages"];
const SOURCE_KEYS: &[&str] = &[
    "kind",
    "output",
    "argument",
    "parameter_type",
    "own_result",
    "certain",
];
/// A key only a TypeScript source has.
const FIELDS_KEY: &str = "fields";
/// What the names of Go's tables start with.
pub(crate) const GO_PREFIX: &str = "go_flow_";
const SINK_KEYS: &[&str] = &["kind", "arguments", "arguments_from", "own_result"];
const OPAQUE_KEYS: &[&str] = &["parameter_type", "field", "unless_made"];
const PROPAGATOR_KEYS: &[&str] = &["from", "to", "result", "fresh", "only"];

/// The built-in models and a repository's own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FlowModels {
    pub(crate) models: Models,
    /// One message per model file or table that could not be used, naming the
    /// file. Such a table is left out; the other models still apply.
    pub(crate) problems: Vec<String>,
    /// The digest of the built-in models and of every repository table read.
    pub(crate) digest: String,
}

/// A data-flow model file or table the run could not use; the other models
/// apply.
pub(crate) fn problem_diagnostic(problem: &str) -> Diagnostic {
    Diagnostic::warning(
        "polint/flow-model",
        "<workspace>",
        TextRange::point(1, 1),
        format!("data-flow model not used: {problem}"),
    )
}

/// Reads the built-in models and every table under `.polint/models` whose name
/// starts with `prefix` (`go_flow_`).
pub(crate) fn load(root: &Path, built_in: &str, prefix: &str) -> FlowModels {
    let mut models = Models::parse(built_in).expect("the built-in flow models parse");
    settle(&mut models, prefix);
    let mut problems = Vec::new();
    let mut digest_parts = vec![built_in.to_string()];
    for ModelFile { name, text } in model_files(root) {
        let text = match text {
            Ok(text) => text,
            Err(error) => {
                problems.push(format!("{name}: could not be read: {error}"));
                continue;
            }
        };
        let table = match toml::from_str::<toml::Table>(&text) {
            Ok(table) => table,
            Err(error) => {
                problems.push(format!("{name}: invalid flow model: {error}"));
                continue;
            }
        };
        let mut read = Models::default();
        for (key, value) in &table {
            let Some(kind) = key.strip_prefix(prefix) else {
                continue;
            };
            let Some(entries) = value.as_array() else {
                problems.push(format!("{name}: `{key}` must be an array of tables"));
                continue;
            };
            for (index, entry) in entries.iter().enumerate() {
                if let Err(problem) = read_table(&mut read, prefix, kind, entry) {
                    problems.push(format!("{name}: {key} {index}: {problem}"));
                }
            }
        }
        settle(&mut read, prefix);
        if read != Models::default() {
            digest_parts.push(name);
            digest_parts.push(text);
            models.extend(read);
        }
    }
    let parts = digest_parts.iter().map(String::as_str).collect::<Vec<_>>();
    FlowModels {
        models,
        problems,
        digest: crate::internal_core::stable_hash(&parts),
    }
}

/// What the tables that do not say so mean. What a TypeScript source or sink returns
/// is its own, a propagator there gives a copy, and what no table names goes nowhere:
/// the program shows the rest at the call. For Go none of it is known.
fn settle(models: &mut Models, prefix: &str) {
    let settled = Some(prefix != GO_PREFIX);
    for source in &mut models.sources {
        source.own_result = source.own_result.or(settled);
    }
    for sink in &mut models.sinks {
        sink.own_result = sink.own_result.or(settled);
    }
    for propagator in &mut models.propagators {
        propagator.fresh = propagator.fresh.or(settled);
        propagator.only = propagator.only.or(settled);
    }
}

/// Reads one `[[<prefix><kind>]]` table into `models`.
fn read_table(
    models: &mut Models,
    prefix: &str,
    kind: &str,
    entry: &toml::Value,
) -> Result<(), String> {
    let Some(table) = entry.as_table() else {
        return Err("must be a table".to_string());
    };
    let allowed: Vec<&str> = match kind {
        "source" => {
            let fields = (prefix != GO_PREFIX).then_some(FIELDS_KEY);
            let keys = TARGET_KEYS.iter().chain(SOURCE_KEYS).copied();
            keys.chain(fields).collect()
        }
        "sink" => TARGET_KEYS.iter().chain(SINK_KEYS).copied().collect(),
        "sanitizer" => TARGET_KEYS.to_vec(),
        "opaque" => TARGET_KEYS.iter().chain(OPAQUE_KEYS).copied().collect(),
        "propagator" => TARGET_KEYS.iter().chain(PROPAGATOR_KEYS).copied().collect(),
        _ => return Err(format!("unknown table `{prefix}{kind}`")),
    };
    if let Some(unknown) = table.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("unknown field `{unknown}`"));
    }
    let parse_error = |error: toml::de::Error| error.message().to_string();
    match kind {
        "source" => {
            let model: SourceModel = entry.clone().try_into().map_err(parse_error)?;
            if model.kind.trim().is_empty() {
                return Err("`kind` must not be empty".to_string());
            }
            match model.output.as_deref() {
                None | Some("result") => {}
                Some("argument") if model.argument.is_some() => {}
                Some("argument") => {
                    return Err("`output = \"argument\"` needs an `argument`".to_string());
                }
                Some(other) => {
                    return Err(format!(
                        "unknown output `{other}` (expected `result` or `argument`)"
                    ));
                }
            }
            if model.parameter_type.is_none() {
                check_target(&model.target)?;
                if !model.fields.is_empty() && model.output.as_deref() == Some("argument") {
                    return Err("`fields` needs a `parameter_type` or a result".to_string());
                }
            }
            models.sources.push(model);
        }
        "sink" => {
            let model: SinkModel = entry.clone().try_into().map_err(parse_error)?;
            if model.kind.trim().is_empty() {
                return Err("`kind` must not be empty".to_string());
            }
            check_target(&model.target)?;
            models.sinks.push(model);
        }
        "sanitizer" => {
            let target: Target = entry.clone().try_into().map_err(parse_error)?;
            check_target(&target)?;
            models.sanitizers.push(target);
        }
        "opaque" => {
            let model: OpaqueModel = entry.clone().try_into().map_err(parse_error)?;
            if model.parameter_type.is_none() {
                check_target(&model.target)?;
            } else if model.target != Target::default() {
                return Err("`parameter_type` goes with no function".to_string());
            }
            models.opaque.push(model);
        }
        _ => {
            let model: PropagatorModel = entry.clone().try_into().map_err(parse_error)?;
            model.from.taken()?;
            let (to, _) = model.to.given()?;
            if model.result.is_some() && to != Given::Result {
                return Err("`result` needs `to = \"result\"`".to_string());
            }
            check_target(&model.target)?;
            models.propagators.push(model);
        }
    }
    Ok(())
}

/// A model names functions by `function`/`functions`, by both `receivers` and
/// `methods`, or by `packages`, in one of these forms.
fn check_target(target: &Target) -> Result<(), String> {
    let names_functions = target
        .function
        .as_deref()
        .is_some_and(|function| !function.trim().is_empty())
        || !target.functions.is_empty();
    let names_methods = !target.receivers.is_empty() && !target.methods.is_empty();
    let has_other = names_functions || !target.receivers.is_empty() || !target.methods.is_empty();
    if target.names_packages() {
        return if has_other {
            Err("`packages` names every function there, and goes with no other name".to_string())
        } else {
            Ok(())
        };
    }
    match (names_functions, names_methods) {
        (true, true) => Err(
            "name either a `function` (or `functions`) or `receivers` and `methods`, not both"
                .to_string(),
        ),
        (false, false) => {
            Err("needs a `function` or `functions`, or both `receivers` and `methods`".to_string())
        }
        _ => Ok(()),
    }
}
