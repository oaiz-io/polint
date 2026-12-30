//! The taint solver: sources to sinks over function bodies, with summaries per
//! (body, entry fact) reused across callers.
//!
//! Within a body, facts close over the body's moves (SSA registers make this
//! flow-sensitive for values; memory is handled through the edges' aliasing
//! rules). At a call, a fact on an argument enters each candidate callee as a
//! fact on its parameter; the callee's summary for that entry says which facts
//! leave it (on its results, on what its pointer parameters point to, on its
//! closure bindings, on globals) and which sinks it reaches. Summaries are
//! computed on demand and memoized; a recursive cycle reads a partial summary
//! and is recomputed until no summary changes, and a recomputed summary equal
//! to the previous one does not wake its dependents. Taint that reaches a
//! source body's results or memory parameters returns to every caller.
//!
//! Facts carry no provenance while the solver runs, and a summary keeps only
//! its exits, the sinks it reaches and the summaries it entered. A reported
//! flow's path is recovered afterwards by re-running the bodies it passes with
//! provenance on: every summary they read is settled by then, so the re-run
//! reaches the same facts.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque, btree_map};
use std::ops::Range;
use std::time::Instant;

use crate::analysis_neutral::taint::held::{
    FunctionFrom, HeldClosures, Holders, captures, function_from,
};
use crate::analysis_neutral::taint::index::{
    BodyIndex, Edge, FxHashMap, FxHashSet, ProgramIndex, Returned, SharedObjects, StoredAt,
};
use crate::analysis_neutral::taint::ir::{
    Algorithm, Callee, ErrorResult, FlowFunction, FlowProgram, FnId, GIVEN, NO_BODY, Operand, Pos,
    RETURNED, Slot, Step, StmtKind, Sym, UNUSED_NAME, ValueKinds, WHOLE,
};
use crate::analysis_neutral::taint::models::DeclaredName;
use crate::analysis_neutral::taint::path::{Fact, Path};

/// Matches a function by name: its qualified name, or its last name (`Exec`),
/// or a `Type.Method` suffix.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct NamePattern(pub(crate) String);

impl NamePattern {
    pub(crate) fn matches(&self, qualified: &str) -> bool {
        let pattern = self.0.as_str();
        if pattern.is_empty() {
            return false;
        }
        if qualified == pattern {
            return true;
        }
        let bare = qualified
            .trim_start_matches('(')
            .replace(")", "")
            .trim_start_matches('*')
            .to_string();
        if bare == pattern || bare.ends_with(&format!("/{pattern}")) {
            return true;
        }
        // `Type.Method` or `Method`/`Func`: compare the trailing segments.
        let parts = bare.rsplit('/').next().unwrap_or(&bare);
        let segments = parts.split('.').collect::<Vec<_>>();
        let wanted = pattern.split('.').collect::<Vec<_>>();
        segments.len() >= wanted.len() && segments[segments.len() - wanted.len()..] == wanted[..]
    }
}

/// Matches a called function: by a name pattern, or by a model target.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Matcher {
    Name(NamePattern),
    Target(crate::analysis_neutral::taint::models::Target),
}

impl Matcher {
    pub(crate) fn name(pattern: &str) -> Matcher {
        Matcher::Name(NamePattern(pattern.to_string()))
    }

    fn names_packages(&self) -> bool {
        matches!(self, Matcher::Target(target) if target.names_packages())
    }

    /// Whether it names a function. A model names it as it is declared.
    pub(crate) fn matches(&self, qualified: &str, declared: &DeclaredName) -> bool {
        match self {
            Matcher::Name(pattern) => pattern.matches(qualified),
            Matcher::Target(target) => target.matches(declared),
        }
    }
}

/// The function's own part of a name such as `db.save` or `lib/a.js#save`.
fn last_part(name: &str) -> &str {
    name.rsplit(['.', '#']).next().unwrap_or(name)
}

/// The ways to write a function's name that a matcher can mean.
fn spellings(name: &str) -> impl Iterator<Item = Cow<'_, str>> {
    // `child_process#exec` is also `exec` of `child_process`.
    let dotted = name
        .contains('#')
        .then(|| Cow::Owned(name.replace('#', ".")));
    std::iter::once(Cow::Borrowed(name)).chain(dotted)
}

/// Which arguments of a call are sinks (the receiver is never counted).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Arguments {
    All,
    Only(Vec<u16>),
    From(u16),
}

impl Arguments {
    pub(crate) fn contains(&self, position: u16) -> bool {
        match self {
            Arguments::All => true,
            Arguments::Only(positions) => positions.contains(&position),
            Arguments::From(first) => position >= *first,
        }
    }

    /// Whether some position from `first` on is one of them.
    fn reaches(&self, first: u16) -> bool {
        match self {
            Arguments::All | Arguments::From(_) => true,
            Arguments::Only(positions) => positions.iter().any(|position| *position >= first),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum SourceSpec {
    /// The result of a call to a matching callee (`result` of several).
    CallResult {
        callee: Matcher,
        result: Option<u16>,
    },
    /// What a pointer argument of a matching call points to after the call.
    CallArgumentPointee { callee: Matcher, argument: u16 },
    /// A parameter of a matching function, or of any function, by position,
    /// type or name.
    Parameter {
        function: Option<Matcher>,
        index: Option<u16>,
        type_name: Option<String>,
        /// The properties of the parameter that are sources; none means all of it.
        fields: Vec<String>,
    },
    /// A value whose origin the program does not show: a parameter of a body
    /// code outside it may call, the result of a call that leaves it, or a name
    /// it does not define.
    UnknownOrigin,
    /// Values named like one of `names` (case-insensitive substring): parameters,
    /// address-taken locals, globals and struct-field loads.
    Named { names: Vec<String> },
    /// A parameter of a closure passed as `argument` to a matching call (a
    /// transaction callback's handle).
    CallbackParameter {
        callee: Matcher,
        argument: u16,
        parameter: u16,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum SinkSpec {
    /// An argument of a call to a matching callee: declared parameter positions
    /// (receiver excluded), and the receiver when `receiver` is set.
    CallArgument {
        callee: Matcher,
        arguments: Arguments,
        receiver: bool,
    },
    /// A value the body holding the source returns.
    Return,
}

/// What an external (bodyless) callee does with taint, when a model says.
#[derive(Clone, Debug, Default)]
pub(crate) struct ExternalModels {
    /// Callees whose results never carry their arguments' taint.
    pub(crate) sanitizers: Vec<Matcher>,
    /// Callees through which taint does not flow (comparisons, tests): nothing gets
    /// it but the text of an error.
    pub(crate) opaque: Vec<Matcher>,
    /// The objects from outside the program where a value that is written ends.
    pub(crate) ending: Vec<Ending>,
    /// Callees that move taint from an argument to what another argument points
    /// to (`json.Unmarshal(data, &v)`), or to their result.
    pub(crate) propagators: Vec<Propagator>,
    /// Callees a source or sink model names, whatever its kind.
    pub(crate) known: Vec<Matcher>,
    /// Those of them whose result holds nothing of their arguments.
    pub(crate) own_results: Vec<Matcher>,
}

/// A parameter whose object belongs to code outside the program.
#[derive(Clone, Debug)]
pub(crate) struct Ending {
    pub(crate) type_name: String,
    pub(crate) field: Option<String>,
    /// Not when the program makes an object into this interface.
    pub(crate) unless_made: String,
}

#[derive(Clone, Debug)]
pub(crate) struct Propagator {
    pub(crate) callee: Matcher,
    pub(crate) from: Taken,
    /// The field of the object there that it takes, or all of it.
    pub(crate) from_field: Option<String>,
    pub(crate) to: Given,
    pub(crate) to_field: Option<String>,
    /// What goes over is a copy: a later write to it stays there.
    pub(crate) fresh: bool,
    /// Nothing happens with what no propagator of the callee names.
    pub(crate) only: bool,
}

/// A propagator at a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Move {
    from: Taken,
    from_field: Option<Sym>,
    to: Given,
    to_field: Option<Sym>,
    fresh: bool,
    only: bool,
}

impl Move {
    /// Whether it says something of an argument of a call.
    fn names(&self, position: u16, receiver: bool) -> bool {
        if self.only {
            return true;
        }
        let argument = |at: u16| position == at.saturating_add(u16::from(receiver));
        let taken = match self.from {
            Taken::Any => true,
            Taken::Receiver => receiver && position == 0,
            Taken::Argument(at) => argument(at),
        };
        taken
            || match self.to {
                Given::Arguments => position >= u16::from(receiver),
                Given::Receiver => receiver && position == 0,
                Given::Argument(at) => argument(at),
                Given::Result | Given::OneResult(_) => false,
            }
    }
}

/// Where a modelled move takes taint from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Taken {
    Receiver,
    Argument(u16),
    Any,
}

/// Where a modelled move gives taint to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Given {
    /// What the argument points to.
    Argument(u16),
    /// What each argument but the receiver points to.
    Arguments,
    /// What the receiver points to.
    Receiver,
    Result,
    /// One of several results.
    OneResult(u16),
}

#[derive(Clone, Debug)]
pub(crate) struct Query {
    pub(crate) sources: Vec<SourceSpec>,
    /// The sources that need not be what the question means by them.
    pub(crate) uncertain: BTreeSet<usize>,
    /// The properties of a call's result that are the source, where not all of it is.
    pub(crate) parts: BTreeMap<usize, Vec<String>>,
    pub(crate) sinks: Vec<SinkSpec>,
    /// Callees whose result is clean whatever goes in (query barriers).
    pub(crate) sanitizers: Vec<Matcher>,
    /// Field steps an access path keeps.
    pub(crate) k: usize,
    /// The most nested callee summaries one summary may wait on. One below that is
    /// computed later, and its callers again.
    pub(crate) max_call_depth: usize,
    /// Facts a unit (package) may process before its bodies stop.
    pub(crate) unit_budget: u64,
    pub(crate) deadline: Option<Instant>,
    /// Kinds of values that cannot carry what the query tracks.
    pub(crate) untracked: ValueKinds,
    /// Calls whose written name says nothing about what they call, as the byte
    /// spans in each file. Only their callees' own names match.
    pub(crate) unnamed_calls: BTreeMap<String, BTreeSet<(u32, u32)>>,
}

impl Default for Query {
    fn default() -> Self {
        Query {
            sources: Vec::new(),
            uncertain: BTreeSet::new(),
            parts: BTreeMap::new(),
            sinks: Vec::new(),
            sanitizers: Vec::new(),
            k: 2,
            max_call_depth: 48,
            unit_budget: 2_000_000,
            deadline: None,
            untracked: ValueKinds::NONE,
            unnamed_calls: BTreeMap::new(),
        }
    }
}

/// How sure a step of a flow is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Precision {
    /// Through statically known calls and modelled library functions.
    Exact,
    /// Through a call variable-type analysis resolved.
    SetupAware,
    /// Through a class-hierarchy candidate, a global, or a library function
    /// without a model (its arguments assumed to reach its result).
    Conservative,
    /// Through a closure assumed called by a library function.
    Heuristic,
}

/// Why part of the program was not fully analysed.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Unknown {
    /// A unit (package) ran out of its step budget.
    UnitBudget(String),
    /// The run deadline passed.
    Deadline,
    /// Nested calls deeper than the limit were not entered, or a recursive
    /// cycle did not settle within its recomputation limit.
    CallDepth(String),
    /// A dynamic call had no known candidate.
    UnresolvedCall { function: String, line: u32 },
    /// A tracked value went where the program does not show what happens to it:
    /// into the named callee, or out of a body code outside the program calls.
    LeavesProgram {
        function: String,
        line: u32,
        callee: Option<String>,
    },
    /// A body that holds a tracked value uses a construct that can reach it
    /// unseen.
    UntrackedValue {
        function: String,
        line: u32,
        construct: String,
    },
}

/// Where a fact leaves a body.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Exit {
    Return(u16, Path),
    Param(u16, Path),
    Free(u16, Path),
    Global(u32, Path),
}

/// Where a fact enters a body.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Entry {
    Param(u16, Path),
    Free(u16, Path),
}

type SummaryKey = (FnId, Entry);

/// An exit of a summary, and what is read below it.
type ExitRead = (SummaryKey, Exit, Vec<Step>);

/// The most times one summary is recomputed in a query.
const MAX_RECOMPUTES: u32 = 64;

/// The construct of a sink that was reached by a path that cannot be rebuilt.
pub(crate) const NO_PATH: &str = "a flow whose path is not known";

/// The most covered writes of one body that are checked for a shared object.
/// Those beyond it are reported without a check.
const MAX_COVERED: usize = 1024;

/// Field steps a summary's entry path keeps.
const MAX_ENTRY_FIELDS: usize = 1;

/// The most origins a path recovery follows back from one fact.
const MAX_TRACE: usize = 10_000;

/// How a fact came to hold, in a frame that records provenance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    /// The query's source with this index seeded it.
    Source(usize),
    /// It entered the body (summary frames).
    Entry,
    /// A move inside the body.
    Move { from: Fact, stmt: u32 },
    /// A callee's summary returned it.
    CallReturn { from: Fact, stmt: u32 },
    /// A body-less callee passed it through, by a model or by default.
    External { from: Fact, stmt: u32 },
    /// Another top frame's body returned it at this call.
    ReturnedFrom { frame: usize, exit: Exit, stmt: u32 },
    /// A global another top frame wrote: that frame and the fact it wrote from.
    Global { frame: usize, fact: Fact },
    /// The same for the variable of a closure that this body made.
    Captured { frame: usize, fact: Fact },
}

/// Where a sink was reached: the query's sink, the call (or return) and the
/// fact that reached it.
#[derive(Clone, Copy, Debug)]
struct Hit {
    sink: usize,
    stmt: u32,
    fact: Fact,
    /// The call argument the fact reached (a method's receiver is 0), or none
    /// for a return.
    argument: Option<u16>,
}

impl Frame {
    fn lose(&mut self, construct: &'static str, line: u32) {
        let first = self.lost.entry(construct).or_insert(line);
        *first = line.min(*first);
    }

    /// Adds an exit; returns whether it is new.
    fn leave(&mut self, exit: Exit) -> bool {
        let new = self.exits.insert(exit);
        if new {
            self.fresh.push(exit);
        }
        new
    }
}

/// A write below a captured variable: the closure's body, the variable, and the path.
type CapturedWrite = (FnId, u16, Path);

/// What a write that is not followed was made to.
const SHARED_OBJECT: &str = "a write to a shared object";
const RETURNED_OBJECT: &str = "a write to what a call returned";

/// A fact that entered a callee summary at a call, kept when the callee may
/// reach a sink.
#[derive(Clone, Copy, Debug)]
struct Nested {
    stmt: u32,
    fact: Fact,
    callee: FnId,
    entry: Entry,
}

/// A body analysed from some facts: a top frame (a source body, or a caller
/// taint returned to) or a summary's frame.
#[derive(Clone, Debug, Default)]
struct Frame {
    function: FnId,
    /// What a summary's frame was entered with.
    entry: Option<Entry>,
    facts: FxHashSet<Fact>,
    /// Each fact's origin and the batch of starting facts it was first derived
    /// from, in a frame re-run to recover paths.
    origins: Option<FxHashMap<Fact, (Origin, u32)>>,
    /// A top frame's starting facts with their origins and the return depth
    /// they arrived at.
    start: Vec<(Fact, Origin, u32)>,
    /// Where facts leave the body, without its callees' writes of globals.
    exits: BTreeSet<Exit>,
    /// The exits that were not returned to the callers yet.
    fresh: Vec<Exit>,
    /// The source facts of a top frame.
    seeded: FxHashSet<Fact>,
    /// The summaries the body's calls entered, each once, with the fact first
    /// passed. A global they write reaches the global's users without passing here.
    entered: Vec<(SummaryKey, Fact)>,
    entered_keys: FxHashSet<SummaryKey>,
    /// The globals a callee wrote, with the fact passed to that callee.
    global_writes: FxHashMap<Exit, Fact>,
    /// What was written below the variables of closures that the body got from outside,
    /// with a fact it came from. It goes to where the closure was made: every body that
    /// passes the closure on would take it back to all of its callers.
    captured_writes: BTreeMap<CapturedWrite, Fact>,
    /// Those that were not delivered yet.
    undelivered: Vec<CapturedWrite>,
    hits: Vec<Hit>,
    nested: Vec<Nested>,
    unknowns: BTreeSet<Unknown>,
    /// Where the body hands a fact to code the program does not show: the line,
    /// and the call or none for a return.
    leaves: BTreeSet<(u32, Option<u32>)>,
    /// The facts that are kept although a wider one covers them, because they are written
    /// by a function that the library calls: they lead back to what the object refers to.
    kept: FxHashSet<Fact>,
    /// The exits such facts leave by.
    kept_exits: BTreeSet<Exit>,
    /// The first line where the body writes a fact below an object another place
    /// can share and that is not followed there, by what the object is.
    lost: BTreeMap<&'static str, u32>,
}

struct Summary {
    frame: usize,
    /// What its callers get. The writes of globals are apart: carried through the
    /// callers they would multiply the work in a cycle of functions.
    exits: BTreeSet<Exit>,
    /// The globals the body writes itself.
    globals: BTreeSet<Exit>,
    /// Those of its exits that are kept although another covers them.
    kept: BTreeSet<Exit>,
    done: bool,
    /// Whether a summary read it before its first computation finished (a
    /// recursive cycle), so that reader saw only part of it.
    read_partial: bool,
    dependents: BTreeSet<SummaryKey>,
}

/// What the query's and the models' matchers say about a call, by the names
/// it is known by.
#[derive(Clone, Debug, Default)]
struct CallMatch {
    sinks: Vec<usize>,
    sources: Vec<usize>,
    /// Nothing flows through the call: every function it can reach is a sanitizer
    /// or opaque.
    blocked: bool,
    /// The callees, by position, that are one where not all of them are.
    cleaning: Vec<usize>,
    /// The call can reach a function outside the program that no model or sink
    /// names beside one that some does.
    unmodelled: bool,
    /// Every function the call can reach is a barrier of the question, which holds
    /// for an error too.
    barrier: bool,
    /// Modelled moves into an argument's pointee or the result.
    propagators: Vec<Move>,
    /// The result holds nothing of the arguments.
    own_result: bool,
    /// A source or sink model names the callee.
    known: bool,
    /// The sinks and sources that no certain name of a callee matches: only a
    /// possible one, or the name written at the call.
    possible_sinks: Vec<usize>,
    possible_sources: Vec<usize>,
}

impl CallMatch {
    fn of(name: &str, program: &FlowProgram, query: &Query, models: &ExternalModels) -> CallMatch {
        let declared = DeclaredName::new(program.declared_name(name));
        let symbol = |field: &String| program.known_symbol(field).unwrap_or(UNUSED_NAME);
        CallMatch::by(query, models, symbol, |matcher| {
            matcher.matches(name, &declared)
        })
    }

    /// What a name that is not certainly a function's own matches: a model's
    /// names are of functions.
    fn possible(name: &str, query: &Query) -> CallMatch {
        CallMatch::by(
            query,
            &ExternalModels::default(),
            |_| UNUSED_NAME,
            |matcher| matches!(matcher, Matcher::Name(pattern) if spellings(name).any(|name| pattern.matches(&name))),
        )
    }

    fn by(
        query: &Query,
        models: &ExternalModels,
        symbol: impl Fn(&String) -> Sym,
        names: impl Fn(&Matcher) -> bool,
    ) -> CallMatch {
        let barrier = query.sanitizers.iter().any(&names);
        let mut moves: Vec<&Propagator> = models
            .propagators
            .iter()
            .filter(|propagator| names(&propagator.callee))
            .collect();
        // What a table says of a function goes before what one says of its package.
        if moves.iter().any(|it| !it.callee.names_packages()) {
            moves.retain(|it| !it.callee.names_packages());
        }
        CallMatch {
            sinks: query
                .sinks
                .iter()
                .enumerate()
                .filter(|(_, sink)| match sink {
                    SinkSpec::CallArgument { callee, .. } => names(callee),
                    SinkSpec::Return => false,
                })
                .map(|(index, _)| index)
                .collect(),
            sources: query
                .sources
                .iter()
                .enumerate()
                .filter(|(_, source)| match source {
                    SourceSpec::CallResult { callee, .. }
                    | SourceSpec::CallArgumentPointee { callee, .. }
                    | SourceSpec::CallbackParameter { callee, .. } => names(callee),
                    SourceSpec::Parameter { .. }
                    | SourceSpec::UnknownOrigin
                    | SourceSpec::Named { .. } => false,
                })
                .map(|(index, _)| index)
                .collect(),
            blocked: barrier
                || models
                    .sanitizers
                    .iter()
                    .chain(models.opaque.iter())
                    .any(&names),
            barrier,
            propagators: moves
                .iter()
                .map(|it| Move {
                    from: it.from,
                    from_field: it.from_field.as_ref().map(&symbol),
                    to: it.to,
                    to_field: it.to_field.as_ref().map(&symbol),
                    fresh: it.fresh,
                    only: it.only,
                })
                .collect(),
            own_result: models.own_results.iter().any(&names),
            known: models.known.iter().any(names),
            ..CallMatch::default()
        }
    }

    /// Adds the sinks and sources a possible name matches.
    fn merge_possible(&mut self, other: &CallMatch) {
        let new = |found: &[usize], known: &[usize]| {
            let found = found.iter().filter(|at| !known.contains(at));
            found.copied().collect::<Vec<_>>()
        };
        let (sinks, sources) = (
            new(&other.sinks, &self.sinks),
            new(&other.sources, &self.sources),
        );
        self.sinks.extend(&sinks);
        self.sources.extend(&sources);
        self.possible_sinks.extend(sinks);
        self.possible_sources.extend(sources);
    }

    /// Decides what a call that can reach several functions does: a value is
    /// only stopped when each of them stops it.
    fn choose(&mut self, callees: &[Callee], targets: &[CallMatch], open: bool) {
        // An open call can reach another function than its callees.
        let other = open && !callees.is_empty();
        let stops = targets.iter().all(|target| target.blocked);
        if !callees.is_empty() {
            self.blocked = stops && !other;
            self.barrier = !other && targets.iter().all(|target| target.barrier);
        }
        if !self.blocked {
            let cleaning = (0..targets.len()).filter(|at| targets[*at].blocked);
            self.cleaning = cleaning.collect();
        }
        // A function declared without a body is named by its declaration too.
        let declares = |name: &str| {
            callees.iter().any(|callee| match callee {
                Callee::External(other) => name
                    .strip_suffix(other.as_str())
                    .is_some_and(|file| file.ends_with('#')),
                Callee::Body(_) => false,
            })
        };
        let unnamed = callees
            .iter()
            .zip(targets)
            .filter(|(callee, target)| match callee {
                Callee::External(name) => !target.settles() && !declares(name),
                Callee::Body(_) => false,
            });
        // What a sink of an open call gets has arrived.
        let moves = |target: &CallMatch| target.blocked || !target.propagators.is_empty();
        self.unmodelled =
            (other && targets.iter().any(moves)) || (targets.len() > 1 && unnamed.count() > 0);
    }

    /// Whether what a call does to a value is known from a name.
    fn settles(&self) -> bool {
        self.blocked || self.known || !self.propagators.is_empty() || !self.sinks.is_empty()
    }

    fn is_empty(&self) -> bool {
        self.sinks.is_empty()
            && self.sources.is_empty()
            && !self.blocked
            && !self.known
            && self.propagators.is_empty()
            && self.cleaning.is_empty()
            && !self.unmodelled
    }

    fn merge(&mut self, other: &CallMatch) {
        self.sinks.extend(other.sinks.iter().copied());
        self.sources.extend(other.sources.iter().copied());
        self.blocked |= other.blocked;
        self.known |= other.known;
        self.barrier |= other.barrier;
        self.own_result |= other.own_result;
        self.propagators.extend(other.propagators.iter().copied());
    }

    fn finish(&mut self) {
        self.sinks.sort_unstable();
        self.sinks.dedup();
        self.sources.sort_unstable();
        self.sources.dedup();
        self.propagators.sort_unstable();
        self.propagators.dedup();
    }
}

/// One flow from a source to a sink.
#[derive(Clone, Debug)]
pub(crate) struct Flow {
    pub(crate) source: SourceSpec,
    pub(crate) source_function: FnId,
    pub(crate) source_pos: Pos,
    pub(crate) sink: SinkSpec,
    pub(crate) sink_function: FnId,
    pub(crate) sink_pos: Pos,
    /// The argument the taint reaches the sink as, as written (a method's
    /// receiver is 0), or none when the sink is a return.
    pub(crate) sink_argument: Option<u16>,
    /// The statements the taint passes, source to sink: (body, statement).
    pub(crate) steps: Vec<(FnId, Pos)>,
    pub(crate) precision: Precision,
    pub(crate) unknowns: BTreeSet<Unknown>,
}

#[derive(Debug, Default)]
pub(crate) struct QueryOutput {
    pub(crate) flows: Vec<Flow>,
    pub(crate) unknowns: BTreeSet<Unknown>,
    /// How many summaries were computed, and how many recomputed after a
    /// callee in their cycle changed.
    pub(crate) summaries_computed: usize,
    pub(crate) summaries_recomputed: usize,
    /// Facts processed.
    pub(crate) steps: u64,
    /// The work beside them: exits read at calls, facts handed to other bodies,
    /// and statements looked at to rebuild paths.
    pub(crate) visits: u64,
}

/// A fact followed back to where it began: its source (none when it entered a
/// summary's body), the body it began in, the statements it passed (first
/// first), the frames it passed, the least precise step and what was read.
#[derive(Clone, Debug)]
struct Walk {
    source: Option<usize>,
    function: FnId,
    steps: Vec<(FnId, Pos)>,
    frames: Vec<usize>,
    precision: Precision,
    read: Read,
}

/// The place that was read where a walk has come to: the path of the fact there and
/// what was read below it. A fact can cover more than was tracked before it, because
/// long paths are cut. A path that then reads another part is only possible. None when
/// it is known to be no more than that, or not asked.
type Read = Option<Vec<Step>>;

/// The most steps a place that was read has.
const MAX_READ: usize = 12;

/// One query over a program.
pub(crate) struct Solver<'p> {
    program: &'p FlowProgram,
    index: &'p ProgramIndex,
    models: &'p ExternalModels,
    query: &'p Query,
    /// What each call statement matches, for the calls that match something.
    matches: FxHashMap<(FnId, u32), CallMatch>,
    frames: Vec<Frame>,
    summaries: FxHashMap<SummaryKey, Summary>,
    unit_steps: Vec<u64>,
    exhausted: Vec<bool>,
    deadline_passed: bool,
    steps: u64,
    visits: u64,
    stack: Vec<SummaryKey>,
    recompute: VecDeque<SummaryKey>,
    queued: FxHashSet<SummaryKey>,
    recomputes: FxHashMap<SummaryKey, u32>,
    summaries_computed: usize,
    summaries_recomputed: usize,
    /// Bodies a sink is reachable from (through calls, and through closures
    /// they create); a frame records the summaries it enters only for these.
    sink_reaching: Vec<bool>,
    /// Bodies a sink that is a call is reachable from.
    reaching_calls: Vec<bool>,
    /// Whether the query asks for values of unknown origin.
    origins: bool,
    /// Whether code outside the program keeps an object that a call gives.
    keeps: bool,
    /// Whether frames being computed record their facts' origins.
    tracing: bool,
    traced_tops: FxHashMap<usize, usize>,
    traced_summaries: FxHashMap<SummaryKey, usize>,
    exit_precisions: FxHashMap<ExitRead, (Precision, Read)>,
    /// The exits whose precision is being found.
    exits_asked: FxHashSet<(SummaryKey, Exit)>,
    /// The summaries whose writes of globals a top frame has collected.
    collected: FxHashSet<SummaryKey>,
    /// The batch of starting facts a traced top frame is closing.
    batch: u32,
    /// Who uses which part of a value that many bodies get.
    parts_used: FxHashMap<Shared, PartsUsed>,
    /// What callees gave back by an exit that is kept, until it is added.
    returned_kept: FxHashSet<Fact>,
    /// The closures each slot can hold that a fact below a captured variable came to.
    closures: FxHashMap<(FnId, Slot), HeldClosures>,
    /// The parameter or captured variable each called function value is.
    functions_from: FxHashMap<(FnId, Slot), Option<FunctionFrom>>,
    /// The callers of a body by the closures they pass as a parameter, or get as its
    /// result (none).
    holders: FxHashMap<(FnId, Option<u16>), Holders>,
    /// The writes to variables of closures that the bodies that made them have.
    handed: FxHashSet<CapturedWrite>,
    /// The facts on globals that every user of the global has.
    delivered: FxHashSet<(u32, Path)>,
    /// Source facts of which it is only possible that the query means them.
    possible: FxHashSet<(FnId, Fact)>,
    /// Where each body first mentions its slots.
    mentions: FxHashMap<FnId, FxHashMap<Slot, Pos>>,
}

/// A value that many bodies get.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Shared {
    /// What a global holds, for the bodies in the index's list of its users.
    Global(u32),
    /// What a body returns, for the calls in the index's list of its callers.
    Result(FnId),
}

/// The places that get a shared value, by position in their list.
#[derive(Clone, Debug, Default)]
struct PartsUsed {
    /// Those that only use these properties of the object it is.
    by_field: FxHashMap<Sym, Vec<u32>>,
    /// Those that can use any part of it.
    any: Vec<u32>,
}

impl PartsUsed {
    fn new(uses: impl Iterator<Item = Option<BTreeSet<Sym>>>) -> PartsUsed {
        let mut parts = PartsUsed::default();
        for (at, fields) in uses.enumerate() {
            let at = at as u32;
            match fields {
                Some(fields) => {
                    for field in fields {
                        parts.by_field.entry(field).or_default().push(at);
                    }
                }
                None => parts.any.push(at),
            }
        }
        parts
    }

    /// The places a property matters to.
    fn of(&self, field: Sym) -> impl Iterator<Item = usize> {
        let some = self.by_field.get(&field).into_iter().flatten();
        some.chain(&self.any).map(|at| *at as usize)
    }
}

/// A fact to close over, and the line of the call whose callee wrote it below
/// the slot.
type Arrival = (Fact, Option<u32>);

impl<'p> Solver<'p> {
    pub(crate) fn new(
        program: &'p FlowProgram,
        index: &'p ProgramIndex,
        models: &'p ExternalModels,
        query: &'p Query,
    ) -> Solver<'p> {
        let mut solver = Solver {
            program,
            index,
            models,
            query,
            matches: FxHashMap::default(),
            frames: Vec::new(),
            summaries: FxHashMap::default(),
            unit_steps: vec![0; index.units.len()],
            exhausted: vec![false; index.units.len()],
            deadline_passed: false,
            steps: 0,
            visits: 0,
            stack: Vec::new(),
            recompute: VecDeque::new(),
            queued: FxHashSet::default(),
            recomputes: FxHashMap::default(),
            summaries_computed: 0,
            summaries_recomputed: 0,
            sink_reaching: Vec::new(),
            reaching_calls: Vec::new(),
            origins: query.sources.contains(&SourceSpec::UnknownOrigin),
            keeps: program.functions.iter().any(|function| {
                let shapes = &function.unsure.calls;
                let gives = |call: u32| {
                    let kind = &function.stmts[call as usize].kind;
                    matches!(kind, StmtKind::Call { dst: Some(_), .. })
                };
                shapes
                    .iter()
                    .any(|(call, shape)| shape.kept && gives(*call))
            }),
            tracing: false,
            traced_tops: FxHashMap::default(),
            traced_summaries: FxHashMap::default(),
            exit_precisions: FxHashMap::default(),
            exits_asked: FxHashSet::default(),
            collected: FxHashSet::default(),
            batch: 0,
            parts_used: FxHashMap::default(),
            returned_kept: FxHashSet::default(),
            closures: FxHashMap::default(),
            functions_from: FxHashMap::default(),
            holders: FxHashMap::default(),
            handed: FxHashSet::default(),
            delivered: FxHashSet::default(),
            possible: FxHashSet::default(),
            mentions: FxHashMap::default(),
        };
        solver.matches = solver.match_calls(models);
        solver.reaching_calls = solver.bodies_reaching_sinks();
        solver.sink_reaching = if query.sinks.contains(&SinkSpec::Return) {
            vec![true; program.functions.len()]
        } else {
            solver.reaching_calls.clone()
        };
        solver
    }

    /// Matches every call statement once per distinct callee name: the names a
    /// call is known by are each candidate callee's and, for an interface call,
    /// the interface method's.
    fn match_calls(&self, models: &ExternalModels) -> FxHashMap<(FnId, u32), CallMatch> {
        let mut by_name: FxHashMap<&'p str, usize> = FxHashMap::default();
        let mut name_matches: Vec<CallMatch> = Vec::new();
        let mut by_possible: FxHashMap<&'p str, CallMatch> = FxHashMap::default();
        let mut matches = FxHashMap::default();
        let program = self.program;
        for (id, function) in program.functions.iter().enumerate() {
            let unnamed = self.query.unnamed_calls.get(&function.file);
            for (stmt_index, stmt) in function.stmts.iter().enumerate() {
                let StmtKind::Call {
                    callees,
                    interface,
                    builtin: None,
                    ..
                } = &stmt.kind
                else {
                    continue;
                };
                let place = (stmt.pos.start_byte, stmt.pos.end_byte);
                let named = !unnamed.is_some_and(|calls| calls.contains(&place));
                let called_as = function.unsure.called_as.get(&(stmt_index as u32));
                // Nor does a callee match by that name because it is kept under it.
                let hidden = called_as.or(interface.as_ref()).filter(|_| !named);
                let hidden = hidden.map(|name| last_part(name));
                let interface = interface.as_ref().filter(|_| named);
                let mut call = CallMatch::default();
                let mut find = |name: &'p str| {
                    let entry = *by_name.entry(name).or_insert_with(|| {
                        let mut found = CallMatch::default();
                        for name in spellings(name) {
                            found.merge(&CallMatch::of(&name, program, self.query, models));
                        }
                        name_matches.push(found);
                        name_matches.len() - 1
                    });
                    name_matches[entry].clone()
                };
                let mut targets: Vec<CallMatch> = Vec::new();
                for callee in callees {
                    let mut target = CallMatch::default();
                    match callee {
                        Callee::Body(id) => {
                            let names = program.function(*id).known_names();
                            names.for_each(|name| target.merge(&find(name)));
                        }
                        // A method outside the program is known by both names.
                        Callee::External(name) => {
                            let names =
                                std::iter::once(name.as_str()).chain(interface.map(String::as_str));
                            names.for_each(|name| target.merge(&find(name)));
                        }
                    }
                    targets.push(target);
                }
                if let Some(method) = interface {
                    call.merge(&find(method));
                }
                targets.iter().for_each(|target| call.merge(target));
                let at = stmt_index as u32;
                call.choose(callees, &targets, function.unsure.open.contains(&at));
                let bodies = callees.iter().filter_map(|callee| match callee {
                    Callee::Body(id) => Some(&program.function(*id).possible_names),
                    Callee::External(_) => None,
                });
                let bodies = bodies
                    .flatten()
                    .filter(|name| hidden != Some(last_part(name)));
                let written = called_as.filter(|_| named);
                for name in bodies.chain(written) {
                    let found = by_possible.entry(name);
                    let found = found.or_insert_with(|| CallMatch::possible(name, self.query));
                    call.merge_possible(found);
                    // The reader of the call sees the sanitizer's name.
                    call.blocked |= found.blocked && written == Some(name);
                }
                if function.call_shape(at).implied {
                    call.sinks.clear();
                    call.sources.clear();
                }
                if !call.is_empty() {
                    call.finish();
                    matches.insert((id as FnId, stmt_index as u32), call);
                }
            }
        }
        matches
    }

    /// Bodies with a sink call, and every body that may call one of them or
    /// create a closure of one.
    fn bodies_reaching_sinks(&self) -> Vec<bool> {
        let count = self.program.functions.len();
        let mut reaching = vec![false; count];
        let mut work = Vec::new();
        for ((function, _), call) in &self.matches {
            if !call.sinks.is_empty() && !reaching[*function as usize] {
                reaching[*function as usize] = true;
                work.push(*function);
            }
        }
        // A library function that calls a function the program does not name there can call
        // any that a closure is made of.
        for (id, function) in self.program.functions.iter().enumerate() {
            let unnamed = function.stmts.iter().any(|stmt| {
                matches!(&stmt.kind, StmtKind::Call {
                    algorithm: Algorithm::Assumed, callees, closure: Some(_), ..
                } if callees.is_empty())
            });
            if unnamed && !work.is_empty() && !reaching[id] {
                reaching[id] = true;
                work.push(id as FnId);
            }
        }
        while let Some(id) = work.pop() {
            let callers = self.index.callers[id as usize]
                .iter()
                .map(|(caller, _)| *caller);
            let creators = self.index.creators[id as usize].iter().copied();
            for caller in callers.chain(creators) {
                if !reaching[caller as usize] {
                    reaching[caller as usize] = true;
                    work.push(caller);
                }
            }
        }
        for (guess, function) in &self.index.guesses {
            reaching[*guess as usize] |= reaching[*function as usize];
        }
        reaching
    }

    /// Runs the query: seeds the sources, closes every source body, returns taint
    /// up to callers, and reports the flows that reach sinks.
    pub(crate) fn run(mut self) -> QueryOutput {
        let mut top_frames: BTreeMap<FnId, usize> = BTreeMap::new();
        let mut pending: VecDeque<(usize, Vec<Arrival>, usize)> = VecDeque::new();
        self.possible = self.possible_sources();
        for (function, facts) in self.seeds() {
            let frame = self.new_frame(function);
            top_frames.insert(function, frame);
            let mut fresh = Vec::new();
            for (fact, source) in facts {
                if self.frames[frame].facts.insert(fact) {
                    self.frames[frame]
                        .start
                        .push((fact, Origin::Source(source), 0));
                    self.frames[frame].seeded.insert(fact);
                    // A source that fills an argument writes to what it points to.
                    let source = &self.query.sources[source];
                    let filled = matches!(source, SourceSpec::CallArgumentPointee { .. });
                    let line = filled.then(|| self.source_pos(function, fact).line);
                    fresh.push((fact, line));
                }
            }
            pending.push_back((frame, fresh, 0));
        }
        while let Some((frame, facts, depth)) = pending.pop_front() {
            self.close(frame, facts, true);
            self.settle();
            self.collect_global_writes(frame);
            // Taint leaving a top body returns to every call of it, and taint in
            // a global reaches every body that uses the global. A body gets a fact
            // once, so this stops.
            self.deliver_captured(frame, depth, &mut top_frames, &mut pending);
            let mut exits = std::mem::take(&mut self.frames[frame].fresh);
            exits.sort_unstable();
            let function = self.frames[frame].function;
            for exit in exits {
                if let Some(line) = self.leaving(frame, exit) {
                    self.frames[frame].leaves.insert((line, None));
                }
                let mut targets: BTreeMap<FnId, Vec<(Fact, Origin)>> = BTreeMap::new();
                if let Exit::Global(global, path) = exit {
                    if self.delivered.contains(&(global, path)) {
                        continue;
                    }
                    let Some(writer) = self.fact_for_exit(frame, exit) else {
                        continue;
                    };
                    self.delivered.insert((global, path));
                    for (user, slot) in self.users_of(global, &path) {
                        targets.entry(user).or_default().push((
                            Fact::new(slot, path),
                            Origin::Global {
                                frame,
                                fact: writer,
                            },
                        ));
                    }
                } else {
                    if let Exit::Free(position, path) = exit {
                        for (creator, stmt, slot) in self.captured(function, position) {
                            let origin = Origin::ReturnedFrom { frame, exit, stmt };
                            let facts = targets.entry(creator).or_default();
                            facts.push((Fact::new(slot, path), origin));
                        }
                    }
                    for (caller, stmt) in self.callers_of(function, exit) {
                        for fact in self.exit_into_caller(caller, stmt, function, exit) {
                            targets
                                .entry(caller)
                                .or_default()
                                .push((fact, Origin::ReturnedFrom { frame, exit, stmt }));
                        }
                    }
                }
                let keeps = self.frames[frame].kept_exits.contains(&exit);
                for (target, facts) in targets {
                    self.visits += facts.len() as u64;
                    let target_frame = match top_frames.get(&target) {
                        Some(existing) => *existing,
                        None => {
                            let created = self.new_frame(target);
                            top_frames.insert(target, created);
                            created
                        }
                    };
                    let stmts = &self.program.function(target).stmts;
                    let mut fresh = Vec::new();
                    for (fact, origin) in facts {
                        if self.in_given(target, fact) {
                            if let Origin::ReturnedFrom { stmt, .. } = origin {
                                let line = stmts[stmt as usize].pos.line;
                                self.frames[target_frame].lose(SHARED_OBJECT, line);
                            }
                        } else if self
                            .program
                            .function(target)
                            .can_have(fact.slot, &fact.path)
                            && self.can_hold(target, fact)
                            && self.frames[target_frame].facts.insert(fact)
                        {
                            if keeps {
                                self.frames[target_frame].kept.insert(fact);
                            }
                            self.frames[target_frame]
                                .start
                                .push((fact, origin, depth as u32 + 1));
                            let written = match origin {
                                Origin::ReturnedFrom {
                                    exit: Exit::Param(..),
                                    stmt,
                                    ..
                                } => Some(stmts[stmt as usize].pos.line),
                                _ => None,
                            };
                            fresh.push((fact, written));
                        }
                    }
                    if !fresh.is_empty() {
                        pending.push_back((target_frame, fresh, depth + 1));
                    }
                }
            }
        }
        let mut output = QueryOutput {
            summaries_computed: self.summaries_computed,
            summaries_recomputed: self.summaries_recomputed,
            steps: self.steps,
            ..QueryOutput::default()
        };
        output.unknowns = first_places(self.unknowns(0..self.frames.len()));
        output.unknowns.extend(self.hidden_callbacks());
        for (unit, exhausted) in self.exhausted.iter().enumerate() {
            if *exhausted {
                output
                    .unknowns
                    .insert(Unknown::UnitBudget(self.index.units[unit].clone()));
            }
        }
        if self.deadline_passed {
            output.unknowns.insert(Unknown::Deadline);
        }
        self.report(&top_frames, &mut output);
        output.visits = self.visits;
        output
            .flows
            .sort_by(|left, right| flow_order(left).cmp(&flow_order(right)));
        output
    }

    /// Adds to a top frame the globals written below its calls, in the
    /// summaries no top frame entered before. A summary is final once its cycle
    /// has settled, and an earlier top frame has given its globals to their users.
    fn collect_global_writes(&mut self, frame: usize) {
        for (key, fact) in std::mem::take(&mut self.frames[frame].entered) {
            let mut work = vec![key];
            while let Some(key) = work.pop() {
                if !self.collected.insert(key) {
                    continue;
                }
                let summary = &self.summaries[&key];
                let (written, below) = (summary.globals.clone(), summary.frame);
                let captured: Vec<CapturedWrite> =
                    self.frames[below].captured_writes.keys().copied().collect();
                for write in captured {
                    let frame = &mut self.frames[frame];
                    if let btree_map::Entry::Vacant(new) = frame.captured_writes.entry(write) {
                        new.insert(fact);
                        frame.undelivered.push(write);
                    }
                }
                work.extend(self.frames[below].entered.iter().map(|(key, _)| *key));
                for exit in written {
                    let frame = &mut self.frames[frame];
                    if !frame.exits.contains(&exit) && !frame.global_writes.contains_key(&exit) {
                        frame.global_writes.insert(exit, fact);
                        frame.fresh.push(exit);
                    }
                }
            }
        }
    }

    /// Hands what was written below the variables of closures to the bodies that made them.
    fn deliver_captured(
        &mut self,
        frame: usize,
        depth: usize,
        top_frames: &mut BTreeMap<FnId, usize>,
        pending: &mut VecDeque<(usize, Vec<Arrival>, usize)>,
    ) {
        let mut writes = std::mem::take(&mut self.frames[frame].undelivered);
        writes.sort_unstable();
        for write in writes {
            if !self.handed.insert(write) {
                continue;
            }
            let (closure, position, path) = write;
            let fact = self.frames[frame].captured_writes[&write];
            for (creator, stmt, slot) in self.captured(closure, position) {
                let target = *top_frames.entry(creator).or_insert_with(|| {
                    self.frames.push(Frame {
                        function: creator,
                        ..Frame::default()
                    });
                    self.frames.len() - 1
                });
                let given = Fact::new(slot, path);
                self.visits += 1;
                if self.frames[target].facts.insert(given) {
                    let origin = Origin::Captured { frame, fact };
                    let start = &mut self.frames[target].start;
                    start.push((given, origin, depth as u32 + 1));
                    let line = self.program.function(creator).stmts[stmt as usize].pos.line;
                    pending.push_back((target, vec![(given, Some(line))], depth + 1));
                }
            }
        }
    }

    /// The bodies a fact on a global can matter to, with the slot that stands
    /// for the global there. One property of a shared object does not matter to
    /// a body that only uses others.
    fn users_of(&mut self, global: u32, path: &Path) -> Vec<(FnId, Slot)> {
        let users = &self.index.global_users[global as usize];
        let field = match path.steps() {
            [Step::Deref, Step::Deref, Step::Field(field), ..] => *field,
            _ => return users.clone(),
        };
        let (program, index) = (self.program, self.index);
        let uses = users.iter().map(|(user, slot)| {
            let hidden = !program.function(*user).unsure.untracked.is_empty();
            let body = &index.bodies[*user as usize];
            body.fields_used(*slot, false).filter(|_| !hidden)
        });
        let parts = self
            .parts_used
            .entry(Shared::Global(global))
            .or_insert_with(|| PartsUsed::new(uses));
        parts.of(field).map(|at| users[at]).collect()
    }

    /// The variables a closure's free variable stands for, each in the body that
    /// makes the closure, with the statement that does.
    fn captured(&self, closure: FnId, position: u16) -> Vec<(FnId, u32, Slot)> {
        let made = self.index.creations[closure as usize].iter();
        made.filter_map(|(creator, at)| {
            let stmt = &self.program.function(*creator).stmts[*at as usize];
            let StmtKind::Closure { bindings, .. } = &stmt.kind else {
                return None;
            };
            let slot = bindings.get(usize::from(position))?.slot()?;
            Some((*creator, *at, slot))
        })
        .collect()
    }

    /// The calls of a body that something leaving it at `exit` can matter to.
    fn callers_of(&mut self, function: FnId, exit: Exit) -> Vec<(FnId, u32)> {
        let callers = &self.index.callers[function as usize];
        let (place, path) = match &exit {
            Exit::Param(position, path) => (Some(*position), path),
            Exit::Return(_, path) => (None, path),
            _ => return callers.clone(),
        };
        let captures = captures(path);
        if !captures.is_empty() {
            return self.callers_holding(function, place, &captures);
        }
        let field = match &exit {
            Exit::Return(_, path) => match path.steps() {
                [Step::Deref, Step::Field(field), ..] => *field,
                _ => return callers.clone(),
            },
            _ => return callers.clone(),
        };
        let (program, index) = (self.program, self.index);
        let uses = callers.iter().map(|(caller, stmt)| {
            let function = program.function(*caller);
            let StmtKind::Call { dst: Some(dst), .. } = &function.stmts[*stmt as usize].kind else {
                return Some(BTreeSet::new());
            };
            let hidden = !function.unsure.untracked.is_empty();
            let body = &index.bodies[*caller as usize];
            body.fields_used(*dst, true).filter(|_| !hidden)
        });
        let parts = self
            .parts_used
            .entry(Shared::Result(function))
            .or_insert_with(|| PartsUsed::new(uses));
        parts.of(field).map(|at| callers[at]).collect()
    }

    /// The callers of a body that can hold a chain of closures where they pass parameter
    /// `place`, or in what they get back.
    fn callers_holding(
        &mut self,
        function: FnId,
        place: Option<u16>,
        captures: &[FnId],
    ) -> Vec<(FnId, u32)> {
        let callers = &self.index.callers[function as usize];
        if !self.holders.contains_key(&(function, place)) {
            let mut holders = Holders::default();
            for (at, (caller, stmt)) in callers.iter().enumerate() {
                let slots = self.slots_at(*caller, *stmt, function, place);
                let held: Vec<HeldClosures> = slots
                    .into_iter()
                    .map(|slot| self.closures_of(*caller, slot).clone())
                    .collect();
                holders.add(at as u32, &held);
            }
            self.holders.insert((function, place), holders);
        }
        let found = self.holders[&(function, place)].of(captures);
        found.into_iter().map(|at| callers[at as usize]).collect()
    }

    /// The slots a call passes as parameter `place` of a callee, or its result.
    fn slots_at(&self, caller: FnId, stmt: u32, callee: FnId, place: Option<u16>) -> Vec<Slot> {
        let function = self.program.function(caller);
        let StmtKind::Call { dst, args, .. } = &function.stmts[stmt as usize].kind else {
            return Vec::new();
        };
        let Some(position) = place else {
            return dst.iter().copied().collect();
        };
        let callee = self.program.function(callee);
        let args = &args[function.arguments_of(stmt, args.len(), callee, position)];
        args.iter().filter_map(|arg| arg.slot()).collect()
    }

    /// The line where a top frame's exit goes to a caller the program does not show.
    fn leaving(&self, frame: usize, exit: Exit) -> Option<u32> {
        let id = self.frames[frame].function;
        let function = self.program.function(id);
        if !self.called_from_outside(id) {
            return None;
        }
        let returned = match exit {
            Exit::Return(position, _) => {
                let returned = &self.index.bodies[id as usize].returned;
                returned
                    .iter()
                    .find(|(_, _, at)| *at == position)
                    .map(|(_, stmt, _)| *stmt)
            }
            Exit::Param(position, path) => {
                // The source still on the object the caller passed did not leave.
                let slot = function.params.get(position as usize)?;
                if self.frames[frame].seeded.contains(&Fact::new(*slot, path))
                    || self.ends_in(function.param_types.get(position as usize)?, &path)
                {
                    return None;
                }
                None
            }
            Exit::Free(..) | Exit::Global(..) => return None,
        };
        let stmt = returned
            .and_then(|stmt| function.stmts.get(stmt as usize))
            .or_else(|| function.stmts.first());
        Some(stmt.map_or(0, |stmt| stmt.pos.line))
    }

    /// Whether what is written at a path of an object that code outside the program made
    /// ends there.
    fn ends_in(&self, type_name: &str, path: &Path) -> bool {
        self.models.ending.iter().any(|it| {
            let field = it.field.as_ref();
            let field = field.map(|it| self.program.known_symbol(it).unwrap_or(UNUSED_NAME));
            it.type_name == type_name
                && !self.program.made.contains(&it.unless_made)
                && path.len() > 1
                && in_field(path, field)
        })
    }

    /// The unknowns of some frames.
    fn unknowns(&self, frames: impl IntoIterator<Item = usize>) -> BTreeSet<Unknown> {
        let mut unknowns = BTreeSet::new();
        for frame in frames {
            let frame = &self.frames[frame];
            unknowns.extend(frame.unknowns.iter().cloned());
            let function = self.program.function(frame.function);
            unknowns.extend(
                frame
                    .leaves
                    .iter()
                    .map(|(line, call)| Unknown::LeavesProgram {
                        function: function.name.clone(),
                        line: *line,
                        callee: call.and_then(|call| outside_callee(function, call)),
                    }),
            );
            let lost = frame.lost.iter();
            unknowns.extend(lost.map(|(construct, line)| Unknown::UntrackedValue {
                function: function.name.clone(),
                line: *line,
                construct: (*construct).to_string(),
            }));
        }
        unknowns
    }

    /// Whether code the program does not show may call a body.
    fn called_from_outside(&self, id: FnId) -> bool {
        let function = self.program.function(id);
        // A body without a file is one the frontend added.
        let written = !function.file.is_empty();
        (written && self.index.callers[id as usize].is_empty()) || function.unsure.exposed
    }

    fn new_frame(&mut self, function: FnId) -> usize {
        self.frames.push(Frame {
            function,
            origins: self.tracing.then(FxHashMap::default),
            ..Frame::default()
        });
        self.frames.len() - 1
    }

    /// The facts a caller gets at one call of `callee` when taint leaves the
    /// callee at `exit`.
    fn exit_into_caller(&self, caller: FnId, stmt: u32, callee: FnId, exit: Exit) -> Vec<Fact> {
        let function = self.program.function(caller);
        let kind = &function.stmts[stmt as usize].kind;
        if let (StmtKind::Closure { bindings, .. }, Exit::Free(position, path)) = (kind, exit) {
            let binding = bindings.get(usize::from(position));
            let slot = binding.and_then(|binding| binding.slot());
            return slot.map(|slot| Fact::new(slot, path)).into_iter().collect();
        }
        let StmtKind::Call {
            dst, args, closure, ..
        } = kind
        else {
            return Vec::new();
        };
        let results = self.program.function(callee).results;
        let k = self.query.k;
        match exit {
            Exit::Return(position, path) => dst
                .map(|dst| {
                    if results > 1 {
                        Fact::new(dst, Path::join(&[Step::Result(position)], path.steps(), k))
                    } else {
                        Fact::new(dst, path)
                    }
                })
                .into_iter()
                .collect(),
            Exit::Param(position, path) => {
                let callee = self.program.function(callee);
                args[function.arguments_of(stmt, args.len(), callee, position)]
                    .iter()
                    .filter_map(|arg| arg.slot())
                    .map(|slot| Fact::new(slot, path))
                    .collect()
            }
            Exit::Free(position, path) => closure
                .map(|closure| {
                    Fact::new(
                        closure,
                        Path::join(&[Step::Capture(callee, position)], path.steps(), k),
                    )
                })
                .into_iter()
                .collect(),
            Exit::Global(..) => Vec::new(),
        }
    }

    /// The sources' facts, by the body they hold in, each with its source (the
    /// first source, when several seed the same fact).
    fn seeds(&self) -> BTreeMap<FnId, Vec<(Fact, usize)>> {
        let mut seeds: BTreeMap<FnId, Vec<(Fact, usize)>> = BTreeMap::new();
        for ((function, stmt), call) in &self.matches {
            for source in &call.sources {
                for (target, fact) in self.call_source_facts(*function, *stmt, *source) {
                    seeds.entry(target).or_default().push((fact, *source));
                }
            }
        }
        for (source_index, source) in self.query.sources.iter().enumerate() {
            if !matches!(
                source,
                SourceSpec::Parameter { .. } | SourceSpec::UnknownOrigin | SourceSpec::Named { .. }
            ) {
                continue;
            }
            for (id, function) in self.program.functions.iter().enumerate() {
                for fact in self.body_source_facts(id as FnId, function, source) {
                    seeds
                        .entry(id as FnId)
                        .or_default()
                        .push((fact, source_index));
                }
            }
        }
        for facts in seeds.values_mut() {
            facts.sort_unstable();
            facts.dedup_by_key(|(fact, _)| *fact);
        }
        seeds
    }

    /// The sources of which it is only possible that the query means them: the
    /// call is known by the name it is written with, or a callback's parameter
    /// where a spread can move the callback, the argument can hold another one,
    /// or the call can be to another function.
    fn possible_sources(&self) -> FxHashSet<(FnId, Fact)> {
        let mut possible = FxHashSet::default();
        let mut certain = FxHashSet::default();
        for ((id, stmt), call) in &self.matches {
            for source in &call.sources {
                let function = self.program.function(*id);
                let facts = self.call_source_facts(*id, *stmt, *source);
                if call.possible_sources.contains(source) || self.query.uncertain.contains(source) {
                    possible.extend(facts);
                    continue;
                }
                // One of several functions, or an open call to one of the program.
                let open_call = function.unsure.open.contains(stmt);
                let several = match &function.stmts[*stmt as usize].kind {
                    StmtKind::Call { callees, .. } => {
                        let body = |callee: &Callee| matches!(callee, Callee::Body(_));
                        callees.iter().any(body) && (callees.len() > 1 || open_call)
                    }
                    _ => false,
                };
                let SourceSpec::CallbackParameter { argument, .. } = &self.query.sources[*source]
                else {
                    let filled = matches!(
                        self.query.sources[*source],
                        SourceSpec::CallArgumentPointee { .. }
                    );
                    let facts_of = if several && filled {
                        &mut possible
                    } else {
                        &mut certain
                    };
                    facts_of.extend(facts);
                    continue;
                };
                let shape = function.call_shape(*stmt);
                let position = argument.saturating_add(u16::from(shape.receiver));
                let spread = shape.spread;
                let moved = spread.is_some_and(|first| position >= first);
                let open = spread.is_none() && function.unsure.may.contains(stmt);
                if moved || open || several || facts.len() > 1 {
                    possible.extend(facts);
                } else {
                    certain.extend(facts);
                }
            }
        }
        for source in &self.query.uncertain {
            let source = &self.query.sources[*source];
            if !matches!(source, SourceSpec::Parameter { .. }) {
                continue;
            }
            for (id, function) in self.program.functions.iter().enumerate() {
                let facts = self.body_source_facts(id as FnId, function, source);
                possible.extend(facts.into_iter().map(|fact| (id as FnId, fact)));
            }
        }
        possible.retain(|fact| !certain.contains(fact));
        possible
    }

    /// The facts a call-matched source seeds at one call.
    fn call_source_facts(&self, function_id: FnId, stmt: u32, source: usize) -> Vec<(FnId, Fact)> {
        let k = self.query.k;
        let function = self.program.function(function_id);
        let StmtKind::Call { dst, args, .. } = &function.stmts[stmt as usize].kind else {
            return Vec::new();
        };
        let mut out = Vec::new();
        match &self.query.sources[source] {
            SourceSpec::CallResult { result, .. } => {
                if let Some(dst) = dst {
                    let path = match result {
                        Some(position) => Path::limited([Step::Result(*position)], k),
                        None => Path::EMPTY,
                    };
                    match self.query.parts.get(&source) {
                        None => out.push((function_id, Fact::new(*dst, path))),
                        Some(fields) => {
                            let facts = self.field_facts(*dst, fields);
                            out.extend(facts.map(|fact| (function_id, fact)));
                        }
                    }
                }
            }
            SourceSpec::CallArgumentPointee { argument, .. } => {
                for slot in self.arguments_at(function, stmt, args, *argument) {
                    let filled = filled_in(function, slot, k);
                    out.extend(filled.map(|fact| (function_id, fact)));
                }
            }
            SourceSpec::CallbackParameter {
                argument,
                parameter,
                ..
            } => {
                for slot in self.arguments_at(function, stmt, args, *argument) {
                    for target in self.closures_in(function_id, slot).0 {
                        let body = self.program.function(target);
                        let at = parameter.saturating_add(u16::from(body.receiver));
                        let at = body.unsure.rest.map_or(at, |rest| at.min(rest));
                        if let Some(param) = body.params.get(at as usize) {
                            out.push((target, Fact::whole(*param)));
                        }
                    }
                }
            }
            SourceSpec::Parameter { .. } | SourceSpec::UnknownOrigin | SourceSpec::Named { .. } => {
            }
        }
        out
    }

    /// The slots passed as written argument `argument` of a call, more than one
    /// when a spread can move them.
    fn arguments_at(
        &self,
        function: &FlowFunction,
        stmt: u32,
        args: &[Operand],
        argument: u16,
    ) -> Vec<Slot> {
        let receiver = function.call_shape(stmt).receiver;
        let position = argument.saturating_add(u16::from(receiver));
        if let Some(written) = function.packed.get(&stmt)
            && let Some(at) = usize::from(position).checked_sub(args.len() - 1)
        {
            return written
                .get(at)
                .and_then(|it| it.slot())
                .into_iter()
                .collect();
        }
        let none = FlowFunction::default();
        args[function.arguments_of(stmt, args.len(), &none, position)]
            .iter()
            .filter_map(|arg| arg.slot())
            .collect()
    }

    /// The bodies a slot can hold as a closure, and whether that is all it can
    /// hold. A closure can be copied before it is passed, and a declared function
    /// be kept in a cell.
    fn closures_in(&self, function: FnId, slot: Slot) -> (Vec<FnId>, bool) {
        let mut found = Vec::new();
        let mut all = true;
        let mut seen = FxHashSet::default();
        let mut work = vec![(function, slot)];
        while let Some((id, slot)) = work.pop() {
            if !seen.insert((id, slot)) {
                continue;
            }
            let body = &self.index.bodies[id as usize];
            let function = self.program.function(id);
            if let Some(stmt) = body.closure_of[slot as usize] {
                match &function.stmts[stmt as usize].kind {
                    StmtKind::Closure {
                        function: Some(Callee::Body(target)),
                        ..
                    } => found.push(*target),
                    _ => all = false,
                }
                continue;
            }
            let before = work.len();
            for edge in &body.by_dst[slot as usize] {
                let edge = &body.edges[*edge as usize];
                match (
                    &function.stmts[edge.stmt as usize].kind,
                    body.global_of[edge.src as usize],
                ) {
                    (StmtKind::Copy { .. }, _) => work.push((id, edge.src)),
                    (StmtKind::Load { .. }, Some(global)) => {
                        for (user, cell) in &self.index.global_users[global as usize] {
                            let body = &self.index.bodies[*user as usize];
                            let written = body.by_dst[*cell as usize].iter();
                            work.extend(
                                written.map(|edge| (*user, body.edges[*edge as usize].src)),
                            );
                        }
                    }
                    _ => all = false,
                }
            }
            all &= work.len() > before;
        }
        (found, all)
    }

    /// Whether a slot can hold the closures a fact is below the captured variables of.
    /// What a function writes to its variables goes back to every caller that can have
    /// passed it, and each of them has passed its own.
    fn can_hold(&mut self, id: FnId, fact: Fact) -> bool {
        let captures = captures(&fact.path);
        captures.is_empty() || self.closures_of(id, fact.slot).allows(&captures)
    }

    fn closures_of(&mut self, id: FnId, slot: Slot) -> &HeldClosures {
        let (program, index) = (self.program, self.index);
        let held = self.closures.entry((id, slot));
        held.or_insert_with(|| HeldClosures::new(program, index, id, slot))
    }

    /// The calls whose callback the query asks about, when what they are given
    /// may be a function the program does not show at the call.
    fn hidden_callbacks(&self) -> Vec<Unknown> {
        let mut hidden = Vec::new();
        for ((id, stmt), call) in &self.matches {
            let function = self.program.function(*id);
            let StmtKind::Call { args, .. } = &function.stmts[*stmt as usize].kind else {
                continue;
            };
            for source in &call.sources {
                let SourceSpec::CallbackParameter { argument, .. } = &self.query.sources[*source]
                else {
                    continue;
                };
                let given = self.arguments_at(function, *stmt, args, *argument);
                if given.iter().any(|slot| !self.closures_in(*id, *slot).1) {
                    hidden.push(Unknown::UntrackedValue {
                        function: function.name.clone(),
                        line: function.stmts[*stmt as usize].pos.line,
                        construct: "a callback that is not known".to_string(),
                    });
                }
            }
        }
        hidden
    }

    /// The facts for these properties of the object in a slot.
    fn field_facts(&self, slot: Slot, fields: &[String]) -> impl Iterator<Item = Fact> {
        fields.iter().map(move |field| {
            let field = self.program.known_symbol(field).unwrap_or(UNUSED_NAME);
            Fact::new(
                slot,
                Path::limited([Step::Deref, Step::Field(field)], self.query.k),
            )
        })
    }

    /// The facts a parameter or named source seeds in one body.
    fn body_source_facts(
        &self,
        id: FnId,
        function: &FlowFunction,
        source: &SourceSpec,
    ) -> Vec<Fact> {
        let k = self.query.k;
        let mut out = Vec::new();
        match source {
            SourceSpec::Parameter {
                function: pattern,
                index,
                type_name,
                fields,
            } => {
                let named = |pattern: &Matcher| {
                    let mut names = function.known_names().flat_map(spellings);
                    names.any(|name| {
                        let declared = DeclaredName::new(self.program.declared_name(&name));
                        pattern.matches(&name, &declared)
                    })
                };
                if pattern.as_ref().is_none_or(named) {
                    let receiver = usize::from(function.receiver);
                    for (position, slot) in function.params.iter().enumerate() {
                        if position < receiver && index.is_some() {
                            continue;
                        }
                        let declared = position - receiver.min(position);
                        if index.is_some_and(|index| index as usize != declared) {
                            continue;
                        }
                        if type_name.as_ref().is_some_and(|wanted| {
                            function.param_types.get(position) != Some(wanted)
                                && function.unsure.guessed.get(slot) != Some(wanted)
                        }) {
                            continue;
                        }
                        if fields.is_empty() {
                            out.push(Fact::whole(*slot));
                        }
                        // What takes the parameter as a whole, or a field by a
                        // computed name, gets those no path names too.
                        out.extend(self.field_facts(*slot, fields));
                    }
                }
            }
            SourceSpec::UnknownOrigin => {
                if self.called_from_outside(id) {
                    out.extend(function.params.iter().map(|slot| Fact::whole(*slot)));
                }
                out.extend(
                    function
                        .unsure
                        .outside
                        .iter()
                        .map(|slot| Fact::whole(*slot)),
                );
                for (at, stmt) in function.stmts.iter().enumerate() {
                    let StmtKind::Call {
                        dst,
                        callees,
                        args,
                        builtin: None,
                        ..
                    } = &stmt.kind
                    else {
                        continue;
                    };
                    let at = at as u32;
                    let found = self.matches.get(&(id, at));
                    let external = leaves_program(callees, found);
                    let shape = function.call_shape(at);
                    if shape.translated || shape.settled {
                        continue;
                    }
                    let modelled = found.is_some_and(|call| {
                        call.blocked || (!call.propagators.is_empty() && !call.unmodelled)
                    });
                    if modelled || !(external || function.unsure.open.contains(&at)) {
                        continue;
                    }
                    out.extend(dst.map(Fact::whole));
                    if shape.by_model || found.is_some_and(|call| call.known) {
                        continue;
                    }
                    // An unknown callee can also fill an object it is given, and
                    // those the object refers to.
                    let any = Path::limited([Step::Deref, Step::Property], k);
                    let given = args.iter().filter_map(|arg| arg.slot()).collect();
                    let slots = self.index.bodies[id as usize].stored_in(given);
                    out.extend(
                        slots
                            .into_iter()
                            .filter(|slot| !function.unsure.text.contains(slot))
                            .map(|slot| Fact::new(slot, any)),
                    );
                }
            }
            SourceSpec::Named { names } => {
                let matches = |name: &str| {
                    let lower = name.to_ascii_lowercase();
                    names.iter().any(|wanted| {
                        !wanted.is_empty() && lower.contains(&wanted.to_ascii_lowercase())
                    })
                };
                // A free variable is named after the captured variable, whose
                // taint the closure's bindings already carry in.
                for (slot, name) in &function.names {
                    if function.free.contains(slot) || !matches(name) {
                        continue;
                    }
                    let path = if function.addresses.contains(slot) {
                        Path::limited([Step::Deref], k)
                    } else {
                        Path::EMPTY
                    };
                    out.push(Fact::new(*slot, path));
                }
                for (slot, name) in &function.globals {
                    let short = name.rsplit(['.', '#']).next().unwrap_or(name);
                    if matches(short) {
                        out.push(Fact::new(*slot, Path::limited([Step::Deref], k)));
                    }
                }
                let body = &self.index.bodies[id as usize];
                for (sym, loads) in &body.field_loads {
                    if matches(self.program.symbol_name(*sym)) {
                        out.extend(loads.iter().map(|dst| Fact::whole(*dst)));
                    }
                }
                // A field read through its address: what the address points to.
                for (sym, addrs) in &body.field_addrs {
                    if matches(self.program.symbol_name(*sym)) {
                        out.extend(
                            addrs
                                .iter()
                                .map(|dst| Fact::new(*dst, Path::limited([Step::Deref], k))),
                        );
                    }
                }
            }
            SourceSpec::CallResult { .. }
            | SourceSpec::CallArgumentPointee { .. }
            | SourceSpec::CallbackParameter { .. } => {}
        }
        out
    }

    /// Counts one step against the body's unit and the run deadline; true when
    /// either has run out.
    fn out_of_budget(&mut self, function: FnId) -> bool {
        if self.deadline_passed {
            return true;
        }
        let unit = self.index.unit_of[function as usize] as usize;
        if self.exhausted[unit] {
            return true;
        }
        self.unit_steps[unit] += 1;
        if self.unit_steps[unit] > self.query.unit_budget {
            self.exhausted[unit] = true;
            return true;
        }
        self.steps += 1;
        if self.steps.is_multiple_of(4096)
            && let Some(deadline) = self.query.deadline
            && Instant::now() >= deadline
        {
            self.deadline_passed = true;
            return true;
        }
        false
    }

    /// Whether a slot of a body holds a kind of value the query does not track.
    fn untracked(&self, function: FnId, slot: Slot) -> bool {
        let classes = &self.program.function(function).classes;
        classes
            .get(slot as usize)
            .is_some_and(|class| self.query.untracked.contains_class(*class))
    }

    /// Adds a fact to a frame unless it or a shorter path that covers it is
    /// there, or it is a whole value of an untracked kind; returns whether it was
    /// added.
    fn add(&mut self, frame: usize, fact: Fact, origin: Origin) -> bool {
        if fact.path.is_empty() && self.untracked(self.frames[frame].function, fact.slot) {
            return false;
        }
        if self.origins && !fact.path.is_empty() {
            let function = self.program.function(self.frames[frame].function);
            if function.unsure.text.contains(&fact.slot) {
                return false;
            }
        }
        let id = self.frames[frame].function;
        if !self.program.function(id).can_have(fact.slot, &fact.path) || self.in_given(id, fact) {
            return false;
        }
        if let Some(Step::Capture(captured, _)) = fact.path.steps().first()
            && let Some(stmt) = self.index.bodies[id as usize].closure_of[fact.slot as usize]
            && let StmtKind::Closure {
                function: Some(Callee::Body(made)),
                ..
            } = &self.program.function(id).stmts[stmt as usize].kind
            && made != captured
            && self.index.bodies[id as usize].by_dst[fact.slot as usize]
                .iter()
                .all(|edge| self.index.bodies[id as usize].edges[*edge as usize].stmt == stmt)
        {
            // The value is this closure, and has the variables of no other.
            return false;
        }
        if let Some(value) = fact.path.behind() {
            // No fact of a value says what is behind it, but one of a value around it does.
            let facts = &self.frames[frame].facts;
            let around = |len| Path::join(&value[..len], &[Step::Behind], self.query.k);
            if (0..=value.len()).any(|len| facts.contains(&Fact::new(fact.slot, around(len)))) {
                return false;
            }
        } else if self.holds(frame, fact) {
            if self.frames[frame].facts.contains(&fact) || !self.is_kept(frame, fact, origin) {
                return false;
            }
            self.frames[frame].kept.insert(fact);
        }
        let frame = &mut self.frames[frame];
        frame.facts.insert(fact);
        if let Some(origins) = frame.origins.as_mut() {
            origins.insert(fact, (origin, self.batch));
        }
        true
    }

    /// Whether a fact stays that a wider one covers: what a function called by the library
    /// writes below an object, and what follows from it.
    fn is_kept(&mut self, frame: usize, fact: Fact, origin: Origin) -> bool {
        if !fact.path.has_memory_step() {
            return false;
        }
        match origin {
            Origin::Move { from, .. } => self.frames[frame].kept.contains(&from),
            Origin::CallReturn { stmt, .. } => {
                let function = self.program.function(self.frames[frame].function);
                let assumed = matches!(
                    &function.stmts[stmt as usize].kind,
                    StmtKind::Call { algorithm: Algorithm::Assumed, callees, .. }
                        if !callees.is_empty()
                );
                assumed || self.returned_kept.contains(&fact)
            }
            _ => false,
        }
    }

    /// The body that a called function value is, where a frame was entered with a variable
    /// that this function has captured: in that frame it is no other.
    fn function_entered_with(&mut self, frame: usize, id: FnId, closure: Slot) -> Option<FnId> {
        let (place, path) = match self.frames[frame].entry? {
            Entry::Param(position, path) => (FunctionFrom::Param(position), path),
            Entry::Free(position, path) => (FunctionFrom::Free(position), path),
        };
        let body = *captures(&path).first()?;
        let (program, index) = (self.program, self.index);
        let from = self.functions_from.entry((id, closure));
        let from = from.or_insert_with(|| function_from(program, index, id, closure));
        (*from == Some(place)).then_some(body)
    }

    /// Whether a fact is on a part of all that a library function passes on. That is one
    /// value for every object it is given, and of which of them the part is, is not known.
    /// What is written there is reported, and not followed into all the others.
    fn in_given(&self, id: FnId, fact: Fact) -> bool {
        if fact.path.is_empty() {
            return false;
        }
        let stmts = &self.program.function(id).stmts;
        let mut results = self.index.bodies[id as usize].results[fact.slot as usize].iter();
        results.any(|stmt| {
            let StmtKind::Call { builtin, .. } = &stmts[*stmt as usize].kind else {
                return false;
            };
            builtin.as_deref() == Some(GIVEN)
        })
    }

    /// Closes a frame over new facts: every fact the body's moves, calls and
    /// returns derive from them. A traced re-run is not counted against the
    /// budgets: it repeats work the budgets already allowed.
    fn close(&mut self, frame: usize, start: Vec<Arrival>, top: bool) {
        let function_id = self.frames[frame].function;
        let index = self.index;
        let query = self.query;
        let body = &index.bodies[function_id as usize];
        let k = query.k;
        let function = self.program.function(function_id);
        if !start.is_empty() {
            for (line, construct) in &function.unsure.untracked {
                self.frames[frame].unknowns.insert(Unknown::UntrackedValue {
                    function: function.name.clone(),
                    line: *line,
                    construct: construct.clone(),
                });
            }
        }
        let return_sink = if top {
            query
                .sinks
                .iter()
                .position(|sink| *sink == SinkSpec::Return)
        } else {
            None
        };
        let mut derived: Vec<(Fact, Origin)> = Vec::new();
        // Written facts that another fact of the slot covers.
        let mut covered: FxHashMap<Fact, u32> = FxHashMap::default();
        for (fact, written) in &start {
            if let Some(line) = *written {
                self.report_write(frame, function_id, *fact, None, line, true, false);
            }
        }
        let mut work: VecDeque<Fact> = start.into_iter().map(|(fact, _)| fact).collect();
        while let Some(fact) = work.pop_front() {
            if !self.tracing && self.out_of_budget(function_id) {
                let unknown = if self.deadline_passed {
                    Unknown::Deadline
                } else {
                    let unit = index.unit_of[function_id as usize] as usize;
                    Unknown::UnitBudget(index.units[unit].clone())
                };
                self.frames[frame].unknowns.insert(unknown);
                return;
            }
            let slot = fact.slot as usize;
            let behind = fact.path.behind();
            if let Some(value) = behind {
                self.fill_behind(frame, fact, value, &mut derived);
            }
            // Moves out of the fact's slot.
            let settled = fact.path.steps().first() == Some(&Step::Settled);
            for edge_id in body.by_src[slot].iter().filter(|_| behind.is_none()) {
                let edge = &body.edges[*edge_id as usize];
                if settled && function.unsure.awaited.contains(&edge.stmt) {
                    continue;
                }
                if let Some(mut path) =
                    forward(&fact.path, edge.src_path.steps(), edge.dst_path.steps(), k)
                {
                    if path.steps() == [Step::Deref] && function.refers_to_object(edge.dst) {
                        // The properties of one object are copied to another,
                        // not the objects they refer to.
                        path = Path::limited([Step::Deref, Step::Property], k);
                    }
                    derived.push((
                        Fact::new(edge.dst, path),
                        Origin::Move {
                            from: fact,
                            stmt: edge.stmt,
                        },
                    ));
                }
            }
            if behind.is_none() {
                move_back(body, fact, k, &mut derived);
                self.share_with_arguments(function_id, fact, &mut derived);
            }
            let keeps = self.frames[frame].kept.contains(&fact);
            // Leaving the body.
            // What is behind an object that a body only got is still there when it gives
            // the object back.
            let entry = self.frames[frame].entry;
            let given = entry.is_some_and(|entry| match entry {
                Entry::Param(_, path) | Entry::Free(_, path) => path.behind().is_some(),
            });
            let returns = body.returns[slot].iter();
            for (stmt, position) in returns.filter(|_| behind.is_none() || given) {
                self.frames[frame].leave(Exit::Return(*position, fact.path));
                if behind.is_some() {
                    continue;
                }
                if let Some(sink) = return_sink {
                    self.frames[frame].hits.push(Hit {
                        sink,
                        stmt: *stmt,
                        fact,
                        argument: None,
                    });
                }
            }
            if fact.path.has_memory_step() {
                let param = body.param_of[slot].map(|at| Exit::Param(at, fact.path));
                let free = body.free_of[slot].map(|at| Exit::Free(at, fact.path));
                for exit in param.into_iter().chain(free) {
                    let place = match exit {
                        Exit::Free(at, _) => at + function.params.len() as u16,
                        Exit::Param(at, _) | Exit::Return(at, _) => at,
                        Exit::Global(..) => continue,
                    };
                    if let Some(write) = captured_write(&fact.path, k) {
                        let frame = &mut self.frames[frame];
                        if let btree_map::Entry::Vacant(new) = frame.captured_writes.entry(write) {
                            new.insert(fact);
                            frame.undelivered.push(write);
                        }
                        // A closure that the body puts there is new to the caller.
                        if !index
                            .shared_objects
                            .stores_closure(function_id, place, &fact.path)
                        {
                            continue;
                        }
                    }
                    self.frames[frame].leave(exit);
                    if keeps {
                        self.frames[frame].kept_exits.insert(exit);
                    }
                }
            }
            if let Some(global) = body.global_of[slot]
                && matches!(fact.path.steps().first(), Some(Step::Deref | Step::Behind))
            {
                self.frames[frame].leave(Exit::Global(global, fact.path));
            }
            // Calls.
            for (stmt, position) in body.arg_uses[slot].iter().filter(|_| behind.is_none()) {
                self.call(
                    frame,
                    function_id,
                    *stmt,
                    Some(*position),
                    fact,
                    &mut derived,
                );
            }
            for (stmt, position) in body.packed_uses[slot].iter().filter(|_| behind.is_none()) {
                self.reach_sinks(frame, function_id, *stmt, *position, fact);
            }
            for stmt in body.closure_uses[slot].iter().filter(|_| behind.is_none()) {
                self.call(frame, function_id, *stmt, None, fact, &mut derived);
            }
            for (fact, origin) in derived.drain(..) {
                if !function.can_have(fact.slot, &fact.path) {
                    continue; // There is no such place, so nothing was written.
                }
                // Before the fact is added, and the lookup only for a write.
                let written = (!self.tracing)
                    .then(|| self.written(function_id, fact, origin))
                    .flatten()
                    .and_then(|(line, stmt)| {
                        let new =
                            !self.came_with(frame, fact) || writes_to_part(body, function, origin);
                        // A source can have put such a value there before. Who keeps the
                        // object outside gets this one too.
                        let kept = self.keeps && is_store(function, origin);
                        (new || kept).then_some((line, stmt, new, kept))
                    });
                let added = self.add(frame, fact, origin);
                if added {
                    work.push_back(fact);
                }
                self.keep_captured_write(frame, fact, origin, added);
                if let Some((line, stmt, new, kept)) = written {
                    self.report_write(frame, function_id, fact, stmt, line, new, kept);
                    // A write behind an object goes to all of its names by itself.
                    let behind =
                        matches!(origin, Origin::Move { from, .. } if from.path.behind().is_some());
                    if added || behind {
                        continue;
                    }
                    if covered.len() < MAX_COVERED {
                        covered.entry(fact).or_insert(line);
                    } else {
                        self.frames[frame].lose(SHARED_OBJECT, line);
                    }
                }
            }
        }
        self.report_covered(frame, covered);
    }

    /// Follows what a library function wrote behind a value: into each object that is stored
    /// there, at whatever depth. The value itself did not change.
    fn fill_behind(
        &mut self,
        frame: usize,
        fact: Fact,
        value: &[Step],
        derived: &mut Vec<(Fact, Origin)>,
    ) {
        let id = self.frames[frame].function;
        let index = self.index;
        let body = &index.bodies[id as usize];
        let k = self.query.k;
        let function = self.program.function(id);
        let at = |slot: Slot, before: &[Step], rest: &[Step], last: Step| {
            let steps = before.iter().chain(rest).chain(std::slice::from_ref(&last));
            Fact::new(slot, Path::limited(steps.copied(), k))
        };
        let edges = |ids: &'p [u32]| ids.iter().map(|id| &body.edges[*id as usize]);
        let text = &function.unsure.text;
        for edge in edges(&body.by_dst[fact.slot as usize]) {
            let (to, from) = (edge.dst_path.steps(), edge.src_path.steps());
            let captured = matches!(to.get(value.len()), Some(Step::Capture(..)));
            if text.contains(&edge.src) || captured || !same_steps(value, to) {
                continue;
            }
            let origin = Origin::Move {
                from: fact,
                stmt: edge.stmt,
            };
            let rest = value.get(to.len()..).unwrap_or_default();
            derived.push((at(edge.src, from, rest, Step::Behind), origin));
            // Where all of the object is tracked already, only this says that what is
            // stored there is written to.
            if !edge.alias {
                let filled = [Step::Deref, Step::Elem].map(|last| at(edge.src, from, rest, last));
                derived.extend(filled.map(|fact| (fact, origin)));
            }
        }
        // An object is also stored there through another name of the place, or another
        // read of it.
        for edge in edges(&body.by_src[fact.slot as usize]) {
            let (to, from) = (edge.dst_path.steps(), edge.src_path.steps());
            if text.contains(&edge.dst) || !same_steps(value, from) {
                continue;
            }
            let kind = &function.stmts[edge.stmt as usize].kind;
            if matches!(kind, StmtKind::Store { .. }) && !body.is_local(edge.dst) {
                // Another place has the object from then on, and all that uses that one.
                if !self.tracing {
                    let line = function.stmts[edge.stmt as usize].pos.line;
                    self.frames[frame].lose(SHARED_OBJECT, line);
                }
                continue;
            }
            if let (StmtKind::Closure { .. }, [Step::Capture(target, at)]) = (kind, to) {
                self.enter_behind(
                    frame,
                    id,
                    edge.stmt,
                    fact,
                    fact,
                    (*target, *at),
                    true,
                    derived,
                );
                self.report_installer(frame, id, edge, (*target, *at), value);
            }
            let origin = Origin::Move {
                from: fact,
                stmt: edge.stmt,
            };
            let rest = value.get(from.len()..).unwrap_or_default();
            derived.push((at(edge.dst, to, rest, Step::Behind), origin));
        }
        // And by a function that gets the object.
        for (stmt, position) in &body.arg_uses[fact.slot as usize] {
            if function.call_shape(*stmt).installs && !self.tracing {
                let line = function.stmts[*stmt as usize].pos.line;
                self.frames[frame].lose(SHARED_OBJECT, line);
            }
            let StmtKind::Call { callees, .. } = &function.stmts[*stmt as usize].kind else {
                continue;
            };
            for callee in callees {
                if let Callee::Body(target) = callee {
                    let callee = self.program.function(*target);
                    for at in function.parameters_of(*stmt, *position, callee) {
                        let target = (*target, at);
                        self.enter_behind(frame, id, *stmt, fact, fact, target, false, derived);
                    }
                }
            }
        }
        if let [Step::Capture(target, at), rest @ ..] = value {
            for stmt in &body.closure_uses[fact.slot as usize] {
                let steps = rest.iter().chain(&[Step::Behind]).copied();
                let inside = Fact::new(fact.slot, Path::limited(steps, k));
                self.enter_behind(
                    frame,
                    id,
                    *stmt,
                    fact,
                    inside,
                    (*target, *at),
                    true,
                    derived,
                );
            }
        }
        if !self.tracing
            && let Some(line) = self.shared_by_library(id, fact.slot, value)
        {
            self.frames[frame].lose(RETURNED_OBJECT, line);
        }
        // One that made it can still have what it stored there.
        for stmt in &body.results[fact.slot as usize] {
            let StmtKind::Call { callees, .. } = &function.stmts[*stmt as usize].kind else {
                continue;
            };
            let kept = callees.iter().any(|callee| match callee {
                Callee::Body(target) => !index.shared_objects.is_own_result(*target, value),
                Callee::External(_) => false,
            });
            if kept && !self.tracing {
                let line = function.stmts[*stmt as usize].pos.line;
                self.frames[frame].lose(RETURNED_OBJECT, line);
            }
        }
    }

    /// The line where a library function gave back a value that shares memory with an object
    /// it was given (`pointer.Load()`), or put another object into it (`pointer.Store(e)`), or
    /// it into another one. What is written behind the value is then also behind that object.
    fn shared_by_library(&self, id: FnId, slot: Slot, value: &[Step]) -> Option<u32> {
        let function = self.program.function(id);
        let body = &self.index.bodies[id as usize];
        let shares = |stmt: u32, given: &dyn Fn(Given) -> bool| {
            let StmtKind::Call { args, .. } = &function.stmts[stmt as usize].kind else {
                return false;
            };
            let matched = self.matches.get(&(id, stmt));
            let mut moves = matched.into_iter().flat_map(|matched| &matched.propagators);
            moves.any(|it| {
                let taken = || self.taken_objects(function, stmt, args, it.from, it.from_field);
                !it.fresh && given(it.to) && taken().iter().any(|taken| taken.slot != slot)
            })
        };
        let result = |to: Given| match to {
            Given::Result => true,
            Given::OneResult(at) => value.first().is_none_or(|it| *it == Step::Result(at)),
            _ => false,
        };
        let results = body.results[slot as usize].iter().copied();
        let mut results = results.filter(|stmt| shares(*stmt, &result));
        let mut uses = body.arg_uses[slot as usize].iter().copied();
        // Where a library function put the value into another object it was given.
        let puts = |stmt: u32| {
            let StmtKind::Call { args, .. } = &function.stmts[stmt as usize].kind else {
                return false;
            };
            let receiver = usize::from(function.call_shape(stmt).receiver);
            let matched = self.matches.get(&(id, stmt));
            let mut moves = matched.into_iter().flat_map(|matched| &matched.propagators);
            moves.any(|it| {
                let argument = |at: usize| args.get(at).and_then(|arg| arg.slot());
                let into = match it.to {
                    Given::Argument(at) => argument(usize::from(at) + receiver),
                    Given::Receiver if receiver > 0 => argument(0),
                    _ => None,
                };
                let taken = self.taken_objects(function, stmt, args, it.from, it.from_field);
                !it.fresh
                    && into.is_some_and(|into| into != slot)
                    && taken.iter().any(|taken| taken.slot == slot)
            })
        };
        let mut given = body.arg_uses[slot as usize].iter().map(|(stmt, _)| *stmt);
        let found = results.next().or_else(|| given.find(|stmt| puts(*stmt)));
        let found = found.or_else(|| {
            let used = uses.find(|(stmt, position)| {
                let receiver = u16::from(function.call_shape(*stmt).receiver);
                shares(*stmt, &|to| match to {
                    Given::Argument(at) => at + receiver == *position,
                    Given::Arguments => *position >= receiver,
                    Given::Receiver => receiver > 0 && *position == 0,
                    Given::Result | Given::OneResult(_) => false,
                })
            });
            used.map(|(stmt, _)| stmt)
        });
        found.map(|stmt| function.stmts[stmt as usize].pos.line)
    }

    /// Reports a write behind a variable where a closure stores what it is given there, and
    /// the closure goes to where its calls are not seen.
    fn report_installer(
        &mut self,
        frame: usize,
        id: FnId,
        edge: &Edge,
        (target, at): (FnId, u16),
        value: &[Step],
    ) {
        if self.tracing {
            return;
        }
        let line = self.program.function(id).stmts[edge.stmt as usize].pos.line;
        if target == NO_BODY {
            // What it does with the variable is not known.
            self.frames[frame].lose(SHARED_OBJECT, line);
            return;
        }
        let shared = &self.index.shared_objects;
        let params = self.program.function(target).params.len() as u16;
        let body = &self.index.bodies[id as usize];
        let slot = edge.dst as usize;
        let elsewhere = !body.arg_uses[slot].is_empty()
            || !body.returns[slot].is_empty()
            || !body.by_src[slot].is_empty();
        if elsewhere && params > 0 && shared.stores_below(target, params + at, value) {
            self.frames[frame].lose(SHARED_OBJECT, line);
        }
    }

    /// Follows a write behind a value into a body that may store an object there: below a
    /// parameter, or below a variable it captured where the closure is made.
    #[allow(clippy::too_many_arguments)]
    fn enter_behind(
        &mut self,
        frame: usize,
        id: FnId,
        stmt: u32,
        fact: Fact,
        inside: Fact,
        (target, at): (FnId, u16),
        captured: bool,
        derived: &mut Vec<(Fact, Origin)>,
    ) {
        let value = inside.path.behind().unwrap_or_default();
        if target == NO_BODY {
            return;
        }
        let place = if captured {
            at + self.program.function(target).params.len() as u16
        } else {
            at
        };
        let shared = &self.index.shared_objects;
        if !shared.stores_below(target, place, value) && !shared.lends(target, place) {
            return;
        }
        let path = Path::join(entry_path(value).steps(), &[Step::Behind], self.query.k);
        let entry = if captured {
            Entry::Free(at, path)
        } else {
            Entry::Param(at, path)
        };
        self.enter(frame, id, stmt, fact, (target, entry), derived);
    }

    /// Whether all of a value is tracked in a summary that was entered with a part of an
    /// object, or with what a closure captured: what is known of it outside may only be that
    /// something was written to it.
    fn is_cut(&self, frame: usize, fact: Fact) -> bool {
        let entry = self.frames[frame].entry;
        let within = entry.is_some_and(|entry| match entry {
            Entry::Param(_, path) => !path.is_empty(),
            Entry::Free(..) => true,
        });
        within && fact.path.is_empty()
    }

    /// Notes a write to a captured variable that the body loses sight of: where all of the
    /// function is tracked already, and where the path to it is cut.
    fn keep_captured_write(&mut self, frame: usize, fact: Fact, origin: Origin, added: bool) {
        let k = self.query.k;
        let (Origin::CallReturn { from, stmt } | Origin::Move { from, stmt }) = origin else {
            return;
        };
        let write = match captured_write(&fact.path, k) {
            Some(write) => {
                let known = self.frames[frame].facts.contains(&fact);
                Some(write).filter(|_| !added && !known)
            }
            // Where the closure is made, the variable is the body's own.
            None => {
                let function = self.program.function(self.frames[frame].function);
                let kind = &function.stmts[stmt as usize].kind;
                let cut = matches!(origin, Origin::Move { .. })
                    && !matches!(kind, StmtKind::Closure { .. });
                captured_write(&from.path, k).filter(|_| cut)
            }
        };
        let frame = &mut self.frames[frame];
        if let Some(write) = write
            && let btree_map::Entry::Vacant(new) = frame.captured_writes.entry(write)
        {
            new.insert(from);
            frame.undelivered.push(write);
        }
    }

    /// Whether a slot has a fact already, as it is or, since anything can be
    /// awaited, as a promise of it or without one.
    fn came_with(&self, frame: usize, fact: Fact) -> bool {
        let facts = &self.frames[frame].facts;
        let other = match fact.path.steps() {
            [Step::Settled, rest @ ..] => Path::join(&[], rest, self.query.k),
            steps => Path::join(&[Step::Settled], steps, self.query.k),
        };
        facts.contains(&fact) || facts.contains(&Fact::new(fact.slot, other))
    }

    /// The line where a move wrote a fact below an object the slot refers to,
    /// with the call that did, or none when the fact came with the slot's value.
    fn written(&self, id: FnId, fact: Fact, origin: Origin) -> Option<(u32, Option<u32>)> {
        if !fact.path.has_memory_step() {
            return None;
        }
        let stmts = &self.program.function(id).stmts;
        let (stmt, call) = match origin {
            Origin::Move { from, stmt } => match &stmts[stmt as usize].kind {
                StmtKind::Store { .. } => (stmt, None),
                // Below a captured variable too: a bound method writes to its object.
                StmtKind::Load { dst, .. }
                | StmtKind::Copy { dst, .. }
                | StmtKind::Closure { dst, .. }
                    if *dst == from.slot =>
                {
                    (stmt, None)
                }
                _ => return None,
            },
            // What only went through the callee was there before.
            Origin::CallReturn { from, stmt } if from.slot != fact.slot => (stmt, Some(stmt)),
            // All that a library function passes on is one value: what comes back
            // below it was written there.
            Origin::CallReturn { from, stmt }
                if from.path.is_empty()
                    && matches!(
                        &stmts[stmt as usize].kind,
                        StmtKind::Call {
                            algorithm: Algorithm::Assumed,
                            ..
                        }
                    ) =>
            {
                (stmt, Some(stmt))
            }
            // A library function wrote to another object it was given.
            Origin::External { from, stmt } if from.slot != fact.slot => {
                match &stmts[stmt as usize].kind {
                    StmtKind::Call { dst, .. } if *dst != Some(fact.slot) => (stmt, Some(stmt)),
                    _ => return None,
                }
            }
            _ => return None,
        };
        Some((stmts[stmt as usize].pos.line, call))
    }

    /// Reports a write of a fact below an object that another place can hold,
    /// where the fact is not followed. `by` is the call that wrote it.
    /// `kept` is for the objects code outside the program keeps, and `new` for all others.
    #[expect(clippy::too_many_arguments, reason = "what is known of one write")]
    fn report_write(
        &mut self,
        frame: usize,
        id: FnId,
        fact: Fact,
        by: Option<u32>,
        line: u32,
        new: bool,
        kept: bool,
    ) {
        let index = self.index;
        let shared = &index.shared_objects;
        let body = &index.bodies[id as usize];
        let k = self.query.k;
        // A write through the address of a part is one to the object it is of.
        let mut work = vec![fact];
        let mut seen = FxHashSet::default();
        while let Some(fact) = work.pop() {
            if !seen.insert(fact) {
                continue;
            }
            if kept {
                self.write_to_kept(frame, id, fact.slot, line);
            }
            if new {
                self.write_to_results(shared, frame, id, fact, by, line);
                self.write_below_arguments(shared, frame, id, fact, line);
            }
            for edge in &body.by_dst[fact.slot as usize] {
                let edge = &body.edges[*edge as usize];
                if edge.alias
                    && let Some(path) =
                        forward(&fact.path, edge.dst_path.steps(), edge.src_path.steps(), k)
                {
                    work.push(Fact::new(edge.src, path));
                }
            }
        }
    }

    /// Reports a write to an object that a call gave and code outside the program keeps.
    fn write_to_kept(&mut self, frame: usize, id: FnId, slot: Slot, line: u32) {
        let function = self.program.function(id);
        for call in &self.index.bodies[id as usize].results[slot as usize] {
            if function.call_shape(*call).kept {
                self.frames[frame].leaves.insert((line, Some(*call)));
            }
        }
    }

    /// Reports a write below what a call returned, unless call `by` gave the
    /// fact: the callee can hold the same object, and so can code the program
    /// does not show. Following the write there would multiply the facts of a
    /// large program.
    fn write_to_results(
        &mut self,
        shared: &SharedObjects,
        frame: usize,
        id: FnId,
        fact: Fact,
        by: Option<u32>,
        line: u32,
    ) {
        let function = self.program.function(id);
        // Below an object the returned one refers to.
        let steps = fact.path.steps().iter();
        let inside = steps.filter(|step| step.is_memory()).count() > 1;
        for stmt in &self.index.bodies[id as usize].results[fact.slot as usize] {
            let StmtKind::Call {
                callees,
                args,
                builtin,
                ..
            } = &function.stmts[*stmt as usize].kind
            else {
                continue;
            };
            if let Some(builtin) = builtin {
                // A function the library called wrote to what the library was given.
                if builtin == GIVEN {
                    self.frames[frame].lose(SHARED_OBJECT, line);
                }
                continue;
            }
            let shape = function.call_shape(*stmt);
            if Some(*stmt) == by || shape.translated || shape.kept {
                continue;
            }
            let kept = callees.iter().any(|callee| {
                let Callee::Body(target) = callee else {
                    return false;
                };
                match shared.returned(*target) {
                    Returned::Shared => true,
                    Returned::NewOutside => inside,
                    Returned::New => false,
                }
            });
            let outside = is_external(callees) || function.unsure.open.contains(stmt);
            let matched = self.matches.get(&(id, *stmt));
            // What a model says of a type is not certain of the object.
            let claimed = shape.by_name && shape.by_model;
            let passes = !claimed && matched.is_some_and(|matched| !matched.propagators.is_empty());
            let text = |arg: &Operand| {
                arg.slot()
                    .is_none_or(|slot| function.unsure.text.contains(&slot))
            };
            // A library function that returns a part of what it was given.
            let part = passes && shape.shares && !args.iter().all(text);
            if kept || part {
                self.frames[frame].lose(RETURNED_OBJECT, line);
            } else if outside
                && !passes
                && matched.is_none_or(|matched| !matched.known && !matched.blocked)
                && !shape.settled
            {
                self.frames[frame].leaves.insert((line, Some(*stmt)));
            }
        }
    }

    /// Reports covered writes to an object that no fact reaches where the slot
    /// got it from: the slot can hold the tracked value or that object.
    fn report_covered(&mut self, frame: usize, covered: FxHashMap<Fact, u32>) {
        let id = self.frames[frame].function;
        let body = &self.index.bodies[id as usize];
        let text = &self.program.function(id).unsure.text;
        let mut derived = Vec::new();
        let mut first: Option<u32> = None;
        for (fact, line) in covered {
            move_back(body, fact, self.query.k, &mut derived);
            // What a library function gave back shares memory with what it was given.
            self.share_with_arguments(id, fact, &mut derived);
            let unseen = derived
                .drain(..)
                .any(|(fact, _)| !text.contains(&fact.slot) && !self.may_hold(frame, fact));
            if unseen {
                first = Some(first.map_or(line, |first| first.min(line)));
            }
        }
        if let Some(line) = first {
            self.frames[frame].lose(SHARED_OBJECT, line);
        }
    }

    /// Reports a write below a property where a callee may have stored an object
    /// of its own arguments: its summary is told the property only.
    fn write_below_arguments(
        &mut self,
        shared: &SharedObjects,
        frame: usize,
        id: FnId,
        fact: Fact,
        line: u32,
    ) {
        let kept = entry_path(fact.path.steps());
        let below = fact.path.steps()[kept.len()..].iter();
        let Some(step) = kept
            .steps()
            .last()
            .filter(|_| below.clone().any(|step| step.is_memory()))
        else {
            return;
        };
        let at = StoredAt::of(*step);
        let function = self.program.function(id);
        for (stmt, position) in &self.index.bodies[id as usize].arg_uses[fact.slot as usize] {
            let StmtKind::Call { callees, .. } = &function.stmts[*stmt as usize].kind else {
                continue;
            };
            let stored = callees.iter().any(|callee| {
                let Callee::Body(target) = callee else {
                    return false;
                };
                let callee = self.program.function(*target);
                let mut parameters = function.parameters_of(*stmt, *position, callee);
                parameters.any(|position| shared.stores_at(*target, position, at))
            });
            if stored {
                self.frames[frame].lose(SHARED_OBJECT, line);
                return;
            }
        }
    }

    /// Whether a slot is the receiver of a library function without a model, at the
    /// statement for what that function passes on. A router is not what its handlers
    /// get. That the value went there is reported.
    fn stays_in_receiver(&self, id: FnId, stmt: u32, slot: Slot) -> bool {
        let function = self.program.function(id);
        let Some(library) = function.call_shape(stmt).given_to else {
            return false;
        };
        let StmtKind::Call { args, .. } = &function.stmts[library as usize].kind else {
            return false;
        };
        let modelled = self.matches.get(&(id, library)).is_some_and(|matched| {
            matched.blocked || matched.known || !matched.propagators.is_empty()
        });
        !modelled
            && function.call_shape(library).receiver
            && args.first().and_then(|arg| arg.slot()) == Some(slot)
    }

    /// What is written to the result of a library function that works on its
    /// arguments (`json.NewEncoder(&buf)`) reaches them.
    fn share_with_arguments(&self, id: FnId, fact: Fact, derived: &mut Vec<(Fact, Origin)>) {
        if !fact.path.has_memory_step() {
            return;
        }
        let function = self.program.function(id);
        for stmt in &self.index.bodies[id as usize].results[fact.slot as usize] {
            let matched = self.matches.get(&(id, *stmt));
            let StmtKind::Call { args, .. } = &function.stmts[*stmt as usize].kind else {
                continue;
            };
            let Some(matched) = matched else {
                continue;
            };
            let origin = Origin::External {
                from: fact,
                stmt: *stmt,
            };
            for it in &matched.propagators {
                let steps = fact.path.steps();
                let part = match it.to {
                    Given::Result => Some(steps),
                    Given::OneResult(at) => steps.strip_prefix(&[Step::Result(at)]),
                    _ => None,
                };
                let part = part.map(|steps| Path::join(&[], steps, self.query.k));
                if it.fresh || !part.is_some_and(|part| in_field(&part, it.to_field)) {
                    continue;
                }
                let reached = self.taken_objects(function, *stmt, args, it.from, it.from_field);
                let slots: BTreeSet<Slot> = reached.iter().map(|fact| fact.slot).collect();
                let deep = slots
                    .into_iter()
                    .filter(|slot| function.is_filled_deeply(*slot));
                let behind = Path::limited([Step::Behind], self.query.k);
                let behind = deep.map(|slot| Fact::new(slot, behind));
                derived.extend(reached.into_iter().chain(behind).map(|fact| (fact, origin)));
            }
        }
    }

    /// Where a value goes that a function gave back to the library function calling it:
    /// where a table sends what that one gets, or else into its results and the object it
    /// is a method of.
    fn given_back(&self, id: FnId, stmt: u32) -> Vec<Fact> {
        let function = self.program.function(id);
        let StmtKind::Call { dst, args, .. } = &function.stmts[stmt as usize].kind else {
            return Vec::new();
        };
        let k = self.query.k;
        let first = usize::from(function.call_shape(stmt).receiver);
        let objects = |args: &[Operand]| -> Vec<Fact> {
            let slots = args.iter().filter_map(|arg| arg.slot());
            let slots = slots.filter(|slot| !function.unsure.text.contains(slot));
            slots
                .flat_map(|slot| pointed_to(function, slot, k))
                .collect()
        };
        let matched = self.matches.get(&(id, stmt));
        let moves = matched.into_iter().flat_map(|matched| &matched.propagators);
        let mut said = moves
            .filter(|it| it.from == Taken::Any && it.from_field.is_none())
            .peekable();
        let mut to: Vec<Fact> = dst.iter().map(|dst| Fact::whole(*dst)).collect();
        if said.peek().is_none() {
            to.extend(objects(args.get(..first).unwrap_or_default()));
        }
        for it in said {
            to.extend(match it.to {
                Given::Receiver => objects(args.get(..first).unwrap_or_default()),
                Given::Arguments => objects(args.get(first..).unwrap_or_default()),
                Given::Argument(at) => {
                    let slots = self.arguments_at(function, stmt, args, at).into_iter();
                    slots
                        .flat_map(|slot| pointed_to(function, slot, k))
                        .collect()
                }
                Given::Result | Given::OneResult(_) => Vec::new(),
            });
        }
        to
    }

    /// The objects a propagator takes a value from, all that they point to.
    fn taken_objects(
        &self,
        function: &FlowFunction,
        stmt: u32,
        args: &[Operand],
        from: Taken,
        field: Option<Sym>,
    ) -> Vec<Fact> {
        let receiver = usize::from(function.call_shape(stmt).receiver);
        let slots: Vec<Slot> = match from {
            Taken::Any => {
                let written = function.packed.get(&stmt);
                let listed = usize::from(written.is_some());
                let args = args[..args.len() - listed].iter();
                let args = args.chain(written.into_iter().flatten());
                args.filter_map(|arg| arg.slot()).collect()
            }
            Taken::Receiver => {
                let receiver = args.get(..receiver).unwrap_or_default();
                receiver.iter().filter_map(|arg| arg.slot()).collect()
            }
            Taken::Argument(at) => self.arguments_at(function, stmt, args, at),
        };
        let k = self.query.k;
        // No callee can change a text or a number.
        let slots = slots.into_iter();
        slots
            .filter(|slot| !function.unsure.text.contains(slot))
            .flat_map(|slot| match field {
                Some(field) => field_paths(field, true, k)
                    .map(|it| Fact::new(slot, it))
                    .into(),
                None => pointed_to(function, slot, k).collect::<Vec<_>>(),
            })
            .collect()
    }

    /// Whether no table of a library function says what happens with an argument, or
    /// with an object beside it that the argument could be written to.
    fn unsaid(
        &self,
        function: &FlowFunction,
        stmt: u32,
        args: &[Operand],
        position: u16,
        moves: &[Move],
    ) -> bool {
        let receiver = function.call_shape(stmt).receiver;
        let said = |at: u16| moves.iter().any(|it| it.names(at, receiver));
        let object = |arg: &Operand| {
            arg.slot()
                .is_some_and(|slot| !function.unsure.text.contains(&slot))
        };
        !said(position)
            || (args.iter().enumerate()).any(|(at, arg)| object(arg) && !said(at as u16))
    }

    /// Notes the sinks a fact reaches as argument `position` of a call.
    fn reach_sinks(&mut self, frame: usize, id: FnId, stmt: u32, position: u16, fact: Fact) {
        let Some(matched) = self.matches.get(&(id, stmt)) else {
            return;
        };
        if matched.sinks.is_empty() || self.untracked(id, fact.slot) {
            return;
        }
        let shape = self.program.function(id).call_shape(stmt);
        let first = u16::from(shape.receiver);
        let hits = matched.sinks.iter().filter_map(|sink| {
            let SinkSpec::CallArgument {
                arguments,
                receiver,
                ..
            } = &self.query.sinks[*sink]
            else {
                return None;
            };
            let hit = if let Some(moved) = shape.spread.filter(|moved| position >= *moved) {
                arguments.reaches(moved.saturating_sub(first))
            } else if position < first {
                *receiver && !shape.bare
            } else {
                arguments.contains(position - first)
            };
            hit.then_some(Hit {
                sink: *sink,
                stmt,
                fact,
                argument: Some(position),
            })
        });
        self.frames[frame].hits.extend(hits);
    }

    /// A fact enters a callee's summary at a call, and what leaves it comes back.
    fn enter(
        &mut self,
        frame: usize,
        caller: FnId,
        stmt: u32,
        fact: Fact,
        key: SummaryKey,
        derived: &mut Vec<(Fact, Origin)>,
    ) {
        let (target, entry) = key;
        let entered = self.entry_fact(target, entry);
        if entered.is_some_and(|it| !self.program.function(target).can_have(it.slot, &it.path)) {
            return;
        }
        let Some(exits) = self.summary_exits(target, entry) else {
            return;
        };
        if self.sink_reaching[target as usize] {
            self.frames[frame].nested.push(Nested {
                stmt,
                fact,
                callee: target,
                entry,
            });
        }
        if self.frames[frame].entered_keys.insert(key) {
            self.frames[frame].entered.push((key, fact));
        }
        self.visits += exits.len() as u64;
        let kept = self.summaries[&key].kept.clone();
        let kind = &self.program.function(caller).stmts[stmt as usize].kind;
        let unseen = matches!(kind, StmtKind::Call { closure: None, .. });
        for exit in exits {
            if let Exit::Free(position, path) = exit
                && unseen
            {
                // The call does not show the closure. It writes to where it was made.
                let frame = &mut self.frames[frame];
                let write = (target, position, path);
                if let btree_map::Entry::Vacant(new) = frame.captured_writes.entry(write) {
                    new.insert(fact);
                    frame.undelivered.push(write);
                }
            }
            for out in self.exit_into_caller(caller, stmt, target, exit) {
                if !self.can_hold(caller, out) {
                    continue;
                }
                if kept.contains(&exit) {
                    self.returned_kept.insert(out);
                }
                derived.push((out, Origin::CallReturn { from: fact, stmt }));
            }
        }
    }

    /// A fact reaches call `stmt` as argument `position`, or as the called closure
    /// value when `position` is `None`.
    fn call(
        &mut self,
        frame: usize,
        function_id: FnId,
        stmt: u32,
        position: Option<u16>,
        fact: Fact,
        derived: &mut Vec<(Fact, Origin)>,
    ) {
        let program = self.program;
        let query = self.query;
        let function = program.function(function_id);
        let StmtKind::Call {
            dst,
            callees,
            algorithm,
            builtin,
            closure,
            args,
            interface,
            ..
        } = &function.stmts[stmt as usize].kind
        else {
            return;
        };
        let k = query.k;
        if let Some(builtin) = builtin {
            if builtin == RETURNED
                && let Some(library) = function.call_shape(stmt).given_to
            {
                let origin = Origin::External { from: fact, stmt };
                let to = self.given_back(function_id, library).into_iter();
                derived.extend(to.map(|fact| (fact, origin)));
                // Without a table it is not known what the library does with it.
                let modelled = self.matches.get(&(function_id, library));
                if !modelled.is_some_and(CallMatch::settles) {
                    let line = function.stmts[stmt as usize].pos.line;
                    self.frames[frame].leaves.insert((line, Some(library)));
                }
            }
            if (builtin == GIVEN || builtin == WHOLE)
                && let Some(dst) = dst
                && !matches!(fact.path.steps().first(), Some(Step::Capture(..)))
                && !self.stays_in_receiver(function_id, stmt, fact.slot)
            {
                derived.push((Fact::whole(*dst), Origin::External { from: fact, stmt }));
            }
            return;
        }
        let shape = function.call_shape(stmt);
        // The first position a spread can move the argument to.
        let moved = shape
            .spread
            .filter(|first| position.is_some_and(|position| position >= *first));
        let line = function.stmts[stmt as usize].pos.line;
        // What the compiler makes a list of reaches a sink as it is written.
        let listed = function.packed.contains_key(&stmt)
            && position.map(usize::from) == args.len().checked_sub(1);
        if let Some(position) = position.filter(|_| !listed) {
            self.reach_sinks(frame, function_id, stmt, position, fact);
        }
        let matched = self.matches.get(&(function_id, stmt));
        if shape.translated {
            return;
        }
        if *algorithm == Algorithm::Assumed && callees.is_empty() {
            // Which function a library function calls is not known. A body of that
            // name calls those it can be: without a sink there, none matters.
            let named = interface.as_ref().and_then(|it| program.by_name.get(it));
            if let (Some(slot), Some(Step::Capture(body, index))) =
                (closure, fact.path.steps().first())
                && *slot == fact.slot
                && *body != NO_BODY
            {
                // What the function has captured shows which one it is.
                let entry = Entry::Free(*index, entry_path(&fact.path.steps()[1..]));
                self.enter(frame, function_id, stmt, fact, (*body, entry), derived);
            } else if named.is_none_or(|body| self.reaching_calls[*body as usize]) {
                self.frames[frame].leaves.insert((line, Some(stmt)));
            }
            return;
        }
        let modelled = matched.is_some_and(|matched| !matched.propagators.is_empty());
        if shape.settled && !modelled {
            return;
        }
        if shape.by_name {
            // The object may be another one than the model means. What it is
            // given then leaves, and an unknown object gives an unknown value.
            if position.is_some_and(|position| position > 0) {
                self.frames[frame].leaves.insert((line, Some(stmt)));
            } else if self.origins && position == Some(0) {
                let any = Path::limited([Step::Deref, Step::Property], k);
                let filled = args[1..]
                    .iter()
                    .filter_map(|arg| arg.slot())
                    .filter(|slot| !function.unsure.text.contains(slot))
                    .map(|slot| Fact::new(slot, any));
                let origin = Origin::External { from: fact, stmt };
                derived.extend(
                    filled
                        .chain(dst.map(Fact::whole))
                        .map(|fact| (fact, origin)),
                );
            }
        }
        if let Some(dst) = dst
            && let Some(error) = shape.error
            && position.is_some()
            && is_external(callees)
        {
            // Its text can quote whatever went in, also where a table says that nothing
            // comes back. Only the question can say otherwise.
            let path = match error {
                ErrorResult::Only => Path::EMPTY,
                ErrorResult::At(at) => Path::limited([Step::Result(at)], k),
            };
            if !matched.is_some_and(|it| it.barrier) {
                let origin = Origin::External { from: fact, stmt };
                derived.push((Fact::new(*dst, path), origin));
            }
        }
        if matched.is_some_and(|matched| matched.blocked) {
            return;
        }
        let propagators = matched
            .map(|matched| matched.propagators.clone())
            .unwrap_or_default();
        if callees.is_empty() && *algorithm == Algorithm::Unknown && interface.is_none() {
            self.frames[frame].unknowns.insert(Unknown::UnresolvedCall {
                function: function.name.clone(),
                line: function.stmts[stmt as usize].pos.line,
            });
        }
        let external = leaves_program(callees, matched) || function.unsure.open.contains(&stmt);
        let unmodelled = matched.is_some_and(|matched| matched.unmodelled);
        // What a sink of the question gets has arrived.
        let known = matched.is_some_and(|matched| matched.known);
        let own_result = matched.is_some_and(|matched| matched.own_result);
        let arrives = known || matched.is_some_and(|matched| !matched.sinks.is_empty());
        let unsaid = position.is_some_and(|position| {
            !propagators.is_empty() && self.unsaid(function, stmt, args, position, &propagators)
        });
        // A library function can only call a function it is given, which is a call here.
        let captured = matches!(fact.path.steps().first(), Some(Step::Capture(..)));
        let settled = !unmodelled && !unsaid && (arrives || !propagators.is_empty());
        if external && !settled && !(captured && position.is_some()) {
            self.frames[frame].leaves.insert((line, Some(stmt)));
        }
        let cleaning = matched.map(|matched| matched.cleaning.clone());
        let cleaning = cleaning.unwrap_or_default();
        let only = closure
            .filter(|_| callees.len() > 1)
            .and_then(|closure| self.function_entered_with(frame, function_id, closure));
        for (at, callee) in callees.iter().enumerate() {
            let Callee::Body(target) = callee else {
                continue;
            };
            if cleaning.contains(&at) || only.is_some_and(|only| only != *target) {
                continue;
            }
            let entries: Vec<Entry> = match (position, closure) {
                (Some(position), _) => function
                    .parameters_of(stmt, position, program.function(*target))
                    .filter(|at| usize::from(*at) < program.function(*target).params.len())
                    .map(|position| Entry::Param(position, entry_path(fact.path.steps())))
                    .collect(),
                (None, Some(_)) => match fact.path.steps().first() {
                    // Taint in this closure's bindings enters its free variable.
                    Some(Step::Capture(body, index)) if body == target => {
                        vec![Entry::Free(*index, entry_path(&fact.path.steps()[1..]))]
                    }
                    Some(_) => Vec::new(),
                    // The whole closure value is tainted: every binding is.
                    None => (0..program.function(*target).free.len())
                        .map(|index| Entry::Free(index as u16, Path::EMPTY))
                        .collect(),
                },
                (None, None) => Vec::new(),
            };
            for entry in entries {
                self.enter(frame, function_id, stmt, fact, (*target, entry), derived);
            }
        }
        if !external {
            return;
        }
        // A library function, or a call with no known candidate: a modelled move
        // into what another argument points to, or else its result carries its
        // arguments (and its receiver).
        for it in &propagators {
            let last = args.len().saturating_sub(1) as u16;
            let at = |argument: u16| {
                let wanted = argument.saturating_add(u16::from(shape.receiver));
                position == Some(wanted)
                    || moved.is_some_and(|first| wanted >= first)
                    || (listed && wanted >= last)
            };
            let taken = match it.from {
                Taken::Argument(argument) => at(argument),
                Taken::Receiver => position == Some(0),
                Taken::Any => position.is_some(),
            };
            let first = usize::from(shape.receiver);
            let given_to = position.is_some_and(|position| match it.to {
                Given::Argument(argument) => at(argument),
                Given::Arguments => usize::from(position) >= first,
                Given::Receiver => position == 0,
                Given::Result | Given::OneResult(_) => false,
            });
            // What is written below the object that holds another reaches that one.
            if given_to
                && !it.fresh
                && (fact.path.has_memory_step() || self.is_cut(frame, fact))
                && in_field(&fact.path, it.to_field)
            {
                let origin = Origin::External { from: fact, stmt };
                let objects = self.taken_objects(function, stmt, args, it.from, it.from_field);
                let others = objects.into_iter().filter(|other| other.slot != fact.slot);
                derived.extend(others.map(|other| (other, origin)));
            }
            if !taken || !in_field(&fact.path, it.from_field) {
                continue;
            }
            let filled = |slots: Vec<Slot>| -> Vec<Fact> {
                let slots = slots.into_iter();
                slots
                    .flat_map(|slot| filled_in(function, slot, k))
                    .collect()
            };
            // No callee can change a text or a number.
            let part = it.from_field.is_some() || it.to_field.is_some();
            let changed = |args: &[Operand]| {
                let slots = args.iter().filter_map(|arg| arg.slot());
                filled(
                    slots
                        .filter(|slot| part || *slot != fact.slot)
                        .filter(|slot| !function.unsure.text.contains(slot))
                        .collect(),
                )
            };
            let given: Vec<Fact> = match it.to {
                Given::Argument(to) => filled(self.arguments_at(function, stmt, args, to)),
                Given::Arguments => changed(args.get(first..).unwrap_or_default()),
                Given::Receiver => changed(args.get(..first).unwrap_or_default()),
                Given::Result => dst.iter().map(|dst| Fact::whole(*dst)).collect(),
                Given::OneResult(position) => {
                    let path = Path::limited([Step::Result(position)], k);
                    dst.iter().map(|dst| Fact::new(*dst, path)).collect()
                }
            };
            let origin = Origin::External { from: fact, stmt };
            let Some(field) = it.to_field else {
                derived.extend(given.into_iter().map(|given| (given, origin)));
                continue;
            };
            let slots: BTreeSet<Slot> = given.iter().map(|given| given.slot).collect();
            let result = match it.to {
                Given::OneResult(position) => Some(Step::Result(position)),
                _ => None,
            };
            for slot in slots {
                let to_result = matches!(it.to, Given::Result | Given::OneResult(_));
                for path in field_paths(field, !to_result, k) {
                    let path =
                        Path::limited(result.into_iter().chain(path.steps().iter().copied()), k);
                    let given = Fact::new(slot, path);
                    // The object it goes to is not known where all of `slot` is tracked.
                    if !to_result
                        && !self.tracing
                        && self.holds(frame, given)
                        && !self.frames[frame].facts.contains(&given)
                    {
                        self.frames[frame].lose(SHARED_OBJECT, line);
                    }
                    derived.push((given, origin));
                }
            }
        }
        let said = own_result || !propagators.is_empty() || !cleaning.is_empty();
        if (unmodelled || (propagators.is_empty() && !own_result))
            && !(shape.by_model && said)
            && let Some(dst) = dst
            && position.is_some()
        {
            derived.push((Fact::whole(*dst), Origin::External { from: fact, stmt }));
        }
    }

    /// The exits of `target`'s summary for `entry`, computing it if needed. A
    /// summary still being computed (a recursive cycle) answers with what it has
    /// so far, and the asking summary is recomputed when it grows; a top frame
    /// asking gets the summary once its cycle has settled. A traced re-run only
    /// reads summaries that exist.
    fn summary_exits(&mut self, target: FnId, entry: Entry) -> Option<Vec<Exit>> {
        let key = (target, entry);
        let asking = self.stack.last().copied();
        if let Some(summary) = self.summaries.get_mut(&key) {
            if let Some(asking) = asking {
                summary.dependents.insert(asking);
                if !summary.done {
                    summary.read_partial = true;
                }
            }
            return Some(summary.exits.iter().copied().collect());
        }
        if self.tracing {
            return None;
        }
        let too_deep = self.stack.len() >= self.query.max_call_depth;
        let frame = self.new_frame(target);
        self.summaries.insert(
            key,
            Summary {
                frame,
                exits: BTreeSet::new(),
                globals: BTreeSet::new(),
                kept: BTreeSet::new(),
                done: false,
                read_partial: false,
                dependents: asking.into_iter().collect(),
            },
        );
        if too_deep {
            // The caller reads it as part of a cycle, and is computed again.
            self.summaries
                .entry(key)
                .and_modify(|it| it.read_partial = true);
            self.queued.insert(key);
            self.recompute.push_back(key);
            return Some(Vec::new());
        }
        self.compute(key);
        if self.stack.is_empty() {
            self.settle();
        }
        Some(self.summaries[&key].exits.iter().copied().collect())
    }

    fn entry_fact(&self, target: FnId, entry: Entry) -> Option<Fact> {
        let function = self.program.function(target);
        match entry {
            Entry::Param(position, path) => function
                .params
                .get(position as usize)
                .map(|slot| Fact::new(*slot, path)),
            Entry::Free(position, path) => function
                .free
                .get(position as usize)
                .map(|slot| Fact::new(*slot, path)),
        }
    }

    /// (Re)computes a summary's frame from its entry fact. The frame keeps its
    /// hits, the summaries it entered and its unknowns; its facts are dropped.
    fn compute(&mut self, key: SummaryKey) {
        let (target, entry) = key;
        self.summaries_computed += 1;
        let frame = self.summaries[&key].frame;
        self.frames[frame] = Frame {
            function: target,
            entry: Some(entry),
            ..Frame::default()
        };
        if let Some(fact) = self.entry_fact(target, entry)
            && !(fact.path.is_empty() && self.untracked(target, fact.slot))
        {
            self.frames[frame].facts.insert(fact);
            self.stack.push(key);
            self.close(frame, vec![(fact, None)], false);
            self.stack.pop();
        }
        let exits = std::mem::take(&mut self.frames[frame].exits);
        let kept = std::mem::take(&mut self.frames[frame].kept_exits);
        self.frames[frame].kept = FxHashSet::default();
        self.frames[frame].facts = FxHashSet::default();
        self.frames[frame].entered_keys = FxHashSet::default();
        self.frames[frame].fresh = Vec::new();
        self.frames[frame].global_writes = FxHashMap::default();
        let (globals, exits): (BTreeSet<_>, BTreeSet<_>) = exits
            .into_iter()
            .partition(|exit| matches!(exit, Exit::Global(..)));
        let summary = self.summaries.get_mut(&key).expect("summary exists");
        summary.globals = globals;
        let first = !summary.done;
        summary.done = true;
        let changed = summary.exits != exits || summary.kept != kept;
        summary.exits = exits;
        summary.kept = kept;
        // A reader is out of date when it read a part of the first computation
        // (a cycle), or when a recomputation changed the summary. A recomputation
        // that comes out equal wakes nobody.
        let stale = if first {
            changed && summary.read_partial
        } else {
            changed
        };
        if stale {
            for dependent in &summary.dependents {
                if self.queued.insert(*dependent) {
                    self.recompute.push_back(*dependent);
                }
            }
        }
    }

    /// Recomputes the summaries whose callees changed after they read them,
    /// until none changes. Exits only grow, so this ends; a summary recomputed
    /// more than [`MAX_RECOMPUTES`] times is not recomputed again and its frame
    /// records the cut.
    fn settle(&mut self) {
        while let Some(key) = self.recompute.pop_front() {
            self.queued.remove(&key);
            let count = self.recomputes.entry(key).or_insert(0);
            *count += 1;
            if *count > MAX_RECOMPUTES {
                let frame = self.summaries[&key].frame;
                let name = self.program.function(key.0).name.clone();
                self.frames[frame].unknowns.insert(Unknown::CallDepth(name));
                continue;
            }
            self.summaries_recomputed += 1;
            self.compute(key);
        }
    }

    /// The summaries that reach a sink: their own, or one in a summary they
    /// entered (transitively).
    fn reaching_summaries(&self) -> FxHashSet<SummaryKey> {
        let mut entered_from: FxHashMap<SummaryKey, Vec<SummaryKey>> = FxHashMap::default();
        let mut reaching = FxHashSet::default();
        let mut work = Vec::new();
        for (key, summary) in &self.summaries {
            let frame = &self.frames[summary.frame];
            if !frame.hits.is_empty() && reaching.insert(*key) {
                work.push(*key);
            }
            for nested in &frame.nested {
                entered_from
                    .entry((nested.callee, nested.entry))
                    .or_default()
                    .push(*key);
            }
        }
        while let Some(key) = work.pop() {
            for caller in entered_from.get(&key).into_iter().flatten() {
                if reaching.insert(*caller) {
                    work.push(*caller);
                }
            }
        }
        reaching
    }

    /// A top frame re-run with provenance, from its starting facts in the order
    /// of the return depth they arrived at: each batch is closed before the next,
    /// so a fact's origins lead only to starting facts of its own depth or less,
    /// and a starting fact returned from another frame leads there to facts of a
    /// smaller depth. Following origins across frames therefore ends at a source.
    fn traced_top(&mut self, frame: usize) -> usize {
        if let Some(traced) = self.traced_tops.get(&frame) {
            return *traced;
        }
        let function = self.frames[frame].function;
        let mut start = self.frames[frame].start.clone();
        start.sort_by_key(|(_, _, depth)| *depth);
        let unknowns = self.frames[frame].unknowns.clone();
        let leaves = self.frames[frame].leaves.clone();
        let lost = self.frames[frame].lost.clone();
        let tracing = std::mem::replace(&mut self.tracing, true);
        let traced = self.new_frame(function);
        self.traced_tops.insert(frame, traced);
        self.frames[traced].unknowns = unknowns;
        self.frames[traced].leaves = leaves;
        self.frames[traced].lost = lost;
        let mut index = 0;
        while index < start.len() {
            let depth = start[index].2;
            self.batch = depth;
            let mut facts = Vec::new();
            while index < start.len() && start[index].2 == depth {
                let (fact, origin, _) = start[index];
                index += 1;
                let keeps = self.frames[frame].kept.contains(&fact);
                if keeps {
                    self.frames[traced].kept.insert(fact);
                }
                // What a closure wrote was followed, also where a wider fact covers it.
                let captured = matches!(origin, Origin::Captured { .. });
                if keeps || captured || !self.holds(traced, fact) {
                    self.frames[traced].facts.insert(fact);
                    if let Some(origins) = self.frames[traced].origins.as_mut() {
                        origins.insert(fact, (origin, depth));
                    }
                    facts.push((fact, None));
                }
            }
            self.close(traced, facts, true);
        }
        self.batch = 0;
        self.tracing = tracing;
        traced
    }

    /// A summary's frame re-run with provenance, from its entry fact.
    fn traced_summary(&mut self, key: SummaryKey) -> Option<usize> {
        if let Some(traced) = self.traced_summaries.get(&key) {
            return Some(*traced);
        }
        let fact = self.entry_fact(key.0, key.1)?;
        let computed = &self.frames[self.summaries.get(&key)?.frame];
        let (unknowns, leaves) = (computed.unknowns.clone(), computed.leaves.clone());
        let lost = computed.lost.clone();
        let tracing = std::mem::replace(&mut self.tracing, true);
        let traced = self.new_frame(key.0);
        self.frames[traced].entry = Some(key.1);
        self.traced_summaries.insert(key, traced);
        self.frames[traced].unknowns = unknowns;
        self.frames[traced].leaves = leaves;
        self.frames[traced].lost = lost;
        self.frames[traced].facts.insert(fact);
        if let Some(origins) = self.frames[traced].origins.as_mut() {
            origins.insert(fact, (Origin::Entry, 0));
        }
        self.close(traced, vec![(fact, None)], false);
        self.tracing = tracing;
        Some(traced)
    }

    /// Reports one flow per sink site (a sink at a call or return) the query
    /// reaches: from a top frame's own hit, or else from the summary nearest to
    /// a top frame by calls that reaches it. Summaries are discovered breadth
    /// first from the top frames' calls, each once, remembering the call that
    /// first entered it; a flow's path is rebuilt along those calls.
    fn report(&mut self, top_frames: &BTreeMap<FnId, usize>, output: &mut QueryOutput) {
        let reaching = self.reaching_summaries();
        let mut entered: FxHashMap<SummaryKey, (Parent, Nested)> = FxHashMap::default();
        let mut order: Vec<SummaryKey> = Vec::new();
        let mut parents: VecDeque<Parent> = top_frames
            .values()
            .map(|frame| Parent::Top(*frame))
            .collect();
        while let Some(parent) = parents.pop_front() {
            let frame = match parent {
                Parent::Top(frame) => frame,
                Parent::Summary(key) => self.summaries[&key].frame,
            };
            for nested in &self.frames[frame].nested {
                let key = (nested.callee, nested.entry);
                if reaching.contains(&key) && !entered.contains_key(&key) {
                    entered.insert(key, (parent, *nested));
                    order.push(key);
                    parents.push_back(Parent::Summary(key));
                }
            }
        }
        let mut reported: BTreeSet<(FnId, u32, usize)> = BTreeSet::new();
        let mut pathless = BTreeSet::new();
        for frame in top_frames.values().copied() {
            let function = self.frames[frame].function;
            for hit in self.frames[frame].hits.clone() {
                let site = (function, hit.stmt, hit.sink);
                if reported.contains(&site) {
                    continue;
                }
                if let Some(flow) = self.top_flow(frame, hit) {
                    reported.insert(site);
                    output.flows.push(flow);
                } else {
                    pathless.insert(site);
                }
            }
        }
        for key in order {
            let frame = self.summaries[&key].frame;
            let function = self.frames[frame].function;
            for hit in self.frames[frame].hits.clone() {
                let site = (function, hit.stmt, hit.sink);
                if reported.contains(&site) {
                    continue;
                }
                if let Some(flow) = self.summary_flow(key, hit, &entered) {
                    reported.insert(site);
                    output.flows.push(flow);
                } else {
                    pathless.insert(site);
                }
            }
        }
        // A sink that was reached is never left out in silence.
        for (function, stmt, _) in pathless.difference(&reported) {
            let function = self.program.function(*function);
            output.unknowns.insert(Unknown::UntrackedValue {
                function: function.name.clone(),
                line: function.stmts[*stmt as usize].pos.line,
                construct: NO_PATH.to_string(),
            });
        }
    }

    /// The flow of a hit in a top frame.
    fn top_flow(&mut self, frame: usize, hit: Hit) -> Option<Flow> {
        let traced = self.traced_top(frame);
        let walk = self.walk(traced, hit.fact, self.whole(hit.fact))?;
        self.flow(walk, Vec::new(), Precision::Exact, traced, hit)
    }

    /// The flow of a hit in a summary's frame: the steps inside it, and inside
    /// each summary up the calls that first entered it, to the top frame and the
    /// source there.
    fn summary_flow(
        &mut self,
        key: SummaryKey,
        hit: Hit,
        entered: &FxHashMap<SummaryKey, (Parent, Nested)>,
    ) -> Option<Flow> {
        let hit_frame = self.traced_summary(key)?;
        let local = self.walk(hit_frame, hit.fact, self.whole(hit.fact))?;
        let mut precision = local.precision;
        let mut read = local.read;
        let mut frames = local.frames;
        // Segments from the sink back to the source, each in source order.
        let mut segments = vec![local.steps];
        let mut current = key;
        for _ in 0..MAX_TRACE {
            let (parent, nested) = *entered.get(&current)?;
            let parent_frame = match parent {
                Parent::Top(frame) => self.traced_top(frame),
                Parent::Summary(parent_key) => self.traced_summary(parent_key)?,
            };
            precision = precision.max(self.call_precision(parent_frame, nested.stmt));
            let caller = self.frames[parent_frame].function;
            segments.push(vec![(
                caller,
                self.program.function(caller).stmts[nested.stmt as usize].pos,
            )]);
            if let Some(below) = read.as_mut() {
                if let Entry::Free(index, _) = nested.entry {
                    below.insert(0, Step::Capture(nested.callee, index));
                }
                if !reads_below(below, &nested.fact.path) {
                    precision = precision.max(Precision::Conservative);
                    read = None;
                }
            }
            let walk = self.walk(parent_frame, nested.fact, read.take())?;
            read.clone_from(&walk.read);
            precision = precision.max(walk.precision);
            frames.extend(walk.frames.iter().copied());
            match parent {
                Parent::Top(_) => {
                    let middle = segments.into_iter().rev().flatten().collect();
                    let walk = Walk { frames, ..walk };
                    return self.flow(walk, middle, precision, hit_frame, hit);
                }
                Parent::Summary(parent_key) => {
                    segments.push(walk.steps);
                    current = parent_key;
                }
            }
        }
        None
    }

    /// A flow from the walk back to its source, the steps after it, and the hit.
    fn flow(
        &self,
        origin: Walk,
        middle: Vec<(FnId, Pos)>,
        precision: Precision,
        hit_frame: usize,
        hit: Hit,
    ) -> Option<Flow> {
        let source = origin.source?;
        let mut steps = origin.steps;
        steps.extend(middle);
        let sink_function = self.frames[hit_frame].function;
        let sink_pos = self.program.function(sink_function).stmts[hit.stmt as usize].pos;
        steps.push((sink_function, sink_pos));
        steps.dedup();
        let source_pos = steps.first().map(|(_, pos)| *pos).unwrap_or_default();
        let mut precision = precision.max(origin.precision);
        // The sink is only possible, or gets something that holds the value.
        precision = precision.max(self.call_precision(hit_frame, hit.stmt));
        let call = self.matches.get(&(sink_function, hit.stmt));
        let possible = call.is_some_and(|call| call.possible_sinks.contains(&hit.sink));
        // A list can be written to between the source and the sink.
        let list = self.program.function(sink_function).is_list(hit.fact.slot);
        if possible || list || !hit.fact.path.is_empty() {
            precision = precision.max(Precision::Conservative);
        }
        let unknowns = self.unknowns(origin.frames.iter().copied().chain([hit_frame]));
        Some(Flow {
            source: self.query.sources[source].clone(),
            source_function: origin.function,
            source_pos,
            sink: self.query.sinks[hit.sink].clone(),
            sink_function,
            sink_pos,
            sink_argument: hit.argument.map(|position| {
                let shape = self.program.function(sink_function).call_shape(hit.stmt);
                position - u16::from(shape.bare)
            }),
            steps,
            precision,
            unknowns,
        })
    }

    /// Whether a frame holds a fact, or a shorter path that covers it.
    fn holds(&self, frame: usize, fact: Fact) -> bool {
        let facts = &self.frames[frame].facts;
        let covered = |path: Path| {
            (0..=path.len()).any(|len| facts.contains(&Fact::new(fact.slot, path.prefix(len))))
        };
        covered(fact.path) || self.unnamed(fact).is_some_and(covered)
    }

    /// Whether a frame holds a fact, or one on a property that a step of any name can
    /// mean: the value was read from there.
    fn may_hold(&self, frame: usize, fact: Fact) -> bool {
        self.holds(frame, fact)
            || fact.path.steps().contains(&Step::Property)
                && self.frames[frame].facts.iter().any(|held| {
                    held.slot == fact.slot
                        && held.path.len() <= fact.path.len()
                        && same_steps(held.path.steps(), fact.path.steps())
                })
    }

    /// The path of a fact without the names of its properties, in a program where a
    /// fact on a property of any name can cover it.
    fn unnamed(&self, fact: Fact) -> Option<Path> {
        let unnamed = self.index.unnamed_properties;
        unnamed.then(|| fact.path.unnamed()).flatten()
    }

    /// A fact's origin in a traced frame, with the batch it was derived in: its
    /// own, or that of the shortest path covering it (a re-run may reach a
    /// covering path first).
    fn origin(&self, frame: usize, fact: Fact) -> Option<(Fact, Origin, u32)> {
        let origins = self.frames[frame].origins.as_ref()?;
        if let Some((origin, batch)) = origins.get(&fact) {
            return Some((fact, *origin, *batch));
        }
        let covering = |path: Path, lens: Range<usize>| {
            lens.into_iter().find_map(|len| {
                let prefix = Fact::new(fact.slot, path.prefix(len));
                origins
                    .get(&prefix)
                    .map(|(origin, batch)| (prefix, *origin, *batch))
            })
        };
        covering(fact.path, 0..fact.path.len()).or_else(|| {
            let path = self.unnamed(fact)?;
            covering(path, 0..path.len() + 1)
        })
    }

    /// Follows a fact in a traced frame back to its source, or to its body's
    /// entry in a summary's frame.
    fn walk(&mut self, frame: usize, fact: Fact, mut read: Read) -> Option<Walk> {
        let mut steps = Vec::new();
        let mut frames = vec![frame];
        let mut precision = Precision::Exact;
        let mut current = (frame, fact);
        let mut visited: FxHashSet<(usize, Fact)> = FxHashSet::default();
        for _ in 0..MAX_TRACE {
            let function = self.frames[current.0].function;
            self.visits += 1;
            if !visited.insert(current) {
                return None;
            }
            let (held, origin, _) = self.origin(current.0, current.1)?;
            let followed = read.is_some();
            let pos = |stmt: u32| self.program.function(function).stmts[stmt as usize].pos;
            match origin {
                Origin::Source(source) => {
                    precision = precision.max(self.source_precision(current.0, held));
                    steps.reverse();
                    let at = self.source_pos(function, held);
                    steps.insert(0, (function, at));
                    return Some(Walk {
                        source: Some(source),
                        function,
                        steps,
                        frames,
                        precision,
                        read,
                    });
                }
                Origin::Entry => {
                    steps.reverse();
                    return Some(Walk {
                        source: None,
                        function,
                        steps,
                        frames,
                        precision,
                        read,
                    });
                }
                Origin::Move { from, stmt } => {
                    precision = precision.max(self.move_precision(function, from, stmt));
                    push_step(&mut steps, (function, pos(stmt)));
                    read = read.and_then(|read| self.read_before(function, stmt, from, held, read));
                    current = (current.0, from);
                }
                Origin::External { from, stmt } => {
                    // A library function gives a new value, which need not hold
                    // what went in.
                    precision = precision.max(Precision::Conservative);
                    push_step(&mut steps, (function, pos(stmt)));
                    current = (current.0, from);
                }
                Origin::CallReturn { from, stmt } => {
                    precision = precision.max(self.call_precision(current.0, stmt));
                    // The steps inside the callee count too.
                    if let Some(below) = read.take_if(|_| precision < Precision::Conservative) {
                        let (inside, before) =
                            self.through_callee(function, from, stmt, held, &below);
                        precision = precision.max(inside);
                        read = before;
                    }
                    push_step(&mut steps, (function, pos(stmt)));
                    current = (current.0, from);
                }
                Origin::ReturnedFrom { frame, exit, stmt } => {
                    precision = precision.max(self.call_precision(current.0, stmt));
                    push_step(&mut steps, (function, pos(stmt)));
                    let traced = self.traced_top(frame);
                    frames.push(traced);
                    let left = self.fact_for_exit(traced, exit)?;
                    read = read
                        .and_then(|read| Some(joined(&left.path, below_exit(&read, held, exit)?)));
                    current = (traced, left);
                }
                Origin::Global { frame, fact } | Origin::Captured { frame, fact } => {
                    precision = precision.max(Precision::Conservative);
                    let traced = self.traced_top(frame);
                    frames.push(traced);
                    current = (traced, fact);
                }
            }
            if precision >= Precision::Conservative {
                read = None;
            } else if followed {
                read = read.filter(|read| reads_below(read, &current.1.path));
                if read.is_none() {
                    precision = Precision::Conservative;
                }
            }
        }
        None
    }

    /// What a sink reads: all of what reaches it. A question for values of unknown
    /// origin does not ask how sure a path is.
    fn whole(&self, fact: Fact) -> Read {
        (!self.origins).then(|| fact.path.steps().to_vec())
    }

    /// What was read before a move inside a body, for what was read after it. None when
    /// it is more or other than the fact that was moved.
    fn read_before(&self, id: FnId, stmt: u32, from: Fact, to: Fact, read: Vec<Step>) -> Read {
        let body = &self.index.bodies[id as usize];
        let edges = |ids: &'p [u32]| {
            let edges = ids.iter().map(|id| &body.edges[*id as usize]);
            edges.filter(move |edge| edge.stmt == stmt)
        };
        let forward = edges(&body.by_src[from.slot as usize])
            .filter(|edge| edge.dst == to.slot)
            .map(|edge| (&edge.dst_path, &edge.src_path));
        let back = edges(&body.by_dst[from.slot as usize])
            .filter(|edge| edge.src == to.slot)
            .map(|edge| (&edge.src_path, &edge.dst_path));
        forward.chain(back).find_map(|(after, before)| {
            let rest = read.get(after.len()..)?;
            let moved = same_steps(&read, after.steps()).then(|| joined(before, rest))?;
            reads_below(&moved, &from.path).then_some(moved)
        })
    }

    /// How sure the path inside a call's callee is, from the argument that holds
    /// `from` to the exit that gave the caller `given`, and what of the argument was
    /// read for `read`.
    fn through_callee(
        &mut self,
        caller: FnId,
        from: Fact,
        stmt: u32,
        given: Fact,
        read: &[Step],
    ) -> (Precision, Read) {
        let program = self.program;
        let StmtKind::Call { callees, args, .. } =
            &program.function(caller).stmts[stmt as usize].kind
        else {
            return (Precision::Conservative, None);
        };
        let mut best = (Precision::Conservative, None);
        for callee in callees {
            let Callee::Body(target) = callee else {
                continue;
            };
            let positions = args
                .iter()
                .enumerate()
                .filter(|(_, arg)| arg.slot() == Some(from.slot))
                .map(|(position, _)| position as u16);
            for position in positions {
                let rest = program.function(*target).unsure.rest;
                let position = rest.map_or(position, |rest| position.min(rest));
                let key = (
                    *target,
                    Entry::Param(position, entry_path(from.path.steps())),
                );
                let exits = self
                    .summaries
                    .get(&key)
                    .map(|summary| summary.exits.clone());
                for exit in exits.into_iter().flatten() {
                    if self
                        .exit_into_caller(caller, stmt, *target, exit)
                        .contains(&given)
                        && let Some(below) = below_exit(read, given, exit)
                    {
                        let (precision, before) = self.exit_precision(key, exit, below);
                        // The callee was entered with a shorter path than `from`.
                        let before = before.filter(|it| reads_below(it, &from.path));
                        if precision < best.0 && before.is_some() {
                            best = (precision, before);
                        }
                    }
                }
            }
        }
        best
    }

    /// How sure a summary's path from its entry to one exit is, for what is read below
    /// the exit, and what of the entry that reads.
    fn exit_precision(&mut self, key: SummaryKey, exit: Exit, below: &[Step]) -> (Precision, Read) {
        let asked = (key, exit, below.to_vec());
        if let Some(known) = self.exit_precisions.get(&asked) {
            return known.clone();
        }
        // A recursive call is not followed while its own exit is.
        if !self.exits_asked.insert((key, exit)) {
            return (Precision::Conservative, None);
        }
        let found = self
            .traced_summary(key)
            .and_then(|frame| {
                let fact = self.fact_for_exit(frame, exit)?;
                self.walk(frame, fact, Some(joined(&fact.path, below)))
            })
            .map_or((Precision::Conservative, None), |walk| {
                (walk.precision, walk.read)
            });
        self.exits_asked.remove(&(key, exit));
        self.exit_precisions.insert(asked, found.clone());
        found
    }

    /// How sure a move inside a body is. One property read as "some property",
    /// or the other way round, is only possible.
    fn move_precision(&self, function: FnId, from: Fact, stmt: u32) -> Precision {
        let function = self.program.function(function);
        let other_property = match &function.stmts[stmt as usize].kind {
            StmtKind::Load { step, .. } => {
                matches!(step, Step::Field(_) | Step::Elem | Step::Property)
                    && from.path.steps().first().is_some_and(|held| held != step)
            }
            _ => false,
        };
        if function.unsure.may.contains(&stmt) || other_property {
            Precision::Conservative
        } else {
            Precision::Exact
        }
    }

    /// How sure it is that a source is one: a parameter can be
    /// guessed from its name, and a source call can have several callees.
    fn source_precision(&self, frame: usize, source: Fact) -> Precision {
        let id = self.frames[frame].function;
        if self.possible.contains(&(id, source)) {
            return Precision::Conservative;
        }
        let function = self.program.function(id);
        let results = &self.index.bodies[id as usize].results;
        match results[source.slot as usize].first() {
            Some(stmt) if function.call_shape(*stmt).guessed => Precision::Heuristic,
            Some(stmt) => self.call_precision(frame, *stmt),
            None if function.unsure.guessed.contains_key(&source.slot) => Precision::Heuristic,
            None => Precision::Exact,
        }
    }

    fn call_precision(&self, frame: usize, stmt: u32) -> Precision {
        let function = self.program.function(self.frames[frame].function);
        if function.unsure.may.contains(&stmt) || function.unsure.open.contains(&stmt) {
            return Precision::Conservative;
        }
        match &function.stmts[stmt as usize].kind {
            StmtKind::Call {
                algorithm, callees, ..
            } => match algorithm {
                Algorithm::Static => Precision::Exact,
                // One of several is only one the call may reach.
                Algorithm::Vta if callees.len() > 1 => Precision::Conservative,
                Algorithm::Vta => Precision::SetupAware,
                Algorithm::Cha | Algorithm::Unknown => Precision::Conservative,
                Algorithm::Assumed | Algorithm::Guess => Precision::Heuristic,
            },
            _ => Precision::Exact,
        }
    }

    /// The fact in a frame that produced an exit: a returned slot holding it, the
    /// parameter or free variable, or the global's slot (or, for a global a
    /// callee wrote, the fact passed to that callee).
    fn fact_for_exit(&self, frame: usize, exit: Exit) -> Option<Fact> {
        let function_id = self.frames[frame].function;
        let function = self.program.function(function_id);
        let body = &self.index.bodies[function_id as usize];
        match exit {
            // In a traced frame, the returned fact derived from the earliest batch.
            Exit::Return(position, path) => body
                .returned
                .iter()
                .filter(|(_, _, at)| *at == position)
                .map(|(slot, _, _)| Fact::new(*slot, path))
                .filter(|fact| self.holds(frame, *fact))
                .min_by_key(|fact| {
                    self.origin(frame, *fact)
                        .map_or(u32::MAX, |(_, _, batch)| batch)
                }),
            Exit::Param(position, path) => function
                .params
                .get(position as usize)
                .map(|slot| Fact::new(*slot, path)),
            Exit::Free(position, path) => function
                .free
                .get(position as usize)
                .map(|slot| Fact::new(*slot, path)),
            Exit::Global(global, path) => body
                .global_slots
                .get(&global)
                .map(|slot| Fact::new(*slot, path))
                // A body can use the global a callee wrote: its own slot then
                // has the taint from the global, not the other way round.
                .filter(|fact| self.holds(frame, *fact))
                .or_else(|| self.frames[frame].global_writes.get(&exit).copied()),
        }
    }

    /// Where a source fact is introduced: its call, its load, or the body start.
    fn source_pos(&mut self, function: FnId, fact: Fact) -> Pos {
        let body = self.program.function(function);
        let mentions = self.mentions.entry(function).or_insert_with(|| {
            self.visits += body.stmts.len() as u64;
            let mut mentions = FxHashMap::default();
            for stmt in &body.stmts {
                let (dst, args) = match &stmt.kind {
                    StmtKind::Call { dst, args, .. } => (*dst, args.as_slice()),
                    StmtKind::Load { dst, .. } | StmtKind::Alias { dst, .. } => {
                        (Some(*dst), &[][..])
                    }
                    _ => continue,
                };
                for slot in args.iter().filter_map(|arg| arg.slot()).chain(dst) {
                    mentions.entry(slot).or_insert(stmt.pos);
                }
            }
            mentions
        });
        let first = || body.stmts.first().map(|stmt| stmt.pos).unwrap_or_default();
        mentions.get(&fact.slot).copied().unwrap_or_else(first)
    }
}

/// How a summary was first entered: from a top frame or from another summary.
#[derive(Clone, Copy, Debug)]
enum Parent {
    Top(usize),
    Summary(SummaryKey),
}

/// What an argument points to: behind a pointer, behind each pointer of a list
/// (`Scan(&a, &b)`), or in a list. An object has no other parts than its properties.
fn pointed_to(function: &FlowFunction, slot: Slot, k: usize) -> impl Iterator<Item = Fact> {
    let places: &[&[Step]] = if function.refers_to_object(slot) || function.is_pointer(slot) {
        &[&[Step::Deref]]
    } else if !function.lists_pointers(slot) {
        &[&[Step::Deref], &[Step::Elem]]
    } else {
        // The longer path first: the shorter one covers it.
        &[&[Step::Deref], &[Step::Elem, Step::Deref], &[Step::Elem]]
    };
    let path = move |steps: &&[Step]| Path::limited(steps.iter().copied(), k);
    places.iter().map(move |steps| Fact::new(slot, path(steps)))
}

/// What a library function writes to when it fills an argument.
fn filled_in(function: &FlowFunction, slot: Slot, k: usize) -> impl Iterator<Item = Fact> {
    let behind = function.is_filled_deeply(slot);
    let behind = behind.then(|| Fact::new(slot, Path::limited([Step::Behind], k)));
    pointed_to(function, slot, k).chain(behind)
}

/// The paths of a field of the object a slot refers to, or of what the field points to.
fn field_paths(field: Sym, behind: bool, k: usize) -> [Path; 2] {
    let object = [Step::Deref, Step::Field(field)];
    let path = |last: Option<Step>| Path::limited(object.into_iter().chain(last), k);
    if behind {
        [path(Some(Step::Deref)), path(Some(Step::Elem))]
    } else {
        [path(None); 2]
    }
}

/// Whether a path holds a part of a field of the object, or of all of it.
fn in_field(path: &Path, field: Option<Sym>) -> bool {
    field.is_none_or(|field| same_steps(path.steps(), &[Step::Deref, Step::Field(field)]))
}

/// Whether a move stores a value through the address of a part of an object. What the
/// address has is what the part holds, also before the store: it does not say that this
/// value came with the object.
fn writes_to_part(body: &BodyIndex, function: &FlowFunction, origin: Origin) -> bool {
    let Origin::Move { stmt, .. } = origin else {
        return false;
    };
    let StmtKind::Store { target, path, .. } = &function.stmts[stmt as usize].kind else {
        return false;
    };
    let address = target.slot().filter(|_| path.as_slice() == [Step::Deref]);
    address.is_some_and(|slot| {
        let mut into = body.by_dst[slot as usize].iter();
        into.any(|edge| body.edges[*edge as usize].alias)
    })
}

/// The write that a path is, when it is below a captured variable: of the innermost
/// closure it goes through.
fn captured_write(path: &Path, k: usize) -> Option<CapturedWrite> {
    let steps = path.steps();
    let last = steps
        .iter()
        .rposition(|step| matches!(step, Step::Capture(..)))?;
    let Step::Capture(body, position) = steps[last] else {
        return None;
    };
    let below = &steps[last + 1..];
    let written = below.iter().any(|step| step.is_memory());
    (written && body != NO_BODY).then(|| (body, position, Path::join(&[], below, k)))
}

/// Whether a call can reach a function without a body, or none is known.
fn is_external(callees: &[Callee]) -> bool {
    let external = |callee: &Callee| matches!(callee, Callee::External(_));
    callees.is_empty() || callees.iter().any(external)
}

/// Whether a fact comes from a statement or a call that writes a value, and not from an
/// object that holds it having another name or being stored itself.
fn is_store(function: &FlowFunction, origin: Origin) -> bool {
    match origin {
        Origin::Move { from, stmt } => {
            matches!(function.stmts[stmt as usize].kind, StmtKind::Store { .. })
                && !from.path.has_memory_step()
        }
        Origin::CallReturn { from, .. } | Origin::External { from, .. } => {
            !from.path.has_memory_step()
        }
        _ => false,
    }
}

/// Whether a call can reach a function without a body, beside those that stop a
/// value.
fn leaves_program(callees: &[Callee], found: Option<&CallMatch>) -> bool {
    let Some(found) = found.filter(|found| !found.cleaning.is_empty()) else {
        return is_external(callees);
    };
    let passing = |(at, callee): (usize, &Callee)| {
        matches!(callee, Callee::External(_)) && !found.cleaning.contains(&at)
    };
    callees.iter().enumerate().any(passing)
}

/// The name of the function without a body that a call can reach.
fn outside_callee(function: &FlowFunction, call: u32) -> Option<String> {
    let StmtKind::Call {
        callees, interface, ..
    } = &function.stmts[call as usize].kind
    else {
        return None;
    };
    let named = callees.iter().find_map(|callee| match callee {
        Callee::External(name) => Some(name.clone()),
        Callee::Body(_) => None,
    });
    named.or_else(|| interface.clone())
}

/// The unknowns with one place for each function and the outside function it
/// calls. A model of that function settles its other places too.
fn first_places(unknowns: BTreeSet<Unknown>) -> BTreeSet<Unknown> {
    let mut seen = BTreeSet::new();
    let mut first = BTreeSet::new();
    // In order, so the first line of a function comes first.
    for unknown in unknowns {
        let new = match &unknown {
            Unknown::LeavesProgram {
                function, callee, ..
            } => seen.insert((function.clone(), callee.clone())),
            Unknown::UntrackedValue {
                function,
                construct,
                ..
            } => seen.insert((function.clone(), Some(construct.clone()))),
            _ => true,
        };
        if new {
            first.insert(unknown);
        }
    }
    first
}

fn push_step(steps: &mut Vec<(FnId, Pos)>, step: (FnId, Pos)) {
    if steps.last() != Some(&step) {
        steps.push(step);
    }
}

fn flow_order(flow: &Flow) -> (FnId, u32, u32, FnId, u32, &SinkSpec, &SourceSpec) {
    (
        flow.sink_function,
        flow.sink_pos.line,
        flow.sink_pos.col,
        flow.source_function,
        flow.source_pos.line,
        &flow.sink,
        &flow.source,
    )
}

/// A path and what was read below it.
fn joined(path: &Path, below: &[Step]) -> Vec<Step> {
    [path.steps(), below].concat()
}

/// Whether what was read is all below a path, and not too long to follow.
fn reads_below(read: &[Step], path: &Path) -> bool {
    (path.len()..=MAX_READ).contains(&read.len()) && same_steps(read, path.steps())
}

/// What was read below the exit of a callee that gave its caller `held`, or none when
/// the path was cut there.
fn below_exit(read: &[Step], held: Fact, exit: Exit) -> Option<&[Step]> {
    let (Exit::Return(_, path)
    | Exit::Param(_, path)
    | Exit::Free(_, path)
    | Exit::Global(_, path)) = exit;
    held.path.steps().ends_with(path.steps()).then_some(())?;
    read.get(held.path.len()..)
}

/// The path a summary is keyed on for a fact entering a body: the fact's steps
/// up to and including the first that is not a dereference. A longer path enters
/// as this shorter one, which covers it, so a body has at most one summary per
/// field of each parameter rather than one per path through its fields.
fn entry_path(steps: &[Step]) -> Path {
    let cut = steps
        .iter()
        .take_while(|step| **step == Step::Deref)
        .count();
    let cut = (cut + 1).min(steps.len());
    Path::limited(steps[..cut].iter().copied(), MAX_ENTRY_FIELDS)
}

/// The steps of a path after `prefix`, when it begins with it.
fn below<'a>(path: &'a Path, prefix: &[Step]) -> Option<&'a [Step]> {
    let steps = path.steps();
    (steps.len() >= prefix.len() && same_steps(steps, prefix)).then(|| &steps[prefix.len()..])
}

/// Whether two paths name the same place as far as the shorter one goes.
fn same_steps(left: &[Step], right: &[Step]) -> bool {
    left.iter().zip(right).all(|(left, right)| {
        left == right
            || matches!(
                (left, right),
                (Step::Property, Step::Field(_)) | (Step::Field(_), Step::Property)
            )
    })
}

/// The path a fact on `fact_path` gives the destination of a move from
/// `src_path` to `dst_path`: the rest below the source prefix, or the whole
/// destination prefix when the fact covers the source prefix.
fn forward(fact_path: &Path, src_path: &[Step], dst_path: &[Step], k: usize) -> Option<Path> {
    if let Some(rest) = below(fact_path, src_path) {
        return Some(Path::join(dst_path, rest, k));
    }
    if fact_path.len() <= src_path.len() && same_steps(fact_path.steps(), src_path) {
        return Some(Path::limited(dst_path.iter().copied(), k));
    }
    None
}

/// Moves into a fact's slot, backwards: memory below the destination is shared
/// with the source; an alias is the same place both ways.
fn move_back(body: &BodyIndex, fact: Fact, k: usize, derived: &mut Vec<(Fact, Origin)>) {
    for edge_id in &body.by_dst[fact.slot as usize] {
        let edge = &body.edges[*edge_id as usize];
        let (dst, src) = (edge.dst_path.steps(), edge.src_path.steps());
        let path = if edge.alias {
            forward(&fact.path, dst, src, k)
        } else {
            backward(&fact.path, dst, src, k)
        };
        if let Some(path) = path {
            derived.push((
                Fact::new(edge.src, path),
                Origin::Move {
                    from: fact,
                    stmt: edge.stmt,
                },
            ));
        }
    }
}

/// The path at the source of a move for a fact below a memory step of its
/// destination, which both now share.
fn backward(fact_path: &Path, dst_path: &[Step], src_path: &[Step], k: usize) -> Option<Path> {
    let rest = below(fact_path, dst_path)?;
    if !rest.iter().any(|step| step.is_memory()) {
        return None;
    }
    Some(Path::join(src_path, rest, k))
}
