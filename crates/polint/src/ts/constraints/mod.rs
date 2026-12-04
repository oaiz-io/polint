//! Value flow of one TypeScript or JavaScript file, lowered from oxc's
//! semantic model into rows the points-to solver reads.
//!
//! The lowering is total: every expression of a lowered file is described by
//! rows, or is an unknown operation whose result is open and whose operands
//! escape. Openness then follows escape: a value that reaches code the rows do
//! not describe may be read and called by that code, so the solver opens what
//! it can reach. A file with `with`, a direct `eval` or a partial parse is not
//! lowered at all, and its calls pass open values.
//!
//! [`described`] decides which call sites the rows describe completely, so
//! that the graph names the rows' callee there and keeps the earlier callee
//! everywhere else.

pub(crate) mod described;
#[cfg(feature = "lang-typescript")]
mod lower;

/// The field a call reads its callee `o[k]` through when the rows cannot
/// fold `k`. It stands for the elements of `o` when `o` is an array the
/// package alone holds and writes by name; it reads nothing otherwise.
pub(crate) const CALLEE_ELEMENTS: &str = "$callee_elements";

/// The field of an object that holds the functions installed on it under a
/// key the rows cannot fold (`o[k] = function () {}`). No read names it: it
/// makes them methods of the object, which receive its receivers as `this`.
pub(crate) const KEYED_MEMBER: &str = "$keyed";

/// The prefixes of the fields that hold the getter and the setter of a
/// field: `$get:exact:size` holds the getter of `size`.
pub(crate) const GETTER_PREFIX: &str = "$get:";
pub(crate) const SETTER_PREFIX: &str = "$set:";
pub(crate) mod platform;

use crate::analysis_api::ImportSyntax;
pub(crate) use crate::analysis_neutral::semantic_graph::constraints::Invocable;
#[cfg(feature = "lang-typescript")]
pub(crate) use lower::{lower_ts_program_value_flows, lower_ts_source_value_flows};

/// A byte range of the lowered file: a function's span or a call site's span,
/// as the frontend records them.
pub(crate) type FlowSpan = (u32, u32);

/// A variable of the lowered rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum FlowVar {
    /// A binding of the file, by oxc symbol index. Top-level bindings of a
    /// script are file-scoped, as in a CommonJS module.
    Local(u32),
    Namespace,
    Module,
    Exports,
    RequestNamespace(u32),
    RequestModule(u32),
    /// The value of one expression.
    Temp(u32),
    /// The function object of the function with this span.
    Function(FlowSpan),
    /// A positional parameter of the function with this span.
    Param(FlowSpan, u8),
    /// The `this` of the function with this span.
    This(FlowSpan),
    /// The returned value of the function with this span.
    Return(FlowSpan),
    /// The elements of the rest parameter of the function with this span:
    /// the arguments past its positional parameters.
    Rest(FlowSpan),
    /// A value the rows do not describe.
    Open,
    /// Values that reach code the rows do not describe: they escape.
    Sink,
    /// Primitive values only: no object, no function.
    Prim,
}

/// An object allocated by a file's rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum FlowObject {
    Site(FlowSpan),
    Namespace,
    Module,
    Exports,
}

/// One flow row of a lowered file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FlowRow {
    /// `dst` holds every value of `src`.
    Copy { dst: FlowVar, src: FlowVar },
    /// `dst` holds the object allocated at `object`.
    Alloc { dst: FlowVar, object: FlowObject },
    /// `dst` holds the values of `field` of the objects of `base`.
    Load {
        dst: FlowVar,
        base: FlowVar,
        field: Box<str>,
    },
    /// `field` of the objects of `base` holds every value of `src`.
    Store {
        base: FlowVar,
        field: Box<str>,
        src: FlowVar,
    },
}

/// One call site of a lowered file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct FlowCall {
    /// The call site's span, as the frontend records it.
    pub(crate) site: FlowSpan,
    pub(crate) callee: FlowVar,
    /// The value `this` is bound to, when the call passes one.
    pub(crate) receiver: Option<FlowVar>,
    pub(crate) arguments: Vec<FlowVar>,
    /// The first argument written as a spread: it and every later argument
    /// reach the callee at positions the rows do not know.
    pub(crate) spread_from: Option<usize>,
    pub(crate) result: FlowVar,
    /// The object a `new` allocates, passed as the receiver.
    pub(crate) constructs: Option<FlowSpan>,
    /// The site constructs with its callee instead of calling it: a `new`, a
    /// `super()` call or the parent call of an implicit derived constructor.
    pub(crate) construct: bool,
    /// A platform invocation stays conservative, even with one known target.
    pub(crate) model: Option<Box<str>>,
}

/// A function whose body was lowered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct LoweredFunction {
    pub(crate) span: FlowSpan,
    /// Positional parameters, each a [`FlowVar::Param`].
    pub(crate) params: u8,
    pub(crate) invocable: Invocable,
}

/// A module a file requests, and how the request is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FlowRequest {
    pub(crate) specifier: Box<str>,
    pub(crate) syntax: ImportSyntax,
}

/// The lowered value flow of one file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TsValueFlows {
    /// False when the file was not lowered; it then has no rows.
    pub(crate) lowered: bool,
    pub(crate) requests: Vec<FlowRequest>,
    pub(crate) esm: bool,
    pub(crate) rows: Vec<FlowRow>,
    pub(crate) calls: Vec<FlowCall>,
    pub(crate) functions: Vec<LoweredFunction>,
    /// The functions with a rest parameter, each with a [`FlowVar::Rest`].
    pub(crate) rests: Vec<FlowSpan>,
    /// The variables whose objects the package writes in a way the rows
    /// cannot name; the rows let them escape as well.
    pub(crate) rewritten: Vec<FlowVar>,
    /// The binding of a parameter, with the methods its function calls on
    /// it unconditionally. An outside instance without each of them is not
    /// read through it.
    pub(crate) required: Vec<(FlowVar, Vec<Box<str>>)>,
}

/// Lowers a file that was not lowered during extraction.
#[cfg(not(feature = "lang-typescript"))]
pub(crate) fn lower_ts_source_value_flows(_file: &crate::analysis_api::SourceFile) -> TsValueFlows {
    TsValueFlows::default()
}

#[cfg(all(test, feature = "lang-go", feature = "lang-typescript"))]
mod callable_values;
