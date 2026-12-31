//! Which values the lowered program describes completely.
//!
//! Difference propagation follows copies, fields and calls across files. An
//! unknown value opens the places it reaches; a value passed to unknown code
//! escapes. Prototype lookup runs after ordinary propagation, respects own
//! fields, and records the inherited slots the graph must also read.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::rc::Rc;

// The solve only looks rows up in its hash tables and never iterates them, so
// the hasher does not change the answer.
use foldhash::{HashMap, HashMapExt, HashSet, HashSetExt};

mod answers;
mod bindings;
pub(crate) mod bound_paths;
mod effects;
mod forward;
mod iteration;
mod packages;
mod receivers;
mod tables;
#[cfg(test)]
mod work;
use packages::{Binding, Boundary, Forwarder};

use super::PrototypeFamily;
use super::copies::{Reaching, Substitutions};
use super::{
    CALLEE_ELEMENTS, DYNAMIC_VALUE, FlowObject, FlowRow, FlowSpan, FlowVar, Intrinsic, TsValueFlows,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Obj {
    Site(FlowSpan),
    Prototype(FlowSpan),
    /// An instance outside code constructs with the function of this span:
    /// it inherits from what the function's `prototype` holds, and outside
    /// code holds it, so it has escaped.
    Instance(FlowSpan),
    Namespace,
    Module,
    Exports,
}

impl From<FlowObject> for Obj {
    fn from(object: FlowObject) -> Self {
        match object {
            FlowObject::Site(span) => Self::Site(span),
            FlowObject::Namespace => Self::Namespace,
            FlowObject::Module => Self::Module,
            FlowObject::Exports => Self::Exports,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Token {
    Unknown,
    Prim,
    Function(u32, FlowSpan),
    Object(u32, Obj),
    /// An object of the program as a receiver outside code holds: the object
    /// itself, or one made from it that inherits its fields. It inherits
    /// from the object and has escaped, and it is not a value of the graph.
    Outside(u32, Obj),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ExternalOrigin {
    Model,
    Import,
    Callback,
    Invocation,
}

/// What a call can be by the rows of the platform model only the data flow reads: a
/// function of a library, or, with a token, a function of the program that one runs.
pub(crate) type Library = BTreeSet<(String, Option<Token>)>;

/// Reading the original variable or field during projection preserves
/// the evidence behind a modeled value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Capture {
    Variable(usize, FlowVar),
    Field(Token, &'static str),
}

/// A direct path suffices for a possible argument flow. A bound path
/// prevents proof of argument identity, even when both paths exist.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ArgumentPaths {
    pub(crate) direct: bool,
    pub(crate) bound: bool,
}

/// Argument sources at a call through a bound local function, including
/// the arguments supplied before the wrapper reached its call site.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct BoundInputs {
    open_from: Option<usize>,
    /// The receiver each bound function was bound with.
    pub(crate) receivers: BTreeSet<(Token, usize, FlowVar)>,
    /// Bound functions that also reach the call without the bind.
    unbound: BTreeSet<Token>,
    pub(crate) positions: Vec<BTreeSet<(usize, FlowVar)>>,
    pub(crate) spread_from: Option<usize>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Described {
    /// Split property access through a mixed receiver. Collection
    /// entries and ordinary numeric properties use separate slots.
    pub(crate) numeric_targets: BTreeMap<FlowVar, Vec<(Token, bool)>>,
    /// Borrowed array methods can write to a different object from
    /// the one on which the method was looked up.
    pub(crate) insertions: BTreeSet<(Token, &'static str, FlowVar)>,
    /// Array-like consumers can read getter results and computed data values.
    pub(crate) element_sources: BTreeSet<(FlowVar, Capture)>,
    /// Receiver reads routed to the function that actually bound them.
    pub(crate) receiver_reads: BTreeSet<(FlowSpan, usize, FlowVar)>,
    /// Receiver tokens routed to the function whose member lookup selected them.
    pub(crate) receiver_token_reads: BTreeSet<(FlowSpan, Token)>,
    /// Direct member call indices whose receivers were paired per callee.
    pub(crate) paired_member_calls: BTreeSet<usize>,
    pub(crate) bound_inputs: BTreeMap<usize, BoundInputs>,
    pub(crate) named: BTreeMap<FlowSpan, u8>,
    /// Local candidates of open calls on outside instances and named
    /// package values, indexed by call. Neither has a local allocation
    /// for the graph to read these functions from.
    pub(crate) open_named: BTreeMap<usize, BTreeSet<Token>>,
    pub(crate) open: BTreeSet<FlowVar>,
    /// The open variables whose unknown value has one explanation: code
    /// outside the package wrote a field of an object it holds. A variable
    /// an unknown value reaches in any other way is not among them.
    pub(crate) open_by_field: BTreeSet<FlowVar>,
    /// The calls (by call index) whose callee set holds functions beside an
    /// unknown value with that one explanation, and nothing else.
    pub(crate) callee_open_by_field: BTreeSet<usize>,
    pub(crate) escaped_functions: BTreeSet<FlowSpan>,
    pub(crate) escaped_objects: BTreeSet<Obj>,
    pub(crate) lookups: BTreeSet<(usize, Token)>,
    /// Loads (by row) of a callee `o[k]` with an unfolded key and each
    /// possible array that contributes known candidates to the call.
    pub(crate) element_reads: BTreeSet<(usize, Token)>,
    pub(crate) external: BTreeMap<usize, BTreeMap<(String, ExternalOrigin), ArgumentPaths>>,
    pub(crate) callbacks: BTreeMap<usize, BTreeSet<(String, Token)>>,
    /// By call; no edge and no open answer comes from these.
    pub(crate) library: BTreeMap<usize, Library>,
    pub(crate) identities: BTreeSet<usize>,
    pub(crate) captured_identities: BTreeMap<usize, BTreeSet<Capture>>,
    pub(crate) capture_sources: BTreeSet<FlowVar>,
    /// Targets reached through bind. The ordinary callee copy keeps
    /// the target but cannot establish positional argument identity.
    pub(crate) bound_targets: BTreeMap<usize, BTreeMap<Token, ArgumentPaths>>,
    /// Direct alternatives at sites which also have a modeled invocation.
    pub(crate) direct_targets: BTreeSet<(FlowSpan, Token)>,
    /// Reads with a dynamic key, as destination and base, of a receiver the
    /// describe solve does not know. The graph solve can still find it.
    pub(crate) table_reads: BTreeSet<(FlowVar, FlowVar)>,
    /// Calls (by index) with a list of unknown length whose callee a dynamic
    /// key may supply, each with the functions that reach it otherwise. Only
    /// those bind values from the list.
    pub(crate) table_calls: BTreeMap<usize, BTreeSet<Token>>,
    pub(crate) model_targets: BTreeMap<usize, BTreeSet<Token>>,
    pub(crate) prototypes: BTreeSet<FlowSpan>,
    /// Calls (by index) whose callee is read from an object that has a
    /// getter for the field: the variable read from, and the getters the
    /// read runs.
    pub(crate) accessor_reads: BTreeMap<usize, (FlowVar, BTreeSet<Token>)>,
}

/// What only the data flow reads of a program.
#[derive(Clone, Copy, Default)]
pub(crate) struct FlowReads<'a> {
    /// The rows of the platform model that only the data flow needs.
    pub(crate) names: bool,
    /// By file and request: the files of other packages it may load. Empty unless flows
    /// follow values through packages.
    pub(crate) links: &'a [Vec<Vec<usize>>],
}

/// Solves every file together. A request is linked only to a lowered file;
/// imports whose target cannot be lowered remain unknown.
/// A call that reaches the function of a [`super::copies::Substitution`]
/// runs its copy instead.
pub(crate) fn describe_program(
    files: &[&TsValueFlows],
    substitutions: &[Substitutions],
    reads: FlowReads<'_>,
    has_node: impl Fn(usize, FlowSpan) -> bool,
    request_target: impl Fn(usize, u32) -> Option<usize>,
) -> Vec<Described> {
    let mut solve = Solve::new(files, substitutions, reads);
    solve.seed(&has_node, &request_target);
    solve.run();
    solve.resolve(has_node, request_target)
}

/// Finds every call site reaching a factory in `files` after propagation
/// (before prototype walks or outside-instance expansion).
pub(crate) fn find_factory_reaching(
    files: &[&TsValueFlows],
    has_node: impl Fn(usize, FlowSpan) -> bool,
    request_target: impl Fn(usize, u32) -> Option<usize>,
) -> Vec<Reaching> {
    let mut solve = Solve::new(files, &[], FlowReads::default());
    solve.seed(&has_node, &request_target);
    let factories = solve.factory_tokens();
    if factories.is_empty() {
        return Vec::new();
    }
    solve.propagate_receivers();
    solve.collect_factory_reaching(&factories)
}

/// Describes the program as [`describe_program`] does without copies, unless
/// `copy` makes copies of the factories (see [`TsValueFlows::factories`]) for
/// the call sites found to reach them; it then returns what `copy` made, and
/// the program is to be described again with the copies.
///
/// The sites are found once the values have propagated through copies,
/// fields and calls, before any prototype walk: a site found only through a
/// prototype chain runs the factory itself, as every call did before. A
/// call a platform model makes is none.
pub(crate) fn describe_or_copy<T>(
    files: &[&TsValueFlows],
    reads: FlowReads<'_>,
    has_node: impl Fn(usize, FlowSpan) -> bool,
    request_target: impl Fn(usize, u32) -> Option<usize>,
    copy: impl FnOnce(Vec<Reaching>) -> Option<T>,
) -> Result<Vec<Described>, T> {
    let mut solve = Solve::new(files, &[], reads);
    solve.seed(&has_node, &request_target);
    let factories = solve.factory_tokens();
    if !factories.is_empty() {
        solve.propagate_receivers();
        let reaching = solve.collect_factory_reaching(&factories);
        if let Some(copies) = copy(reaching) {
            return Err(copies);
        }
    }
    solve.run();
    Ok(solve.resolve(has_node, request_target))
}

#[cfg(test)]
pub(crate) fn describe(flows: &TsValueFlows, has_node: impl Fn(FlowSpan) -> bool) -> Described {
    describe_program(
        &[flows],
        &[],
        FlowReads::default(),
        |_, span| has_node(span),
        |_, _| None,
    )
    .pop()
    .unwrap_or_default()
}

/// A token by its rank among every token the program can hold. Ranks follow
/// the order of [`Token`], so reading a set of ranks upwards reads its tokens
/// in the order a `BTreeSet<Token>` holds them, and the solve can keep its
/// sets and tables over small numbers without changing the order anything
/// happens in.
type Tok = u32;

/// The field that links an object to the objects whose fields were copied
/// into it without the rows knowing which (`Object.assign` from a source of
/// unknown shape). A read of a field follows the link; `super` and the
/// prototype chain do not.
pub(crate) const COPIED_FROM: &str = "$copied";

/// A spread or object rest copies own enumerable values into a fresh
/// object. It cannot inherit methods or accessors from the source.
pub(in crate::ts::constraints) const SNAPSHOT_SOURCE: &str = "$snapshot";

/// The field that marks an object the package writes in a way the rows
/// cannot name (a computed key, a source of unknown shape, an accessor, a
/// decorator). An unknown value in a field of such an object is not only
/// what outside code may have put there. The field holds nothing and no read
/// names it.
const REWRITTEN: &str = "$rewritten";

/// `Token::Unknown` and `Token::Prim` sort before every other token.
const UNKNOWN: Tok = 0;
const PRIM: Tok = 1;

/// How many tokens a set keeps in a sorted vector before it becomes a tree.
const FEW: usize = 32;

/// A sparse bitset becomes a dense bitset once it holds more than one token in
/// this many of all tokens, or once its sparse chunk table would take as much
/// memory as the dense word array: from there a membership test is one read.
const DENSE_SHARE: usize = 64;

/// The tokens of one node, read in ascending order.
///
/// Most nodes hold a handful of tokens and a few, such as the sink, hold a
/// large share of all of them; the propagation tests membership far more often
/// than it inserts.
#[derive(Debug, Clone)]
enum TokenSet {
    Few(Vec<Tok>),
    /// Sorted `(word_index, non_zero_mask)` pairs, 64 tokens per word.
    Sparse {
        chunks: Vec<(u32, u64)>,
        len: usize,
    },
    Bits {
        words: Vec<u64>,
        len: usize,
    },
}

impl Default for TokenSet {
    fn default() -> Self {
        Self::Few(Vec::new())
    }
}

impl TokenSet {
    fn len(&self) -> usize {
        match self {
            Self::Few(tokens) => tokens.len(),
            Self::Sparse { len, .. } | Self::Bits { len, .. } => *len,
        }
    }

    /// Adds `token`, one of `universe` tokens, and says whether it is new.
    fn insert(&mut self, token: Tok, universe: usize) -> bool {
        match self {
            Self::Few(tokens) => {
                let Err(at) = tokens.binary_search(&token) else {
                    return false;
                };
                if tokens.len() < FEW {
                    tokens.insert(at, token);
                } else {
                    let mut chunks: Vec<(u32, u64)> = Vec::with_capacity(tokens.len() + 1);
                    for &existing in tokens.iter() {
                        insert_sparse_chunk(&mut chunks, existing);
                    }
                    insert_sparse_chunk(&mut chunks, token);
                    let len = tokens.len() + 1;
                    let dense_words = universe.div_ceil(64);
                    if len.saturating_mul(DENSE_SHARE) > universe
                        || chunks.len().saturating_mul(2) >= dense_words
                    {
                        let mut words = vec![0u64; dense_words];
                        for &(word_idx, mask) in &chunks {
                            words[word_idx as usize] = mask;
                        }
                        *self = Self::Bits { words, len };
                    } else {
                        *self = Self::Sparse { chunks, len };
                    }
                }
                true
            }
            Self::Sparse { chunks, len } => {
                let word_idx = token >> 6;
                let bit = 1u64 << (token & 63);
                match chunks.binary_search_by_key(&word_idx, |&(idx, _)| idx) {
                    Ok(pos) => {
                        if chunks[pos].1 & bit != 0 {
                            return false;
                        }
                        chunks[pos].1 |= bit;
                    }
                    Err(pos) => {
                        chunks.insert(pos, (word_idx, bit));
                    }
                }
                *len += 1;
                let dense_words = universe.div_ceil(64);
                if (*len).saturating_mul(DENSE_SHARE) > universe
                    || chunks.len().saturating_mul(2) >= dense_words
                {
                    let mut words = vec![0u64; dense_words];
                    for &(idx, mask) in chunks.iter() {
                        words[idx as usize] = mask;
                    }
                    let promoted_len = *len;
                    *self = Self::Bits {
                        words,
                        len: promoted_len,
                    };
                }
                true
            }
            Self::Bits { words, len } => {
                let word = &mut words[token as usize >> 6];
                let bit = 1u64 << (token & 63);
                if *word & bit != 0 {
                    return false;
                }
                *word |= bit;
                *len += 1;
                true
            }
        }
    }

    fn contains(&self, token: Tok) -> bool {
        match self {
            Self::Few(tokens) => tokens.binary_search(&token).is_ok(),
            Self::Sparse { chunks, .. } => {
                let word_idx = token >> 6;
                chunks
                    .binary_search_by_key(&word_idx, |&(idx, _)| idx)
                    .is_ok_and(|pos| chunks[pos].1 & (1u64 << (token & 63)) != 0)
            }
            Self::Bits { words, .. } => words
                .get(token as usize >> 6)
                .is_some_and(|word| word & (1u64 << (token & 63)) != 0),
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::Few(tokens) => tokens.is_empty(),
            Self::Sparse { len, .. } | Self::Bits { len, .. } => *len == 0,
        }
    }

    fn multiple_receivers(&self) -> bool {
        self.iter().filter(|&token| token > PRIM).nth(1).is_some()
    }

    fn iter(&self) -> TokenIter<'_> {
        match self {
            Self::Few(tokens) => TokenIter::Few(tokens.iter()),
            Self::Sparse { chunks, .. } => TokenIter::Sparse {
                chunks,
                next: 0,
                word_base: 0,
                bits: 0,
            },
            Self::Bits { words, .. } => TokenIter::Bits {
                words,
                next: 0,
                bits: 0,
            },
        }
    }
}

fn insert_sparse_chunk(chunks: &mut Vec<(u32, u64)>, token: Tok) {
    let word_idx = token >> 6;
    let bit = 1u64 << (token & 63);
    if let Some(last) = chunks.last_mut()
        && last.0 == word_idx
    {
        last.1 |= bit;
        return;
    }
    match chunks.binary_search_by_key(&word_idx, |&(idx, _)| idx) {
        Ok(pos) => chunks[pos].1 |= bit,
        Err(pos) => chunks.insert(pos, (word_idx, bit)),
    }
}

enum TokenIter<'a> {
    Few(std::slice::Iter<'a, Tok>),
    Sparse {
        chunks: &'a [(u32, u64)],
        next: usize,
        word_base: Tok,
        bits: u64,
    },
    /// `bits` holds what is left of word `next - 1`.
    Bits {
        words: &'a [u64],
        next: usize,
        bits: u64,
    },
}

impl Iterator for TokenIter<'_> {
    type Item = Tok;

    fn next(&mut self) -> Option<Tok> {
        match self {
            Self::Few(tokens) => tokens.next().copied(),
            Self::Sparse {
                chunks,
                next,
                word_base,
                bits,
            } => loop {
                if *bits != 0 {
                    let bit = bits.trailing_zeros();
                    *bits &= *bits - 1;
                    return Some(*word_base + bit);
                }
                let &(word_idx, mask) = chunks.get(*next)?;
                *next += 1;
                *word_base = word_idx << 6;
                *bits = mask;
            },
            Self::Bits { words, next, bits } => loop {
                if *bits != 0 {
                    let bit = bits.trailing_zeros();
                    *bits &= *bits - 1;
                    return Some((*next as Tok - 1) * 64 + bit);
                }
                *bits = *words.get(*next)?;
                *next += 1;
            },
        }
    }
}

#[derive(Clone, Copy)]
struct Load {
    /// [`OUTSIDE_FIELD`] for the read of a field from the outside instances.
    file: usize,
    row: usize,
    dst: usize,
    field: usize,
    /// Whether a read from an outside value also reads the field from the
    /// outside instances: a read from a parameter, through which outside
    /// code hands a receiver in. An unknown value reaches other bindings
    /// too, from an escaped object outside code may write; and what `this`
    /// of a method holds from outside is given by the objects the method is
    /// stored on.
    outside: bool,
    /// The methods an outside instance needs to be read through this load:
    /// an index into the requirements, or [`NO_REQUIREMENT`].
    require: u32,
}

/// The requirement of a [`Load`] any outside instance meets.
const NO_REQUIREMENT: u32 = u32::MAX;

/// Implicit members have no prototype allocation for an ordinary lookup
/// to follow. Classify each field once when interning its name.
#[derive(Clone, Copy)]
enum Builtin {
    Object,
    Function,
    Array,
    Unnamed,
    Other,
}

impl Builtin {
    fn for_field(field: &str) -> Self {
        let Some(name) = field.strip_prefix("exact:") else {
            return Self::Unnamed;
        };
        match name {
            "constructor"
            | "hasOwnProperty"
            | "isPrototypeOf"
            | "propertyIsEnumerable"
            | "toLocaleString"
            | "toString"
            | "valueOf"
            | "__proto__"
            | "__defineGetter__"
            | "__defineSetter__"
            | "__lookupGetter__"
            | "__lookupSetter__" => Self::Object,
            "apply" | "arguments" | "bind" | "call" | "caller" | "length" | "name"
            | "prototype" => Self::Function,
            _ if super::platform::embedded().is_some_and(|p| p.array_prototype.contains(name)) => {
                Self::Array
            }
            _ => Self::Other,
        }
    }
}

/// The file of a [`Load`] that reads a field from the outside instances.
const OUTSIDE_FIELD: usize = usize::MAX;

#[derive(Clone, Copy)]
struct Store {
    possible: bool,
    src: usize,
    field: usize,
}

/// Whether a read of a field an object may hold itself can also give an
/// inherited member.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Inherits {
    No,
    Yes,
    /// It can, but the member found is not a reliable candidate.
    Unnamed,
}

/// One load of a field from one object that reached its base: the field is
/// also looked up along the object's prototype chain.
#[derive(Clone, Copy)]
struct Lookup {
    load: Load,
    token: Tok,
    /// Which [`LookupKey`] answers it: every lookup of one field from one
    /// object shares a walk.
    key: u32,
    /// The pass in which the walk's result was last applied to this load;
    /// zero before the first.
    applied: u32,
}

/// What the walk of one field from one object found, for every lookup of it.
#[derive(Default)]
struct LookupKey {
    /// The pass this was last worked out in; zero before the first.
    pass: u32,
    /// The pass in which `found` last became a different value.
    changed: u32,
    /// `None` while the object stores the field itself and inherits through
    /// nothing escaped, when the load's own row is the whole answer.
    found: Option<Rc<Found>>,
}

/// Marks a node that is no lookup's slot.
const NO_KEY: u32 = u32::MAX;

/// What a prototype walk for one field finds from one object.
#[derive(Default, PartialEq, Eq)]
struct Found {
    /// The objects on the chain that hold the field themselves, in order.
    holders: Rc<Vec<Tok>>,
    unknown: bool,
    /// The unknown value has an explanation other than outside code writing
    /// a field of an object it holds.
    plain: bool,
    prim: bool,
    /// Functions on the chain without the field: outside code may add it, so
    /// they escape. In order.
    escaping: Rc<Vec<Tok>>,
}

#[derive(Clone)]
struct LocalInputs {
    receivers: HashMap<Token, Vec<usize>>,
    unbound: BTreeSet<Token>,
    arguments: Vec<usize>,
    spread_from: Option<usize>,
}

#[derive(Clone)]
struct Call {
    origin: (usize, usize),
    result: usize,
    receiver: Option<usize>,
    /// For `x.m()`: the row and field of the read of `m`, and `x`.
    member_call: Option<(usize, usize, FlowVar)>,
    arguments: Vec<usize>,
    spread_from: Option<usize>,
    /// Only local function parameters consume the recovered prefix.
    /// Intrinsic and package alternatives use their own argument mapping.
    local_inputs: Option<Rc<LocalInputs>>,
    /// The functions the call runs a copy of, each with its copy.
    copies: Vec<(Tok, Tok)>,
}

impl Call {
    /// The function that runs when `token` is called here: itself, or the
    /// copy made of it for this call.
    fn runs(&self, token: Tok) -> Tok {
        self.copies
            .iter()
            .find(|(function, _)| *function == token)
            .map_or(token, |(_, copy)| *copy)
    }

    /// Any argument after an unknown-length spread can occupy this slot.
    fn candidates(&self, position: usize) -> &[usize] {
        match self.spread_from {
            Some(start) if start <= position => &self.arguments[start..],
            _ => self.arguments.get(position..=position).unwrap_or_default(),
        }
    }

    /// The first argument to bind supplies this. A destination supplied
    /// after the bound prefix may instead come from a later invocation.
    fn bind_destination(
        &self,
        start: usize,
        position: usize,
        targets: &mut BTreeSet<usize>,
        pending: &mut Vec<(usize, Intrinsic)>,
    ) {
        targets.extend(self.candidates(start + 1 + position));
        let prefix = self
            .spread_from
            .unwrap_or(self.arguments.len())
            .saturating_sub(start + 1);
        if let Some(remaining) = position.checked_sub(prefix) {
            let first = if self.spread_from.is_some() {
                0
            } else {
                remaining
            };
            for index in first..=remaining {
                pending.push((self.result, Intrinsic::SetReceiver(index)));
            }
        }
    }
}

struct Solve<'a> {
    files: &'a [&'a TsValueFlows],
    reads: FlowReads<'a>,
    /// By file; empty when no copies were made.
    substitutions: &'a [Substitutions],
    functions: HashMap<(u32, FlowSpan), u8>,
    /// Every token the program can hold, ascending. A token's number is its
    /// position here.
    tokens: Vec<Token>,
    index: HashMap<(usize, FlowVar), usize>,
    vars: Vec<Option<(usize, FlowVar)>>,
    sets: Vec<TokenSet>,
    delta: Vec<Vec<Tok>>,
    queue: VecDeque<usize>,
    successors: Vec<Vec<usize>>,
    edges: HashSet<(usize, usize)>,
    /// How often a set grew.
    growth: usize,
    loads_by_base: Vec<Vec<Load>>,
    stores_by_base: Vec<Vec<Store>>,
    calls_by_callee: Vec<Vec<Call>>,
    boundary: Vec<(usize, Boundary)>,
    /// An implicit prototype can supply a replacement iterator even
    /// for a fresh array literal in another module.
    iterator_replaced: bool,
    iteration_reads: Vec<(usize, usize)>,
    bound_results: HashMap<usize, (usize, &'a super::BoundValue)>,
    /// By node: whether it is the result of a bind.
    bind_result: Vec<bool>,
    /// By token: whether the function has left the result of a bind.
    left_bind: Vec<bool>,
    /// By token: the last join that took it, and how many joins there were.
    joined: Vec<u64>,
    joins: u64,
    /// Every list this pass joined, so walks that find the same objects
    /// share one.
    shared: HashSet<Rc<Vec<Tok>>>,
    /// Functions that reached a call after leaving a bind. The receiver
    /// written there applies only if another path supplies them unbound.
    held_receivers: BTreeSet<((usize, usize), Tok)>,
    /// The slots that hold a function which left a bind on another path.
    unbound_slots: bound_paths::UnboundSlots,
    /// The size of the graph when the paths of bound functions were last read.
    bound_paths_read: (usize, usize),
    callback_uses: HashMap<usize, BTreeSet<(usize, usize, String)>>,
    /// Binding call or apply captures the target separately from the
    /// forwarder itself. Record where its first argument comes from.
    bound_links: BTreeMap<usize, BTreeSet<(usize, Binding)>>,
    fields: HashMap<Box<str>, usize>,
    internal: Vec<bool>,
    private: Vec<bool>,
    /// By field: whether an object has it only if it holds it itself.
    own_only: Vec<bool>,
    numeric: Vec<bool>,
    getter: Vec<bool>,
    getter_slots: HashMap<Tok, Vec<usize>>,
    private_getter_slots: HashMap<Tok, Vec<usize>>,
    indexed_getters: Vec<usize>,
    /// Skip optional alias and accessor lookups for plain receivers.
    dynamic_members: Vec<bool>,
    /// Getter slot key by the key a property read uses.
    accessors: HashMap<usize, usize>,
    /// Numeric stores on the allocating expression itself. A later
    /// assignment through a binding need not precede the read.
    initial_indices: HashSet<(Tok, usize)>,
    unpositioned: BTreeSet<usize>,
    inserted: HashSet<Tok>,
    /// Reads that may pick a writer from the receiver's element union.
    indexed_reads: Vec<(Tok, usize, usize)>,
    indirect_reads: BTreeSet<(Tok, usize)>,
    /// Computed extraction is a possible call, not evidence that an
    /// accessor function belongs in every field the descriptor reaches.
    accessor_effects: BTreeSet<(usize, usize)>,
    /// Each possible setter source shares one pair of input nodes.
    setter_inputs: BTreeMap<usize, (usize, usize)>,
    /// Identical sets of callback targets share effect links across calls.
    setter_targets: HashMap<Vec<Tok>, effects::SetterTargets>,
    /// Shared receiver and result nodes for each key on implicit prototypes.
    implicit_properties: BTreeMap<(PrototypeFamily, usize), (usize, usize)>,
    enumerated: HashSet<usize>,
    /// Shallow copies read own values even if the result is discarded.
    copy_inputs: HashSet<usize>,
    /// Unknown callees can read inherited properties. JSON serialization
    /// visits only the object's own enumerable values.
    outside_arguments: HashSet<usize>,
    serialized: Vec<usize>,
    /// Source to destination of a shallow copy. Only subsequent reads
    /// through the copy can affect the original's nested objects.
    snapshot_copies: HashMap<usize, Vec<usize>>,
    builtin: Vec<Builtin>,
    slots: HashMap<(Tok, usize), usize>,
    /// By token: the slots of its fields.
    slots_of: Vec<Vec<usize>>,
    stored: HashSet<(Tok, usize)>,
    /// A later store through a binding or a deletion can leave an
    /// inherited method visible at a read of this particular key.
    open_fields: HashSet<(Tok, usize)>,
    /// By token: where loads from it write.
    loads_of: Vec<Vec<usize>>,
    /// By node: whether it is the prototype link of an object.
    chain_link: Vec<bool>,
    /// Prototype slots and their owners. New prototype values add reverse
    /// links for inherited getters during ordinary delta propagation.
    prototype_owners: HashMap<usize, Tok>,
    prototype_children: HashMap<Tok, Vec<Tok>>,
    /// Whether propagation changed anything a prototype walk reads since the
    /// last pass over the lookups: a prototype link's tokens, a stored field
    /// or an escaped object.
    chains_changed: bool,
    lookups: Vec<Lookup>,
    lookup_keys: Vec<LookupKey>,
    /// By node: the lookup key of a slot, or [`NO_KEY`].
    key_of_slot: Vec<u32>,
    /// The number of the current pass over the lookups with fresh walks.
    pass: u32,
    found: HashMap<(Tok, usize), Rc<Found>>,
    /// By token, for the current pass.
    inherits_escaped: Vec<Option<bool>>,
    /// By token.
    escaped: Vec<bool>,
    /// By token.
    exported: Vec<bool>,
    descriptions: Vec<Described>,
    sink: usize,
    export: usize,
    prototype: usize,
    proto: usize,
    /// The field [`super::CONSTRUCTED`].
    constructed_here: usize,
    /// The field [`COPIED_FROM`].
    copied: usize,
    snapshot: usize,
    /// Allocated lazily, so programs without opaque copies skip the lookup pass.
    snapshot_objects: Vec<bool>,
    /// The fields [`CALLEE_ELEMENTS`] and `$elements`.
    callee_elements: usize,
    /// The field that marks an array, `$array`.
    array_marker: usize,
    dynamic_value: usize,
    keyed: usize,
    /// Computed stores have no named field in the projected graph. Keep
    /// their source variables for consumers that read every index.
    keyed_sources: HashMap<Tok, Vec<usize>>,
    member_sources: HashMap<Tok, Vec<(usize, usize)>>,
    /// The original object for each Object.getOwnPropertyDescriptors result.
    reflected_maps: HashMap<Tok, usize>,
    collections: HashSet<Tok>,
    numeric_elements: usize,
    enumerated_value: usize,
    descriptor_entries: usize,
    descriptor_maps: Vec<(Tok, usize)>,
    /// A descriptor's get and value fields can themselves be accessors.
    descriptor_inputs: HashSet<usize>,
    elements: usize,
    /// The field [`REWRITTEN`].
    rewritten: usize,
    rewritten_indices: usize,
    named_rewrites: Vec<bool>,
    /// By token: whether a store marked the object as [`REWRITTEN`].
    rewritten_objects: Vec<bool>,
    consumed: Vec<usize>,
    /// Receivers of methods that can move existing array elements.
    array_mutations: BTreeSet<usize>,
    array_resizes: BTreeSet<usize>,
    computed_stores: BTreeSet<usize>,
    /// Values the package may write through an alias the rows lost.
    lost_aliases: Vec<usize>,
    /// Values supplied by an outside caller, import or unknown call.
    outside_inputs: Vec<usize>,
    /// Functions with a node that `new` may invoke.
    constructible: HashSet<(u32, FlowSpan)>,
    /// The functions only `new` can run: `this` is an instance there, never
    /// an object outside code calls them on.
    construct_only: HashSet<(u32, FlowSpan)>,
    /// Functions with a node that have a rest parameter.
    rests: HashSet<(u32, FlowSpan)>,
    /// Functions that may have an outside instance, to check once the queue
    /// drains.
    constructors: Vec<Tok>,
    /// By function token: whether it has an outside instance.
    constructed: HashSet<Tok>,
    /// The outside instances, in the order they were made.
    outside: Vec<Tok>,
    /// The objects of the program outside code holds, in the order it came
    /// to hold them: the module objects of each file, and each object that
    /// escaped or was exported.
    held_outside: Vec<Tok>,
    /// By token: whether it is in `held_outside`.
    held: Vec<bool>,
    /// The nodes an unknown value was added to for a reason other than
    /// outside code writing a field of an object it holds. Every node an
    /// edge reaches from one holds such a value too.
    plain_unknown: Vec<usize>,
    /// By field and requirement: the node that reads the field from every
    /// outside instance that meets the requirement, in the order they were
    /// made.
    outside_fields: HashMap<(usize, u32), usize>,
    outside_field_list: Vec<(usize, u32, usize)>,
    /// The fields of the methods each requirement names, and the
    /// requirements by those fields.
    requirements: Vec<Vec<usize>>,
    requirement_ids: HashMap<Vec<usize>, u32>,
    /// Reads of a field from an outside instance that did not meet the
    /// requirement when last checked: field, requirement, node, instance.
    unmet: Vec<(usize, u32, usize, Tok)>,
    /// The nodes of [`Solve::outside_field`] that read at least one outside
    /// instance.
    reading: HashSet<usize>,
    /// Loads, by file and row, of a field from an outside value, which also
    /// read the field from every outside instance.
    outside_reads: HashSet<(usize, usize)>,
    /// Direct member calls (`x.m()`) whose receivers are paired inline with
    /// only the target methods reachable through each receiver's lookup chain.
    member_calls: Vec<receivers::MemberCall>,
    member_call_at: HashMap<(usize, usize), usize>,
}

impl<'a> Solve<'a> {
    fn new(
        files: &'a [&'a TsValueFlows],
        substitutions: &'a [Substitutions],
        reads: FlowReads<'a>,
    ) -> Self {
        let mut solve = Self {
            files,
            reads,
            substitutions,
            functions: HashMap::new(),
            tokens: Vec::new(),
            index: HashMap::new(),
            vars: Vec::new(),
            sets: Vec::new(),
            delta: Vec::new(),
            queue: VecDeque::new(),
            successors: Vec::new(),
            edges: HashSet::new(),
            growth: 0,
            loads_by_base: Vec::new(),
            stores_by_base: Vec::new(),
            calls_by_callee: Vec::new(),
            boundary: Vec::new(),
            iterator_replaced: false,
            iteration_reads: Vec::new(),
            bound_results: HashMap::new(),
            bind_result: Vec::new(),
            left_bind: Vec::new(),
            joined: Vec::new(),
            joins: 0,
            shared: HashSet::new(),
            held_receivers: BTreeSet::new(),
            unbound_slots: bound_paths::UnboundSlots::default(),
            bound_paths_read: (0, 0),
            callback_uses: HashMap::new(),
            bound_links: BTreeMap::new(),
            fields: HashMap::new(),
            internal: Vec::new(),
            private: Vec::new(),
            own_only: Vec::new(),
            numeric: Vec::new(),
            getter: Vec::new(),
            getter_slots: HashMap::new(),
            private_getter_slots: HashMap::new(),
            indexed_getters: Vec::new(),
            dynamic_members: Vec::new(),
            accessors: HashMap::new(),
            initial_indices: HashSet::new(),
            unpositioned: BTreeSet::new(),
            inserted: HashSet::new(),
            indexed_reads: Vec::new(),
            indirect_reads: BTreeSet::new(),
            accessor_effects: BTreeSet::new(),
            setter_inputs: BTreeMap::new(),
            setter_targets: HashMap::new(),
            implicit_properties: BTreeMap::new(),
            enumerated: HashSet::new(),
            copy_inputs: HashSet::new(),
            outside_arguments: HashSet::new(),
            serialized: Vec::new(),
            snapshot_copies: HashMap::new(),
            builtin: Vec::new(),
            slots: HashMap::new(),
            slots_of: Vec::new(),
            stored: HashSet::new(),
            open_fields: HashSet::new(),
            loads_of: Vec::new(),
            chain_link: Vec::new(),
            prototype_owners: HashMap::new(),
            prototype_children: HashMap::new(),
            chains_changed: true,
            lookups: Vec::new(),
            lookup_keys: Vec::new(),
            key_of_slot: Vec::new(),
            pass: 0,
            found: HashMap::new(),
            inherits_escaped: Vec::new(),
            escaped: Vec::new(),
            exported: Vec::new(),
            descriptions: files.iter().map(|_| Described::default()).collect(),
            sink: 0,
            export: 0,
            prototype: 0,
            proto: 0,
            constructed_here: 0,
            copied: 0,
            snapshot: 0,
            snapshot_objects: Vec::new(),
            callee_elements: 0,
            array_marker: 0,
            dynamic_value: 0,
            keyed: 0,
            keyed_sources: HashMap::new(),
            member_sources: HashMap::new(),
            reflected_maps: HashMap::new(),
            collections: HashSet::new(),
            numeric_elements: 0,
            enumerated_value: 0,
            descriptor_entries: 0,
            descriptor_maps: Vec::new(),
            descriptor_inputs: HashSet::new(),
            elements: 0,
            rewritten: 0,
            rewritten_indices: 0,
            named_rewrites: Vec::new(),
            rewritten_objects: Vec::new(),
            consumed: Vec::new(),
            array_mutations: BTreeSet::new(),
            array_resizes: BTreeSet::new(),
            computed_stores: BTreeSet::new(),
            lost_aliases: Vec::new(),
            outside_inputs: Vec::new(),
            constructible: HashSet::new(),
            construct_only: HashSet::new(),
            rests: HashSet::new(),
            constructors: Vec::new(),
            constructed: HashSet::new(),
            outside: Vec::new(),
            held_outside: Vec::new(),
            held: Vec::new(),
            plain_unknown: Vec::new(),
            outside_fields: HashMap::new(),
            outside_field_list: Vec::new(),
            requirements: Vec::new(),
            requirement_ids: HashMap::new(),
            unmet: Vec::new(),
            reading: HashSet::new(),
            outside_reads: HashSet::new(),
            member_calls: Vec::new(),
            member_call_at: HashMap::new(),
        };
        solve.sink = solve.var(0, FlowVar::Sink);
        solve.export = solve.node(None);
        solve.prototype = solve.field("exact:prototype");
        solve.proto = solve.field("$proto");
        solve.constructed_here = solve.field(super::CONSTRUCTED);
        solve.copied = solve.field(COPIED_FROM);
        solve.snapshot = solve.field(SNAPSHOT_SOURCE);
        solve.callee_elements = solve.field(CALLEE_ELEMENTS);
        solve.array_marker = solve.field("$array");
        solve.dynamic_value = solve.field(DYNAMIC_VALUE);
        solve.keyed = solve.field(super::KEYED_MEMBER);
        solve.enumerated_value = solve.field(super::ENUMERATED_VALUE);
        solve.descriptor_entries = solve.field(super::DESCRIPTOR_ENTRIES);
        solve.elements = solve.field("$elements");
        solve.numeric_elements = solve.field(super::NUMERIC_ELEMENTS);
        solve.rewritten = solve.field(REWRITTEN);
        solve.rewritten_indices = solve.field("$rewritten_indices");
        solve
    }

    fn node(&mut self, var: Option<(usize, FlowVar)>) -> usize {
        let node = self.sets.len();
        self.vars.push(var);
        self.sets.push(TokenSet::default());
        self.delta.push(Vec::new());
        self.successors.push(Vec::new());
        self.loads_by_base.push(Vec::new());
        self.stores_by_base.push(Vec::new());
        self.calls_by_callee.push(Vec::new());
        self.chain_link.push(false);
        self.bind_result.push(false);
        self.key_of_slot.push(NO_KEY);
        node
    }

    fn var_file(file: usize, var: FlowVar) -> usize {
        if matches!(var, FlowVar::Open | FlowVar::Sink | FlowVar::Prim) {
            usize::MAX
        } else {
            file
        }
    }

    fn var(&mut self, file: usize, var: FlowVar) -> usize {
        let file = Self::var_file(file, var);
        if let Some(&node) = self.index.get(&(file, var)) {
            return node;
        }
        let node = self.node(Some((file, var)));
        self.index.insert((file, var), node);
        node
    }

    /// A private name belongs to the class that declares it, so equal names
    /// in different files are different fields.
    fn qualify_field(file: usize, field: &str) -> std::borrow::Cow<'_, str> {
        match super::private_name(field) {
            Some((accessor, name)) => format!("{accessor}private:{name}:{file}").into(),
            None => field.into(),
        }
    }

    fn field_for(&mut self, file: usize, field: &str) -> usize {
        let qualified = Self::qualify_field(file, field);
        self.field(qualified.as_ref())
    }

    fn field(&mut self, field: &str) -> usize {
        if let Some(&id) = self.fields.get(field) {
            return id;
        }
        // An accessor can be the only mention of the property in the
        // program. Descriptor reads still need a key for that property.
        if let Some(key) = field.strip_prefix(super::GETTER_PREFIX) {
            self.field(key);
        }
        let id = self.fields.len();
        self.fields.insert(field.into(), id);
        let private = super::private_name(field);
        self.private.push(private.is_some());
        self.own_only
            .push(private.is_some_and(|(_, name)| name.starts_with(super::STATIC_PRIVATE)));
        self.getter.push(field.starts_with(super::GETTER_PREFIX));
        if field
            .strip_prefix(super::GETTER_PREFIX)
            .and_then(|key| key.strip_prefix("exact:"))
            .is_some_and(|index| index.parse::<usize>().is_ok())
        {
            self.indexed_getters.push(id);
        }
        self.numeric.push(
            field
                .strip_prefix("exact:")
                .is_some_and(|key| key.parse::<usize>().is_ok()),
        );
        // Internal slots other than the prototype link hold primitives only.
        self.internal
            .push(field.starts_with('$') && field != "$proto");
        self.builtin.push(Builtin::for_field(field));
        id
    }

    /// Numbers every token the solve can make: the two constants, each
    /// function that has a node and its prototype object, and each allocated
    /// object. The solve makes a token nowhere else, so every token has a
    /// number before the first is added.
    fn number_tokens(&mut self) {
        let mut tokens = vec![Token::Unknown, Token::Prim];
        for &(file, span) in self.functions.keys() {
            tokens.push(Token::Function(file, span));
            tokens.push(Token::Object(file, Obj::Prototype(span)));
        }
        for &(file, span) in &self.constructible {
            tokens.push(Token::Object(file, Obj::Instance(span)));
        }
        for (file, flows) in self.files.iter().enumerate() {
            if !flows.lowered {
                continue;
            }
            for flow in &flows.rows {
                if let FlowRow::Alloc { object, .. } = flow {
                    tokens.push(Token::Object(file as u32, (*object).into()));
                    tokens.push(Token::Outside(file as u32, (*object).into()));
                }
            }
        }
        tokens.sort_unstable();
        tokens.dedup();
        debug_assert!(Tok::try_from(tokens.len()).is_ok());
        debug_assert_eq!(tokens[UNKNOWN as usize], Token::Unknown);
        debug_assert_eq!(tokens[PRIM as usize], Token::Prim);
        self.slots_of = vec![Vec::new(); tokens.len()];
        self.loads_of = vec![Vec::new(); tokens.len()];
        self.inherits_escaped = vec![None; tokens.len()];
        self.escaped = vec![false; tokens.len()];
        self.exported = vec![false; tokens.len()];
        self.held = vec![false; tokens.len()];
        self.rewritten_objects = vec![false; tokens.len()];
        self.left_bind = vec![false; tokens.len()];
        self.joined = vec![0; tokens.len()];
        self.named_rewrites = vec![false; tokens.len()];
        self.dynamic_members = vec![false; tokens.len()];
        self.tokens = tokens;
        // Outside code reaches a file's module objects by importing the file.
        for token in 0..self.tokens.len() {
            if matches!(
                self.tokens[token],
                Token::Object(_, Obj::Namespace | Obj::Module | Obj::Exports)
            ) {
                self.hold_outside(token as Tok);
            }
        }
    }

    /// The receiver outside code calls the methods of the held object
    /// `object` on. An object that escaped is one outside code may also
    /// write, so it is its own receiver. An object the package only exports
    /// keeps the fields the package gave it, so its receiver is a view of it:
    /// an escaped object of its own that inherits from it, where a method
    /// reads the object's fields through `this` and writes none of them.
    /// An object with no view (a function's `prototype`, whose receivers are
    /// the function's outside instances) has none until it escapes.
    fn receiver(&mut self, object: Tok) -> Option<Tok> {
        if self.escaped[object as usize] {
            return Some(object);
        }
        let Token::Object(file, obj) = self.tokens[object as usize] else {
            return None;
        };
        // Only an allocated object has a view.
        let view = self.tokens.binary_search(&Token::Outside(file, obj)).ok()? as Tok;
        if !self.escaped[view as usize] {
            // The link is made before the view counts as escaped, so it
            // carries nothing to the sink: outside code holding the view
            // does not thereby hold the object to write it. What a method
            // stores on the view itself does escape.
            let link = self.slot(view, self.proto);
            self.store_field(view, self.proto);
            self.add(link, object);
            self.escaped[view as usize] = true;
            self.chains_changed = true;
        }
        Some(view)
    }

    /// Records that outside code holds the object `token`.
    fn hold_outside(&mut self, token: Tok) {
        if !std::mem::replace(&mut self.held[token as usize], true) {
            self.held_outside.push(token);
        }
    }

    /// The number of `token`. A token `number_tokens` did not list would be a
    /// defect; it reads as unknown, which claims nothing about the value.
    fn tok(&self, token: Token) -> Tok {
        match self.tokens.binary_search(&token) {
            Ok(rank) => rank as Tok,
            Err(_) => {
                debug_assert!(false, "a token outside the numbered set");
                UNKNOWN
            }
        }
    }

    fn add(&mut self, node: usize, token: Tok) {
        if self.sets[node].insert(token, self.tokens.len()) {
            self.growth += 1;
            if self.delta[node].is_empty() {
                self.queue.push_back(node);
            }
            self.delta[node].push(token);
            if self.chain_link[node] {
                self.chains_changed = true;
            }
        }
    }

    fn add_slice(&mut self, node: usize, tokens: &[Tok]) {
        let universe = self.tokens.len();
        let set = &mut self.sets[node];
        let delta = &mut self.delta[node];
        let was_empty = delta.is_empty();
        let mut added = false;
        for &token in tokens {
            if set.insert(token, universe) {
                delta.push(token);
                added = true;
            }
        }
        if added {
            self.growth += 1;
            if was_empty {
                self.queue.push_back(node);
            }
            if self.chain_link[node] {
                self.chains_changed = true;
            }
        }
    }

    fn add_set(&mut self, dst: usize, src: &TokenSet) {
        let universe = self.tokens.len();
        let set = &mut self.sets[dst];
        let delta = &mut self.delta[dst];
        let was_empty = delta.is_empty();
        let mut added = false;
        match (src, set) {
            (
                TokenSet::Bits {
                    words: src_words, ..
                },
                TokenSet::Bits {
                    words: dst_words,
                    len,
                },
            ) => {
                for (word_idx, (&src_word, dst_word)) in
                    src_words.iter().zip(dst_words.iter_mut()).enumerate()
                {
                    let mut diff = src_word & !*dst_word;
                    if diff != 0 {
                        *dst_word |= diff;
                        *len += diff.count_ones() as usize;
                        added = true;
                        let base = (word_idx as Tok) << 6;
                        while diff != 0 {
                            let bit = diff.trailing_zeros();
                            diff &= diff - 1;
                            delta.push(base + bit);
                        }
                    }
                }
            }
            (
                TokenSet::Sparse {
                    chunks: src_chunks, ..
                },
                TokenSet::Bits {
                    words: dst_words,
                    len,
                },
            ) => {
                for &(word_idx, src_mask) in src_chunks {
                    let dst_word = &mut dst_words[word_idx as usize];
                    let mut diff = src_mask & !*dst_word;
                    if diff != 0 {
                        *dst_word |= diff;
                        *len += diff.count_ones() as usize;
                        added = true;
                        let base = word_idx << 6;
                        while diff != 0 {
                            let bit = diff.trailing_zeros();
                            diff &= diff - 1;
                            delta.push(base + bit);
                        }
                    }
                }
            }
            (_, dst_set) => {
                for token in src.iter() {
                    if dst_set.insert(token, universe) {
                        delta.push(token);
                        added = true;
                    }
                }
            }
        }
        if added {
            self.growth += 1;
            if was_empty {
                self.queue.push_back(dst);
            }
            if self.chain_link[dst] {
                self.chains_changed = true;
            }
        }
    }

    /// Adds an unknown value to `node` that outside code writing a field of
    /// an object it holds does not explain: a parameter outside code fills,
    /// an import nothing links, the result of unknown code, a field of an
    /// unknown object.
    fn add_unknown(&mut self, node: usize) {
        self.plain_unknown.push(node);
        self.add(node, UNKNOWN);
    }

    fn edge(&mut self, src: usize, dst: usize) {
        if src != dst && self.edges.insert((src, dst)) {
            self.successors[src].push(dst);
            // `add_set` never touches `src` here, so its set is lent out
            // instead of copied.
            let tokens = std::mem::take(&mut self.sets[src]);
            if self.bind_result[src] {
                for token in tokens.iter() {
                    self.left_bind[token as usize] = true;
                }
            }
            self.add_set(dst, &tokens);
            self.sets[src] = tokens;
        }
    }

    fn slot(&mut self, token: Tok, field: usize) -> usize {
        if let Some(&node) = self.slots.get(&(token, field)) {
            return node;
        }
        let node = self.node(None);
        self.slots.insert((token, field), node);
        self.slots_of[token as usize].push(node);
        if !self.private[field]
            && (field == self.keyed || field == self.descriptor_entries || self.getter[field])
        {
            self.dynamic_members[token as usize] = true;
        }
        if self.getter[field] {
            if self.private[field] {
                self.private_getter_slots
                    .entry(token)
                    .or_default()
                    .push(node);
            } else {
                self.getter_slots.entry(token).or_default().push(node);
            }
        }
        self.chain_link[node] =
            field == self.proto || field == self.copied || field == self.snapshot;
        if field == self.proto {
            self.prototype_owners.insert(node, token);
        }
        if self.escaped[token as usize] {
            self.edge(node, self.sink);
        }
        if self.exported[token as usize]
            || matches!(
                self.tokens[token as usize],
                Token::Object(_, Obj::Namespace | Obj::Module | Obj::Exports)
            )
        {
            self.edge(node, self.export);
        }
        if field == self.prototype
            && let Token::Function(file, span) = self.tokens[token as usize]
        {
            let object = self.tok(Token::Object(file, Obj::Prototype(span)));
            self.add(node, object);
            self.store_field(token, field);
            self.descriptions[file as usize].prototypes.insert(span);
            self.constructors.push(token);
        }
        node
    }

    /// Records that `token` holds `field` itself.
    fn store_field(&mut self, token: Tok, field: usize) {
        if self.stored.insert((token, field)) {
            self.chains_changed = true;
        }
    }

    fn seed(
        &mut self,
        has_node: impl Fn(usize, FlowSpan) -> bool,
        request_target: impl Fn(usize, u32) -> Option<usize>,
    ) {
        for (file, flows) in self.files.iter().enumerate() {
            if !flows.lowered {
                continue;
            }
            for &span in &flows.rests {
                if has_node(file, span) {
                    self.rests.insert((file as u32, span));
                }
            }
            for function in &flows.functions {
                if has_node(file, function.span) {
                    self.functions
                        .insert((file as u32, function.span), function.params);
                    if function.invocable.construct {
                        self.constructible.insert((file as u32, function.span));
                    }
                    if !function.invocable.call {
                        self.construct_only.insert((file as u32, function.span));
                    }
                }
            }
        }
        self.number_tokens();
        let open = self.var(0, FlowVar::Open);
        self.add_unknown(open);
        let prim = self.var(0, FlowVar::Prim);
        self.add(prim, PRIM);
        for (file, flows) in self.files.iter().enumerate() {
            if !flows.lowered {
                continue;
            }
            let mut written = BTreeSet::new();
            let mut read = BTreeSet::new();
            let mut required = HashMap::<FlowVar, u32>::new();
            for (binding, methods) in &flows.required {
                let mut fields: Vec<usize> = methods
                    .iter()
                    .map(|method| self.field_for(file, method))
                    .collect();
                fields.sort_unstable();
                fields.dedup();
                let next = self.requirements.len() as u32;
                let id = *self.requirement_ids.entry(fields.clone()).or_insert(next);
                if id == next {
                    self.requirements.push(fields);
                }
                required.insert(*binding, id);
            }
            // Outside code hands a receiver in through a parameter: the
            // parameters, and the bindings a parameter is copied into.
            let mut copies_from = HashMap::<FlowVar, Vec<FlowVar>>::new();
            let mut receivers = BTreeSet::new();
            let mut pending = VecDeque::new();
            for flow in &flows.rows {
                if let FlowRow::Copy { dst, src } = flow {
                    if matches!(src, FlowVar::Param(..)) {
                        if receivers.insert(*dst) {
                            pending.push_back(*dst);
                        }
                    } else {
                        copies_from.entry(*src).or_default().push(*dst);
                    }
                }
            }
            while let Some(var) = pending.pop_front() {
                for &dst in copies_from.get(&var).into_iter().flatten() {
                    if receivers.insert(dst) {
                        pending.push_back(dst);
                    }
                }
            }
            // A lexical private field stored on `this` from a parameter (or
            // its copies) carries that parameter-derived receiver into reads
            // of the same private field on `this`.
            let mut param_private_fields = HashSet::<&str>::new();
            for flow in &flows.rows {
                if let FlowRow::Store {
                    base: FlowVar::This(_),
                    field,
                    src,
                    ..
                } = flow
                    && field.starts_with("private:")
                    && (matches!(src, FlowVar::Param(..)) || receivers.contains(src))
                {
                    param_private_fields.insert(field.as_ref());
                }
            }
            if !param_private_fields.is_empty() {
                for flow in &flows.rows {
                    if let FlowRow::Load {
                        dst,
                        base: FlowVar::This(_),
                        field,
                    } = flow
                        && param_private_fields.contains(field.as_ref())
                        && receivers.insert(*dst)
                    {
                        pending.push_back(*dst);
                    }
                }
                while let Some(var) = pending.pop_front() {
                    for &dst in copies_from.get(&var).into_iter().flatten() {
                        if receivers.insert(dst) {
                            pending.push_back(dst);
                        }
                    }
                }
            }
            // The one named read that writes a variable, or none when anything
            // else writes it too.
            let mut member_reads = HashMap::<FlowVar, Option<(usize, FlowVar, usize)>>::new();
            for (row, flow) in flows.rows.iter().enumerate() {
                match flow {
                    FlowRow::Copy { dst, src } => {
                        member_reads.insert(*dst, None);
                        written.insert(*dst);
                        read.insert(*src);
                        let (dst, src) = (self.var(file, *dst), self.var(file, *src));
                        self.edge(src, dst);
                    }
                    FlowRow::Alloc { dst, object } => {
                        member_reads.insert(*dst, None);
                        written.insert(*dst);
                        let dst = self.var(file, *dst);
                        let object = self.tok(Token::Object(file as u32, (*object).into()));
                        self.add(dst, object);
                    }
                    FlowRow::Load { dst, base, field } => {
                        written.insert(*dst);
                        read.insert(*base);
                        let iteration = field.as_ref() == "$array";
                        let outside =
                            matches!(base, FlowVar::Param(..)) || receivers.contains(base);
                        let require = required.get(base).copied().unwrap_or(NO_REQUIREMENT);
                        let is_named = field.starts_with("exact:") || field.starts_with("private:");
                        let (dst_var, base_var) = (*dst, *base);
                        let (dst, base, field) = (
                            self.var(file, *dst),
                            self.var(file, *base),
                            self.field_for(file, field),
                        );
                        let only = is_named && !member_reads.contains_key(&dst_var);
                        member_reads.insert(dst_var, only.then_some((row, base_var, field)));
                        if iteration {
                            self.iteration_reads.push((base, dst));
                        } else if field == self.enumerated_value {
                            self.enumerated.insert(dst);
                        } else if field == self.callee_elements {
                            // A direct a[k]() can select a mutator. Keep
                            // the known functions as candidates of this
                            // call while opening reads of fixed positions.
                            self.array_mutations.insert(base);
                        }
                        self.loads_by_base[base].push(Load {
                            file,
                            row,
                            dst,
                            field,
                            outside,
                            require,
                        });
                    }
                    FlowRow::Store {
                        base,
                        field,
                        src,
                        possible,
                    } => {
                        read.insert(*base);
                        read.insert(*src);
                        let direct = matches!(base, FlowVar::Temp(_));
                        let (base, src, field) = (
                            self.var(file, *base),
                            self.var(file, *src),
                            self.field_for(file, field),
                        );
                        // Before propagation the allocating temporary holds
                        // its own token. Copies into aliases have not run.
                        if direct && !possible && self.numeric[field] {
                            self.initial_indices
                                .extend(self.sets[base].iter().map(|token| (token, field)));
                        }
                        if field == self.snapshot {
                            self.snapshot_copies.entry(src).or_default().push(base);
                        }
                        if field == self.snapshot || field == self.copied {
                            self.copy_inputs.insert(src);
                        }
                        if self.getter[field]
                            || field == self.descriptor_entries
                            || field == self.keyed
                        {
                            self.descriptor_inputs.insert(src);
                        }
                        self.stores_by_base[base].push(Store {
                            src,
                            field,
                            possible: *possible && !self.internal[field],
                        });
                    }
                }
            }
            for &(var, kind) in &flows.intrinsic_roots {
                if let Intrinsic::DescriptorSource {
                    target,
                    plural: true,
                } = kind
                {
                    let result = self.var(file, var);
                    let source = self.var(file, target);
                    for token in self.sets[result].iter().filter(|&t| t > PRIM) {
                        self.reflected_maps.insert(token, source);
                    }
                }
                if matches!(kind, Intrinsic::Collection) {
                    // The allocation temporary still holds only its own token.
                    let node = self.var(file, var);
                    self.collections
                        .extend(self.sets[node].iter().filter(|&t| t > PRIM));
                }
            }
            for &(var, kind) in &flows.rewritten {
                read.insert(var);
                let node = self.var(file, var);
                match kind {
                    super::Rewrite::Unpositioned => {
                        self.unpositioned.insert(node);
                        continue;
                    }
                    super::Rewrite::ArraySlots => {
                        self.array_mutations.insert(node);
                    }
                    super::Rewrite::ArrayLength => {
                        self.array_resizes.insert(node);
                    }
                    super::Rewrite::Computed => {
                        self.computed_stores.insert(node);
                    }
                    super::Rewrite::Consumer => self.consumed.push(node),
                    super::Rewrite::LostAlias => {
                        self.lost_aliases.push(node);
                        continue;
                    }
                    super::Rewrite::Object => {}
                }
                // The store holds nothing: it marks the objects it reaches.
                self.stores_by_base[node].push(Store {
                    possible: false,
                    src: node,
                    field: match kind {
                        super::Rewrite::ArraySlots | super::Rewrite::ArrayLength => {
                            self.rewritten_indices
                        }
                        _ => self.rewritten,
                    },
                });
            }
            for (&var, binding) in &flows.bound_values {
                let result = self.var(file, var);
                self.var(file, binding.receiver);
                for &arg in &binding.prefix {
                    self.var(file, arg);
                }
                self.bound_results.insert(result, (file, binding));
                self.bind_result[result] = true;
            }
            for (var, name) in &flows.globals {
                let node = self.var(file, *var);
                self.boundary
                    .push((node, Boundary::Global(format!("platform#{name}").into())));
            }
            if self.reads.names {
                for (var, property, ty) in &flows.typed {
                    let node = self.var(file, *var);
                    let value = Boundary::typed(property.as_deref(), ty);
                    self.boundary.extend(value.map(|value| (node, value)));
                }
            }
            for (index, call) in flows.calls.iter().enumerate() {
                written.insert(call.result);
                read.insert(call.callee);
                read.extend(call.receiver);
                read.extend(call.arguments.iter().copied());
                let callee = self.var(file, call.callee);
                let copies = if call.model.is_some() {
                    Vec::new()
                } else {
                    self.substitutions
                        .get(file)
                        .and_then(|substitutions| substitutions.get(&call.site))
                        .into_iter()
                        .flatten()
                        .filter_map(|substitution| {
                            let function = self
                                .tokens
                                .binary_search(&Token::Function(
                                    substitution.file,
                                    substitution.function,
                                ))
                                .ok()?;
                            let copy = self
                                .tokens
                                .binary_search(&Token::Function(
                                    substitution.file,
                                    substitution.copy,
                                ))
                                .ok()?;
                            Some((function as Tok, copy as Tok))
                        })
                        .collect()
                };
                let member_call = if call.model.is_none()
                    && !call.construct
                    && let Some(recv_var) = call.receiver
                    && let Some(&Some((row, load_base, field))) = member_reads.get(&call.callee)
                    && load_base == recv_var
                {
                    Some((row, field, recv_var))
                } else {
                    None
                };
                let call = Call {
                    local_inputs: None,
                    origin: (file, index),
                    copies,
                    result: self.var(file, call.result),
                    receiver: call.receiver.map(|var| self.var(file, var)),
                    member_call,
                    arguments: call
                        .arguments
                        .iter()
                        .map(|&var| self.var(file, var))
                        .collect(),
                    spread_from: call.spread_from,
                };
                self.calls_by_callee[callee].push(call);
            }
            for &var in read.union(&written) {
                let node = self.var(file, var);
                match var {
                    FlowVar::Function(span) => {
                        if self.functions.contains_key(&(file as u32, span)) {
                            let function = self.tok(Token::Function(file as u32, span));
                            self.add(node, function);
                        } else {
                            self.add_unknown(node);
                        }
                    }
                    FlowVar::RequestNamespace(request) | FlowVar::RequestModule(request) => {
                        let local = request_target(file, request);
                        if let Some(target) = local
                            .filter(|&target| self.files.get(target).is_some_and(|f| f.lowered))
                        {
                            let target_var = if matches!(var, FlowVar::RequestNamespace(_)) {
                                FlowVar::Namespace
                            } else {
                                FlowVar::Module
                            };
                            let src = self.var(target, target_var);
                            self.edge(src, node);
                        } else {
                            if local.is_none()
                                && let Some(request) = flows.requests.get(request as usize)
                                && let Some(boundary) = Boundary::request(
                                    &request.specifier,
                                    matches!(var, FlowVar::RequestModule(_)),
                                )
                            {
                                self.boundary.push((node, boundary));
                            }
                            self.outside_inputs.push(node);
                            self.add_unknown(node);
                            // The value stays one from outside. What the package's own
                            // file has there comes beside it.
                            let module = match var {
                                FlowVar::RequestNamespace(_) => FlowVar::Namespace,
                                _ => FlowVar::Module,
                            };
                            let links = self.reads.links.get(file);
                            let linked = links.and_then(|it| it.get(request as usize));
                            for &target in linked.into_iter().flatten() {
                                let src = self.var(target, module);
                                self.edge(src, node);
                            }
                        }
                    }
                    FlowVar::Outside => {
                        self.outside_inputs.push(node);
                        self.add_unknown(node);
                    }
                    FlowVar::Local(_) | FlowVar::Temp(_) if !written.contains(&var) => {
                        self.add_unknown(node)
                    }
                    _ => {}
                }
            }
            for function in &flows.functions {
                if !self.functions.contains_key(&(file as u32, function.span)) {
                    self.open_signature(file as u32, function.span, function.params, self.sink);
                }
            }
        }
    }

    fn open_signature(&mut self, file: u32, span: FlowSpan, params: u8, boundary: usize) {
        for position in 0..params {
            let param = self.var(file as usize, FlowVar::Param(span, position));
            self.outside_inputs.push(param);
            self.add_unknown(param);
        }
        let this = self.var(file as usize, FlowVar::This(span));
        self.outside_inputs.push(this);
        self.add_unknown(this);
        if self.rests.contains(&(file, span)) {
            let rest = self.var(file as usize, FlowVar::Rest(span));
            self.outside_inputs.push(rest);
            self.add_unknown(rest);
        }
        let ret = self.var(file as usize, FlowVar::Return(span));
        self.edge(ret, boundary);
    }

    fn boundary(&mut self, token: Tok, escape: bool) {
        let crossed = if escape {
            &mut self.escaped
        } else {
            &mut self.exported
        };
        if std::mem::replace(&mut crossed[token as usize], true) {
            return;
        }
        if escape {
            self.chains_changed = true;
        }
        let boundary = if escape { self.sink } else { self.export };
        match self.tokens[token as usize] {
            Token::Function(file, span) => {
                let params = self.functions.get(&(file, span)).copied().unwrap_or(0);
                self.open_signature(file, span, params, boundary);
                self.constructors.push(token);
                if escape {
                    self.descriptions[file as usize]
                        .escaped_functions
                        .insert(span);
                }
            }
            // An outside instance is not a value of the graph, and neither is
            // an object as outside code holds it.
            Token::Object(_, Obj::Instance(_)) | Token::Outside(..) => {}
            // What a namespace object holds escapes with it, through its
            // slots below. The object itself is not one outside code writes.
            Token::Object(_, Obj::Namespace) => self.hold_outside(token),
            Token::Object(file, object) => {
                if escape {
                    self.descriptions[file as usize]
                        .escaped_objects
                        .insert(object);
                }
                self.hold_outside(token);
            }
            _ => {}
        }
        // The module boundary allows outside calls but assumes outside code
        // neither rewrites exports nor writes fields of exported objects.
        // Neither loop below gives the token a slot or a load, so each list
        // is read in place.
        for index in 0..self.slots_of[token as usize].len() {
            let slot = self.slots_of[token as usize][index];
            self.edge(slot, boundary);
        }
        if escape && self.outside_writes(token) {
            for index in 0..self.loads_of[token as usize].len() {
                let dst = self.loads_of[token as usize][index];
                self.add(dst, UNKNOWN);
            }
        }
    }

    /// Whether code outside the package can write a field of the object: it
    /// holds the object, and the object is not a module namespace object,
    /// whose fields are the module's own export bindings and which nothing
    /// outside the module can write, extend or give an accessor.
    fn outside_writes(&self, token: Tok) -> bool {
        self.escaped[token as usize]
            && !matches!(
                self.tokens[token as usize],
                Token::Object(_, Obj::Namespace)
            )
    }

    fn load(&mut self, mut load: Load, token: Tok) {
        if load.field == self.numeric_elements && !self.collections.contains(&token) {
            load.field = self.elements;
        }
        if load.field == self.constructed_here {
            if matches!(self.tokens[token as usize], Token::Object(_, Obj::Site(_))) {
                self.add(load.dst, token);
            }
            return;
        }
        if load.field == self.descriptor_entries {
            if token > PRIM {
                self.descriptor_maps.push((token, load.dst));
            } else if token == UNKNOWN {
                self.add_unknown(load.dst);
            }
            return;
        }
        if load.field == self.dynamic_value || load.field == self.enumerated_value {
            if token == UNKNOWN {
                // Keep the connection to the receiver when a computed
                // read can return an escaped object, e.g. a proxy trap.
                self.add_unknown(load.dst);
            } else if token != PRIM {
                self.indirect_reads.insert((token, load.dst));
            }
            return;
        }
        if token != UNKNOWN
            && token != PRIM
            && (self.numeric[load.field] || load.field == self.callee_elements)
        {
            self.indexed_reads.push((token, load.field, load.dst));
        }
        if load.field == self.callee_elements {
            // Recorded only: the graph reads the elements of the arrays that
            // pass the check in `finish`. The callee here is the unknown
            // value the rows give beside it, so no site is named from it.
            if token != UNKNOWN && token != PRIM {
                self.slot(token, self.elements);
                self.descriptions[load.file]
                    .element_reads
                    .insert((load.row, self.tokens[token as usize]));
            }
            return;
        }
        if token == UNKNOWN || token == PRIM {
            if token == PRIM && self.internal[load.field] {
                self.add(load.dst, PRIM);
            } else {
                self.add_unknown(load.dst);
            }
            // An outside value may be an instance outside code made with a
            // constructor of the package. Its internal slots and prototype
            // link are not fields a program reads by name.
            if token == UNKNOWN
                && load.outside
                && !self.internal[load.field]
                && load.field != self.proto
            {
                let node = self.outside_field(load.field, load.require);
                self.edge(node, load.dst);
                self.outside_reads.insert((load.file, load.row));
            }
            return;
        }
        let slot = self.slot(token, load.field);
        self.edge(slot, load.dst);
        self.loads_of[token as usize].push(load.dst);
        if self.key_of_slot[slot] == NO_KEY {
            self.key_of_slot[slot] = self.lookup_keys.len() as u32;
            self.lookup_keys.push(LookupKey::default());
        }
        self.lookups.push(Lookup {
            load,
            token,
            key: self.key_of_slot[slot],
            applied: 0,
        });
        if self.outside_writes(token) {
            self.add(load.dst, UNKNOWN);
        }
    }

    fn store(&mut self, mut store: Store, token: Tok) {
        if store.field == self.numeric_elements && !self.collections.contains(&token) {
            store.field = self.elements;
        }
        if store.field == self.rewritten || store.field == self.rewritten_indices {
            if token > PRIM && store.field == self.rewritten {
                self.named_rewrites[token as usize] = true;
            }
            if token != UNKNOWN
                && token != PRIM
                && !std::mem::replace(&mut self.rewritten_objects[token as usize], true)
            {
                // A walk may have read a field of it as absent.
                self.chains_changed = true;
            }
            return;
        }
        if token == UNKNOWN || token == PRIM {
            self.edge(store.src, self.sink);
        } else {
            if store.field == self.snapshot {
                if self.snapshot_objects.is_empty() {
                    self.snapshot_objects.resize(self.tokens.len(), false);
                }
                self.snapshot_objects[token as usize] = true;
            }
            let slot = self.slot(token, store.field);
            if store.field == self.keyed {
                self.keyed_sources.entry(token).or_default().push(store.src);
            } else if !self.internal[store.field]
                && !self.private[store.field]
                && store.field != self.proto
            {
                self.member_sources
                    .entry(token)
                    .or_default()
                    .push((store.field, store.src));
            }
            if store.possible && self.open_fields.insert((token, store.field)) {
                self.chains_changed = true;
            }
            self.store_field(token, store.field);
            self.edge(store.src, slot);
        }
    }

    fn bind_receiver(&mut self, file: usize, span: FlowSpan, this: usize, src: usize) {
        self.edge(src, this);
        self.record_receiver(file, span, src);
    }

    fn record_receiver(&mut self, file: usize, span: FlowSpan, src: usize) {
        let (origin, var) = self.vars[src].expect("receiver variable");
        self.descriptions[file]
            .receiver_reads
            .insert((span, origin, var));
        if origin != file && origin != usize::MAX {
            self.descriptions[origin].capture_sources.insert(var);
        }
    }

    fn call(&mut self, call: &Call, token: Tok) {
        let original = token;
        let token = call.runs(token);
        let Token::Function(file, span) = self.tokens[token as usize] else {
            if token != PRIM {
                for &src in call.receiver.iter().chain(&call.arguments) {
                    self.outside_arguments.insert(src);
                    self.edge(src, self.sink);
                }
                self.outside_inputs.push(call.result);
                self.add_unknown(call.result);
            }
            return;
        };
        let params = self.functions.get(&(file, span)).copied().unwrap_or(0);
        let this = self.var(file as usize, FlowVar::This(span));
        let local = call.local_inputs.as_deref();
        if let Some(inputs) = local.filter(|inputs| !inputs.receivers.is_empty()) {
            // Different functions at the same site can have different bound
            // receivers. Route them to their own signatures, including copies.
            let function = self.tokens[original as usize];
            let sources = inputs.receivers.get(&function);
            for &src in sources.into_iter().flatten() {
                self.bind_receiver(file as usize, span, this, src);
            }
            if sources.is_none() || inputs.unbound.contains(&function) {
                self.written_receiver(call, original);
            }
        } else if self.left_bind[original as usize] {
            self.held_receivers.insert((call.origin, original));
        } else {
            self.written_receiver(call, original);
        }
        let (arguments, spread_from) = local
            .map_or((&call.arguments, call.spread_from), |inputs| {
                (&inputs.arguments, inputs.spread_from)
            });
        let bound = spread_from.unwrap_or(arguments.len());
        let rest = self
            .rests
            .contains(&(file, span))
            .then(|| self.var(file as usize, FlowVar::Rest(span)));
        // Past the positional parameters an argument reaches the rest
        // parameter, or only `arguments`, which lets it escape. An argument
        // from a spread may fill any parameter from the spread on.
        let past = rest.unwrap_or(self.sink);
        for (position, &arg) in arguments.iter().enumerate() {
            if position < bound {
                if position < usize::from(params) {
                    let param = self.var(file as usize, FlowVar::Param(span, position as u8));
                    self.edge(arg, param);
                } else {
                    self.edge(arg, past);
                }
                continue;
            }
            for at in bound.min(usize::from(params))..usize::from(params) {
                let param = self.var(file as usize, FlowVar::Param(span, at as u8));
                self.edge(arg, param);
            }
            self.edge(arg, past);
        }
        let ret = self.var(file as usize, FlowVar::Return(span));
        self.edge(ret, call.result);
    }

    fn propagate(&mut self) {
        while let Some(node) = self.queue.pop_front() {
            let delta = std::mem::take(&mut self.delta[node]);
            if self.chain_link[node]
                && let Some(&child) = self.prototype_owners.get(&node)
            {
                for &parent in &delta {
                    if parent > PRIM {
                        self.prototype_children
                            .entry(parent)
                            .or_default()
                            .push(child);
                    }
                }
            }
            if self.bind_result[node] {
                for &token in &delta {
                    self.left_bind[token as usize] = true;
                }
            }
            // Propagate the whole delta batch to each existing successor first
            // so `sets[dst]` stays cache-hot across the slice. Any successor
            // added later by `loads`/`stores`/`calls`/`boundary` receives the
            // full set of `node` (which already contains `delta`).
            let succ_len = self.successors[node].len();
            for index in 0..succ_len {
                let dst = self.successors[node][index];
                self.add_slice(dst, &delta);
            }
            // Loads, stores and calls are fixed once seeded, so the node's
            // lists are set aside while its tokens run.
            let loads = std::mem::take(&mut self.loads_by_base[node]);
            let stores = std::mem::take(&mut self.stores_by_base[node]);
            let calls = std::mem::take(&mut self.calls_by_callee[node]);
            let is_sink = node == self.sink;
            let is_export = node == self.export;
            if !loads.is_empty() || !stores.is_empty() || !calls.is_empty() || is_sink || is_export
            {
                for token in delta {
                    for &load in &loads {
                        self.load(load, token);
                    }
                    for &store in &stores {
                        self.store(store, token);
                    }
                    for call in &calls {
                        self.call(call, token);
                    }
                    if is_sink {
                        self.boundary(token, true);
                    }
                    if is_export {
                        self.boundary(token, false);
                    }
                }
            }
            self.loads_by_base[node] = loads;
            self.stores_by_base[node] = stores;
            self.calls_by_callee[node] = calls;
        }
    }

    fn may_inherit(&self, token: Tok, field: usize) -> bool {
        self.inherits(token, field) == Inherits::Yes
    }

    /// A possible write does not establish that the receiver had an
    /// own property at every read. Preserve the inherited alternatives.
    fn inherits(&self, token: Tok, field: usize) -> Inherits {
        if self.own_only[field] {
            return Inherits::No;
        }
        if !self.stored.contains(&(token, field)) {
            return Inherits::Yes;
        }
        if self.internal[field]
            || matches!(
                self.tokens[token as usize],
                Token::Outside(..) | Token::Object(_, Obj::Instance(_))
            )
            || field == self.proto
            || !self.open_fields.contains(&(token, field))
        {
            return Inherits::No;
        }
        // Look for a field supplied by a real ancestor. Treating every
        // missing member as an alternative to an own write introduces an
        // unknown value at every read of an initialized instance.
        let Some(&link) = self.slots.get(&(token, self.proto)) else {
            return Inherits::No;
        };
        let mut inherits = Inherits::No;
        let mut pending = self.sets[link].iter().collect::<Vec<_>>();
        let mut seen = HashSet::new();
        while let Some(parent) = pending.pop() {
            if parent <= PRIM || !seen.insert(parent) {
                continue;
            }
            if self.stored.contains(&(parent, field)) {
                // A shared constructor prototype reached through outside
                // receivers conflates writes from independent instances.
                // Its member is not named, so the own one is not alone.
                if self.outside_writes(token)
                    && self.outside_writes(parent)
                    && matches!(
                        self.tokens[parent as usize],
                        Token::Object(_, Obj::Prototype(_))
                    )
                {
                    inherits = Inherits::Unnamed;
                    continue;
                }
                return Inherits::Yes;
            }
            for link in [self.proto, self.copied] {
                if let Some(&slot) = self.slots.get(&(parent, link)) {
                    pending.extend(self.sets[slot].iter());
                }
            }
        }
        inherits
    }

    /// Reads lookup `index` from what its object inherits through its
    /// prototype chain.
    ///
    /// The walk is worked out once per pass for every lookup of the same field
    /// from the same object, at the first of them, which is where a walk per
    /// lookup would have worked it out and kept it. Its result is applied to a
    /// load only when the load has not had that result before: what a lookup
    /// adds is never taken back, so applying the same result again adds
    /// nothing.
    fn lookup(&mut self, index: usize) {
        let Lookup {
            load,
            token,
            key,
            applied,
        } = self.lookups[index];
        let key = key as usize;
        if self.lookup_keys[key].pass != self.pass {
            // An object that stores the field itself and inherits through
            // nothing escaped is read by the load's own row alone.
            let found = if self.may_inherit(token, load.field)
                || self.inherits_escaped(token, 0, &mut HashSet::new())
            {
                Some(self.walk(token, load.field, 0, &mut HashSet::new()))
            } else {
                None
            };
            let state = &mut self.lookup_keys[key];
            if state.found != found {
                state.changed = self.pass;
                state.found = found;
            }
            state.pass = self.pass;
        }
        let state = &self.lookup_keys[key];
        let Some(found) = &state.found else {
            return;
        };
        if applied != 0 && applied >= state.changed {
            return;
        }
        let found = Rc::clone(found);
        self.lookups[index].applied = self.pass;
        for &holder in found.holders.iter() {
            let slot = self.slot(holder, load.field);
            self.edge(slot, load.dst);
            // The load's own row already reads a field the loaded object
            // stores itself; only a field held up the chain needs a lookup.
            // What an outside instance holds reaches the graph only as the
            // candidates of the sites it names.
            if load.file != OUTSIDE_FIELD
                && holder != token
                && !matches!(
                    self.tokens[token as usize],
                    Token::Object(_, Obj::Instance(_)) | Token::Outside(..)
                )
            {
                self.descriptions[load.file]
                    .lookups
                    .insert((load.row, self.tokens[holder as usize]));
            }
        }
        if found.plain {
            self.add_unknown(load.dst);
        } else if found.unknown {
            self.add(load.dst, UNKNOWN);
        }
        if found.prim {
            self.add(load.dst, PRIM);
        }
        for &function in found.escaping.iter() {
            self.add(self.sink, function);
        }
    }

    /// Walks `field` up the prototype chain from `token`. A result is kept for
    /// the rest of the pass, so every load of the field from an object shares
    /// one walk and the work stays linear in the prototype graph. A token met
    /// again on the current path is a cycle, and the walk is left open there,
    /// as it is past the depth limit.
    fn walk(&mut self, token: Tok, field: usize, depth: u8, path: &mut HashSet<Tok>) -> Rc<Found> {
        if let Some(found) = self.found.get(&(token, field)) {
            return Rc::clone(found);
        }
        if depth >= 16 || token == UNKNOWN || token == PRIM || !path.insert(token) {
            return Rc::new(Found {
                unknown: true,
                plain: true,
                ..Found::default()
            });
        }
        // Outside code may shadow any field of an escaped object, so the
        // inherited value is a candidate beside an unknown one.
        let mut found = Found {
            unknown: self.outside_writes(token),
            ..Found::default()
        };
        let mut holders = Vec::new();
        let mut escaping = Vec::new();
        if self.stored.contains(&(token, field)) {
            holders.push(token);
            // Every getter and setter escapes the object that holds it, and
            // outside code may define one on an escaped object: a store
            // through a setter an ancestor holds writes no own field, so the
            // own value is a candidate beside an unknown one.
            if self.inherits_escaped(token, 0, &mut HashSet::new()) {
                found.unknown = true;
                // A chain too long or too tangled to walk is not an object
                // outside code holds.
                found.plain |= self.chain_is_irregular(token);
            }
        }
        // Many parents can hold the same objects, so the results are joined
        // once all of them are known.
        let mut joined = Vec::new();
        let mut held = !holders.is_empty();
        let inherits = self.inherits(token, field);
        if inherits == Inherits::Unnamed {
            found.unknown = true;
            found.plain = true;
        }
        if inherits == Inherits::Yes
            && let Some(&proto) = self.slots.get(&(token, self.proto))
            && !self.sets[proto].is_empty()
        {
            let parents: Vec<Tok> = self.sets[proto].iter().collect();
            for parent in parents {
                // An untouched constructor prototype contributes no
                // alternative to an own method installed by an initializer.
                if held
                    && matches!(
                        self.tokens[parent as usize],
                        Token::Object(_, Obj::Prototype(_))
                    )
                    && !self.stored.contains(&(parent, field))
                    && !self.slots.contains_key(&(parent, self.proto))
                    && !self.slots.contains_key(&(parent, self.copied))
                    && !self.rewritten_objects[parent as usize]
                    && !self.outside_writes(parent)
                {
                    continue;
                }
                let inherited = self.walk(parent, field, depth + 1, path);
                held |= !inherited.holders.is_empty();
                found.unknown |= inherited.unknown;
                found.plain |= inherited.plain;
                found.prim |= inherited.prim;
                joined.push(inherited);
            }
        } else if !held && (self.internal[field] || self.own_only[field]) {
            found.prim = true;
        } else if !held
            && !matches!(
                self.tokens[token as usize],
                Token::Object(_, Obj::Namespace)
            )
        {
            // A field nothing on the chain stores. On an object outside code
            // holds, outside code may have added it; on any other, only the
            // package can have, through a store the rows do not name. Such a
            // store marks the object rewritten, and its reads are open for
            // that already: on a function that is no member of the built-in
            // `Function.prototype`, the field is absent and reads undefined.
            let function = matches!(self.tokens[token as usize], Token::Function(..));
            if function
                && matches!(self.builtin[field], Builtin::Other | Builtin::Array)
                && !self.outside_writes(token)
                && !self.rewritten_objects[token as usize]
            {
                found.prim = true;
            } else {
                found.unknown = true;
                // An inherited built-in remains callable even without
                // outside writes to an escaped prototype.
                found.plain |= !self.outside_writes(token) || self.has_builtin(token, field);
            }
            if function {
                escaping.push(token);
            }
        }
        // Every field of an object this one was copied from may be a field
        // of this one, beside what it holds or inherits itself.
        if let Some(&copied) = self.slots.get(&(token, self.copied))
            && !self.sets[copied].is_empty()
            && field != self.copied
        {
            let sources: Vec<Tok> = self.sets[copied].iter().collect();
            for source in sources {
                let from_source = self.walk(source, field, depth + 1, path);
                found.unknown |= from_source.unknown;
                found.plain |= from_source.plain;
                joined.push(from_source);
            }
        }
        path.remove(&token);
        found.holders = self.join(holders, joined.iter().map(|found| &found.holders));
        found.escaping = self.join(escaping, joined.iter().map(|found| &found.escaping));
        let found = Rc::new(found);
        self.found.insert((token, field), Rc::clone(&found));
        found
    }

    /// The tokens of `own` and `others`, in order. Objects that inherit from
    /// each other find the same tokens, so each list is read once.
    fn join<'f>(
        &mut self,
        mut own: Vec<Tok>,
        others: impl Iterator<Item = &'f Rc<Vec<Tok>>>,
    ) -> Rc<Vec<Tok>> {
        let mut others: Vec<_> = others.filter(|tokens| !tokens.is_empty()).collect();
        others.sort_unstable_by_key(|tokens| Rc::as_ptr(tokens));
        others.dedup_by_key(|tokens| Rc::as_ptr(tokens));
        if own.is_empty()
            && let [only] = others[..]
        {
            return Rc::clone(only);
        }
        self.joins += 1;
        for &token in &own {
            self.joined[token as usize] = self.joins;
        }
        for &token in others.into_iter().flat_map(|tokens| tokens.iter()) {
            if std::mem::replace(&mut self.joined[token as usize], self.joins) != self.joins {
                own.push(token);
            }
        }
        own.sort_unstable();
        let own = Rc::new(own);
        if let Some(shared) = self.shared.get(&own) {
            return Rc::clone(shared);
        }
        self.shared.insert(Rc::clone(&own));
        own
    }

    /// Whether an object `token` inherits through, past itself, has escaped.
    /// A chain past the depth limit or through a cycle counts as escaped; an
    /// outside prototype is one the receiver's claim assumes closed.
    fn inherits_escaped(&mut self, token: Tok, depth: u8, path: &mut HashSet<Tok>) -> bool {
        if let Some(escaped) = self.inherits_escaped[token as usize] {
            return escaped;
        }
        if depth >= 16 || !path.insert(token) {
            return true;
        }
        let mut escaped = false;
        if let Some(&proto) = self.slots.get(&(token, self.proto)) {
            let parents: Vec<Tok> = self.sets[proto].iter().collect();
            for parent in parents {
                if parent == UNKNOWN || parent == PRIM {
                    continue;
                }
                escaped =
                    self.outside_writes(parent) || self.inherits_escaped(parent, depth + 1, path);
                if escaped {
                    break;
                }
            }
        }
        path.remove(&token);
        self.inherits_escaped[token as usize] = Some(escaped);
        escaped
    }

    /// The node that reads `field` from every outside instance that meets
    /// `require`, now and as more are made.
    fn outside_field(&mut self, field: usize, require: u32) -> usize {
        if let Some(&node) = self.outside_fields.get(&(field, require)) {
            return node;
        }
        let node = self.node(None);
        self.outside_fields.insert((field, require), node);
        self.outside_field_list.push((field, require, node));
        for index in 0..self.outside.len() {
            let instance = self.outside[index];
            self.read_outside(field, require, node, instance);
        }
        node
    }

    fn read_outside(&mut self, field: usize, require: u32, node: usize, instance: Tok) {
        if require != NO_REQUIREMENT && !self.meets(instance, require) {
            self.unmet.push((field, require, node, instance));
            return;
        }
        self.reading.insert(node);
        let load = Load {
            file: OUTSIDE_FIELD,
            row: usize::MAX,
            dst: node,
            field,
            outside: false,
            require: NO_REQUIREMENT,
        };
        self.load(load, instance);
    }

    /// Whether `instance` has each method of `require`: a function the
    /// package stores in the field on the instance or along its prototype
    /// chain. A chain through an unknown object, past the depth limit or
    /// through a cycle may have any.
    fn meets(&self, instance: Tok, require: u32) -> bool {
        self.requirements[require as usize]
            .iter()
            .all(|&field| self.has_method(instance, field))
    }

    fn has_method(&self, instance: Tok, field: usize) -> bool {
        let mut seen = BTreeSet::from([instance]);
        let mut frontier = vec![instance];
        for _ in 0..16 {
            let mut next = Vec::new();
            for token in frontier {
                if let Some(&slot) = self.slots.get(&(token, field))
                    && self.sets[slot].iter().any(|value| {
                        matches!(
                            self.tokens[value as usize],
                            Token::Function(..) | Token::Outside(..)
                        )
                    })
                {
                    return true;
                }
                for link in [self.proto, self.copied] {
                    let Some(&link) = self.slots.get(&(token, link)) else {
                        continue;
                    };
                    for parent in self.sets[link].iter() {
                        if parent == UNKNOWN {
                            return true;
                        }
                        if parent != PRIM && seen.insert(parent) {
                            next.push(parent);
                        }
                    }
                }
            }
            if next.is_empty() {
                return false;
            }
            frontier = next;
        }
        true
    }

    /// Reads through the outside instances that have come to meet their
    /// requirement since last checked; says whether any did.
    fn meet_requirements(&mut self) -> bool {
        let unmet = std::mem::take(&mut self.unmet);
        let mut met = false;
        for (field, require, node, instance) in unmet {
            if self.meets(instance, require) {
                met = true;
                self.read_outside(field, NO_REQUIREMENT, node, instance);
            } else {
                self.unmet.push((field, require, node, instance));
            }
        }
        met
    }

    /// A requirement no outside instance meets does not explain the value:
    /// it is no instance of the package's classes, and their fields say
    /// nothing about it. Such a read reads every outside instance, as it
    /// does without a requirement. Says whether any read was made.
    fn read_unexplained(&mut self) -> bool {
        let unexplained: Vec<(usize, usize, Tok)> = self
            .unmet
            .iter()
            .filter(|(_, _, node, _)| !self.reading.contains(node))
            .map(|&(field, _, node, instance)| (field, node, instance))
            .collect();
        if unexplained.is_empty() {
            return false;
        }
        let reading = &self.reading;
        self.unmet.retain(|(_, _, node, _)| reading.contains(node));
        for (field, node, instance) in unexplained {
            self.read_outside(field, NO_REQUIREMENT, node, instance);
        }
        true
    }

    /// The getters a read of the field of load `row` from `base` runs: those
    /// the objects `base` holds, or an object on their prototype chains,
    /// keep for the field.
    fn getters_read(&self, file: usize, row: usize, base: FlowVar) -> BTreeSet<Token> {
        let mut getters = BTreeSet::new();
        let FlowRow::Load { field, .. } = &self.files[file].rows[row] else {
            return getters;
        };
        let qualified = Self::qualify_field(file, field);
        let Some(&getter) = self
            .fields
            .get(format!("{}{qualified}", super::GETTER_PREFIX).as_str())
        else {
            return getters;
        };
        let functions = |slot: usize, into: &mut BTreeSet<Token>| {
            into.extend(self.sets[slot].iter().filter_map(|value| {
                let value = self.tokens[value as usize];
                matches!(value, Token::Function(..)).then_some(value)
            }));
        };
        let base_file = Self::var_file(file, base);
        let Some(&node) = self.index.get(&(base_file, base)) else {
            return getters;
        };
        let mut seen = BTreeSet::new();
        let mut frontier: Vec<Tok> = self.sets[node]
            .iter()
            .filter(|token| *token != UNKNOWN && *token != PRIM)
            .collect();
        // A visited token already accounts for all of its parents, even
        // on a cycle. A depth cutoff would silently lose inherited getters.
        while let Some(token) = frontier.pop() {
            if !seen.insert(token) {
                continue;
            }
            if let Some(&slot) = self.slots.get(&(token, getter)) {
                functions(slot, &mut getters);
                continue;
            }
            // A field the object holds itself hides a getter further up.
            if !self.may_inherit(token, self.fields[qualified.as_ref()]) {
                continue;
            }
            for link in [self.proto, self.copied] {
                if let Some(&link) = self.slots.get(&(token, link)) {
                    frontier.extend(
                        self.sets[link]
                            .iter()
                            .filter(|parent| *parent != UNKNOWN && *parent != PRIM),
                    );
                }
            }
        }
        getters
    }

    /// Makes the outside instance of each function that outside code can
    /// reach and construct with, and whose `prototype` the program reads:
    /// an escaped object that inherits from what `prototype` holds, and
    /// `this` of the function when outside code constructs with it. A
    /// function whose `prototype` nothing reads gives its instances nothing
    /// to inherit, so it is left without one. Says whether one was made.
    fn construct_outside(&mut self) -> bool {
        let mut made = false;
        let mut index = 0;
        while index < self.constructors.len() {
            let function = self.constructors[index];
            index += 1;
            let Token::Function(file, span) = self.tokens[function as usize] else {
                continue;
            };
            if !self.constructible.contains(&(file, span))
                || !(self.escaped[function as usize] || self.exported[function as usize])
                || !self.slots.contains_key(&(function, self.prototype))
                || !self.constructed.insert(function)
            {
                continue;
            }
            let instance = self.tok(Token::Object(file, Obj::Instance(span)));
            let prototype = self.slot(function, self.prototype);
            let link = self.slot(instance, self.proto);
            self.store_field(instance, self.proto);
            self.edge(prototype, link);
            self.receive(file, span, instance);
            self.boundary(instance, true);
            self.outside.push(instance);
            for at in 0..self.outside_field_list.len() {
                let (field, require, node) = self.outside_field_list[at];
                self.read_outside(field, require, node, instance);
            }
            made = true;
        }
        self.constructors.clear();
        made
    }

    /// Adds `instance` to `this` of the function of `span`; says whether it
    /// was new there.
    fn receive(&mut self, file: u32, span: FlowSpan, instance: Tok) -> bool {
        let this = self.var(file as usize, FlowVar::This(span));
        if self.sets[this].contains(instance) {
            return false;
        }
        self.add(this, instance);
        true
    }

    /// Outside code calls an escaped method on the objects it holds that
    /// inherit the object the method is stored on: `this` of an escaped
    /// function stored in a field of an object holds each outside instance
    /// and each escaped object whose prototype chain reaches that object,
    /// the object itself included (`exports.a = function () { this.b() }`).
    /// Says whether `this` of any function grew.
    fn factory_tokens(&self) -> HashSet<Tok> {
        self.files
            .iter()
            .enumerate()
            .flat_map(|(file, flows)| {
                flows
                    .factories
                    .iter()
                    .map(move |extent| Token::Function(file as u32, extent.span))
            })
            .filter_map(|token| self.tokens.binary_search(&token).ok())
            .map(|rank| rank as Tok)
            .collect()
    }

    fn collect_factory_reaching(&self, factories: &HashSet<Tok>) -> Vec<Reaching> {
        let mut reaching = BTreeSet::new();
        for (file, flows) in self.files.iter().enumerate() {
            if !flows.lowered {
                continue;
            }
            for call in &flows.calls {
                if call.model.is_some()
                    || matches!(call.callee, FlowVar::Open | FlowVar::Sink | FlowVar::Prim)
                {
                    continue;
                }
                let Some(&node) = self.index.get(&(file, call.callee)) else {
                    continue;
                };
                let mut factory_hits = Vec::new();
                for token in self.sets[node].iter() {
                    if factories.contains(&token)
                        && let Token::Function(factory_file, factory) = self.tokens[token as usize]
                    {
                        factory_hits.push((factory_file as usize, factory));
                    }
                }
                if factory_hits.is_empty() {
                    continue;
                }
                let mut callable_args = Vec::new();
                let mut collect_arg = |slot: usize, arg: FlowVar| {
                    let Some(&arg_node) = self.index.get(&(file, arg)) else {
                        return;
                    };
                    for token in self.sets[arg_node].iter() {
                        if let Token::Function(fn_file, fn_span) = self.tokens[token as usize] {
                            callable_args.push((slot, fn_file, fn_span));
                        }
                    }
                };
                if let Some(receiver) = call.receiver {
                    collect_arg(0, receiver);
                }
                for (arg_index, &arg) in call.arguments.iter().enumerate() {
                    collect_arg(arg_index + 1, arg);
                }
                for (factory_file, factory) in factory_hits {
                    reaching.insert(Reaching {
                        file,
                        site: call.site,
                        factory_file,
                        factory,
                        callable_args: callable_args.clone(),
                    });
                }
            }
        }
        reaching.into_iter().collect()
    }

    fn receive_outside(&mut self) -> bool {
        if self.outside.is_empty() && self.held_outside.is_empty() {
            return false;
        }
        // Every object on the prototype chain of each receiver outside code
        // holds, the receiver itself included, with the receivers that
        // inherit it. Reuse scratch buffers across receivers to avoid
        // repeated per-instance set and vector allocations.
        let mut inheritors = HashMap::<Tok, Vec<Tok>>::new();
        let mut holder_order = Vec::<Tok>::new();
        let mut seen = HashSet::<Tok>::new();
        let mut seen_order = Vec::<Tok>::new();
        let mut frontier = Vec::<Tok>::new();
        let mut next = Vec::<Tok>::new();
        for index in 0..self.outside.len() + self.held_outside.len() {
            let instance = match index.checked_sub(self.outside.len()) {
                None => self.outside[index],
                Some(held) => match self.receiver(self.held_outside[held]) {
                    Some(receiver) => receiver,
                    None => continue,
                },
            };
            seen.clear();
            seen_order.clear();
            frontier.clear();
            seen.insert(instance);
            seen_order.push(instance);
            frontier.push(instance);
            for _ in 0..16 {
                next.clear();
                for &token in &frontier {
                    if let Some(&link) = self.slots.get(&(token, self.proto)) {
                        for parent in self.sets[link].iter() {
                            if parent != UNKNOWN && parent != PRIM && seen.insert(parent) {
                                seen_order.push(parent);
                                next.push(parent);
                            }
                        }
                    }
                }
                if next.is_empty() {
                    break;
                }
                std::mem::swap(&mut frontier, &mut next);
            }
            for &token in &seen_order {
                match inheritors.entry(token) {
                    std::collections::hash_map::Entry::Occupied(mut entry) => {
                        entry.get_mut().push(instance);
                    }
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        holder_order.push(token);
                        entry.insert(vec![instance]);
                    }
                }
            }
        }
        holder_order.sort_unstable();
        let mut grew = false;
        let mut methods = Vec::<(u32, FlowSpan)>::new();
        // Many holders are inherited by the same instances. A method that just
        // received them needs them from no other holder. Only the last list of
        // each method is kept: a field can hold any of many methods, and then
        // every pair of method and list would be kept.
        let mut lists = HashMap::<&[Tok], usize>::new();
        let mut given = HashMap::new();
        for holder in holder_order {
            let instances = &inheritors[&holder];
            #[cfg(test)]
            if work::afresh() {
                given.clear();
            }
            let next = lists.len();
            let list = *lists.entry(instances).or_insert(next);
            for at in 0..self.slots_of[holder as usize].len() {
                let slot = self.slots_of[holder as usize][at];
                if self.chain_link[slot] {
                    continue;
                }
                methods.clear();
                for token in self.sets[slot].iter() {
                    // A bound function runs on its own receiver, whichever
                    // object outside code reads it from.
                    if let Token::Function(file, span) = self.tokens[token as usize]
                        && !self.construct_only.contains(&(file, span))
                        && (!self.left_bind[token as usize]
                            || self.unbound_slots.contains(slot, token))
                    {
                        methods.push((file, span));
                    }
                }
                if methods.is_empty() {
                    continue;
                }
                for &(file, span) in &methods {
                    let Some(&this) = self.index.get(&(file as usize, FlowVar::This(span))) else {
                        continue;
                    };
                    // Only `this` outside code may bind: an escaped method's.
                    if !self.sets[this].contains(UNKNOWN) || given.insert(this, list) == Some(list)
                    {
                        continue;
                    }
                    let growth = self.growth;
                    self.add_slice(this, instances);
                    grew |= self.growth != growth;
                    #[cfg(test)]
                    work::keep("lists given", given.len());
                }
            }
        }
        grew
    }

    /// Whether one of the loads that write `var` reads its field from an
    /// outside value or from a binding that holds an outside instance, or
    /// reads it from what such a load wrote, a few fields deep
    /// (`this.output.write()`).
    fn read_on_instance(
        &self,
        file: usize,
        var: FlowVar,
        loads_by_dst: &HashMap<FlowVar, Vec<(usize, FlowVar)>>,
    ) -> bool {
        let mut seen = HashSet::new();
        seen.insert(var);
        let mut queue = VecDeque::from([(var, 0u8)]);
        while let Some((current, depth)) = queue.pop_front() {
            for &(row, base) in loads_by_dst.get(&current).into_iter().flatten() {
                let base_file = if matches!(base, FlowVar::Open | FlowVar::Sink | FlowVar::Prim) {
                    usize::MAX
                } else {
                    file
                };
                if self.outside_reads.contains(&(file, row))
                    || self.index.get(&(base_file, base)).is_some_and(|&node| {
                        self.sets[node].iter().any(|token| {
                            matches!(
                                self.tokens[token as usize],
                                Token::Object(_, Obj::Instance(_)) | Token::Outside(..)
                            )
                        })
                    })
                {
                    return true;
                }
                if depth < 4 && seen.insert(base) {
                    queue.push_back((base, depth + 1));
                }
            }
        }
        false
    }

    /// Propagates, and says whether that changed a prototype chain, so walks
    /// start afresh and every lookup is read again.
    fn propagate_chains(&mut self) -> bool {
        self.propagate();
        let changed = std::mem::take(&mut self.chains_changed);
        if changed {
            self.found.clear();
            self.shared.clear();
            self.inherits_escaped.fill(None);
            self.pass += 1;
        }
        changed
    }

    /// Propagates along with the receivers calls pass, before any lookup
    /// reads a prototype chain.
    fn propagate_receivers(&mut self) {
        loop {
            self.propagate_chains();
            self.bind_receivers();
            self.route_receivers(false);
            if self.queue.is_empty() {
                break;
            }
        }
    }

    fn run(&mut self) {
        // How many lookups the walks kept from the last pass have answered.
        let mut answered = 0;
        loop {
            if self.propagate_chains() {
                answered = 0;
            }
            // Otherwise nothing a walk reads has changed. Walking again
            // would find, for each lookup already answered, what it found
            // before, in the same order, and applying that again would add
            // nothing; only the lookups propagation has recorded since are
            // new, and they read on from the walks kept.
            //
            // A lookup changes nothing a walk reads and records no lookup:
            // the slots it reads exist and it adds tokens to variables only.
            let nodes = self.sets.len();
            let recorded = self.lookups.len();
            for index in answered..recorded {
                self.lookup(index);
            }
            debug_assert_eq!(self.sets.len(), nodes, "a lookup made a slot");
            debug_assert_eq!(self.lookups.len(), recorded, "a lookup recorded a lookup");
            debug_assert!(!self.chains_changed, "a lookup changed a chain");
            answered = recorded;
            if self.queue.is_empty() {
                self.bind_receivers();
                self.route_receivers(false);
                if !self.queue.is_empty() || self.chains_changed {
                    continue;
                }
                // Outside instances and the methods they receive are read
                // from the propagated sets, once they are settled.
                let constructed = self.construct_outside();
                let received = self.receive_outside();
                let met = self.meet_requirements();
                if !(constructed || received || met || self.chains_changed)
                    && self.queue.is_empty()
                    && !self.read_unexplained()
                {
                    self.route_receivers(true);
                    if self.queue.is_empty() && !self.chains_changed {
                        break;
                    }
                }
            }
        }
    }

    /// An open model signature alone is not evidence that an array
    /// came back from outside. Follow actual inputs through value flow
    /// and through properties of unknown objects, including descriptor
    /// and collection reads. Effect-only projections can carry the
    /// alias without copying the unknown token into a callee set.
    fn mutates_outside(&self, writes: &BTreeSet<usize>, dynamic: &[Vec<usize>]) -> bool {
        if writes.is_empty() {
            return false;
        }
        let mut visited = vec![false; self.sets.len()];
        let mut pending = self.outside_inputs.clone();
        while let Some(node) = pending.pop() {
            if node == self.sink
                || node == self.export
                || std::mem::replace(&mut visited[node], true)
            {
                continue;
            }
            if writes.contains(&node) {
                return true;
            }
            pending.extend(&self.successors[node]);
            pending.extend(dynamic.get(node).into_iter().flatten());
            pending.extend(self.loads_by_base[node].iter().map(|load| load.dst));
        }
        false
    }

    /// Trace a computed write back to the unknown calls that could
    /// return one of their inputs. A method on an unrelated object
    /// does not become writable merely because it also escaped.
    fn returned_write_targets(&self) -> HashSet<Tok> {
        if self.computed_stores.is_empty() {
            return HashSet::new();
        }
        // A copy or a field read can carry the returned alias. Do not
        // cross another call or a shared heap slot in reverse: those
        // edges merge independent invocations of the same function.
        let mut sources = HashMap::<usize, Vec<usize>>::new();
        let mut pending = Vec::new();
        for (file, flows) in self.files.iter().enumerate() {
            let node = |v| self.index.get(&(Self::var_file(file, v), v)).copied();
            for &(var, kind) in &flows.rewritten {
                if matches!(kind, super::Rewrite::Computed) {
                    pending.extend(node(var));
                }
            }
            for row in &flows.rows {
                let (dst, src) = match *row {
                    FlowRow::Copy { dst, src } | FlowRow::Load { dst, base: src, .. } => (dst, src),
                    _ => continue,
                };
                if let (Some(dst), Some(src)) = (node(dst), node(src))
                    && dst != self.sink
                    && dst != self.export
                    && self.sets[src].contains(UNKNOWN)
                {
                    sources.entry(dst).or_default().push(src);
                }
            }
        }
        let mut written = HashSet::new();
        while let Some(node) = pending.pop() {
            if written.insert(node) {
                pending.extend(sources.remove(&node).unwrap_or_default());
            }
        }
        let inputs = self
            .calls_by_callee
            .iter()
            .enumerate()
            .filter(|(node, _)| self.sets[*node].contains(UNKNOWN))
            .flat_map(|(_, calls)| calls)
            .filter(|call| written.contains(&call.result))
            .flat_map(|call| call.receiver.iter().chain(&call.arguments).copied())
            .filter(|&node| {
                !self.sets[node].contains(UNKNOWN) && !self.sets[node].multiple_receivers()
            });
        let mut returned = HashSet::new();
        let mut pending = inputs.collect::<Vec<_>>();
        while let Some(node) = pending.pop() {
            for token in self.sets[node].iter().filter(|&t| t > PRIM) {
                if returned.insert(token) {
                    pending.extend(
                        self.member_sources
                            .get(&token)
                            .into_iter()
                            .flatten()
                            .map(|&(_, src)| src)
                            .filter(|&src| {
                                !self.sets[src].contains(UNKNOWN)
                                    && !self.sets[src].multiple_receivers()
                            }),
                    );
                }
            }
        }
        returned
    }

    /// By node: whether an unknown value reaches it that outside code
    /// writing a field of an object it holds does not explain. Every value
    /// follows the edges, so such a value reaches what its node reaches.
    fn plain_unknown_nodes(&self, dynamic: &[Vec<usize>]) -> Vec<bool> {
        let mut plain = vec![false; self.sets.len()];
        let mut work = self.plain_unknown.clone();
        // An unknown receiver may be an array that escaped and came
        // back. Moving its elements is a write by this package, so an
        // indexed read cannot rely on outside code leaving it intact.
        // Check named properties separately against actual call inputs.
        if self.mutates_outside(&self.computed_stores, dynamic)
            || self.mutates_outside(&self.array_mutations, dynamic)
            || self.mutates_outside(&self.array_resizes, dynamic)
        {
            work.extend(
                self.indexed_reads
                    .iter()
                    .filter_map(|&(token, _, dst)| self.outside_writes(token).then_some(dst)),
            );
        }
        // A read from an object the package may have rewritten, or from one
        // that inherits or was copied from such an object, may find what the
        // package wrote there.
        let returned = self.returned_write_targets();
        let mut rewrites = self.named_rewrites.clone();
        self.mark_lost_aliases(&mut rewrites);
        for token in 0..self.tokens.len() {
            if !self.loads_of[token].is_empty()
                && ((self.outside_writes(token as Tok) && returned.contains(&(token as Tok)))
                    || self.reads_rewritten(token as Tok, &rewrites))
            {
                work.extend(&self.loads_of[token]);
            }
        }
        // Array methods and length changes can replace indices, including
        // inherited indices, while leaving named methods untouched.
        let length = self.fields.get("exact:length").copied();
        for lookup in &self.lookups {
            let field = lookup.load.field;
            if (self.numeric[field] || self.internal[field] || Some(field) == length)
                && self.reads_rewritten(lookup.token, &self.rewritten_objects)
            {
                work.push(lookup.load.dst);
            }
        }
        while let Some(node) = work.pop() {
            if !std::mem::replace(&mut plain[node], true) {
                work.extend(&self.successors[node]);
            }
        }
        plain
    }

    /// Marks every object the package may write through an alias the rows
    /// lost: the objects such an alias may be, and what their fields hold, at
    /// any depth, since the write can go through a field (`a.sub.run = f`).
    ///
    /// A field can also come from a prototype or from the source of a copy.
    /// That object is another one, which other objects share. It is not
    /// written itself, so only the objects its fields hold are marked. The
    /// methods found there stay as they are.
    ///
    /// This is for the claims alone. The rows do not show the write, so there
    /// is no value to add to a field, only a field to claim less of.
    fn mark_lost_aliases(&self, rewrites: &mut [bool]) {
        let mut seen = HashSet::new();
        // Each node with whether a link led to the objects it holds, and
        // whether it is a field of such an object.
        let mut pending: Vec<_> = self
            .lost_aliases
            .iter()
            .map(|&node| (node, false, false))
            .collect();
        while let Some((node, linked, shared)) = pending.pop() {
            for token in self.sets[node].iter().filter(|&token| token > PRIM) {
                let method = shared && matches!(self.tokens[token as usize], Token::Function(..));
                if method || !seen.insert((token, linked)) {
                    continue;
                }
                rewrites[token as usize] |= !linked;
                let links = [self.proto, self.copied, self.snapshot]
                    .map(|link| self.slots.get(&(token, link)));
                pending.extend(self.slots_of[token as usize].iter().map(|slot| {
                    let link = links.contains(&Some(slot));
                    (*slot, link, linked && !link)
                }));
            }
        }
    }

    /// Whether the prototype chain of `token` reaches an object twice or runs
    /// past the depth a walk follows.
    fn chain_is_irregular(&self, token: Tok) -> bool {
        let mut seen = BTreeSet::from([token]);
        let mut frontier = vec![token];
        for _ in 0..16 {
            let mut next = Vec::new();
            for token in frontier {
                if let Some(&slot) = self.slots.get(&(token, self.proto)) {
                    for parent in self.sets[slot].iter() {
                        if parent == UNKNOWN || parent == PRIM {
                            continue;
                        }
                        if !seen.insert(parent) {
                            return true;
                        }
                        next.push(parent);
                    }
                }
            }
            if next.is_empty() {
                return false;
            }
            frontier = next;
        }
        true
    }

    /// Whether `token`, or an object it inherits or was copied from, is one
    /// the package may have rewritten. A chain past the depth limit counts.
    fn reads_rewritten(&self, token: Tok, writes: &[bool]) -> bool {
        if writes[token as usize] {
            return true;
        }
        if !self.slots.contains_key(&(token, self.proto))
            && !self.slots.contains_key(&(token, self.copied))
        {
            return false;
        }
        let mut seen = BTreeSet::from([token]);
        let mut frontier = vec![token];
        for _ in 0..16 {
            let mut next = Vec::new();
            for token in frontier {
                if writes[token as usize] {
                    return true;
                }
                for link in [self.proto, self.copied] {
                    if let Some(&slot) = self.slots.get(&(token, link)) {
                        for parent in self.sets[slot].iter() {
                            if parent != UNKNOWN && parent != PRIM && seen.insert(parent) {
                                next.push(parent);
                            }
                        }
                    }
                }
            }
            if next.is_empty() {
                return false;
            }
            frontier = next;
        }
        true
    }

    // A getter with no return node has no value to propagate.
    fn getter_results(&self, slot: usize) -> impl Iterator<Item = usize> + '_ {
        self.sets[slot].iter().filter_map(|v| {
            let Token::Function(file, span) = self.tokens[v as usize] else {
                return None;
            };
            self.index
                .get(&(file as usize, FlowVar::Return(span)))
                .copied()
        })
    }

    // A saved value can reach a call through copies, parameters, returns
    // and heap slots. Revisit these links as the solve discovers aliases.
    // Reading a data property alone should not import every method of
    // every other receiver into the array's element flow.
    fn reaches_callee(&self, value: usize) -> bool {
        let mut pending = vec![value];
        let mut seen = HashSet::new();
        while let Some(node) = pending.pop() {
            if node == self.sink || node == self.export || !seen.insert(node) {
                continue;
            }
            if !self.calls_by_callee[node].is_empty() {
                return true;
            }
            // A data value may flow into several unrelated parameters.
            // Keep identity returns across those ambiguous handoffs.
            let successors = &self.successors[node];
            let parameter = |dst: usize| match self.vars[dst] {
                Some((file, FlowVar::Param(span, _))) => Some((file, FlowVar::Return(span))),
                _ => None,
            };
            let mut parameters = successors.iter().filter_map(|&dst| parameter(dst));
            if parameters.nth(1).is_none() {
                pending.extend(successors);
                continue;
            }
            for &target in successors {
                let Some(returned) = parameter(target) else {
                    pending.push(target);
                    continue;
                };
                // A saved callback can be passed independently to a
                // dispatcher and an unrelated helper. A shared expression
                // result can instead merge arguments of unrelated callees.
                let saved = matches!(self.vars[node], Some((_, FlowVar::Local(_))));
                if saved && !self.calls_by_callee[target].is_empty() {
                    return true;
                }
                for &binding in &self.successors[target] {
                    if saved && !self.calls_by_callee[binding].is_empty() {
                        return true;
                    }
                    if self.vars[binding] == Some(returned) {
                        pending.push(binding);
                    }
                    pending.extend(
                        self.successors[binding]
                            .iter()
                            .copied()
                            .filter(|&dst| self.vars[dst] == Some(returned)),
                    );
                }
            }
        }
        false
    }

    /// Follow the same heap, parameter and return links as the writer
    /// value. A syntactic alias walk alone misses calls through collections
    /// and helpers. An effect opens reads, never establishes a call target.
    fn apply_intrinsic_writes(
        &mut self,
        state: &mut effects::Projections,
        maps: &HashMap<Tok, Vec<usize>>,
    ) -> bool {
        let mut pending = Vec::new();
        let mut applied = Vec::new();
        let mut computed_arrays = Vec::new();
        let mut array_reads = HashSet::new();
        for (file, flows) in self.files.iter().enumerate() {
            for &(var, kind) in &flows.intrinsic_roots {
                let kind = match kind {
                    Intrinsic::DescriptorMap(_)
                    | Intrinsic::DescriptorValue(_)
                    | Intrinsic::ReadProperties { .. }
                    | Intrinsic::Collection
                    | Intrinsic::DescriptorGetter { .. } => continue,
                    Intrinsic::ComputedArray { base, arrays_only } => {
                        let base = self.var(file, base);
                        let dst = self.index[&(file, var)];
                        if self.sets[base]
                            .iter()
                            .any(|token| self.has_array_elements(token))
                            && self.reaches_callee(dst)
                        {
                            array_reads.insert(dst);
                        }
                        computed_arrays.extend(
                            self.sets[base]
                                .iter()
                                // A constructed instance can be an Array subclass
                                // even when there is no literal element marker.
                                .filter(|&token| {
                                    !arrays_only
                                        || self.has_array_elements(token)
                                        || self.slots.contains_key(&(token, self.proto))
                                })
                                .map(|token| (token, dst)),
                        );
                        continue;
                    }
                    Intrinsic::ApplySource(list)
                    | Intrinsic::IndexedSource(list)
                    | Intrinsic::IterationSource(list) => {
                        let list = self.var(file, list);
                        let dst = self.index[&(file, var)];
                        applied.push((list, dst, kind));
                        continue;
                    }
                    Intrinsic::DescriptorSource { target, plural } => Intrinsic::Descriptor {
                        source: self.var(file, target),
                        plural,
                        projected: false,
                    },
                    _ => kind,
                };
                pending.push((self.index[&(file, var)], kind));
            }
        }
        let mut seen = HashSet::new();
        let mut targets = BTreeSet::new();
        let mut array_targets = BTreeSet::new();
        let mut insertions = BTreeSet::new();
        let mut forwarded = Vec::<forward::Invocation<'_>>::new();
        let mut linked_binds = 0;
        let mut wrappers = HashMap::<usize, Vec<(usize, bool, Option<usize>)>>::new();
        let mut rebound = HashSet::new();
        let mut bound_writers = Vec::<(usize, usize, &Call)>::new();
        let mut bound_links = BTreeSet::new();
        let mut bindings = Vec::new();
        let mut reflective_reads = BTreeSet::new();
        let mut descriptor_copies = None;
        let mut accessor_reads = BTreeSet::new();
        let mut installers = BTreeSet::new();
        let mut prototypes = BTreeSet::new();
        let mut families = BTreeMap::<_, BTreeSet<_>>::new();
        self.dynamic_sources(state);
        let dynamic = &state.dynamic;
        let computed_receivers = &state.aliases;
        let group = effects::read_groups(dynamic);
        let mut sent = HashSet::new();
        let reads_before = self.indirect_reads.len();
        let effects_before = self.accessor_effects.len();
        let before_elements = self.edges.len();
        // A direct a[k]() has its own element load to preserve the
        // receiver. It can select the same callbacks as const f = a[k].
        // Keep the other possible receivers of the same call. Any of
        // them can supply a bound callback with a different argument list.
        array_reads.extend(
            self.indexed_reads
                .iter()
                .filter_map(|&(token, field, dst)| {
                    (field == self.callee_elements
                        && (self.has_array_elements(token) || self.collections.contains(&token)))
                    .then_some(dst)
                }),
        );
        computed_arrays.extend(
            self.indexed_reads
                .iter()
                .filter_map(|&(token, field, dst)| {
                    (field == self.callee_elements
                        && (self.is_array(token) || array_reads.contains(&dst)))
                    .then_some((token, dst))
                }),
        );
        if !self.collections.is_empty() {
            // Collection entries never supply an extracted property.
            // Only recover the missing numeric union for holders on
            // which an ordinary indexed property was actually stored.
            let mut collection_reads = HashSet::new();
            for &(token, dst) in &self.indirect_reads {
                if self.collections.contains(&token)
                    && self.stored.contains(&(token, self.numeric_elements))
                    && !self.enumerated.contains(&dst)
                {
                    collection_reads.insert(dst);
                }
            }
            // These reads need not have an array literal at the read
            // site. Recover the elements of alternative array receivers
            // as well as ordinary properties of the collection.
            if !collection_reads.is_empty() {
                let mut elements = Vec::new();
                for &(token, dst) in &self.indirect_reads {
                    if !collection_reads.contains(&dst) {
                        continue;
                    }
                    computed_arrays.push((token, dst));
                    array_reads.insert(dst);
                    if self.has_array_elements(token)
                        && let Some(&slot) = self.slots.get(&(token, self.elements))
                    {
                        elements.push((token, slot, dst));
                    }
                }
                for (token, slot, dst) in elements {
                    self.edge(slot, dst);
                    let (file, value) = self.vars[dst].expect("computed property read");
                    self.descriptions[file].element_sources.insert((
                        value,
                        Capture::Field(self.tokens[token as usize], "$elements"),
                    ));
                }
            }
        }
        self.link_member_reads(computed_arrays, maps, &array_reads);
        for (list, dst, kind) in applied {
            if self.sets[list].multiple_receivers() && self.sets[list].contains(UNKNOWN) {
                continue;
            }
            let iteration = matches!(kind, Intrinsic::IterationSource(_));
            let all_elements = !matches!(kind, Intrinsic::ApplySource(_));
            self.link_list_values(list, dst, all_elements.then_some(maps), iteration);
            if iteration {
                // Yielded values already carry the mutation aliases. An
                // iterable need not enumerate any of its own properties.
                continue;
            }
            for src in self.list_sources(list, computed_receivers) {
                self.accessor_effects.insert((src, dst));
            }
        }
        let new_elements = self.edges.len() != before_elements;
        let mut computed_calls = BTreeMap::<usize, Vec<&Call>>::new();
        let writes = loop {
            let Some((node, kind)) = pending.pop() else {
                if linked_binds == seen.len() {
                    // A nested invocation can itself return a bound method.
                    // Propagate these results before finalizing its effects.
                    let writes = self.forwarded_effects(
                        &seen,
                        computed_receivers,
                        &mut forwarded,
                        &mut pending,
                    );
                    pending.retain(|pair| {
                        pair.0 != self.sink && pair.0 != self.export && !seen.contains(pair)
                    });
                    if pending.is_empty() {
                        break writes;
                    }
                    continue;
                }
                // A bound call can itself forward bind. Wait until both
                // the forwarder and its method have reached the call.
                linked_binds = seen.len();
                let direct = bindings.len();
                for &forward::Invocation {
                    method: forwarder,
                    call,
                    start,
                    receiver,
                    ..
                } in &forwarded
                {
                    if receiver.is_none() && seen.contains(&(forwarder, Intrinsic::Bind)) {
                        for &method in call.candidates(start) {
                            bindings.push((method, call, start + 1));
                        }
                    }
                }
                // A bound call can capture both the receiver and part
                // of a writer's arguments. Each rebind shifts the remaining
                // destinations by the number of newly captured values.
                for &(target, first, call) in &bound_writers {
                    call.bind_writer(target, first, &seen, &mut targets, &mut pending);
                }
                // An indirect bind receives the method as this. It can
                // capture a mutator receiver or part of a writer's prefix.
                // Propagate only the remaining destination positions.
                for &(method, call, start) in &bindings {
                    let (file, index) = call.origin;
                    if start > 0 || self.files[file].calls[index].model.is_some() {
                        // A forwarder supplied the method as bind's receiver.
                        // A lowered model already removed the forwarding prefix.
                        call.link_bound(method, start + 1, Forwarder::Bound, &mut bound_links);
                    }
                    // An indirect bind can capture the missing receiver of
                    // a previously forwarded call, just like method.bind.
                    for &(target, apply, receiver) in wrappers.get(&method).into_iter().flatten() {
                        if !rebound.insert((call.origin, start, target, apply, receiver)) {
                            continue;
                        }
                        if receiver.is_none() {
                            call.bind_forwarder(target, start + 1, apply, &mut pending);
                        } else {
                            pending.push((
                                call.result,
                                Intrinsic::BoundForward {
                                    method: target,
                                    apply,
                                    receiver,
                                },
                            ));
                        }
                        forwarded.push(forward::Invocation {
                            method: target,
                            call,
                            start: start + 1,
                            apply,
                            receiver,
                        });
                        if !apply {
                            let first = start + usize::from(receiver.is_none());
                            if !call.candidates(first).is_empty() {
                                call.bind_writer(target, first, &seen, &mut targets, &mut pending);
                            }
                        }
                    }
                    // Binding bind itself captures the method to bind on
                    // the next call. Process newly discovered bindings
                    // until no new intrinsic reaches a call.
                    if seen.contains(&(method, Intrinsic::Bind)) {
                        for &captured in call.candidates(start) {
                            pending.push((call.result, Intrinsic::BoundBind(captured)));
                        }
                    }
                    // The bind operation may itself have been forwarded.
                    // Preserve whether its target takes a list even when
                    // there was no direct read of the target's bind field.
                    for kind in [Intrinsic::Call, Intrinsic::Apply] {
                        if seen.contains(&(method, kind)) {
                            for &target in call.candidates(start) {
                                let prefix = if kind == Intrinsic::Apply {
                                    Forwarder::Apply
                                } else {
                                    Forwarder::Call
                                };
                                call.link_bound(target, start + 1, prefix, &mut bound_links);
                                if kind == Intrinsic::Call && !call.candidates(start + 1).is_empty()
                                {
                                    call.bind_writer(
                                        target,
                                        start + 1,
                                        &seen,
                                        &mut targets,
                                        &mut pending,
                                    );
                                }
                                call.bind_forwarder(
                                    target,
                                    start + 1,
                                    kind == Intrinsic::Apply,
                                    &mut pending,
                                );
                            }
                        }
                    }
                    if seen.contains(&(method, Intrinsic::ReflectApply)) {
                        // Reflect.apply ignores bind's thisArg. A prefix can
                        // capture the method and receiver separately, even
                        // when the resulting wrapper crosses a heap slot.
                        let first = start + 1;
                        if call.candidates(first).is_empty()
                            || call.spread_from.is_some_and(|at| at <= first)
                        {
                            pending.push((call.result, Intrinsic::ReflectApply));
                        }
                        for &target in call.candidates(first) {
                            call.link_bound(target, first + 1, Forwarder::Apply, &mut bound_links);
                            call.bind_forwarder(target, first + 1, true, &mut pending);
                        }
                    }
                    if seen.contains(&(method, Intrinsic::ArrayMutation)) {
                        for &receiver in call.candidates(start) {
                            array_targets.insert(receiver);
                            // A bound apply supplies the receiver inside
                            // its argument list, which may be stored.
                            if start > 0 {
                                array_targets
                                    .extend(self.list_sources(receiver, computed_receivers));
                            }
                        }
                    }
                    for position in forward::destinations(&seen, method) {
                        if start > 0 {
                            // The same list can supply a writer's target
                            // or explicit receiver in the bound prefix.
                            for &list in call.candidates(start) {
                                targets.extend(self.list_sources(list, computed_receivers));
                            }
                        }
                        call.bind_destination(start, position, &mut targets, &mut pending);
                    }
                }
                bindings.truncate(direct);
                continue;
            };
            if node == self.sink || node == self.export || !seen.insert((node, kind)) {
                continue;
            }
            if let Intrinsic::BoundForward {
                method,
                apply,
                receiver,
            } = kind
            {
                wrappers
                    .entry(node)
                    .or_default()
                    .push((method, apply, receiver));
            }
            if let Intrinsic::ImplicitPrototype(family) = kind {
                families.entry(node).or_default().insert(family);
                prototypes.insert(node);
            } else if kind == Intrinsic::InstancePrototype {
                prototypes.insert(node);
            }
            pending.extend(self.successors[node].iter().map(|&dst| (dst, kind)));
            if let Some(reads) = dynamic.get(node)
                && (reads.len() < 2 || sent.insert((group[node], kind)))
            {
                let projected = match kind {
                    Intrinsic::Descriptor { source, plural, .. } => Intrinsic::Descriptor {
                        source,
                        plural,
                        projected: true,
                    },
                    _ => kind,
                };
                pending.extend(reads.iter().map(|&dst| (dst, projected)));
            }
            if matches!(kind, Intrinsic::Descriptor { .. }) {
                // A descriptor's fields can be read through a shallow copy
                // or an inheriting object. Copy these field effects only:
                // spreading a function does not copy its call behavior.
                let copies = descriptor_copies.get_or_insert_with(|| {
                    let mut copies = HashMap::<usize, Vec<usize>>::new();
                    for (dst, stores) in self.stores_by_base.iter().enumerate() {
                        for store in stores {
                            if [self.snapshot, self.copied, self.proto].contains(&store.field) {
                                copies.entry(store.src).or_default().push(dst);
                            }
                        }
                    }
                    copies
                });
                if let Some(destinations) = copies.get(&node) {
                    pending.extend(destinations.iter().map(|&dst| (dst, kind)));
                }
            }
            for load in &self.loads_by_base[node] {
                let FlowRow::Load { field, .. } = &self.files[load.file].rows[load.row] else {
                    continue;
                };
                // Aliased descriptor readers can bypass the direct platform
                // model. Their results can expose a mutator even when its
                // source is a built-in prototype with no local heap slots.
                let computed = matches!(field.as_ref(), DYNAMIC_VALUE | super::ENUMERATED_VALUE);
                if let Intrinsic::Descriptor {
                    source,
                    plural,
                    projected,
                } = kind
                {
                    if plural {
                        if computed || !self.internal[load.field] {
                            pending.push((
                                load.dst,
                                Intrinsic::Descriptor {
                                    source,
                                    plural: false,
                                    projected,
                                },
                            ));
                        }
                    } else {
                        let accessor = match field.as_ref() {
                            "exact:get" => Some(super::ANY_GETTER),
                            "exact:set" => Some(super::ANY_SETTER),
                            _ => None,
                        };
                        if computed || (projected && accessor.is_some()) {
                            pending.push((load.dst, Intrinsic::ComputedAccessor(source)));
                        } else if let Some(slot) = accessor {
                            accessor_reads.insert((source, load.dst, slot, false));
                        }
                        // A built-in can itself be installed as a getter
                        // or setter. It has no local body to follow when
                        // the descriptor came through a computed read.
                        if computed
                            || field.as_ref() == "exact:value"
                            || (projected && accessor.is_some())
                        {
                            pending.push((load.dst, Intrinsic::ArrayMutation));
                            pending.push((load.dst, Intrinsic::PropertyWrite));
                            // Reflect.set can write to its fourth argument instead.
                            pending.push((load.dst, Intrinsic::Set));
                        }
                    }
                }
                // A stored bound method can escape before invocation.
                // Keep its possible destinations even when the intrinsic
                // is discovered only through a heap load.
                if field.as_ref() == "exact:bind" {
                    for call in &self.calls_by_callee[load.dst] {
                        match kind {
                            Intrinsic::DefineGetter | Intrinsic::DefineSetter => {
                                installers.extend(call.candidates(0));
                            }
                            Intrinsic::ArrayMutation => array_targets.extend(call.candidates(0)),
                            Intrinsic::Bind => {
                                for &method in call.candidates(0) {
                                    pending.push((call.result, Intrinsic::BoundBind(method)));
                                }
                            }
                            Intrinsic::Call | Intrinsic::Apply => {
                                for &method in call.candidates(0) {
                                    let apply = kind == Intrinsic::Apply;
                                    call.bind_forwarder(method, 1, apply, &mut pending);
                                    forwarded.push(forward::Invocation {
                                        method,
                                        call,
                                        start: 1,
                                        apply,
                                        receiver: None,
                                    });
                                }
                            }
                            Intrinsic::ReflectApply | Intrinsic::BoundForward { .. } => {
                                // A second bind can close the receiver or supply
                                // the entire argument list. Account for effects
                                // of the captured prefix even if the resulting
                                // wrapper escapes before it is called.
                                forwarded.push(forward::Invocation {
                                    method: node,
                                    call,
                                    start: 0,
                                    apply: false,
                                    receiver: None,
                                });
                                if let Intrinsic::BoundForward {
                                    method,
                                    apply,
                                    receiver,
                                } = kind
                                {
                                    if !apply {
                                        let first = usize::from(receiver.is_none());
                                        if !call.candidates(first).is_empty() {
                                            bound_writers.push((method, first, call));
                                        }
                                    }
                                    if receiver.is_some() {
                                        pending.push((call.result, kind));
                                    } else {
                                        call.bind_forwarder(method, 1, apply, &mut pending);
                                    }
                                }
                            }
                            Intrinsic::GetPrototype => pending.push((call.result, kind)),
                            Intrinsic::PropertyWrite => targets.extend(call.candidates(1)),
                            Intrinsic::ReflectGet | Intrinsic::BoundGet(_) => {
                                // A stored bound read can outlive the local
                                // binding that supplied the target or this.
                                for &src in call.candidates(1).iter().chain(call.candidates(3)) {
                                    pending.push((call.result, Intrinsic::BoundGet(src)));
                                }
                                pending.push((call.result, kind));
                            }
                            Intrinsic::Set | Intrinsic::SetReceiver(_) => {
                                let position = match kind {
                                    Intrinsic::SetReceiver(position) => position,
                                    _ => {
                                        targets.extend(call.candidates(1));
                                        3
                                    }
                                };
                                call.bind_destination(0, position, &mut targets, &mut pending);
                            }
                            _ => {}
                        }
                    }
                }
                if kind == Intrinsic::Object && field.as_ref() == "exact:assign" {
                    pending.push((load.dst, Intrinsic::Assign));
                }
                if let Some(member) = Intrinsic::member(field, |base| base == kind) {
                    pending.push((load.dst, member));
                }
            }
            for call in &self.calls_by_callee[node] {
                match kind {
                    Intrinsic::DefineGetter | Intrinsic::DefineSetter => {
                        installers.extend(call.receiver);
                    }
                    Intrinsic::ArrayMutation => array_targets.extend(call.receiver),
                    Intrinsic::ArrayInsert(first) => {
                        if let Some(receiver) = call.receiver {
                            let start = first.min(call.spread_from.unwrap_or(first));
                            insertions.extend(
                                call.arguments
                                    .iter()
                                    .skip(start)
                                    .map(|&src| (receiver, src)),
                            );
                        }
                    }
                    Intrinsic::ReflectApply => {
                        for &method in call.candidates(0) {
                            forwarded.push(forward::Invocation {
                                method,
                                call,
                                start: 1,
                                apply: true,
                                receiver: None,
                            });
                        }
                    }
                    Intrinsic::Call | Intrinsic::Apply => {
                        if let Some(method) = call.receiver {
                            forwarded.push(forward::Invocation {
                                method,
                                call,
                                start: 0,
                                apply: kind == Intrinsic::Apply,
                                receiver: None,
                            });
                        }
                    }
                    // bind can itself be invoked through call or Reflect.apply.
                    // Its first argument can become the method of a forwarder.
                    Intrinsic::Bind | Intrinsic::BoundBind(_) => {
                        let method = match kind {
                            Intrinsic::BoundBind(captured) => {
                                call.link_bound(captured, 1, Forwarder::Bound, &mut bound_links);
                                Some(captured)
                            }
                            _ => call.receiver,
                        };
                        if let Some(method) = method {
                            bindings.push((method, call, 0));
                        }
                        for &method in call.candidates(0) {
                            pending.push((
                                call.result,
                                Intrinsic::BoundForward {
                                    method,
                                    apply: false,
                                    receiver: None,
                                },
                            ));
                        }
                    }
                    Intrinsic::BoundForward {
                        method,
                        apply,
                        receiver,
                    } => {
                        forwarded.push(forward::Invocation {
                            method,
                            call,
                            start: 0,
                            apply,
                            receiver,
                        });
                    }
                    Intrinsic::GetDescriptor | Intrinsic::GetDescriptors => {
                        for &source in call.candidates(0) {
                            let descriptor = Intrinsic::Descriptor {
                                source,
                                plural: kind == Intrinsic::GetDescriptors,
                                projected: false,
                            };
                            pending.push((call.result, descriptor));
                        }
                    }
                    Intrinsic::ComputedAccessor(source) => {
                        computed_calls.entry(source).or_default().push(call);
                    }
                    Intrinsic::LookupGetter | Intrinsic::LookupSetter => {
                        if let Some(receiver) = call.receiver {
                            let slot = if kind == Intrinsic::LookupGetter {
                                super::ANY_GETTER
                            } else {
                                super::ANY_SETTER
                            };
                            accessor_reads.insert((receiver, call.result, slot, true));
                        }
                    }
                    Intrinsic::GetPrototype => {
                        pending.push((call.result, Intrinsic::InstancePrototype));
                    }
                    Intrinsic::ReflectGet => {
                        for &src in call.candidates(0).iter().chain(call.candidates(2)) {
                            reflective_reads.insert((src, call.result));
                        }
                    }
                    Intrinsic::BoundGet(src) => {
                        reflective_reads.insert((src, call.result));
                        // The remaining prefix can shift the receiver to
                        // either of the first two argument positions.
                        for &arg in call.candidates(0).iter().chain(call.candidates(1)) {
                            reflective_reads.insert((arg, call.result));
                        }
                    }
                    Intrinsic::SetReceiver(position) => targets.extend(call.candidates(position)),
                    Intrinsic::Set | Intrinsic::PropertyWrite => {
                        // Reflect.set can use an explicit receiver. After
                        // a spread any later argument can fill that slot.
                        let args = &call.arguments;
                        let spread = call.spread_from.unwrap_or(args.len()).min(args.len());
                        if kind == Intrinsic::Set && spread > 3 {
                            targets.insert(args[3]);
                        } else {
                            targets.extend(args.first());
                            if spread == 0 || (kind == Intrinsic::Set && spread <= 3) {
                                targets.extend(&args[spread..]);
                            }
                        }
                    }
                    _ => {}
                }
            }
        };
        targets.extend(writes.properties);
        array_targets.extend(writes.arrays);
        reflective_reads.extend(writes.reads);
        insertions.extend(writes.insertions);
        // The effect relation already tracks projections from a computed
        // value. Forward the invocation's receiver and return there too,
        // without assigning a concrete callee to an unknown property.
        for (source, calls) in computed_calls {
            let receivers = self.sets[source].iter().chain(
                computed_receivers
                    .get(&source)
                    .into_iter()
                    .filter(|aliases| !aliases.values.multiple_receivers())
                    .flat_map(|aliases| aliases.values.iter()),
            );
            for (file, span) in self.accessor_functions(receivers) {
                let ret = self.index.get(&(file, FlowVar::Return(span)));
                let this = self.index.get(&(file, FlowVar::This(span)));
                let param = self.index.get(&(file, FlowVar::Param(span, 0)));
                for call in &calls {
                    if let Some(&ret) = ret {
                        self.accessor_effects.insert((ret, call.result));
                    }
                    if let (Some(receiver), Some(&this)) = (call.receiver, this) {
                        self.accessor_effects.insert((receiver, this));
                    }
                    if let Some(&param) = param {
                        self.accessor_effects
                            .extend(call.candidates(0).iter().map(|&arg| (arg, param)));
                    }
                }
            }
        }
        // An indirect Reflect.get loses its key. A getter can return
        // either a field value or the receiver itself. Keep both effects
        // without merging every field into the value of the call.
        for (src, dst) in reflective_reads {
            for token in self.sets[src].iter() {
                if token != UNKNOWN && token != PRIM {
                    self.indirect_reads.insert((token, dst));
                }
            }
            if self.computed_writes(dst, &targets, dynamic).is_none() {
                targets.insert(src);
            }
        }
        // A new insertion can carry an intrinsic or an import name even
        // when its unknown token was already present in the element slot.
        let before = self.edges.len();
        for (source, dst, slot, inherited) in accessor_reads {
            if let Some(&field) = self.fields.get(slot) {
                // A computed object may have only mutation aliases. Reuse
                // those receivers without adding them to ordinary reads.
                let mut receivers = self.sets[source].iter().collect::<Vec<_>>();
                if let Some(aliases) = computed_receivers.get(&source) {
                    receivers.extend(aliases.values.iter());
                }
                self.link_extracted_accessors(receivers, dst, field, inherited);
            }
        }
        self.link_consumer_writes(computed_receivers, &mut array_targets);
        let implicit = prototypes
            .iter()
            .copied()
            .filter(|&node| {
                families.contains_key(&node)
                    || installers.contains(&node)
                    || writes.accessors.contains(&node)
            })
            .collect::<BTreeSet<_>>();
        self.link_setter_writes(&implicit, dynamic, computed_receivers);
        for (receiver, src) in insertions {
            let tokens = self.sets[receiver].iter().collect::<Vec<_>>();
            for token in tokens {
                if token != UNKNOWN && token != PRIM {
                    self.inserted.insert(token);
                    // Borrowed insertions create enumerable properties.
                    // Preserve the argument alongside explicit numeric
                    // stores for dynamic reads and shallow copies.
                    if self.vars[src].is_some() && !self.has_array_elements(token) {
                        let members = self.member_sources.entry(token).or_default();
                        if !members.contains(&(self.numeric_elements, src)) {
                            members.push((self.numeric_elements, src));
                        }
                    }
                    if let Some((file, var)) = self.vars[src]
                        && file != usize::MAX
                    {
                        let field = if self.collections.contains(&token) {
                            super::NUMERIC_ELEMENTS
                        } else {
                            "$elements"
                        };
                        self.descriptions[file].insertions.insert((
                            self.tokens[token as usize],
                            field,
                            var,
                        ));
                    }
                    self.store(
                        Store {
                            src,
                            possible: false,
                            field: self.numeric_elements,
                        },
                        token,
                    );
                }
            }
        }
        // A possible mutation of a computed value invalidates the
        // source objects. Joining their values into the result instead
        // would also propagate them to unrelated calls and heap slots.
        self.computed_stores.extend(&targets);
        self.array_mutations.extend(&array_targets);
        // Forwarding a property writer can install a descriptor. An
        // array method only moves indices and cannot install an accessor.
        let mut intercepts = BTreeSet::new();
        let (aliases, fields, indexed_aliases) = self.computed_mutations(dynamic, &targets);
        array_targets.extend(indexed_aliases);
        // A named store through an alias can change that field without
        // replacing every method of every possible receiver.
        let open = self.var(0, FlowVar::Open);
        self.open_builtin_overrides(open);
        let mut inherited = BTreeMap::<_, BTreeSet<_>>::new();
        self.iterator_replaced |= prototypes
            .iter()
            .any(|node| installers.contains(node) || writes.accessors.contains(node));
        self.link_iteration(&prototypes, &seen, open);
        for node in prototypes {
            let installed = installers.contains(&node) || writes.accessors.contains(&node);
            // Assigning an ordinary data property, even with an unknown
            // key, cannot install an accessor on unrelated objects.

            // A prototype obtained from an arbitrary instance is not
            // necessarily a prototype shared by all object literals.
            if !implicit.contains(&node) {
                continue;
            }
            let sources = families.entry(node).or_default();
            if seen.contains(&(node, Intrinsic::InstancePrototype)) || sources.is_empty() {
                sources.insert(PrototypeFamily::Any);
            }
            if installed || targets.contains(&node) {
                intercepts.extend(sources.iter().copied());
            }
            for store in &self.stores_by_base[node] {
                if self.getter[store.field] {
                    intercepts.extend(sources.iter().copied());
                } else if (self.internal[store.field] || store.field == self.proto)
                    && store.field != self.keyed
                    && store.field != self.descriptor_entries
                {
                    continue;
                }
                for &family in sources.iter() {
                    inherited
                        .entry(family)
                        .or_default()
                        .insert((store.field, store.src));
                }
            }
        }
        if !intercepts.is_empty() {
            self.open_inherited_assignments(open, &intercepts);
        }
        for (family, properties) in inherited {
            self.link_implicit_properties(family, properties);
        }
        for slot in fields {
            self.edge(open, slot);
        }
        targets.extend(aliases);
        let all_writes = targets;
        let mut targets = array_targets;
        targets.extend(&all_writes);
        self.link_getter_writes(&targets);
        self.link_descriptor_entries();
        self.link_snapshot_writes(&targets, &seen);
        // Package names travel separately from points-to tokens. A new
        // wrapper can propagate a label without enqueuing a token.
        let mut new_bound_link = false;
        for (target, wrapper, prefix) in bound_links {
            new_bound_link |= self
                .bound_links
                .entry(target)
                .or_default()
                .insert((wrapper, prefix));
        }
        let changed = new_elements
            || (new_bound_link && !self.boundary.is_empty())
            || self.edges.len() != before
            || self.indirect_reads.len() != reads_before
            || self.accessor_effects.len() != effects_before;
        for node in targets {
            self.edge(node, self.sink);
            let tokens = self.sets[node].iter().collect::<Vec<_>>();
            for token in tokens {
                self.store(
                    Store {
                        src: node,
                        possible: false,
                        field: if all_writes.contains(&node) {
                            self.rewritten
                        } else {
                            self.rewritten_indices
                        },
                    },
                    token,
                );
            }
        }
        changed
    }

    fn reordered_indices(&self, token: Tok) -> bool {
        self.rewritten_objects[token as usize]
            && self
                .array_mutations
                .iter()
                .any(|&node| self.sets[node].contains(token))
    }

    /// Notes the objects of `node`, whose elements an array method may move.
    fn note_moved(&self, node: usize, moved: &mut [bool]) {
        #[cfg(test)]
        work::count("sets searched for moved elements", 1);
        for token in self.sets[node].iter() {
            moved[token as usize] = true;
        }
    }

    fn is_array(&self, token: Tok) -> bool {
        self.stored.contains(&(token, self.array_marker))
    }

    fn has_builtin(&self, token: Tok, field: usize) -> bool {
        match self.builtin[field] {
            Builtin::Object => true,
            Builtin::Function => matches!(self.tokens[token as usize], Token::Function(..)),
            Builtin::Array => self.is_array(token),
            Builtin::Unnamed | Builtin::Other => false,
        }
    }

    // A possible store through any alias can leave an implicit member
    // visible. Definite own properties on literals do not open the slot.
    fn open_builtin_overrides(&mut self, open: usize) {
        let slots = self
            .open_fields
            .iter()
            .filter(|&&(token, field)| self.has_builtin(token, field))
            .filter_map(|key| self.slots.get(key).copied())
            .collect::<BTreeSet<_>>();
        for slot in slots {
            self.edge(open, slot);
        }
    }

    // An accessor on a built-in prototype can intercept even the
    // first assignment to a fresh object. The implicit prototype has no
    // local allocation. Open assignments only on receivers that can
    // inherit the accessor. Literal properties are defined directly.
    fn open_inherited_assignments(&mut self, open: usize, families: &BTreeSet<PrototypeFamily>) {
        let mut slots = BTreeSet::new();
        for (base, stores) in self.stores_by_base.iter().enumerate() {
            let temporary = matches!(self.vars[base], Some((_, FlowVar::Temp(_))));
            for store in stores {
                if self.internal[store.field] || (temporary && !store.possible) {
                    continue;
                }
                for token in self.sets[base].iter() {
                    if let Some(&slot) = self.slots.get(&(token, store.field))
                        && families
                            .iter()
                            .any(|&family| self.inherits_builtin(token, family))
                    {
                        slots.insert(slot);
                    }
                }
            }
        }
        for slot in slots {
            self.edge(open, slot);
        }
    }

    /// An implicit prototype has no allocation token connecting it to its
    /// descendants. Group all possible receivers and results by property
    /// key. Only mutation effects flow across these links. Adding every
    /// receiver to a computed getter's ordinary this binding would also
    /// connect unrelated calls inside its body.
    fn link_implicit_properties(
        &mut self,
        family: PrototypeFamily,
        properties: BTreeSet<(usize, usize)>,
    ) {
        if properties.is_empty() {
            return;
        }
        let keys = self
            .accessors
            .iter()
            .map(|(&field, &getter)| (getter, field))
            .collect::<HashMap<_, _>>();
        let mut groups = BTreeMap::<usize, BTreeSet<usize>>::new();
        for (field, src) in properties {
            let key = if self.getter[field] {
                // A named getter with no literal read can still be
                // reached through a computed property.
                keys.get(&field).copied().unwrap_or(field)
            } else {
                field
            };
            let key = if key == self.descriptor_entries {
                self.keyed
            } else {
                key
            };
            self.link_implicit_result((family, key), src, self.getter[field]);
            let getters = groups.entry(key).or_default();
            if self.getter[field] {
                getters.insert(src);
            }
        }
        for index in 0..self.lookups.len() {
            let Lookup { load, token, .. } = self.lookups[index];
            if !self.inherits_builtin(token, family) {
                continue;
            }
            if self.getter[load.field] {
                // Reflect.get can supply its own receiver.
                for field in [Some(self.keyed), keys.get(&load.field).copied()]
                    .into_iter()
                    .flatten()
                {
                    if let Some(getters) = groups.get(&field) {
                        for &getter in getters {
                            self.edge(getter, load.dst);
                        }
                    }
                }
            } else if !self.internal[load.field] && load.field != self.proto {
                for key in [self.keyed, load.field] {
                    // A data property on a built-in prototype cannot
                    // replace an existing own method. Only an accessor
                    // can intercept the assignment itself.
                    if groups.get(&key).is_some_and(BTreeSet::is_empty)
                        && self.stored.contains(&(token, load.field))
                    {
                        continue;
                    }
                    if let Some(&(receivers, result)) = self.implicit_properties.get(&(family, key))
                    {
                        self.add(receivers, token);
                        self.accessor_effects.insert((result, load.dst));
                    }
                }
            }
        }
        let reads = self
            .indirect_reads
            .iter()
            .copied()
            .filter(|&(token, dst)| {
                !self.enumerated.contains(&dst) && self.inherits_builtin(token, family)
            })
            .collect::<Vec<_>>();
        for key in groups.keys() {
            let (receivers, result) = self.implicit_properties[&(family, *key)];
            for &(token, dst) in &reads {
                self.add(receivers, token);
                self.accessor_effects.insert((result, dst));
            }
        }
    }

    // An explicit prototype can connect a plain object to a built-in
    // prototype. With no such link, arrays and functions have separate
    // prototype chains below Object.prototype.
    fn inherits_builtin(&self, token: Tok, family: PrototypeFamily) -> bool {
        match family {
            PrototypeFamily::Any => true,
            PrototypeFamily::Array => {
                self.is_array(token) || self.slots.contains_key(&(token, self.proto))
            }
            PrototypeFamily::Function => {
                matches!(self.tokens[token as usize], Token::Function(..))
                    || self.slots.contains_key(&(token, self.proto))
            }
        }
    }

    fn link_implicit_result(&mut self, key: (PrototypeFamily, usize), src: usize, getter: bool) {
        let (receivers, result) = match self.implicit_properties.get(&key) {
            Some(&nodes) => nodes,
            None => {
                let nodes = (self.node(None), self.node(None));
                self.implicit_properties.insert(key, nodes);
                nodes
            }
        };
        if !getter {
            self.accessor_effects.insert((src, result));
            return;
        }
        for token in self.sets[src].iter() {
            if let Token::Function(file, span) = self.tokens[token as usize] {
                if let Some(&this) = self.index.get(&(file as usize, FlowVar::This(span))) {
                    self.accessor_effects.insert((receivers, this));
                }
                if let Some(&ret) = self.index.get(&(file as usize, FlowVar::Return(span))) {
                    self.accessor_effects.insert((ret, result));
                }
            }
        }
    }

    fn accessor_functions(
        &self,
        receivers: impl Iterator<Item = Tok>,
    ) -> BTreeSet<(usize, FlowSpan)> {
        let mut functions = BTreeSet::new();
        for token in receivers {
            for key in [super::ANY_GETTER, super::ANY_SETTER] {
                if let Some(&field) = self.fields.get(key)
                    && let Some(&slot) = self.slots.get(&(token, field))
                {
                    for value in self.sets[slot].iter() {
                        if let Token::Function(file, span) = self.tokens[value as usize] {
                            functions.insert((file as usize, span));
                        }
                    }
                }
            }
        }
        functions
    }

    /// Reading a descriptor returns the accessor itself. Only a later
    /// invocation produces the getter's result. The key can be lost when
    /// descriptors are copied or enumerated, so each candidate stays open.
    /// Legacy accessor lookups can also find a prototype's accessor.
    fn link_extracted_accessors(
        &mut self,
        mut pending: Vec<Tok>,
        dst: usize,
        field: usize,
        inherited: bool,
    ) {
        let mut seen = HashSet::new();
        while let Some(token) = pending.pop() {
            if token <= PRIM || !seen.insert(token) {
                continue;
            }
            if let Some(&slot) = self.slots.get(&(token, field)) {
                let open = self.var(0, FlowVar::Open);
                self.edge(open, dst);
                self.edge(slot, dst);
            }
            if inherited && let Some(&parents) = self.slots.get(&(token, self.proto)) {
                pending.extend(self.sets[parents].iter());
            }
        }
    }

    /// An inherited getter runs on the object being read, not the
    /// prototype defining the getter. This also applies to computed reads
    /// where only the mutation effects of the result are tracked. A copy
    /// reads the getter on the source, so only follow prototype links.
    fn link_getter_receivers(&mut self) {
        if self.getter_slots.is_empty() && self.private_getter_slots.is_empty() {
            return;
        }
        let mut pending = Vec::new();
        for (&owner, slots) in self
            .getter_slots
            .iter()
            .chain(self.private_getter_slots.iter())
        {
            for &slot in slots {
                for token in self.sets[slot].iter() {
                    if let Token::Function(file, span) = self.tokens[token as usize]
                        && let Some(&this) = self.index.get(&(file as usize, FlowVar::This(span)))
                    {
                        pending.push((owner, this));
                    }
                }
            }
        }
        let mut seen = HashSet::new();
        while let Some((receiver, this)) = pending.pop() {
            if seen.insert((receiver, this)) {
                self.add(this, receiver);
                if let Some(derived) = self.prototype_children.get(&receiver) {
                    pending.extend(derived.iter().map(|&child| (child, this)));
                }
            }
        }
    }

    /// An accessor can return a mutable object. The getter call is already
    /// recorded separately, but its result must also reach writes through
    /// the property, even if the getter was inherited.
    fn link_getter_writes(&mut self, targets: &BTreeSet<usize>) {
        if self.accessors.is_empty() {
            return;
        }
        let mut checked = HashSet::new();
        for index in 0..self.lookups.len() {
            let load = self.lookups[index].load;
            if load.file == OUTSIDE_FIELD
                || !self.accessors.contains_key(&load.field)
                || !checked.insert((load.file, load.row))
                || (self.calls_by_callee[load.dst].is_empty()
                    && !self.descriptor_inputs.contains(&load.dst)
                    && !self.reaches_write(load.dst, targets))
            {
                continue;
            }
            let FlowRow::Load { base, .. } = self.files[load.file].rows[load.row] else {
                continue;
            };
            let invoked = !self.calls_by_callee[load.dst].is_empty()
                || self.descriptor_inputs.contains(&load.dst);
            if !invoked && self.local_holder(load).is_none() {
                continue;
            }
            for getter in self.getters_read(load.file, load.row, base) {
                if let Token::Function(file, span) = getter {
                    let result = self.var(file as usize, FlowVar::Return(span));
                    if invoked {
                        self.edge(result, load.dst);
                    } else {
                        self.accessor_effects.insert((result, load.dst));
                    }
                }
            }
        }
    }

    /// A descriptor map contributes its own values, including entries
    /// copied by spread, rest or Object.assign. The destination consumes
    /// these through the unknown-key descriptor path, never as proof of
    /// which property is defined.
    fn link_descriptor_entries(&mut self) {
        let mut seen = HashSet::new();
        let mut pending = self.descriptor_maps.clone();
        let mut slots = Vec::new();
        while let Some((map, dst)) = pending.pop() {
            if !seen.insert((map, dst)) {
                continue;
            }
            self.effect_slots(map, self.dynamic_value, &mut slots);
            for slot in slots.drain(..) {
                self.edge(slot, dst);
            }
            for link in [self.snapshot, self.copied] {
                if let Some(&slot) = self.slots.get(&(map, link)) {
                    pending.extend(
                        self.sets[slot]
                            .iter()
                            .filter(|&t| t > PRIM)
                            .map(|t| (t, dst)),
                    );
                }
            }
        }
    }

    /// One field of an opaque spread can carry a nested object that a
    /// later operation mutates. Resolve that field only when its value
    /// reaches a write, including through parameters, returns and aliases.
    /// Following every field would connect otherwise unrelated snapshots.
    fn link_snapshot_writes(
        &mut self,
        targets: &BTreeSet<usize>,
        effects: &HashSet<(usize, Intrinsic)>,
    ) {
        if self.snapshot_objects.is_empty() {
            return;
        }
        let writers: HashSet<_> = effects.iter().map(|&(node, _)| node).collect();
        // A load can read many copies of the same source. Group the
        // receivers so each (source, field, destination) is tested once,
        // even when several paths through spreads reach that source.
        let mut groups = Vec::<(Load, Vec<Tok>)>::new();
        let mut by_read = HashMap::new();
        for &Lookup { load, token, .. } in &self.lookups {
            if self.snapshot_objects[token as usize] && !self.internal[load.field] {
                let group = *by_read.entry((load.field, load.dst)).or_insert_with(|| {
                    groups.push((load, Vec::new()));
                    groups.len() - 1
                });
                groups[group].1.push(token);
            }
        }
        let mut demanded = HashMap::new();
        let mut sources = HashMap::new();
        let mut visited = vec![usize::MAX; self.tokens.len()];
        let mut results = Vec::new();
        for (group, (load, receivers)) in groups.into_iter().enumerate() {
            // A read shared by several snapshots can expose a mutation
            // without making their fields interchangeable in ordinary calls.
            let shared = receivers.len() > 1;
            if shared && self.local_holder(load).is_none() {
                continue;
            }
            // Each receiver's own slot was already linked by load().
            for &receiver in &receivers {
                visited[receiver as usize] = group;
            }
            for receiver in receivers {
                // Object rest and spread copy own data fields. A prototype
                // method or an inherited getter is not one of those fields.
                let holders = sources
                    .entry(receiver)
                    .or_insert_with(|| self.snapshot_sources(receiver));
                for &source in holders.iter() {
                    if visited[source as usize] == group {
                        continue;
                    }
                    visited[source as usize] = group;
                    // A shallow copy reads an enumerable own getter once
                    // and stores its result, not the accessor itself.
                    if let Some(&getter) = self.accessors.get(&load.field)
                        && let Some(&slot) = self.slots.get(&(source, getter))
                    {
                        results.extend(self.getter_results(slot));
                        for result in results.drain(..) {
                            self.edge(result, load.dst);
                        }
                    }
                    if let Some(&slot) = self.slots.get(&(source, load.field))
                        && !self.edges.contains(&(slot, load.dst))
                        && (writers.contains(&slot)
                            || *demanded
                                .entry(load.dst)
                                .or_insert_with(|| self.reaches_write(load.dst, targets)))
                    {
                        if shared {
                            self.accessor_effects.insert((slot, load.dst));
                        } else {
                            self.edge(slot, load.dst);
                        }
                    }
                }
            }
        }
    }

    fn snapshot_sources(&self, token: Tok) -> BTreeSet<Tok> {
        let mut seen = BTreeSet::from([token]);
        let mut pending = vec![token];
        while let Some(copy) = pending.pop() {
            if let Some(&slot) = self.slots.get(&(copy, self.snapshot)) {
                for source in self.sets[slot].iter() {
                    if source != UNKNOWN && source != PRIM && seen.insert(source) {
                        pending.push(source);
                    }
                }
            }
        }
        seen.remove(&token);
        seen
    }

    /// Follow a computed value through local copies and arguments.
    /// A named assignment affects only that key. A mutating method can
    /// replace arbitrary fields, represented here by None.
    fn computed_writes(
        &self,
        dst: usize,
        targets: &BTreeSet<usize>,
        dynamic: &[Vec<usize>],
    ) -> Option<BTreeSet<usize>> {
        let mut pending = vec![dst];
        let mut seen = HashSet::new();
        let mut keys = BTreeSet::new();
        while let Some(node) = pending.pop() {
            if node == self.sink || node == self.export || !seen.insert(node) {
                continue;
            }
            if targets.contains(&node) {
                return None;
            }
            if self.array_mutations.contains(&node) || self.array_resizes.contains(&node) {
                keys.insert(self.rewritten_indices);
            }
            for store in &self.stores_by_base[node] {
                // A computed assignment or length change can replace
                // any slot even without a named, possible store.
                if store.field == self.rewritten {
                    return None;
                }
                if store.possible {
                    keys.insert(store.field);
                    if self.numeric[store.field] {
                        keys.insert(self.elements);
                    }
                }
            }
            // The value can pass through an object field or array entry.
            // A shallow copy is a different object, so only the projection walk
            // follows the extra links to copies.
            pending.extend(&self.successors[node]);
            pending.extend(dynamic.get(node).into_iter().flatten());
        }
        Some(keys)
    }

    fn reaches_write(&self, dst: usize, targets: &BTreeSet<usize>) -> bool {
        let mut pending = vec![dst];
        let mut seen = HashSet::default();
        while let Some(node) = pending.pop() {
            if node == self.sink || node == self.export || !seen.insert(node) {
                continue;
            }
            // The field may itself hold a container of methods. The
            // callee inside it can acquire a writer tag only after we
            // pass the container to the load.
            if targets.contains(&node)
                || !self.stores_by_base[node].is_empty()
                || (node != dst && !self.calls_by_callee[node].is_empty())
            {
                return true;
            }
            pending.extend(&self.successors[node]);
            pending.extend(self.loads_by_base[node].iter().map(|load| load.dst));
        }
        false
    }

    /// Inserted values have no fixed position, but a shallow copy can
    /// still expose their aliases through any numeric property.
    fn link_copied_insertions(&mut self, root: Tok, dst: usize) {
        let mut pending = vec![root];
        let mut seen = HashSet::new();
        while let Some(token) = pending.pop() {
            if token <= PRIM || !seen.insert(token) {
                continue;
            }
            if token != root && self.inserted.contains(&token) {
                self.link_numeric_elements(token, dst, true);
            }
            for link in [self.snapshot, self.copied] {
                if let Some(&slot) = self.slots.get(&(token, link)) {
                    pending.extend(self.sets[slot].iter());
                }
            }
        }
    }

    /// An insertion may supply an object, an imported callback or a
    /// property writer. Resolve the whole value through the normal heap
    /// links after stores through aliases have reached the receiver.
    /// The union cannot establish which element occupies this position.
    fn link_indexed_reads(&mut self, maps: &HashMap<Tok, Vec<usize>>) {
        if self.indexed_reads.is_empty() {
            return;
        }
        let unpositioned = self
            .unpositioned
            .iter()
            .flat_map(|&node| self.sets[node].iter())
            .collect::<HashSet<_>>();
        let computed_receivers = self
            .indexed_reads
            .iter()
            .filter_map(|&(token, field, _)| (field == self.callee_elements).then_some(token))
            .collect::<HashSet<_>>();
        let mut moved = vec![false; self.tokens.len()];
        for &node in &self.array_mutations {
            self.note_moved(node, &mut moved);
        }
        let mut noted = (self.growth, None);
        for index in 0..self.indexed_reads.len() {
            let (token, field, dst) = self.indexed_reads[index];
            // The read before may have given such a method another receiver.
            let before = std::mem::replace(&mut noted, (self.growth, Some(dst)));
            if let (growth, Some(linked)) = before
                && growth != self.growth
                && self.array_mutations.contains(&linked)
            {
                self.note_moved(linked, &mut moved);
            }
            #[cfg(test)]
            if work::afresh() {
                moved.fill(false);
                for &node in &self.array_mutations {
                    self.note_moved(node, &mut moved);
                }
            }
            if self.numeric[field]
                && let Some(entries) = maps.get(&token)
            {
                self.link_element_sources(dst, entries.clone(), Vec::new(), Some(field));
            }
            if self.numeric[field]
                && !self.inserted.is_empty()
                && (self.slots.contains_key(&(token, self.snapshot))
                    || self.slots.contains_key(&(token, self.copied)))
            {
                self.link_copied_insertions(token, dst);
            }
            // An append preserves occupied array indices. An array-like
            // object can already have an index at or beyond its length.
            let array = self.has_array_elements(token);
            let collection = self.collections.contains(&token);
            let inserted = self.inserted.contains(&token);
            let reordered = !array
                && self.numeric[field]
                && self.rewritten_objects[token as usize]
                && moved[token as usize];
            // A write to a[1] cannot supply a[0] just because both
            // assignments happened after the literal was allocated.
            // If all positions are known, a missing position is a hole,
            // not a reason to consider every other element.
            let positioned =
                array && self.numeric[field] && !inserted && !unpositioned.contains(&token);
            if (collection && !inserted && !reordered)
                || ((positioned || self.initial_indices.contains(&(token, field)))
                    && !self.rewritten_objects[token as usize]
                    && !computed_receivers.contains(&token)
                    && (!inserted || array))
            {
                continue;
            }
            self.link_numeric_elements(token, dst, array || inserted || reordered);
        }
    }

    fn link_numeric_elements(&mut self, token: Tok, dst: usize, capture: bool) {
        let (slot, key) = if self.collections.contains(&token) {
            (self.numeric_elements, super::NUMERIC_ELEMENTS)
        } else {
            (self.elements, "$elements")
        };
        if let Some(&elements) = self.slots.get(&(token, slot)) {
            let open = self.var(0, FlowVar::Open);
            self.edge(open, dst);
            self.edge(elements, dst);
            if capture && let Some((file, value)) = self.vars[dst] {
                self.descriptions[file]
                    .element_sources
                    .insert((value, Capture::Field(self.tokens[token as usize], key)));
            }
        }
    }

    fn bound_calls(&mut self) {
        let paths = self.bound_paths();
        for (file, index, label, id) in &paths.callbacks {
            self.descriptions[*file]
                .callbacks
                .entry(*index)
                .or_default()
                .insert((label.clone(), self.tokens[*id as usize]));
        }
        let bound = paths
            .bound
            .iter()
            .flat_map(|(&origin, sources)| sources.iter().map(move |&(id, _)| (origin, id, true)));
        let direct = paths.direct.iter().map(|&(origin, id)| (origin, id, false));
        for ((file, index), id, bound) in bound.chain(direct) {
            let token = self.tokens[id as usize];
            let description = &mut self.descriptions[file];
            if self.files[file].calls[index].model.is_some() {
                if bound {
                    description
                        .model_targets
                        .entry(index)
                        .or_default()
                        .insert(token);
                }
                continue;
            }
            let reached = description
                .bound_targets
                .entry(index)
                .or_default()
                .entry(token)
                .or_default();
            reached.bound |= bound;
            reached.direct |= !bound;
        }
        for &(file, index) in paths.bound.keys() {
            if let Some(inputs) = self.bound_inputs((file, index), &paths) {
                self.descriptions[file].bound_inputs.insert(index, inputs);
            }
        }
        self.spread_inputs();
        // Copies of a closure share one source site. A separate copy
        // can call the same target without going through a wrapper.
        for (file, description) in self.descriptions.iter_mut().enumerate() {
            for (&index, targets) in &description.bound_targets {
                let site = self.files[file].calls[index].site;
                for (&token, paths) in targets {
                    if paths.direct {
                        description.direct_targets.insert((site, token));
                    }
                }
            }
        }
    }

    fn settle_and_bound_calls(&mut self) -> effects::Projections {
        self.accessors = self
            .fields
            .iter()
            .filter_map(|(name, &accessor)| {
                Some((
                    *self.fields.get(name.strip_prefix(super::GETTER_PREFIX)?)?,
                    accessor,
                ))
            })
            .collect();
        // Both argument lists and iterable consumers can obtain their
        // indexed inputs from a descriptor map, including through aliases.
        let mut descriptors = Vec::new();
        let mut single = Vec::new();
        let mut serializers = Vec::new();
        let mut getters = Vec::new();
        for (file, flows) in self.files.iter().enumerate() {
            for &(var, kind) in &flows.intrinsic_roots {
                if let Intrinsic::DescriptorMap(map) = kind {
                    descriptors.push((self.var(file, var), self.var(file, map)));
                } else if let Intrinsic::DescriptorValue(descriptor) = kind {
                    single.push((self.var(file, var), self.var(file, descriptor)));
                } else if let Intrinsic::ReadProperties { method } = kind {
                    let node = self.var(file, var);
                    self.serialized.push(node);
                    serializers.push((node, self.var(file, method)));
                } else if let Intrinsic::DescriptorGetter { target, getter } = kind {
                    let invoked = self.var(file, var);
                    self.descriptor_inputs.insert(invoked);
                    getters.push((self.var(file, target), self.var(file, getter), invoked));
                }
            }
        }
        let maps_of = |solve: &Self, descriptors: &[(usize, usize)]| {
            let mut maps = HashMap::<Tok, Vec<usize>>::new();
            for &(target, map) in descriptors {
                for token in solve.sets[target].iter().filter(|&t| t > PRIM) {
                    maps.entry(token).or_default().push(map);
                }
            }
            maps
        };
        let mut projections = effects::Projections::default();
        loop {
            // Imported names share an unknown token. A new link can
            // propagate a name even if it did not enqueue an ordinary token.
            let maps = maps_of(self, &descriptors);
            for &(dst, descriptor) in &single {
                self.link_descriptor_value(dst, descriptor);
            }
            self.link_indexed_reads(&maps);
            self.link_getter_receivers();
            self.link_descriptor_getters(&getters);
            for &(object, method) in &serializers {
                self.link_serializer(object, method);
            }
            let new_link = self.package_calls(&maps);
            let new_insertion = self.apply_intrinsic_writes(&mut projections, &maps);
            if self.queue.is_empty() && !new_link && !new_insertion && !self.chains_changed {
                break;
            }
            self.run();
        }
        // The last pass left these links unchanged, so they still describe
        // every descriptor map.
        self.link_tables(&maps_of(self, &descriptors));
        self.bound_calls();
        projections
    }

    fn finalize_descriptions(&mut self, projections: effects::Projections) -> Vec<Described> {
        self.describe_receivers();
        let plain = self.plain_unknown_nodes(&projections.dynamic);
        drop(projections);
        if !self.collections.is_empty() {
            for (file, flows) in self.files.iter().enumerate() {
                for row in &flows.rows {
                    if let FlowRow::Store { base, field, .. } | FlowRow::Load { base, field, .. } =
                        row
                        && field.as_ref() == super::NUMERIC_ELEMENTS
                    {
                        let node = self.index[&(Self::var_file(file, *base), *base)];
                        if self.sets[node]
                            .iter()
                            .any(|id| self.collections.contains(&id))
                        {
                            self.descriptions[file]
                                .numeric_targets
                                .entry(*base)
                                .or_insert_with(|| {
                                    self.sets[node]
                                        .iter()
                                        .filter(|id| *id > PRIM)
                                        .map(|id| {
                                            (
                                                self.tokens[id as usize],
                                                self.collections.contains(&id),
                                            )
                                        })
                                        .collect()
                                });
                        }
                    }
                }
            }
        }
        // Moving elements invalidates their positions, not the set of
        // candidates of a computed call. Check the contents of each array
        // independently, including stores through an unknown key.
        for file in 0..self.descriptions.len() {
            let reads = std::mem::take(&mut self.descriptions[file].element_reads);
            self.descriptions[file].element_reads = reads
                .into_iter()
                .filter(|&(_, token)| {
                    let token = self.tok(token);
                    !self.collections.contains(&token) && self.slots
                        .get(&(token, self.elements))
                        .is_some_and(|&slot| !self.sets[slot].contains(UNKNOWN))
                        // A computed write can add a candidate without
                        // replacing every existing element of the array.
                        && (self.is_array(token) || !self.stored.contains(&(token, self.keyed)))
                })
                .collect();
        }
        for (file, flows) in self.files.iter().enumerate() {
            if !flows.lowered {
                continue;
            }
            let mut sites = BTreeMap::<FlowSpan, Option<u8>>::new();
            let modeled = flows
                .calls
                .iter()
                .enumerate()
                .filter(|(index, call)| {
                    call.model.is_some()
                        || self.descriptions[file].bound_targets.contains_key(index)
                })
                .map(|(_, call)| call.site)
                .collect::<HashSet<_>>();
            // An outside instance or a named package value can hold local
            // functions alongside the unknown value. Keep those candidates
            // without closing the site.
            let mut open = BTreeMap::<usize, BTreeSet<Token>>::new();
            let mut unnamed = BTreeSet::<FlowSpan>::new();
            let mut empty = BTreeSet::<FlowSpan>::new();
            let mut loads_by_dst = HashMap::<FlowVar, Vec<(usize, FlowVar)>>::new();
            for (row, flow) in flows.rows.iter().enumerate() {
                if let FlowRow::Load { dst, base, .. } = flow {
                    loads_by_dst.entry(*dst).or_default().push((row, *base));
                }
            }
            for (index, call) in flows.calls.iter().enumerate() {
                let callee_file = Self::var_file(file, call.callee);
                if call.model.is_none() {
                    for &(row, base) in loads_by_dst.get(&call.callee).into_iter().flatten() {
                        let getters = self.getters_read(file, row, base);
                        if !getters.is_empty() {
                            self.descriptions[file]
                                .accessor_reads
                                .insert(index, (base, getters));
                        }
                    }
                }
                let callee = self.index[&(callee_file, call.callee)];
                let set = &self.sets[callee];
                if call.model.is_some() {
                    // The heap projection omits computed descriptor maps.
                    // Keep the installed getter on its implicit call so
                    // captured arguments can reach the returned callback.
                    if self.descriptor_inputs.contains(&callee) {
                        for id in set.iter() {
                            if let Token::Function(origin, span) = self.tokens[id as usize] {
                                let origin = origin as usize;
                                let var = FlowVar::Function(span);
                                self.descriptions[file]
                                    .element_sources
                                    .insert((call.callee, Capture::Variable(origin, var)));
                                if origin != file {
                                    self.descriptions[origin].capture_sources.insert(var);
                                }
                            }
                        }
                    }
                    self.descriptions[file]
                        .model_targets
                        .entry(index)
                        .or_default()
                        .extend(set.iter().map(|token| self.tokens[token as usize]));
                    sites.insert(call.site, None);
                    continue;
                }
                if modeled.contains(&call.site) {
                    let description = &mut self.descriptions[file];
                    let bound = description.bound_targets.get(&index);
                    for id in set.iter() {
                        let token = self.tokens[id as usize];
                        if matches!(token, Token::Function(..))
                            && bound.and_then(|m| m.get(&token)).is_none_or(|p| p.direct)
                        {
                            description.direct_targets.insert((call.site, token));
                        }
                    }
                }
                // A callee that holds nothing never runs: the call adds
                // nothing to its site. A site whose calls all hold nothing
                // stays unnamed.
                if set.is_empty() {
                    empty.insert(call.site);
                    continue;
                }
                let mut pad = None::<u8>;
                for token in set.iter() {
                    match self.tokens[token as usize] {
                        Token::Function(file, span) => {
                            let params = self.functions.get(&(file, span)).copied().unwrap_or(0);
                            pad = Some(pad.map_or(params, |held| held.max(params)));
                        }
                        Token::Prim | Token::Unknown => {}
                        // Calling an object the package made, or a module
                        // object, throws: it gives the site no callee.
                        Token::Object(
                            _,
                            Obj::Site(_) | Obj::Exports | Obj::Module | Obj::Namespace,
                        ) => {}
                        _ => {
                            pad = None;
                            break;
                        }
                    }
                }
                let entry = sites.entry(call.site).or_insert(Some(0));
                *entry = entry.zip(pad).map(|(held, pad)| held.max(pad));
                let by_field = set.contains(UNKNOWN)
                    && pad.is_some()
                    && !plain[self.index[&(callee_file, call.callee)]];
                if by_field {
                    // The rows name every function the package gives the
                    // callee. What else it may hold is what outside code
                    // wrote into a field: the site is named, and its callee
                    // stays open in that one way.
                    self.descriptions[file].callee_open_by_field.insert(index);
                } else if set.contains(UNKNOWN) {
                    if self.descriptions[file].external.contains_key(&index)
                        || self.read_on_instance(file, call.callee, &loads_by_dst)
                    {
                        open.entry(index).or_default().extend(
                            set.iter()
                                .map(|token| self.tokens[token as usize])
                                .filter(|token| matches!(token, Token::Function(..))),
                        );
                    } else {
                        unnamed.insert(call.site);
                    }
                }
            }
            for site in empty {
                sites.entry(site).or_insert(None);
            }
            let named = sites
                .into_iter()
                .filter(|(site, _)| !unnamed.contains(site))
                .filter_map(|(site, pad)| Some((site, pad?)))
                .collect::<BTreeMap<_, _>>();
            open.retain(|&index, _| named.contains_key(&flows.calls[index].site));
            self.descriptions[file].open_named = open;
            self.descriptions[file].named = named;
        }
        for (node, (var, set)) in self.vars.iter().zip(&self.sets).enumerate() {
            if let Some((file, var)) = var
                && *file != usize::MAX
                && set.contains(UNKNOWN)
            {
                self.descriptions[*file].open.insert(*var);
                if !plain[node] {
                    self.descriptions[*file].open_by_field.insert(*var);
                }
            }
        }
        std::mem::take(&mut self.descriptions)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::ts::constraints::{FlowCall, Invocable, LoweredFunction};

    const F: FlowSpan = (10, 20);
    const G: FlowSpan = (30, 40);
    const SITE: FlowSpan = (50, 55);
    const OBJ: FlowSpan = (60, 70);

    fn flows(rows: Vec<FlowRow>, calls: Vec<FlowCall>) -> TsValueFlows {
        TsValueFlows {
            lowered: true,
            rows,
            calls,
            functions: vec![
                LoweredFunction {
                    span: F,
                    params: 1,
                    invocable: Invocable::PLAIN,
                },
                LoweredFunction {
                    span: G,
                    params: 0,
                    invocable: Invocable::PLAIN,
                },
            ],
            ..TsValueFlows::default()
        }
    }

    fn call(callee: FlowVar, arguments: Vec<FlowVar>) -> FlowCall {
        FlowCall {
            site: SITE,
            callee,
            receiver: None,
            arguments,
            spread_from: None,
            result: FlowVar::Temp(99),
            constructs: None,
            construct: false,
            model: None,
        }
    }

    fn copy(dst: FlowVar, src: FlowVar) -> FlowRow {
        FlowRow::Copy { dst, src }
    }

    #[test]
    fn a_token_set_reads_ascending_in_every_form() {
        for universe in [1_usize, 40, 64, 65, 500, 5_000] {
            let mut set = TokenSet::default();
            let mut reference = BTreeSet::new();
            // A fixed sequence that repeats tokens and reaches every one.
            let mut state = 0x9E37_79B9_u32;
            for step in 0..universe * 3 {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let token = if step % 3 == 0 {
                    (step / 3) as Tok
                } else {
                    state % universe as Tok
                };
                assert_eq!(
                    set.insert(token, universe),
                    reference.insert(token),
                    "token {token} of {universe}"
                );
            }
            assert_eq!(
                set.iter().collect::<Vec<_>>(),
                reference.iter().copied().collect::<Vec<_>>(),
                "{universe} tokens"
            );
            for token in 0..universe as Tok {
                assert!(set.contains(token), "token {token} of {universe}");
            }
            assert!(!set.is_empty());
        }

        let mut set = TokenSet::default();
        assert!(set.is_empty());
        assert_eq!(set.iter().next(), None);
        // Descending inserts, so each form has to place a token before the
        // ones it holds.
        for token in (1_000..1_000 + FEW as Tok).rev() {
            assert!(set.insert(token, 1_000_000));
        }
        assert!(matches!(set, TokenSet::Few(_)));
        assert!(set.insert(7, 1_000_000));
        assert!(matches!(set, TokenSet::Sparse { .. }));
        assert!(!set.insert(7, 1_000_000));
        assert!(!set.contains(8));
        assert_eq!(set.iter().next(), Some(7));
        // In a small universe the same number of tokens is a large share.
        let mut dense = TokenSet::default();
        for token in (0..FEW as Tok + 2).rev() {
            assert!(dense.insert(token * 3, 200));
        }
        assert!(matches!(dense, TokenSet::Bits { .. }));
        assert!(!dense.insert(3, 200));
        assert!(!dense.contains(4));
        assert!(!dense.contains(100_000));
        assert_eq!(
            dense.iter().collect::<Vec<_>>(),
            (0..FEW as Tok + 2)
                .map(|token| token * 3)
                .collect::<Vec<_>>()
        );
    }

    /// A lookup recorded after the prototype chains have settled reads the
    /// walks kept from the pass before: here the object the second load reads
    /// from reaches its base only through the first load's lookup.
    #[test]
    fn a_lookup_recorded_after_the_chains_settle_is_answered() {
        const PROTO: FlowSpan = (80, 90);
        const INNER: FlowSpan = (100, 110);
        const INNER_PROTO: FlowSpan = (120, 130);
        let rows = vec![
            FlowRow::Alloc {
                dst: FlowVar::Local(1),
                object: FlowObject::Site(PROTO),
            },
            FlowRow::Alloc {
                dst: FlowVar::Local(2),
                object: FlowObject::Site(INNER),
            },
            FlowRow::Alloc {
                dst: FlowVar::Local(3),
                object: FlowObject::Site(INNER_PROTO),
            },
            FlowRow::Store {
                possible: false,
                base: FlowVar::Local(3),
                field: "exact:run".into(),
                src: FlowVar::Function(G),
            },
            FlowRow::Store {
                possible: false,
                base: FlowVar::Local(2),
                field: "$proto".into(),
                src: FlowVar::Local(3),
            },
            FlowRow::Store {
                possible: false,
                base: FlowVar::Local(1),
                field: "exact:next".into(),
                src: FlowVar::Local(2),
            },
            FlowRow::Alloc {
                dst: FlowVar::Local(0),
                object: FlowObject::Site(OBJ),
            },
            FlowRow::Store {
                possible: false,
                base: FlowVar::Local(0),
                field: "$proto".into(),
                src: FlowVar::Local(1),
            },
            FlowRow::Load {
                dst: FlowVar::Temp(1),
                base: FlowVar::Local(0),
                field: "exact:next".into(),
            },
            FlowRow::Load {
                dst: FlowVar::Temp(2),
                base: FlowVar::Temp(1),
                field: "exact:run".into(),
            },
        ];
        let described = describe(
            &flows(rows, vec![call(FlowVar::Temp(2), Vec::new())]),
            |_| true,
        );
        assert_eq!(described.named, BTreeMap::from([(SITE, 0)]));
        assert_eq!(
            described.lookups,
            BTreeSet::from([
                (8, Token::Object(0, Obj::Site(PROTO))),
                (9, Token::Object(0, Obj::Site(INNER_PROTO))),
            ])
        );
    }

    /// A walk whose result changes between passes is applied again: the
    /// field is stored on the prototype only through a value the first pass
    /// of lookups delivers, so the first walk for it finds nothing and the
    /// second finds its holder.
    #[test]
    fn a_lookup_is_applied_again_when_its_walk_finds_something_new() {
        const PROTO: FlowSpan = (80, 90);
        let rows = vec![
            FlowRow::Alloc {
                dst: FlowVar::Local(1),
                object: FlowObject::Site(PROTO),
            },
            FlowRow::Alloc {
                dst: FlowVar::Local(0),
                object: FlowObject::Site(OBJ),
            },
            FlowRow::Store {
                possible: false,
                base: FlowVar::Local(0),
                field: "$proto".into(),
                src: FlowVar::Local(1),
            },
            FlowRow::Store {
                possible: false,
                base: FlowVar::Local(1),
                field: "exact:self".into(),
                src: FlowVar::Local(1),
            },
            FlowRow::Load {
                dst: FlowVar::Temp(1),
                base: FlowVar::Local(0),
                field: "exact:self".into(),
            },
            FlowRow::Store {
                possible: false,
                base: FlowVar::Temp(1),
                field: "exact:run".into(),
                src: FlowVar::Function(G),
            },
            FlowRow::Load {
                dst: FlowVar::Temp(2),
                base: FlowVar::Local(0),
                field: "exact:run".into(),
            },
        ];
        let described = describe(
            &flows(rows, vec![call(FlowVar::Temp(2), Vec::new())]),
            |_| true,
        );
        // The first walk left the load open; the second added the holder.
        assert!(described.open.contains(&FlowVar::Temp(2)));
        assert!(described.named.is_empty());
        assert_eq!(
            described.lookups,
            BTreeSet::from([
                (4, Token::Object(0, Obj::Site(PROTO))),
                (6, Token::Object(0, Obj::Site(PROTO))),
            ])
        );
    }

    /// Two objects that are each other's prototype: a walk stops where it
    /// meets its own path and leaves the load open, and a field one of them
    /// holds is still found, beside an unknown value.
    #[test]
    fn a_prototype_cycle_leaves_its_lookups_open() {
        const PROTO: FlowSpan = (80, 90);
        let rows = vec![
            FlowRow::Alloc {
                dst: FlowVar::Local(1),
                object: FlowObject::Site(PROTO),
            },
            FlowRow::Alloc {
                dst: FlowVar::Local(0),
                object: FlowObject::Site(OBJ),
            },
            FlowRow::Store {
                possible: false,
                base: FlowVar::Local(0),
                field: "$proto".into(),
                src: FlowVar::Local(1),
            },
            FlowRow::Store {
                possible: false,
                base: FlowVar::Local(1),
                field: "$proto".into(),
                src: FlowVar::Local(0),
            },
            FlowRow::Store {
                possible: false,
                base: FlowVar::Local(1),
                field: "exact:run".into(),
                src: FlowVar::Function(G),
            },
            FlowRow::Load {
                dst: FlowVar::Temp(1),
                base: FlowVar::Local(0),
                field: "exact:missing".into(),
            },
            FlowRow::Load {
                dst: FlowVar::Temp(2),
                base: FlowVar::Local(0),
                field: "exact:run".into(),
            },
            FlowRow::Load {
                dst: FlowVar::Temp(3),
                base: FlowVar::Local(1),
                field: "exact:missing".into(),
            },
        ];
        let described = describe(
            &flows(rows, vec![call(FlowVar::Temp(2), Vec::new())]),
            |_| true,
        );
        for temp in [1, 2, 3] {
            assert!(described.open.contains(&FlowVar::Temp(temp)), "temp {temp}");
        }
        assert!(described.named.is_empty());
        assert_eq!(
            described.lookups,
            BTreeSet::from([(6, Token::Object(0, Obj::Site(PROTO)))])
        );
    }

    #[test]
    fn a_local_function_callee_is_named_with_its_parameter_count() {
        let described = describe(
            &flows(
                vec![copy(FlowVar::Local(0), FlowVar::Function(F))],
                vec![call(FlowVar::Local(0), Vec::new())],
            ),
            |_| true,
        );
        assert_eq!(described.named, BTreeMap::from([(SITE, 1)]));
        assert!(described.escaped_functions.is_empty());
    }

    #[test]
    fn an_unwritten_local_is_unknown_and_its_site_is_not_named() {
        let described = describe(
            &flows(
                vec![copy(FlowVar::Local(0), FlowVar::Function(F))],
                vec![call(FlowVar::Local(1), vec![FlowVar::Local(0)])],
            ),
            |_| true,
        );
        assert!(described.named.is_empty());
        assert_eq!(described.escaped_functions, BTreeSet::from([F]));
        assert!(described.open.contains(&FlowVar::Param(F, 0)));
    }

    #[test]
    fn a_function_without_a_node_is_unknown() {
        let described = describe(
            &flows(
                vec![copy(FlowVar::Local(0), FlowVar::Function(F))],
                vec![call(FlowVar::Local(0), Vec::new())],
            ),
            |span| span != F,
        );
        assert!(described.named.is_empty());
    }

    #[test]
    fn a_callback_passed_to_a_parameter_is_named_through_the_parameter() {
        // f(g) where f calls its parameter: the inner site is described.
        let inner = FlowCall {
            site: (12, 14),
            ..call(FlowVar::Local(2), Vec::new())
        };
        let described = describe(
            &flows(
                vec![
                    copy(FlowVar::Local(0), FlowVar::Function(F)),
                    copy(FlowVar::Local(2), FlowVar::Param(F, 0)),
                ],
                vec![call(FlowVar::Local(0), vec![FlowVar::Function(G)]), inner],
            ),
            |_| true,
        );
        assert_eq!(described.named.get(&(12, 14)), Some(&0));
        assert!(!described.open.contains(&FlowVar::Param(F, 0)));
    }

    #[test]
    fn a_stored_method_is_named_and_an_unstored_field_is_unknown() {
        let rows = vec![
            FlowRow::Alloc {
                dst: FlowVar::Local(0),
                object: FlowObject::Site(OBJ),
            },
            FlowRow::Store {
                possible: false,
                base: FlowVar::Local(0),
                field: "exact:run".into(),
                src: FlowVar::Function(G),
            },
            FlowRow::Load {
                dst: FlowVar::Temp(1),
                base: FlowVar::Local(0),
                field: "exact:run".into(),
            },
            FlowRow::Load {
                dst: FlowVar::Temp(2),
                base: FlowVar::Local(0),
                field: "exact:toString".into(),
            },
        ];
        let described = describe(
            &flows(rows, vec![call(FlowVar::Temp(1), Vec::new())]),
            |_| true,
        );
        assert_eq!(described.named, BTreeMap::from([(SITE, 0)]));
        assert!(described.open.contains(&FlowVar::Temp(2)));
        assert!(!described.open.contains(&FlowVar::Temp(1)));
    }

    #[test]
    fn an_escaped_object_exposes_its_slots() {
        let rows = vec![
            FlowRow::Alloc {
                dst: FlowVar::Local(0),
                object: FlowObject::Site(OBJ),
            },
            FlowRow::Store {
                possible: false,
                base: FlowVar::Local(0),
                field: "exact:run".into(),
                src: FlowVar::Function(F),
            },
            copy(FlowVar::Sink, FlowVar::Local(0)),
        ];
        let described = describe(&flows(rows, Vec::new()), |_| true);
        assert_eq!(described.escaped_objects, BTreeSet::from([Obj::Site(OBJ)]));
        assert_eq!(described.escaped_functions, BTreeSet::from([F]));
        assert!(described.open.contains(&FlowVar::Param(F, 0)));
    }

    #[test]
    fn an_escaped_object_inherits_its_prototype_methods_beside_an_unknown_value() {
        const PROTO: FlowSpan = (80, 90);
        let rows = vec![
            FlowRow::Alloc {
                dst: FlowVar::Local(1),
                object: FlowObject::Site(PROTO),
            },
            FlowRow::Store {
                possible: false,
                base: FlowVar::Local(1),
                field: "exact:run".into(),
                src: FlowVar::Function(G),
            },
            FlowRow::Alloc {
                dst: FlowVar::Local(0),
                object: FlowObject::Site(OBJ),
            },
            FlowRow::Store {
                possible: false,
                base: FlowVar::Local(0),
                field: "$proto".into(),
                src: FlowVar::Local(1),
            },
            copy(FlowVar::Sink, FlowVar::Local(0)),
            FlowRow::Load {
                dst: FlowVar::Temp(1),
                base: FlowVar::Local(0),
                field: "exact:run".into(),
            },
        ];
        let described = describe(
            &flows(rows, vec![call(FlowVar::Temp(1), Vec::new())]),
            |_| true,
        );
        // The rows name the one method the chain holds; what else the call
        // may reach is what outside code writes on the escaped object.
        assert!(described.named.contains_key(&SITE));
        assert!(described.callee_open_by_field.contains(&0));
        assert!(described.open.contains(&FlowVar::Temp(1)));
        assert!(described.open_by_field.contains(&FlowVar::Temp(1)));
        assert!(
            described
                .lookups
                .contains(&(5, Token::Object(0, Obj::Site(PROTO))))
        );
    }

    #[test]
    fn an_own_field_under_an_escaped_prototype_is_open_and_needs_no_lookup() {
        const PROTO: FlowSpan = (80, 90);
        let rows = vec![
            FlowRow::Alloc {
                dst: FlowVar::Local(1),
                object: FlowObject::Site(PROTO),
            },
            copy(FlowVar::Sink, FlowVar::Local(1)),
            FlowRow::Alloc {
                dst: FlowVar::Local(0),
                object: FlowObject::Site(OBJ),
            },
            FlowRow::Store {
                possible: false,
                base: FlowVar::Local(0),
                field: "$proto".into(),
                src: FlowVar::Local(1),
            },
            FlowRow::Store {
                possible: false,
                base: FlowVar::Local(0),
                field: "exact:run".into(),
                src: FlowVar::Function(G),
            },
            FlowRow::Load {
                dst: FlowVar::Temp(1),
                base: FlowVar::Local(0),
                field: "exact:run".into(),
            },
        ];
        let described = describe(
            &flows(rows, vec![call(FlowVar::Temp(1), Vec::new())]),
            |_| true,
        );
        // A setter the escaped prototype may gain takes the store, so the
        // load is open, in the one way outside code writing a held object
        // explains; the load's own row reads the own field.
        assert!(described.named.contains_key(&SITE));
        assert!(described.callee_open_by_field.contains(&0));
        assert!(described.open.contains(&FlowVar::Temp(1)));
        assert!(described.lookups.is_empty());
    }

    #[test]
    fn reading_a_property_of_a_function_escapes_it() {
        let rows = vec![
            copy(FlowVar::Local(0), FlowVar::Function(F)),
            FlowRow::Load {
                dst: FlowVar::Temp(1),
                base: FlowVar::Local(0),
                field: "exact:call".into(),
            },
        ];
        let described = describe(&flows(rows, Vec::new()), |_| true);
        assert_eq!(described.escaped_functions, BTreeSet::from([F]));
        assert!(described.open.contains(&FlowVar::Temp(1)));
    }

    #[test]
    fn spread_arguments_bind_their_values_to_the_parameters_they_may_fill() {
        let spread = FlowCall {
            spread_from: Some(0),
            ..call(FlowVar::Local(0), vec![FlowVar::Local(1)])
        };
        let described = describe(
            &flows(
                vec![
                    copy(FlowVar::Local(0), FlowVar::Function(F)),
                    copy(FlowVar::Local(1), FlowVar::Function(G)),
                ],
                vec![spread.clone()],
            ),
            |_| true,
        );
        assert!(!described.open.contains(&FlowVar::Param(F, 0)));
        // An element the rows do not describe reaches the parameter as one.
        let described = describe(
            &flows(
                vec![
                    copy(FlowVar::Local(0), FlowVar::Function(F)),
                    copy(FlowVar::Local(1), FlowVar::Open),
                ],
                vec![spread],
            ),
            |_| true,
        );
        assert!(described.open.contains(&FlowVar::Param(F, 0)));
    }

    #[test]
    fn a_new_of_an_unknown_callee_escapes_its_object() {
        let construct = FlowCall {
            receiver: Some(FlowVar::Temp(5)),
            constructs: Some(OBJ),
            ..call(FlowVar::Open, Vec::new())
        };
        let rows = vec![FlowRow::Alloc {
            dst: FlowVar::Temp(5),
            object: FlowObject::Site(OBJ),
        }];
        let described = describe(&flows(rows, vec![construct]), |_| true);
        assert_eq!(described.escaped_objects, BTreeSet::from([Obj::Site(OBJ)]));
    }

    #[test]
    fn a_file_that_was_not_lowered_describes_nothing() {
        let mut unlowered = flows(
            vec![copy(FlowVar::Local(0), FlowVar::Function(F))],
            vec![call(FlowVar::Local(0), Vec::new())],
        );
        unlowered.lowered = false;
        assert_eq!(describe(&unlowered, |_| true), Described::default());
    }

    #[test]
    fn open_named_is_isolated_per_call_index_and_follows_reverse_param_copy_chain() {
        let mut file_flows = flows(
            vec![
                // Export F (constructible) with prototype method G so an outside instance exists.
                FlowRow::Alloc {
                    dst: FlowVar::Exports,
                    object: FlowObject::Exports,
                },
                FlowRow::Store {
                    possible: false,
                    base: FlowVar::Exports,
                    field: "exact:F".into(),
                    src: FlowVar::Function(F),
                },
                FlowRow::Load {
                    dst: FlowVar::Temp(1),
                    base: FlowVar::Function(F),
                    field: "exact:prototype".into(),
                },
                FlowRow::Store {
                    possible: false,
                    base: FlowVar::Temp(1),
                    field: "exact:run".into(),
                    src: FlowVar::Function(G),
                },
                // Reverse-ordered copy chain from Param(F, 0) -> Local(2) -> Local(1) -> Local(0).
                copy(FlowVar::Local(0), FlowVar::Local(1)),
                copy(FlowVar::Local(1), FlowVar::Local(2)),
                copy(FlowVar::Local(2), FlowVar::Param(F, 0)),
                FlowRow::Load {
                    dst: FlowVar::Temp(2),
                    base: FlowVar::Local(0),
                    field: "exact:run".into(),
                },
                copy(FlowVar::Local(3), FlowVar::Function(G)),
            ],
            vec![
                // Call 0: closed call at SITE.
                call(FlowVar::Local(3), Vec::new()),
                // Call 1: open call read from outside-instance receiver at the same SITE.
                call(FlowVar::Temp(2), Vec::new()),
            ],
        );
        file_flows.functions[0].invocable = Invocable {
            call: true,
            construct: true,
        };
        let described = describe(&file_flows, |_| true);
        assert!(described.named.contains_key(&SITE));
        assert!(!described.open_named.contains_key(&0));
        assert_eq!(
            described.open_named.get(&1),
            Some(&BTreeSet::from([Token::Function(0, G)]))
        );
    }

    /// Lowers `source` as the frontend does, so a test counts what the solve
    /// makes of real rows.
    #[cfg(feature = "lang-typescript")]
    fn lowered(source: String) -> TsValueFlows {
        use crate::analysis_api::SourceFile;
        use crate::internal_core::{FileId, Language};

        let file = SourceFile::new(
            FileId::from_raw(0),
            std::path::PathBuf::from("main.js"),
            "main.js".into(),
            Language::JavaScript,
            source.into(),
            "test".into(),
        );
        let flows = crate::ts::constraints::lower_ts_source_value_flows(&file);
        assert!(flows.lowered);
        flows
    }

    /// The size of every nonempty `$copied` slot.
    #[cfg(feature = "lang-typescript")]
    fn copied_sizes(solve: &Solve) -> Vec<usize> {
        solve
            .slots
            .iter()
            .filter(|((_, field), _)| *field == solve.copied)
            .map(|(_, &slot)| solve.sets[slot].len())
            .filter(|&len| len > 0)
            .collect()
    }

    /// Counts work, not time. Were an input also a possible accumulator, each
    /// of the n inputs would be a copy of all n: n + 1 targets and
    /// (n + 1) * (n + 1) entries.
    #[cfg(feature = "lang-typescript")]
    #[test]
    fn seeded_reduce_copies_only_into_the_accumulator() {
        let inputs = [100, 200, 400];
        for reduction in [
            "xs.reduce((a, x) => Object.assign(a, x), {});",
            // The rows cannot say what a parameter holds.
            "export function fold(seed) { return xs.reduce((a, x) => Object.assign(a, x), seed); }
fold({});",
        ] {
            let work = inputs.map(|n| {
                let flows = lowered(format!(
                    "const xs = [{}];\n{reduction}",
                    vec!["{}"; n].join(",")
                ));
                let files = [&flows];
                let mut solve = Solve::new(&files, &[], FlowReads::default());
                solve.seed(|_, _| true, |_, _| None);
                solve.run();
                let sizes = copied_sizes(&solve);
                (sizes.len(), sizes.iter().sum::<usize>())
            });
            // One target: the seed. It holds the inputs and the unknown value.
            assert_eq!(
                work,
                inputs.map(|n| (1, n + 1)),
                "{reduction}: (targets, entries)"
            );
        }
    }

    /// Each object is read for its own function and an unknown one. Were the
    /// read to follow every copy made by the helper, each would find all n.
    #[cfg(feature = "lang-typescript")]
    #[test]
    fn a_merge_helper_does_not_mix_the_fields_of_its_targets() {
        let targets = [100, 200, 400];
        let work = targets.map(|n| {
            let uses: String = (0..n)
                .map(|i| {
                    format!(
                        "const o{i} = {{run: () => 0}}; merge(o{i}, {{run: () => {i}}}); o{i}.run();\n"
                    )
                })
                .collect();
            let flows = lowered(format!(
                "function merge(a, b) {{ Object.assign(a, b); }}\n{uses}"
            ));
            let files = [&flows];
            let mut solve = Solve::new(&files, &[], FlowReads::default());
            solve.seed(|_, _| true, |_, _| None);
            solve.run();
            flows
                .calls
                .iter()
                .filter(|call| call.model.is_none() && call.arguments.is_empty())
                .map(|call| solve.sets[solve.index[&(0, call.callee)]].len())
                .sum::<usize>()
        });
        assert_eq!(work, targets.map(|n| 2 * n));
    }

    /// An input that became the accumulator would receive its pushes. A
    /// collection with numeric elements then turns each computed read of the
    /// inputs into a read of all their members.
    #[cfg(feature = "lang-typescript")]
    #[test]
    fn seeded_push_does_not_write_to_input_collections() {
        let inputs = [100, 200, 400];
        let work = inputs.map(|n| {
            let objects: Vec<String> = (0..n).map(|i| format!("{{p{i}: {{}}}}")).collect();
            let flows = lowered(format!(
                "const xs = [new Map(), {}];
xs.reduce((a, x) => {{ a.push(x); return a; }}, []);
export function read(key) {{
  for (const x of xs) {{ const v = x[key]; if (v) Object.assign(v, v); }}
}}",
                objects.join(", ")
            ));
            let files = [&flows];
            let mut solve = Solve::new(&files, &[], FlowReads::default());
            solve.seed(|_, _| true, |_, _| None);
            solve.run();
            solve.settle_and_bound_calls();
            let pushed_into = solve
                .collections
                .iter()
                .filter(|&&token| solve.stored.contains(&(token, solve.numeric_elements)))
                .count();
            (
                solve.collections.len(),
                pushed_into,
                copied_sizes(&solve).iter().sum::<usize>(),
            )
        });
        assert_eq!(
            work,
            [(1, 0, 0); 3],
            "(collections, collections pushed into, copied entries)"
        );
    }

    /// Solves `once`, followed by `each` for each of `n` copies, where `@` is
    /// the number of the copy, and hands the settled solve to `then`.
    #[cfg(feature = "lang-typescript")]
    fn solve_copies<T>(
        once: &str,
        each: &str,
        n: usize,
        then: impl FnOnce(Solve<'_>, effects::Projections) -> T,
    ) -> T {
        let copies: String = (0..n).map(|i| each.replace('@', &i.to_string())).collect();
        let flows = lowered(format!("{once}\n{copies}"));
        let files = [&flows];
        let mut solve = Solve::new(&files, &[], FlowReads::default());
        solve.seed(|_, _| true, |_, _| None);
        solve.run();
        let projections = solve.settle_and_bound_calls();
        then(solve, projections)
    }

    /// What a solve hands on: its links, the values of every variable and the
    /// descriptions, from which the rows of a package graph are made.
    #[cfg(feature = "lang-typescript")]
    type Solved = (Vec<(usize, usize)>, Vec<Vec<Tok>>, Vec<Described>);

    #[cfg(feature = "lang-typescript")]
    fn solved(once: &str, each: &str, n: usize) -> Solved {
        solve_copies(once, each, n, |mut solve, projections| {
            let mut links: Vec<_> = solve.edges.iter().copied().collect();
            links.sort_unstable();
            let sets = solve.sets.iter().map(|set| set.iter().collect());
            let sets = sets.collect();
            (links, sets, solve.finalize_descriptions(projections))
        })
    }

    /// Checks that reusing an answer changes none, in a program of `n` copies.
    #[cfg(feature = "lang-typescript")]
    fn assert_same_without_reuse(once: &str, each: &str, n: usize) {
        let reused = solved(once, each, n);
        let afresh = work::without_reuse(|| solved(once, each, n));
        assert!(reused == afresh, "{once}\n{each}");
    }

    /// Checks that four times as many copies take about four times as many
    /// steps. Steps for each pair of copies would be 16 times as many.
    #[cfg(feature = "lang-typescript")]
    fn assert_linear(what: &'static str, once: &str, each: &str) {
        let steps = |n| work::steps(what, || solve_copies(once, each, n, |_, _| ()));
        let (few, many) = (steps(50), steps(200));
        assert!(few > 0, "{what}: nothing was counted");
        assert!(many <= 5 * few, "{what}: {few} steps, then {many}");
        assert_same_without_reuse(once, each, 5);
    }

    /// Every read of the table holds all n functions, but only one read
    /// reaches a call the platform model describes.
    #[cfg(feature = "lang-typescript")]
    #[test]
    fn members_of_a_table_are_passed_on_only_towards_modeled_calls() {
        assert_linear(
            "values towards modeled calls",
            "const t = {}, pass = (x) => x; ((k) => { const x = t[k]; x.call(null); })('m0');",
            "t.m@ = () => @; const r@ = (k) => { const x = t[k]; return pass(x); }; r@('m@');\n",
        );
    }

    /// Every name reaches every variable the pool is read into. The walk
    /// would keep an entry with the name for each such pair.
    #[cfg(feature = "lang-typescript")]
    #[test]
    fn names_of_imports_are_kept_once() {
        assert_linear(
            "names kept",
            POOL,
            "import { a@ } from 'pkg'; const r@ = put(a@); put(r@); r@();\n",
        );
    }

    /// One read per copy, and each sees the objects of all copies.
    #[cfg(feature = "lang-typescript")]
    #[test]
    fn reads_of_the_same_objects_list_their_members_once() {
        assert_linear(
            "lists of members",
            &format!("{POOL} const list = [() => 0]; put(list);"),
            "const o@ = {}; o@.m@ = () => o@; put(o@); const r@ = (k) => put(list)[k](); r@('m@');\n",
        );
    }

    /// Every object inherits the members of all copies. Kept for each object,
    /// the lists would hold every pair of object and member at once.
    #[cfg(feature = "lang-typescript")]
    #[test]
    fn lists_of_members_are_not_kept_for_each_receiver() {
        let run = "const run = (o, k) => o[k](); run([() => 0], 0);";
        for (once, each) in [
            (
                format!("const p = {{}}; {run}"),
                "p.m@ = () => @; run(Object.create(p), 'm@');\n",
            ),
            (
                format!("class C {{}} {run}"),
                "C.prototype.m@ = () => @; run(new C(), 'm@');\n",
            ),
            // Two reads, one of which sees another object as well.
            (
                format!("const p = {{}}; {run} const more = (o, k) => o[k](); more([() => 1], 0);"),
                "p.m@ = () => @; const o@ = Object.create(p); run(o@, 'm@'); more(o@, 'm@');\n",
            ),
            // The arrays inherit as well.
            (
                format!("const p = {{}}; {run}"),
                "p.m@ = () => @; const a@ = [() => 0]; Object.setPrototypeOf(a@, p); run(a@, 'm@');\n",
            ),
            // Descriptor maps from outside, which supply nothing. Each read
            // has an array of its own.
            (
                "const p = { run: () => 0 }, plugins = globalThis.plugins;".into(),
                "Object.defineProperties(p, plugins.p@); const r@ = (c, k) => (c ? p : [() => 0])[k]();\n",
            ),
        ] {
            assert_linear("entries of answers", &once, each);
        }
    }

    /// An array leaves out its own numbered members, also when a copy leads
    /// back to it. What it visits must not hide them from the next receiver.
    #[cfg(feature = "lang-typescript")]
    #[test]
    fn a_cycle_through_an_array_keeps_its_members_for_the_others() {
        let run = "const copy = (x, y) => { Object.assign(x, y); }; copy(c, a);
const run = (o, k) => { o[k](); }; run(a, 0); run(b, 0);";
        for objects in [
            "const a = [() => 0], c = {}, b = Object.create(c); Object.setPrototypeOf(a, c);",
            "const a = [() => 0], b = {}, c = {}; Object.setPrototypeOf(a, c); Object.setPrototypeOf(b, c);",
        ] {
            assert_same_without_reuse(objects, run, 1);
        }
    }

    /// The questions of one step differ and are long: together they have an
    /// entry for each pair of copies. The first program adds few links.
    #[cfg(feature = "lang-typescript")]
    #[test]
    fn answers_never_outgrow_the_links_and_can_be_forgotten() {
        for (once, each) in [
            // Loops: any copied iterator, and one of their own.
            (
                "const iter = () => ({ next() { return { done: true }; } }); const wrap = (x) => ({ ...x });".into(),
                "const a@ = { [Symbol.iterator]: iter };
for (const x of { ...wrap(a@), [Symbol.iterator]: iter }) {}\n",
            ),
            // Reads: any object of the pool, or an array of their own.
            (
                POOL.to_owned(),
                "put({}); const r@ = (c, k) => (c ? put(0) : [() => 0])[k](); r@(0, 'm');\n",
            ),
            // Calls: any function of the pool, in a field of their own.
            (
                format!("const o = {{}}, p = {{}}; {POOL}"),
                "put(() => @); o.m@ = put(0); p.m@ = put(0); ((c) => (c ? o : p).m@())(@);\n",
            ),
        ] {
            let mut links = 0;
            let entries = work::steps("entries of answers", || {
                links = solve_copies(&once, each, 100, |solve, _| solve.edges.len());
            });
            assert!(0 < entries && entries <= links, "{entries} of {links}: {each}");
            let kept = solved(&once, each, 100);
            let mut forgetting = None;
            let times = work::steps("times answers were forgotten", || {
                forgetting = Some(work::with_room(1000, || solved(&once, each, 100)));
            });
            assert!(times > 0, "{each}");
            assert!(Some(kept) == forgetting, "{each}");
        }
    }

    /// Each object has a field that can hold any of n functions, and is the
    /// only one to inherit from itself.
    #[cfg(feature = "lang-typescript")]
    #[test]
    fn a_method_keeps_only_the_last_receivers_it_was_given() {
        assert_linear(
            "lists given",
            POOL,
            "put(() => @); export const o@ = { cb: put(0) };\n",
        );
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn calls_on_the_same_receivers_are_answered_once() {
        assert_linear(
            "receivers of calls",
            MIXED_POOL,
            "const o@ = { m() { return this; } }; put(o@); put(put(o@).m());\n",
        );
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn loops_over_the_same_objects_read_their_iterators_once() {
        assert_linear(
            "iterator methods",
            POOL,
            "const o@ = { *[Symbol.iterator]() { yield o@; } }; put(o@); for (const x of put(o@)) x.go;\n",
        );
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn indexed_reads_note_the_moved_elements_once() {
        assert_linear(
            "sets searched for moved elements",
            "",
            "const l@ = { 0: () => l@, length: 1 }; Array.prototype.reverse.call(l@); l@[0]();\n",
        );
    }

    /// Whatever is put into the pool can come out of it at every call.
    #[cfg(feature = "lang-typescript")]
    const POOL: &str = "const pool = []; const put = (o) => { pool.push(o); return pool[0]; };";

    /// The same with an array in it, so that a read with an unknown key can
    /// select any member of the others.
    #[cfg(feature = "lang-typescript")]
    const MIXED_POOL: &str =
        "const pool = []; const put = (o) => { pool.push(o); return pool[0]; }; put([() => 0]);";

    /// In these programs a value that answers a question arrives after the
    /// question was asked for the first time.
    #[cfg(feature = "lang-typescript")]
    #[test]
    fn values_that_arrive_late_change_a_reused_answer() {
        for (once, each) in [
            // An object gets another member through a read that listed it.
            (
                MIXED_POOL,
                "const o@ = {}; put(o@); put({ h: () => o@ }); const w@ = (k) => { put(0)[k]().late = () => () => @; }; w@('h'); const r@ = (k) => put(0)[k](); r@('late')();\n",
            ),
            // What one mixed read finds is read again.
            (
                "const call = (x, k) => x[k](); call([() => 0], 0); const use = (x, k) => x[k](); use([() => [() => 1]], 0);",
                "call(use({ m: () => ({ w: () => @ }) }, 'm'), 'w');\n",
            ),
            // The element read is the array whose elements move.
            (
                POOL,
                "const l@ = [[() => 0, () => @]]; l@[0].reverse(); l@[0][0](); put(l@)[0].reverse(); put({ 0: l@[0] })[0][0]();\n",
            ),
            // A method takes a receiver that calls it on the next one.
            (
                POOL,
                "class C@ { m(x) { return x.m(this); } n() { return put(this).n(); } } put(new C@()); put(0).m(put(new C@())).n();\n",
            ),
            // An iterator is installed by a computed store, and yields itself.
            (
                POOL,
                "const o@ = {}; put(o@)[Symbol.iterator] = function* () { yield this; yield () => @; }; for (const x of put(o@)) { x(); put(x); }\n",
            ),
            // Outside code holds the receivers and gets more from each call.
            (
                "export class Base { run() { return this.next(); } next() { return this; } }",
                "export class C@ extends Base { next() { this.run = () => @; return super.next(); } }\nexport const f@ = (x) => x.next(new C@());\n",
            ),
            // An imported name comes out of a bound member.
            (
                MIXED_POOL,
                "import { save as s@ } from 'pkg'; put([() => s@]); put({ m: () => s@.bind(null, @) }); const r@ = (k) => put(0)[k]()(@); r@('m');\n",
            ),
        ] {
            assert_same_without_reuse(once, each, 5);
        }
    }
}
