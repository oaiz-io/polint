//! Typed Go frontend facts shared between the engine and SDK fact views
//! (`GoTypes` and `Routes`).

use crate::internal_core::{FileId, Span, StableKeyId};
use serde::Deserialize;
#[cfg(any(feature = "engine", test))]
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct GoSemanticFunctionId(pub(crate) u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct GoSemanticMethodSetId(pub(crate) u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct GoSemanticImplementsId(pub(crate) u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct GoSemanticInstantiationId(pub(crate) u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct GoSemanticFieldId(pub(crate) u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct GoSemanticParamId(pub(crate) u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct GoSemanticRouteId(pub(crate) u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct GoSemanticRouteServeId(pub(crate) u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) enum GoSemanticFunctionKind {
    Function,
    Method,
    Init,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) enum GoGenericKind {
    Type,
    Func,
}

/// How a route's handler or middleware was identified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) enum GoRouteFunctionKind {
    /// A declared function or method, passed by name or as a method value.
    Function,
    /// A function literal.
    Literal,
    /// The value a call returned; named by the function that produced it.
    Factory,
    /// A value read from a struct field nothing visible stored a function in.
    Field,
    /// A value the route interpreter could not identify.
    Unknown,
}

/// One handler or middleware of a route, as the route interpreter named it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct GoRouteFunction {
    pub(crate) name: String,
    pub(crate) kind: GoRouteFunctionKind,
    /// The struct field the value was read from (`pkg.Type.Field`), if any.
    pub(crate) field: Option<String>,
}

/// What a route serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) enum GoRouteTransport {
    /// An HTTP route: a method and a path.
    Http,
    /// A message subscription: a topic and a handler name.
    Message,
}

/// A route the program registers with a modelled framework: where it is
/// registered, what it serves, its handler, and the middleware a request
/// passes through first.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct GoSemanticRouteFact {
    pub(crate) id: GoSemanticRouteId,
    pub(crate) stable_key: StableKeyId,
    pub(crate) framework: String,
    pub(crate) transport: GoRouteTransport,
    /// The HTTP method, `*` for any, `?` when it is not a constant; empty for a
    /// message route.
    pub(crate) method: String,
    /// The full path (with every group and mount prefix) or the topic; parts
    /// the interpreter could not read are `{?}`.
    pub(crate) path: String,
    pub(crate) path_complete: bool,
    /// The path the registration call itself names, without the prefixes of
    /// the groups and mounts above it.
    pub(crate) registered_path: String,
    /// A message handler's registered name.
    pub(crate) name: Option<String>,
    pub(crate) handlers: Vec<GoRouteFunction>,
    pub(crate) middleware: Vec<GoRouteFunction>,
    pub(crate) middleware_complete: bool,
    /// The routers the registration acted on (one per calling context that
    /// reached it with the same result), and the routers they derive from.
    pub(crate) routers: Vec<String>,
    pub(crate) router_roots: Vec<String>,
    /// The function the registration call is written in.
    pub(crate) function: String,
    pub(crate) relative_file: Option<String>,
    pub(crate) file: Option<FileId>,
    pub(crate) span: Option<Span>,
}

/// A call that dispatches requests to a router (an `http.Handler` serve call,
/// a test server): every route below one of `router_roots` is reachable from
/// `function`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct GoSemanticRouteServeFact {
    pub(crate) id: GoSemanticRouteServeId,
    pub(crate) stable_key: StableKeyId,
    pub(crate) function: String,
    pub(crate) router_roots: Vec<String>,
    pub(crate) relative_file: Option<String>,
    pub(crate) file: Option<FileId>,
    pub(crate) span: Option<Span>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct GoSemanticFunctionFact {
    pub(crate) id: GoSemanticFunctionId,
    pub(crate) stable_key: StableKeyId,
    pub(crate) package_id: String,
    pub(crate) package_path: String,
    pub(crate) name: String,
    pub(crate) qualified: String,
    pub(crate) signature: String,
    pub(crate) kind: GoSemanticFunctionKind,
    pub(crate) receiver: Option<String>,
    pub(crate) relative_file: Option<String>,
    pub(crate) file: Option<FileId>,
    pub(crate) span: Option<Span>,
}

/// A concrete type of a loaded package that implements an interface, directly
/// or (`via_pointer`) only through a pointer to it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct GoSemanticImplementsFact {
    pub(crate) id: GoSemanticImplementsId,
    pub(crate) stable_key: StableKeyId,
    pub(crate) package_id: String,
    pub(crate) type_name: String,
    pub(crate) interface: String,
    pub(crate) via_pointer: bool,
}

/// A generic type or function instantiation written in source.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct GoSemanticInstantiationFact {
    pub(crate) id: GoSemanticInstantiationId,
    pub(crate) stable_key: StableKeyId,
    pub(crate) package_id: String,
    pub(crate) generic: String,
    pub(crate) generic_kind: GoGenericKind,
    pub(crate) type_args: Vec<String>,
    pub(crate) type_name: String,
    pub(crate) relative_file: Option<String>,
    pub(crate) file: Option<FileId>,
    pub(crate) span: Option<Span>,
}

/// A field of a struct type declared in a loaded package.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct GoSemanticFieldFact {
    pub(crate) id: GoSemanticFieldId,
    pub(crate) stable_key: StableKeyId,
    pub(crate) package_id: String,
    pub(crate) owner: String,
    pub(crate) name: String,
    pub(crate) index: u32,
    pub(crate) field_type: String,
    pub(crate) embedded: bool,
    pub(crate) tag: Option<String>,
    pub(crate) relative_file: Option<String>,
    pub(crate) file: Option<FileId>,
    pub(crate) span: Option<Span>,
}

/// A declared parameter of a function with source.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct GoSemanticParamFact {
    pub(crate) id: GoSemanticParamId,
    pub(crate) stable_key: StableKeyId,
    pub(crate) package_id: String,
    pub(crate) function: String,
    pub(crate) index: u32,
    pub(crate) name: String,
    pub(crate) type_name: String,
    pub(crate) variadic: bool,
    pub(crate) relative_file: Option<String>,
    pub(crate) file: Option<FileId>,
    pub(crate) span: Option<Span>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct GoSemanticMethodSetFact {
    pub(crate) id: GoSemanticMethodSetId,
    pub(crate) stable_key: StableKeyId,
    pub(crate) package_id: String,
    pub(crate) package_path: String,
    pub(crate) type_name: String,
    pub(crate) methods: Vec<String>,
}
