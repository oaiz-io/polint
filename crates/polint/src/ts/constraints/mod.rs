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

pub(crate) mod copies;
pub(crate) mod described;
#[cfg(feature = "lang-typescript")]
mod lower;

use std::collections::BTreeMap;
use std::ops::Range;

use serde::{Deserialize, Serialize};

/// The field a call reads its callee `o[k]` through when the rows cannot
/// fold `k`. The receiver's own properties and elements remain candidates
/// even if their order can change. The call stays open.
pub(crate) const CALLEE_ELEMENTS: &str = "$callee_elements";

/// A computed value read `o[k]`. The describe solve follows only possible
/// mutation effects through it, and the graph solve also links the
/// receiver's own properties and elements.
pub(crate) const DYNAMIC_VALUE: &str = "$dynamic_value";

/// An own value copied into an Object.values or Object.entries result.
/// It is followed like a computed read.
pub(crate) const ENUMERATED_VALUE: &str = "$enumerated_value";

/// The accessor prefix and lexical name of a private field.
pub(crate) fn private_name(field: &str) -> Option<(&'static str, &str)> {
    ["", GETTER_PREFIX, SETTER_PREFIX]
        .into_iter()
        .find_map(|accessor| {
            let name = field.strip_prefix(accessor)?.strip_prefix("private:")?;
            Some((accessor, name))
        })
}

/// Marks the name of a static private member. Only the constructor of the
/// declaring class has it, and no subclass inherits it.
pub(crate) const STATIC_PRIVATE: &str = "static:";

/// The objects a value holds that the package itself constructs.
pub(crate) const CONSTRUCTED: &str = "$constructed";

/// The slot of a literal that holds all of its own properties and elements,
/// for a read whose key and receiver are both unknown while describing.
pub(crate) const TABLE_MEMBERS: &str = "$table_members";

/// Own entries read by Object.create and Object.defineProperties after
/// the descriptor map reaches the call through ordinary value flow.
pub(super) const DESCRIPTOR_ENTRIES: &str = "$descriptor_entries";

/// Values installed under keys the rows cannot fold. These supply
/// possible mutation aliases and method receivers, never exact targets.
pub(crate) const KEYED_MEMBER: &str = "$keyed";

/// A numeric property contributes to array-like elements, but never
/// to the internal entries of a Map or Set.
pub(crate) const NUMERIC_ELEMENTS: &str = "$numeric_elements";

/// The prefixes of the fields that hold the getter and the setter of a
/// field: `$get:exact:size` holds the getter of `size`.
pub(crate) const GETTER_PREFIX: &str = "$get:";
pub(crate) const SETTER_PREFIX: &str = "$set:";
pub(super) const ANY_GETTER: &str = "$any_getter";
pub(super) const ANY_SETTER: &str = "$any_setter";
pub(crate) mod platform;

use crate::analysis_api::ImportSyntax;
pub(crate) use crate::analysis_neutral::semantic_graph::constraints::Invocable;
#[cfg(feature = "lang-typescript")]
pub(crate) use lower::{lower_ts_program_value_flows, lower_ts_source_value_flows};

/// A byte range of the lowered file: a function's span or a call site's span,
/// as the frontend records them.
pub(crate) type FlowSpan = (u32, u32);

/// A variable of the lowered rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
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
    /// An open value supplied by other code, which can return an escaped
    /// object. Widening a model signature alone does not imply this.
    Outside,
    /// Values that reach code the rows do not describe: they escape.
    Sink,
    /// Primitive values only: no object, no function.
    Prim,
}

/// The implicit prototype a literal can inherit a property from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) enum PrototypeFamily {
    Any,
    Array,
    Function,
}

/// Possible built-in effects survive binding copies and destructuring.
/// These labels describe possible writes. They cannot establish a callee.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum Intrinsic {
    Global,
    Object,
    ImplicitPrototype(PrototypeFamily),
    /// Unlike Array.prototype itself, a prototype reached through an
    /// instance can be the object providing an array iterator's next.
    InstancePrototype,
    /// A built-in constructor or an inherited constructor property can
    /// expose the prototype of a literal. This tracks effects only.
    ImplicitConstructor(PrototypeFamily),
    GetPrototype,
    /// The indexed properties of an array-like argument to apply.
    ApplySource(FlowVar),
    /// An indexed consumer can read computed keys and getter results.
    IndexedSource(FlowVar),
    /// Ordinary iteration consults array indices only on an array.
    IterationSource(FlowVar),
    /// A dynamic key on a known array may read a named member as well.
    ComputedArray {
        base: FlowVar,
        arrays_only: bool,
    },
    /// Object.create and Object.defineProperties take an own descriptor
    /// map. Its numeric keys can supply values to array-like consumers.
    DescriptorMap(FlowVar),
    /// A single property descriptor can supply either data or a getter.
    DescriptorValue(FlowVar),
    /// Serialization can invoke getters on nested values.
    ReadProperties {
        method: FlowVar,
    },
    /// Activate a possible installed getter only when its holder is read.
    DescriptorGetter {
        target: FlowVar,
        getter: FlowVar,
    },
    Collection,
    PropertyWrite,
    /// Object.assign can install a symbol method from any source.
    Assign,
    DefineProperty,
    DefineProperties,
    Reflect,
    Set,
    /// Position of the optional receiver after binding a prefix of Reflect.set.
    SetReceiver(usize),
    ReflectApply,
    ReflectGet,
    GetDescriptor,
    GetDescriptors,
    /// The lowering records the source binding. The solver follows the
    /// corresponding node so an extracted accessor retains its own body.
    DescriptorSource {
        target: FlowVar,
        plural: bool,
    },
    /// The map (plural) and its entries have different fields. Once a
    /// computed read supplies the descriptor, only its effects propagate.
    Descriptor {
        source: usize,
        plural: bool,
        projected: bool,
    },
    /// A possible accessor from a computed read of a descriptor or its fields.
    ComputedAccessor(usize),
    LookupGetter,
    LookupSetter,
    DefineGetter,
    DefineSetter,
    /// Node supplying the target or receiver captured by Reflect.get.bind.
    BoundGet(usize),
    Call,
    Apply,
    Bind,
    /// Binding bind to a forwarding method creates a function that can
    /// bind the method supplied to its next call.
    BoundBind(usize),
    /// A bound call or apply can capture the method and its receiver.
    BoundForward {
        method: usize,
        apply: bool,
        receiver: Option<usize>,
    },
    ArrayMutation,
    ArrayInsert(usize),
}

impl Intrinsic {
    fn member(field: &str, has: impl Fn(Self) -> bool) -> Option<Self> {
        Some(match field {
            "exact:Reflect" if has(Intrinsic::Global) => Intrinsic::Reflect,
            "exact:Object" if has(Intrinsic::Global) => Intrinsic::Object,
            "exact:Array" if has(Self::Global) => Self::ImplicitConstructor(PrototypeFamily::Array),
            "exact:Function" if has(Self::Global) => {
                Self::ImplicitConstructor(PrototypeFamily::Function)
            }
            "exact:prototype" => {
                let constructor = |family| has(Self::ImplicitConstructor(family));
                let family = if has(Self::Object) || constructor(PrototypeFamily::Any) {
                    PrototypeFamily::Any
                } else {
                    match (
                        constructor(PrototypeFamily::Array),
                        constructor(PrototypeFamily::Function),
                    ) {
                        (true, false) => PrototypeFamily::Array,
                        (false, true) => PrototypeFamily::Function,
                        (true, true) => PrototypeFamily::Any,
                        (false, false) => return None,
                    }
                };
                Self::ImplicitPrototype(family)
            }
            "exact:getPrototypeOf" if has(Self::Object) || has(Self::Reflect) => Self::GetPrototype,
            "exact:getOwnPropertyDescriptors" if has(Intrinsic::Object) => {
                Intrinsic::GetDescriptors
            }
            "exact:getOwnPropertyDescriptor"
                if has(Intrinsic::Object) || has(Intrinsic::Reflect) =>
            {
                Intrinsic::GetDescriptor
            }
            "exact:assign" | "exact:defineProperties" if has(Intrinsic::Object) => {
                Intrinsic::PropertyWrite
            }
            "exact:defineProperty" | "exact:setPrototypeOf"
                if has(Intrinsic::Object) || has(Intrinsic::Reflect) =>
            {
                Intrinsic::PropertyWrite
            }
            "exact:deleteProperty" if has(Intrinsic::Reflect) => Intrinsic::PropertyWrite,
            "exact:get" if has(Intrinsic::Reflect) => Intrinsic::ReflectGet,
            "exact:set" if has(Intrinsic::Reflect) => Intrinsic::Set,
            "exact:apply" if has(Intrinsic::Reflect) => Intrinsic::ReflectApply,
            _ => return None,
        })
    }
}

/// An object allocated by a file's rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) enum FlowObject {
    Site(FlowSpan),
    Namespace,
    Module,
    Exports,
}

/// One flow row of a lowered file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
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
        /// A later write can leave an inherited property visible at
        /// an earlier read. An initializer establishes an own property.
        possible: bool,
        base: FlowVar,
        field: Box<str>,
        src: FlowVar,
    },
}

/// One call site of a lowered file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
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

impl FlowCall {
    /// A leading spread can be empty, so any later argument may occupy
    /// the first position in the flow-insensitive argument representation.
    pub(in crate::ts) fn first_argument_candidates(&self) -> &[FlowVar] {
        if self.spread_from == Some(0) {
            &self.arguments
        } else {
            &self.arguments[..self.arguments.len().min(1)]
        }
    }
}

/// A function whose body was lowered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct LoweredFunction {
    pub(crate) span: FlowSpan,
    /// Positional parameters, each a [`FlowVar::Param`].
    pub(crate) params: u8,
    pub(crate) invocable: Invocable,
}

/// A module a file requests, and how the request is written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FlowRequest {
    pub(crate) specifier: Box<str>,
    pub(crate) syntax: ImportSyntax,
}

/// Scope of a write whose individual destinations are not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Rewrite {
    Object,
    /// An implicit consumer may mutate the value or its reachable fields.
    Consumer,
    /// A property write with no known key, possibly through outside code.
    Computed,
    ArraySlots,
    /// An element is stored without a corresponding numbered property.
    /// Appends leave the original literal prefix in place.
    Unpositioned,
    /// A length change invalidates indices without moving inherited properties.
    ArrayLength,
    /// The package may write the object, or one it holds, through an alias
    /// the rows lost. This weakens what is claimed of their fields and moves
    /// no value.
    LostAlias,
}

/// Keep the entire positional prefix. A later invocation appends its
/// written arguments after every captured value, including literals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BoundValue {
    target: FlowVar,
    receiver: FlowVar,
    prefix: Vec<FlowVar>,
    spread_from: Option<usize>,
}

/// Deterministic pair-sequence serde for maps whose keys cannot be JSON object
/// keys (such as enums or tuples), rejecting duplicate keys on deserialization.
mod sorted_pair_map {
    use std::collections::BTreeMap;

    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<K, V, S>(map: &BTreeMap<K, V>, serializer: S) -> Result<S::Ok, S::Error>
    where
        K: Serialize,
        V: Serialize,
        S: Serializer,
    {
        let pairs: Vec<(&K, &V)> = map.iter().collect();
        pairs.serialize(serializer)
    }

    pub(super) fn deserialize<'de, K, V, D>(deserializer: D) -> Result<BTreeMap<K, V>, D::Error>
    where
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        let pairs = Vec::<(K, V)>::deserialize(deserializer)?;
        let mut map = BTreeMap::new();
        for (key, value) in pairs {
            if map.insert(key, value).is_some() {
                return Err(D::Error::custom("duplicate key in serialized map"));
            }
        }
        Ok(map)
    }
}

/// The lowered value flow of one file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TsValueFlows {
    /// False when the file was not lowered; it then has no rows.
    pub(crate) lowered: bool,
    pub(crate) requests: Vec<FlowRequest>,
    pub(crate) globals: Vec<(FlowVar, Box<str>)>,
    /// The values whose written type is an object of a library, or has one as the
    /// property of this name, with the type as `module#Name`.
    pub(crate) typed: Vec<(FlowVar, Option<Box<str>>, Box<str>)>,
    pub(crate) esm: bool,
    pub(crate) rows: Vec<FlowRow>,
    pub(crate) calls: Vec<FlowCall>,
    pub(crate) functions: Vec<LoweredFunction>,
    /// The functions with a rest parameter, each with a [`FlowVar::Rest`].
    pub(crate) rests: Vec<FlowSpan>,
    /// The variables whose objects the package writes in a way the rows
    /// cannot name; the rows let them escape as well.
    pub(super) rewritten: Vec<(FlowVar, Rewrite)>,
    /// The normal iterator's positional values for a fixed spread tail,
    /// keyed by its first temporary. The width counts lowered slots,
    /// including any padding used by a platform operation.
    #[serde(with = "sorted_pair_map")]
    spread_positions: BTreeMap<FlowVar, (usize, Vec<FlowVar>)>,
    /// Bound functions keyed by the temporary allocated for each bind.
    #[serde(with = "sorted_pair_map")]
    bound_values: BTreeMap<FlowVar, BoundValue>,
    /// Builtins whose possible writes follow value-flow links.
    pub(crate) intrinsic_roots: Vec<(FlowVar, Intrinsic)>,
    /// The binding of a parameter, with the methods its function calls on
    /// it unconditionally. An outside instance without each of them is not
    /// read through it.
    pub(crate) required: Vec<(FlowVar, Vec<Box<str>>)>,
    /// The functions of the file that make closures over their own bindings
    /// and can be copied for one call; see [`copies`].
    pub(crate) factories: Vec<FunctionExtent>,
    /// The number of [`FlowVar::Temp`] variables the rows use: a copy numbers
    /// its own from here.
    pub(crate) temps: u32,
    /// The copies of functions made for one call each, by the span that names
    /// the copy, with the span of the function copied; see [`copies`].
    #[serde(with = "sorted_pair_map")]
    pub(crate) copied_functions: BTreeMap<FlowSpan, FlowSpan>,
    /// The index of the first call made by a copy, once one is made: every
    /// call from it on is in a copy.
    pub(crate) first_copied_call: Option<usize>,
}

/// Where the lowering of one function wrote: the rows, calls and other lists
/// of its body and the bodies of the functions in it, each a range of the
/// file's list, and the bindings declared in it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FunctionExtent {
    pub(crate) span: FlowSpan,
    pub(crate) rows: Range<usize>,
    pub(crate) calls: Range<usize>,
    pub(crate) functions: Range<usize>,
    pub(crate) rests: Range<usize>,
    pub(crate) required: Range<usize>,
    pub(crate) rewritten: Range<usize>,
    pub(crate) intrinsic_roots: Range<usize>,
    pub(crate) temps: Range<u32>,
    /// The bindings declared in the function, by symbol, ascending. Nothing
    /// outside the extent reads or writes them.
    pub(crate) locals: Vec<u32>,
}

impl TsValueFlows {
    /// Validates internal index, range, and variable references on deserialized
    /// value flows before projection consumes them.
    pub(crate) fn validate(&self) -> Result<(), String> {
        let req_len = self.requests.len();
        let check_span = |span: FlowSpan, label: &str| -> Result<(), String> {
            if span.0 > span.1 {
                return Err(format!("{label} span {}..{} is inverted", span.0, span.1));
            }
            Ok(())
        };
        let check_var = |var: FlowVar, label: &str| -> Result<(), String> {
            match var {
                FlowVar::RequestNamespace(idx) | FlowVar::RequestModule(idx) => {
                    if (idx as usize) >= req_len {
                        return Err(format!(
                            "{label} request index {idx} out of bounds ({req_len})"
                        ));
                    }
                }
                FlowVar::Temp(temp) => {
                    if temp >= self.temps {
                        return Err(format!(
                            "{label} temp index {temp} out of bounds ({})",
                            self.temps
                        ));
                    }
                }
                FlowVar::Function(span)
                | FlowVar::Param(span, _)
                | FlowVar::This(span)
                | FlowVar::Return(span)
                | FlowVar::Rest(span) => check_span(span, label)?,
                FlowVar::Local(_)
                | FlowVar::Namespace
                | FlowVar::Module
                | FlowVar::Exports
                | FlowVar::Open
                | FlowVar::Outside
                | FlowVar::Sink
                | FlowVar::Prim => {}
            }
            Ok(())
        };

        if !self.lowered
            && (!self.rows.is_empty()
                || !self.calls.is_empty()
                || !self.functions.is_empty()
                || !self.factories.is_empty())
        {
            return Err("unlowered TsValueFlows carries lowered rows or calls".to_string());
        }
        for &(var, _) in &self.globals {
            check_var(var, "global")?;
        }
        for &(var, ..) in &self.typed {
            check_var(var, "typed")?;
        }
        for row in &self.rows {
            match row {
                FlowRow::Copy { dst, src } => {
                    check_var(*dst, "row copy dst")?;
                    check_var(*src, "row copy src")?;
                }
                FlowRow::Alloc { dst, object } => {
                    check_var(*dst, "row alloc dst")?;
                    if let FlowObject::Site(span) = *object {
                        check_span(span, "row alloc site")?;
                    }
                }
                FlowRow::Load { dst, base, .. } => {
                    check_var(*dst, "row load dst")?;
                    check_var(*base, "row load base")?;
                }
                FlowRow::Store { base, src, .. } => {
                    check_var(*base, "row store base")?;
                    check_var(*src, "row store src")?;
                }
            }
        }
        for call in &self.calls {
            check_span(call.site, "call site")?;
            check_var(call.callee, "call callee")?;
            if let Some(receiver) = call.receiver {
                check_var(receiver, "call receiver")?;
            }
            for &arg in &call.arguments {
                check_var(arg, "call arg")?;
            }
            if let Some(spread) = call.spread_from
                && spread > call.arguments.len()
            {
                return Err(format!(
                    "call spread_from {spread} exceeds arguments len {}",
                    call.arguments.len()
                ));
            }
            check_var(call.result, "call result")?;
            if let Some(constructs) = call.constructs {
                check_span(constructs, "call constructs")?;
            }
        }
        for func in &self.functions {
            check_span(func.span, "lowered function")?;
        }
        for &rest in &self.rests {
            check_span(rest, "rest function")?;
        }
        for &(var, _) in &self.rewritten {
            check_var(var, "rewritten")?;
        }
        for (&var, (_, vals)) in &self.spread_positions {
            check_var(var, "spread_positions key")?;
            for &v in vals {
                check_var(v, "spread_positions val")?;
            }
        }
        for (&var, bound) in &self.bound_values {
            check_var(var, "bound_values key")?;
            check_var(bound.target, "bound_values target")?;
            check_var(bound.receiver, "bound_values receiver")?;
            for &arg in &bound.prefix {
                check_var(arg, "bound_values prefix")?;
            }
            if let Some(spread) = bound.spread_from
                && spread > bound.prefix.len()
            {
                return Err(format!(
                    "bound_values spread_from {spread} exceeds prefix len {}",
                    bound.prefix.len()
                ));
            }
        }
        for &(var, intrinsic) in &self.intrinsic_roots {
            check_var(var, "intrinsic_roots var")?;
            match intrinsic {
                Intrinsic::ApplySource(v)
                | Intrinsic::IndexedSource(v)
                | Intrinsic::IterationSource(v)
                | Intrinsic::ComputedArray { base: v, .. }
                | Intrinsic::DescriptorMap(v)
                | Intrinsic::DescriptorValue(v)
                | Intrinsic::ReadProperties { method: v }
                | Intrinsic::DescriptorSource { target: v, .. } => {
                    check_var(v, "intrinsic inner var")?;
                }
                Intrinsic::DescriptorGetter { target, getter } => {
                    check_var(target, "intrinsic getter target")?;
                    check_var(getter, "intrinsic getter")?;
                }
                _ => {}
            }
        }
        for (var, _) in &self.required {
            check_var(*var, "required")?;
        }
        let check_range = |range: &Range<usize>, len: usize, label: &str| -> Result<(), String> {
            if range.start > range.end || range.end > len {
                return Err(format!(
                    "factory {label} range {}..{} out of bounds ({len})",
                    range.start, range.end
                ));
            }
            Ok(())
        };
        for factory in &self.factories {
            check_span(factory.span, "factory")?;
            check_range(&factory.rows, self.rows.len(), "rows")?;
            check_range(&factory.calls, self.calls.len(), "calls")?;
            check_range(&factory.functions, self.functions.len(), "functions")?;
            check_range(&factory.rests, self.rests.len(), "rests")?;
            check_range(&factory.required, self.required.len(), "required")?;
            check_range(&factory.rewritten, self.rewritten.len(), "rewritten")?;
            check_range(
                &factory.intrinsic_roots,
                self.intrinsic_roots.len(),
                "intrinsic_roots",
            )?;
            if factory.temps.start > factory.temps.end || factory.temps.end > self.temps {
                return Err(format!(
                    "factory temps range {}..{} out of bounds ({})",
                    factory.temps.start, factory.temps.end, self.temps
                ));
            }
        }
        for (&copy_span, &orig_span) in &self.copied_functions {
            check_span(copy_span, "copied_functions key")?;
            check_span(orig_span, "copied_functions value")?;
        }
        if let Some(first) = self.first_copied_call
            && first > self.calls.len()
        {
            return Err(format!(
                "first_copied_call {first} out of bounds ({})",
                self.calls.len()
            ));
        }
        Ok(())
    }
}

/// Lowers a file that was not lowered during extraction.
#[cfg(not(feature = "lang-typescript"))]
pub(crate) fn lower_ts_source_value_flows(_file: &crate::analysis_api::SourceFile) -> TsValueFlows {
    TsValueFlows::default()
}

#[cfg(all(test, feature = "lang-go", feature = "lang-typescript"))]
mod callable_values;
