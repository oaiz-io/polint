//! Data-flow models as data: sources, sinks, sanitizers, opaque functions and
//! propagators, read from TOML tables (the built-in defaults and a repository's
//! own).

use serde::Deserialize;

use crate::analysis_neutral::taint::solver::{
    Arguments, ExternalModels, Given, Matcher, Propagator, SinkSpec, SourceSpec, Taken,
};

/// Names functions: by qualified name (`os/exec.Command`), as methods of named
/// types (`receivers` with `methods`; a pointer receiver, an interface method and
/// a generic instance all match), or all those of `packages`.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
pub(crate) struct Target {
    #[serde(default)]
    pub(crate) function: Option<String>,
    #[serde(default)]
    pub(crate) functions: Vec<String>,
    #[serde(default)]
    pub(crate) receivers: Vec<String>,
    #[serde(default)]
    pub(crate) methods: Vec<String>,
    #[serde(default)]
    pub(crate) packages: Vec<String>,
}

impl Target {
    /// Whether it names a function.
    pub(crate) fn matches(&self, qualified: &str) -> bool {
        if self.names_packages() {
            let receiver = split_method(qualified).map_or(qualified, |(receiver, _)| receiver);
            let package = package_of(receiver);
            return self.packages.iter().any(|wanted| wanted == package);
        }
        if let Some((receiver, method)) = split_method(qualified) {
            let receiver = strip_type_args(receiver);
            return self.methods.iter().any(|wanted| wanted == method)
                && self.receivers.iter().any(|wanted| wanted == receiver);
        }
        let name = strip_type_args(qualified);
        self.function.as_deref() == Some(name) || self.functions.iter().any(|wanted| wanted == name)
    }

    /// Whether it names whole packages. What another table says of one function
    /// there goes first.
    pub(crate) fn names_packages(&self) -> bool {
        !self.packages.is_empty()
    }
}

/// `(*pkg/path.Type[T]).Method` → (`pkg/path.Type[T]`, `Method`).
fn split_method(qualified: &str) -> Option<(&str, &str)> {
    let rest = qualified.strip_prefix('(')?;
    let close = rest.find(").")?;
    let receiver = rest[..close].trim_start_matches('*');
    let method = &rest[close + 2..];
    Some((receiver, method))
}

/// The package or module of a function or a type: what comes before the `#`, or
/// before the first dot after the last slash.
fn package_of(name: &str) -> &str {
    if let Some((module, _)) = name.split_once('#') {
        return module;
    }
    let name = strip_type_args(name);
    let last = name.rfind('/').map_or(0, |slash| slash + 1);
    match name[last..].find('.') {
        Some(dot) => &name[..last + dot],
        None => name,
    }
}

/// A name without its generic type arguments (`pkg.F[int]` → `pkg.F`). In a name
/// that a file's path begins, a bracket is part of the path
/// (`app/[id]/route.ts#GET`).
fn strip_type_args(name: &str) -> &str {
    match name.find('[') {
        Some(open) if !name.contains('#') => &name[..open],
        _ => name,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub(crate) struct SourceModel {
    pub(crate) kind: String,
    #[serde(flatten)]
    pub(crate) target: Target,
    /// `result`, or `argument` (what argument `argument` points to).
    #[serde(default)]
    pub(crate) output: Option<String>,
    #[serde(default)]
    pub(crate) argument: Option<u16>,
    /// A parameter of this type is a source.
    #[serde(default)]
    pub(crate) parameter_type: Option<String>,
    /// The properties of such a parameter that are sources; none means all of it.
    #[serde(default)]
    pub(crate) fields: Vec<String>,
    /// The result of the call holds nothing of its arguments.
    #[serde(default)]
    pub(crate) own_result: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub(crate) struct SinkModel {
    pub(crate) kind: String,
    #[serde(flatten)]
    pub(crate) target: Target,
    /// Argument positions that are sinks (receiver excluded); none means all.
    #[serde(default)]
    pub(crate) arguments: Vec<u16>,
    /// Every argument from this position on is a sink.
    #[serde(default)]
    pub(crate) arguments_from: Option<u16>,
    /// The result of the call holds nothing of its arguments.
    #[serde(default)]
    pub(crate) own_result: Option<bool>,
}

/// Where a propagator takes taint from: an argument position, the receiver, or
/// any of them.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub(crate) enum PropagatorFrom {
    Argument(u16),
    /// `"receiver"` or `"any"`.
    Named(String),
}

impl PropagatorFrom {
    pub(crate) fn taken(&self) -> Taken {
        match self {
            PropagatorFrom::Argument(position) => Taken::Argument(*position),
            PropagatorFrom::Named(name) if name == "any" => Taken::Any,
            PropagatorFrom::Named(_) => Taken::Receiver,
        }
    }
}

/// Where a propagator gives taint to: what an argument points to, what all of
/// them or the receiver do, or the result.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub(crate) enum PropagatorTo {
    Argument(u16),
    Named(Given),
}

impl PropagatorTo {
    pub(crate) fn given(&self) -> Given {
        match self {
            PropagatorTo::Argument(position) => Given::Argument(*position),
            PropagatorTo::Named(given) => *given,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct PropagatorModel {
    #[serde(flatten)]
    pub(crate) target: Target,
    pub(crate) from: PropagatorFrom,
    /// The argument whose pointee gets the taint, `"arguments"`, `"receiver"` or
    /// `"result"`.
    pub(crate) to: PropagatorTo,
    /// Which of several results it is.
    #[serde(default)]
    pub(crate) result: Option<u16>,
    /// The result works on what it was made from, or is a part of it: what is
    /// written to the result reaches the arguments and the receiver too.
    #[serde(default)]
    pub(crate) shares: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub(crate) struct Models {
    #[serde(default, rename = "source")]
    pub(crate) sources: Vec<SourceModel>,
    #[serde(default, rename = "sink")]
    pub(crate) sinks: Vec<SinkModel>,
    #[serde(default, rename = "sanitizer")]
    pub(crate) sanitizers: Vec<Target>,
    #[serde(default, rename = "opaque")]
    pub(crate) opaque: Vec<Target>,
    #[serde(default, rename = "propagator")]
    pub(crate) propagators: Vec<PropagatorModel>,
}

impl Models {
    pub(crate) fn parse(text: &str) -> Result<Models, toml::de::Error> {
        toml::from_str(text)
    }

    /// Adds another model document's tables after this one's.
    pub(crate) fn extend(&mut self, other: Models) {
        self.sources.extend(other.sources);
        self.sinks.extend(other.sinks);
        self.sanitizers.extend(other.sanitizers);
        self.opaque.extend(other.opaque);
        self.propagators.extend(other.propagators);
    }

    /// The sources of one kind (`http_request`, `message_payload`), as the
    /// solver's sources.
    pub(crate) fn sources_of_kind(&self, kind: &str) -> Vec<SourceSpec> {
        self.sources
            .iter()
            .filter(|model| model.kind == kind)
            .map(|model| {
                if let Some(type_name) = &model.parameter_type {
                    SourceSpec::Parameter {
                        function: None,
                        index: None,
                        type_name: Some(type_name.clone()),
                        fields: model.fields.clone(),
                    }
                } else if model.output.as_deref() == Some("argument") {
                    SourceSpec::CallArgumentPointee {
                        callee: Matcher::Target(model.target.clone()),
                        argument: model.argument.unwrap_or(0),
                    }
                } else {
                    SourceSpec::CallResult {
                        callee: Matcher::Target(model.target.clone()),
                        result: None,
                    }
                }
            })
            .collect()
    }

    /// The sinks of one kind (`sql`, `exec`, `log`, `publish`), as the solver's
    /// sinks.
    pub(crate) fn sinks_of_kind(&self, kind: &str) -> Vec<SinkSpec> {
        self.sinks
            .iter()
            .filter(|model| model.kind == kind)
            .map(|model| SinkSpec::CallArgument {
                callee: Matcher::Target(model.target.clone()),
                arguments: if !model.arguments.is_empty() {
                    Arguments::Only(model.arguments.clone())
                } else if let Some(first) = model.arguments_from {
                    Arguments::From(first)
                } else {
                    Arguments::All
                },
                receiver: false,
            })
            .collect()
    }

    /// What the models say library functions do with taint.
    pub(crate) fn external(&self) -> ExternalModels {
        let target = |target: &Target| Matcher::Target(target.clone());
        ExternalModels {
            sanitizers: self.sanitizers.iter().map(target).collect(),
            opaque: self.opaque.iter().map(target).collect(),
            propagators: self
                .propagators
                .iter()
                .map(|model| Propagator {
                    callee: target(&model.target),
                    from: model.from.taken(),
                    to: match (model.to.given(), model.result) {
                        (Given::Result, Some(position)) => Given::OneResult(position),
                        (given, _) => given,
                    },
                    shares: model.shares,
                })
                .collect(),
            known: self
                .sources
                .iter()
                .map(|model| &model.target)
                .chain(self.sinks.iter().map(|model| &model.target))
                .map(target)
                .collect(),
            own_results: {
                let sources = self.sources.iter().map(|it| (&it.target, it.own_result));
                let sinks = self.sinks.iter().map(|it| (&it.target, it.own_result));
                sources
                    .chain(sinks)
                    .filter(|(_, own)| *own == Some(true))
                    .map(|(it, _)| target(it))
                    .collect()
            },
        }
    }
}
