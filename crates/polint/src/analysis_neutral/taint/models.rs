//! Data-flow models as data: sources, sinks, sanitizers, opaque functions and
//! propagators, read from TOML tables (the built-in defaults and a repository's
//! own).

use std::collections::BTreeSet;

use serde::Deserialize;

use crate::analysis_neutral::taint::solver::{
    Arguments, Ending, ExternalModels, Given, Matcher, Propagator, SinkSpec, SourceSpec, Taken,
};

/// Names functions: by qualified name (`os/exec.Command`), as methods of named
/// types (`receivers` with `methods`; a pointer receiver, an interface method and
/// a generic instance all match), or all those of `packages`.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
pub(crate) struct Target {
    #[serde(default)]
    pub(crate) function: Option<String>,
    #[serde(default)]
    pub(crate) functions: BTreeSet<String>,
    #[serde(default)]
    pub(crate) receivers: BTreeSet<String>,
    #[serde(default)]
    pub(crate) methods: BTreeSet<String>,
    #[serde(default)]
    pub(crate) packages: BTreeSet<String>,
}

impl Target {
    /// Whether it names a function.
    pub(crate) fn matches(&self, name: &DeclaredName) -> bool {
        if self.names_packages() {
            return self.packages.contains(name.package);
        }
        if let Some((receiver, method)) = name.method {
            return self.methods.contains(method) && self.receivers.contains(receiver);
        }
        self.function.as_deref() == Some(name.whole) || self.functions.contains(name.whole)
    }

    /// Whether it names whole packages. What another table says of one function
    /// there goes first.
    pub(crate) fn names_packages(&self) -> bool {
        !self.packages.is_empty()
    }
}

/// The name a function is declared with, taken apart once for all tables.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DeclaredName<'a> {
    whole: &'a str,
    /// The receiver's type and the method, for a method.
    method: Option<(&'a str, &'a str)>,
    package: &'a str,
}

impl<'a> DeclaredName<'a> {
    pub(crate) fn new(whole: &'a str) -> DeclaredName<'a> {
        let method = split_method(whole);
        DeclaredName {
            whole,
            method,
            package: package_of(method.map_or(whole, |(receiver, _)| receiver)),
        }
    }
}

/// `(*pkg/path.Type).Method` → (`pkg/path.Type`, `Method`).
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
    let last = name.rfind('/').map_or(0, |slash| slash + 1);
    match name[last..].find('.') {
        Some(dot) => &name[..last + dot],
        None => name,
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
    /// `false` when the kind says more than the call or the type shows: what a router
    /// gives need not be the address of the page. A flow from there is only possible.
    #[serde(default)]
    pub(crate) certain: Option<bool>,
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

/// A place of a call that a propagator names: an argument by its position, or by a
/// word `receiver`, `any`, `arguments` or `result`. A field of the object there
/// follows a dot (`receiver.Stdout`, `0.Body`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub(crate) enum Place {
    Argument(u16),
    Named(String),
}

impl Place {
    /// The place without its field, and the field.
    fn parts(&self) -> (Result<u16, &str>, Option<&str>) {
        let name = match self {
            Place::Argument(position) => return (Ok(*position), None),
            Place::Named(name) => name.as_str(),
        };
        let (place, field) = match name.split_once('.') {
            Some((place, field)) => (place, Some(field)),
            None => (name, None),
        };
        (place.parse().map_err(|_| place), field)
    }

    pub(crate) fn taken(&self) -> Result<(Taken, Option<&str>), String> {
        let (place, field) = self.parts();
        let taken = match place {
            Ok(position) => Taken::Argument(position),
            Err("any") => Taken::Any,
            Err("receiver") => Taken::Receiver,
            Err(other) => {
                return Err(format!(
                    "unknown `from` `{other}` (expected a position, `receiver` or `any`)"
                ));
            }
        };
        Ok((taken, field))
    }

    pub(crate) fn given(&self) -> Result<(Given, Option<&str>), String> {
        let (place, field) = self.parts();
        let given = match place {
            Ok(position) => Given::Argument(position),
            Err("arguments") => Given::Arguments,
            Err("receiver") => Given::Receiver,
            Err("result") => Given::Result,
            Err(other) => {
                return Err(format!(
                    "unknown `to` `{other}` (expected a position, `arguments`, `receiver` or \
                     `result`)"
                ));
            }
        };
        Ok((given, field))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct PropagatorModel {
    #[serde(flatten)]
    pub(crate) target: Target,
    pub(crate) from: Place,
    /// The argument whose pointee gets the taint, `"arguments"`, `"receiver"` or
    /// `"result"`.
    pub(crate) to: Place,
    /// Which of several results it is.
    #[serde(default)]
    pub(crate) result: Option<u16>,
    /// What goes over is a copy. Without it, what is written later below `to`
    /// reaches the object at `from` too.
    #[serde(default)]
    pub(crate) fresh: Option<bool>,
    /// The function does nothing with what no table of it names. Without it, a value
    /// passed there is one that leaves the program.
    #[serde(default)]
    pub(crate) only: Option<bool>,
}

/// Functions through which nothing flows, but into an error.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub(crate) struct OpaqueModel {
    #[serde(flatten)]
    pub(crate) target: Target,
    /// What is written to an object of this type that comes from code outside the
    /// program ends there. The table names no function then.
    #[serde(default)]
    pub(crate) parameter_type: Option<String>,
    /// The field of the object that is so, or all of it.
    #[serde(default)]
    pub(crate) field: Option<String>,
    /// The interface whose objects can come back to the program when it makes one: the
    /// type itself, unless it is given.
    #[serde(default)]
    pub(crate) unless_made: Option<String>,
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
    pub(crate) opaque: Vec<OpaqueModel>,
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
    /// Each with whether what it names is certainly one of the kind.
    pub(crate) fn sources_of_kind(&self, kind: &str) -> Vec<(SourceSpec, bool)> {
        self.sources
            .iter()
            .filter(|model| model.kind == kind)
            .map(|model| {
                let source = if let Some(type_name) = &model.parameter_type {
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
                };
                (source, model.certain != Some(false))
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
            opaque: self
                .opaque
                .iter()
                .filter(|it| it.parameter_type.is_none())
                .map(|it| target(&it.target))
                .collect(),
            ending: self
                .opaque
                .iter()
                .filter_map(|model| {
                    let type_name = model.parameter_type.clone()?;
                    Some(Ending {
                        unless_made: model.unless_made.clone().unwrap_or(type_name.clone()),
                        type_name,
                        field: model.field.clone(),
                    })
                })
                .collect(),
            propagators: self
                .propagators
                .iter()
                .filter_map(|model| {
                    // A table that names another place was refused when it was read.
                    let (from, from_field) = model.from.taken().ok()?;
                    let (to, to_field) = model.to.given().ok()?;
                    Some(Propagator {
                        callee: target(&model.target),
                        from,
                        from_field: from_field.map(str::to_string),
                        to: match (to, model.result) {
                            (Given::Result, Some(position)) => Given::OneResult(position),
                            (given, _) => given,
                        },
                        to_field: to_field.map(str::to_string),
                        fresh: model.fresh == Some(true),
                        only: model.only == Some(true),
                    })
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
