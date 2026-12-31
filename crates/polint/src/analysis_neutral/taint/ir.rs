//! The flow program the data-flow solver reads: per function body, numbered
//! value slots and the statements that move values between them. A frontend
//! lowers its own IR into this shape (Go: the semantic sidecar's SSA; TypeScript:
//! its MIR, one slot per assignment).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use crate::analysis_neutral::taint::path::Path;

/// A function body's index in its [`FlowProgram`].
pub(crate) type FnId = u32;
/// A value slot of one function body.
pub(crate) type Slot = u32;
/// An interned struct field name.
pub(crate) type Sym = u32;

/// Stands for every field name that no path of the program uses. What reads a
/// field without naming it treats them all alike.
pub(crate) const UNUSED_NAME: Sym = Sym::MAX;

/// One step of an access path below a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Step {
    /// A struct field.
    Field(Sym),
    /// An element of a slice, array, map, string or channel.
    Elem,
    /// A property whose name is not known: any property of the object, and any
    /// element.
    Property,
    /// What a pointer points to.
    Deref,
    /// The value a promise settles to.
    Settled,
    /// The names of an object's properties.
    Names,
    /// The Nth value of a tuple (a call with several results).
    Result(u16),
    /// All that is reached from the value, but not the value: a library function that is
    /// given it wrote there. Only the last step of a path.
    Behind,
    /// The Nth free-variable binding of a closure of the body with this id
    /// ([`NO_BODY`] when the program has no body for it).
    Capture(FnId, u16),
}

/// What stands for a library function's arguments when it calls something itself:
/// one value, that holds any of them.
pub(crate) const GIVEN: &str = "given";

/// Stands for the methods that write a part of an object to another part of it: gives
/// all of the object for any part.
pub(crate) const WHOLE: &str = "whole";

/// Gives a library function what a function that it calls gave back to it.
pub(crate) const RETURNED: &str = "returned";

/// The function id a capture step names when the closure's body is unknown.
pub(crate) const NO_BODY: FnId = FnId::MAX;

impl Step {
    /// A step into memory another value may share: through a pointer, or into
    /// the elements a slice, map or channel refers to.
    pub(crate) fn is_memory(self) -> bool {
        matches!(
            self,
            Step::Deref | Step::Elem | Step::Property | Step::Behind
        )
    }
}

/// An operand: a slot, or a constant of the body.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Operand {
    Slot(Slot),
    Const(u32),
}

impl Operand {
    pub(crate) fn slot(self) -> Option<Slot> {
        match self {
            Operand::Slot(slot) => Some(slot),
            Operand::Const(_) => None,
        }
    }
}

/// How a call's candidate callees were found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Algorithm {
    /// The one callee the call names.
    Static,
    /// Variable-type analysis.
    Vta,
    /// Class-hierarchy analysis.
    Cha,
    /// A function without a body is given it, and is assumed to call it. Without
    /// a candidate, `interface` says what it can be: the name of a body that calls
    /// them all, or a description.
    Assumed,
    /// No call: a body with this statement says which functions an `Assumed` call
    /// can come to.
    Guess,
    /// No candidate is known.
    Unknown,
}

/// A candidate callee: a body in the program, or a function the program does
/// not have the body of, named.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Callee {
    Body(FnId),
    External(String),
}

/// How the call is made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub(crate) enum CallMode {
    #[default]
    Call,
    Go,
    Defer,
}

/// Where a statement is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub(crate) struct Pos {
    pub(crate) line: u32,
    pub(crate) col: u32,
    /// The call expression's byte span, for a call.
    pub(crate) start_byte: u32,
    pub(crate) end_byte: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StmtKind {
    /// `dst` gets everything `src` has.
    Copy { dst: Slot, src: Operand },
    /// `dst` gets what is at `base.step`.
    Load {
        dst: Slot,
        base: Operand,
        step: Step,
    },
    /// `dst.dst_path` is the same place as `base.path`: an address
    /// (`dst = &base.field`: `dst_path` is `[Deref]`, `path` `[Deref, Field]`),
    /// or a slice of an array (`dst_path` `[Elem]`, `path` `[Deref, Elem]`).
    Alias {
        dst: Slot,
        dst_path: Vec<Step>,
        base: Operand,
        path: Vec<Step>,
    },
    /// `target.path` gets `value` (`path` is `[Deref]` for `*target = value`).
    Store {
        target: Operand,
        path: Vec<Step>,
        value: Operand,
    },
    /// `dst` is a new memory location.
    Alloc { dst: Slot },
    /// `dst` is a closure of `function` binding `bindings` to its free variables.
    Closure {
        dst: Slot,
        function: Option<Callee>,
        bindings: Vec<Operand>,
    },
    /// A call: `dst` is its result (a tuple when the callee has several), `args`
    /// its arguments (a method's receiver first), `closure` the called closure
    /// value whose bindings are the callee's free variables. The `builtin` named
    /// [`GIVEN`] gives all that a library function gets and can pass on.
    Call {
        dst: Option<Slot>,
        callees: Vec<Callee>,
        algorithm: Algorithm,
        builtin: Option<String>,
        closure: Option<Slot>,
        args: Vec<Operand>,
        mode: CallMode,
        /// For an interface call, the interface method (`(pkg.Iface).Method`).
        interface: Option<String>,
    },
    /// The body returns `values`, one per result.
    Return { values: Vec<Operand> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stmt {
    pub(crate) kind: StmtKind,
    pub(crate) pos: Pos,
}

/// One function body.
#[derive(Clone, Debug, Default)]
pub(crate) struct FlowFunction {
    /// The qualified name (`example.com/app.F`, `(*example.com/app.T).M`).
    pub(crate) name: String,
    /// The other names the body is written with, as qualified as `name`.
    pub(crate) written_names: Vec<String>,
    /// The names of places its value can be in.
    pub(crate) possible_names: Vec<String>,
    /// The package (the unit) the body belongs to.
    pub(crate) unit: String,
    /// The file the body is written in, as the frontend names it.
    pub(crate) file: String,
    pub(crate) params: Vec<Slot>,
    /// Parameter 0 is the receiver, which the positions a question names do not
    /// count.
    pub(crate) receiver: bool,
    pub(crate) param_types: Vec<String>,
    pub(crate) free: Vec<Slot>,
    pub(crate) results: u16,
    pub(crate) slots: u32,
    /// Names of named slots: parameters, free variables, address-taken locals.
    pub(crate) names: BTreeMap<Slot, String>,
    /// The named slots that hold the address of the variable they are named after.
    pub(crate) addresses: BTreeSet<Slot>,
    /// The global each global-address slot stands for.
    pub(crate) globals: BTreeMap<Slot, String>,
    pub(crate) consts: Vec<String>,
    /// The kind of value each slot holds (`c` a context, `b` a boolean, `n` a
    /// number, `s` text, `p` a list of pointers, `l` another list, `o` one that can only refer to an
    /// object, never to a variable, `t` text of the platform, which refers to nothing, `a` a
    /// value of any type, `*` a pointer, `.` anything else); empty when every slot is `.`.
    pub(crate) classes: Vec<u8>,
    pub(crate) stmts: Vec<Stmt>,
    /// The calls whose last argument is a list the compiler makes, each with the
    /// arguments written there.
    pub(crate) packed: BTreeMap<u32, Vec<Operand>>,
    /// The fields of the object a slot holds or refers to, where the frontend knows
    /// them and the value it comes from can be another object.
    pub(crate) has: BTreeMap<Slot, BTreeSet<Sym>>,
    /// What the frontend could not settle.
    pub(crate) unsure: Unsure,
    /// The body this one is a copy of. A place in a copy is the same place.
    pub(crate) copy_of: Option<FnId>,
}

/// What a frontend leaves unsure about a body.
#[derive(Clone, Debug, Default)]
pub(crate) struct Unsure {
    /// Statements that may not move the value they name: a write another write can
    /// replace, a read that can see another value, or a call matched by its
    /// method's name.
    pub(crate) may: BTreeSet<u32>,
    /// Calls that may also reach a function that is not among their callees.
    pub(crate) open: BTreeSet<u32>,
    /// The parameter that takes every argument from its position on.
    pub(crate) rest: Option<u16>,
    /// Parameters whose type is guessed from their names.
    pub(crate) guessed: BTreeMap<Slot, String>,
    /// Copies that give an awaited value where it is no promise. What a promise
    /// settles to comes by another statement.
    pub(crate) awaited: BTreeSet<u32>,
    /// Slots whose value comes from code the program does not show.
    pub(crate) outside: BTreeSet<Slot>,
    /// Slots that hold text, a number or another value that refers to nothing, which no
    /// callee can change.
    pub(crate) text: BTreeSet<Slot>,
    /// Code the program does not show may call the body.
    pub(crate) exposed: bool,
    /// Constructs that can use any value of the body unseen, with their lines.
    pub(crate) untracked: BTreeSet<(u32, String)>,
    /// The name a call is written with (`api.read`), by its statement.
    pub(crate) called_as: BTreeMap<u32, String>,
    /// What is particular about a call, by its statement.
    pub(crate) calls: BTreeMap<u32, CallShape>,
}

/// What a frontend knows about how a call is written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CallShape {
    /// Argument 0 is the receiver, which the positions a question names do not
    /// count.
    pub(crate) receiver: bool,
    /// The first argument a spread can move: the ones from here on take any
    /// position from here on.
    pub(crate) spread: Option<u16>,
    /// Argument 0 is not written: a function called by its name, or the object
    /// `new` creates.
    pub(crate) bare: bool,
    /// The callee is known by the name of a method only, on an object that may
    /// have another method of that name.
    pub(crate) by_name: bool,
    /// The type of the object the method is called on is guessed.
    pub(crate) guessed: bool,
    /// Other statements already move what the call moves. It only names the
    /// function.
    pub(crate) translated: bool,
    /// It is not written: another call does this too. That one is the sink or source.
    pub(crate) implied: bool,
    /// By means of the result, an object can be stored below an argument unseen.
    pub(crate) installs: bool,
    /// Other statements move what the call moves, but for a model's propagators.
    pub(crate) settled: bool,
    /// The name says what comes out, also where the call can reach another function.
    /// That it can is reported.
    pub(crate) by_model: bool,
    /// The result can be, or hold, a part of an argument.
    pub(crate) shares: bool,
    /// Code outside the program keeps what it is given: it can call a function and
    /// change an object, also when the call only names the place.
    pub(crate) kept: bool,
    /// The error the call gives. Its text can quote whatever went in.
    pub(crate) error: Option<ErrorResult>,
    /// For [`GIVEN`] and [`RETURNED`]: the call of the library function.
    pub(crate) given_to: Option<u32>,
}

/// Which result of a call is an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ErrorResult {
    /// The only one.
    Only,
    /// One of several.
    At(u16),
}

/// Kinds of values a query can declare unable to carry what it tracks: a value
/// of such a kind never holds taint, and never reaches a sink.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ValueKinds(u8);

impl ValueKinds {
    pub(crate) const NONE: ValueKinds = ValueKinds(0);
    /// `context.Context` values.
    pub(crate) const CONTEXT: ValueKinds = ValueKinds(1);
    /// Booleans.
    pub(crate) const BOOLEAN: ValueKinds = ValueKinds(2);
    /// Numbers (integers, floats, complex numbers, and named types of them).
    pub(crate) const NUMBER: ValueKinds = ValueKinds(4);

    pub(crate) fn union(self, other: ValueKinds) -> ValueKinds {
        ValueKinds(self.0 | other.0)
    }

    /// Whether a slot of this class is one of these kinds.
    pub(crate) fn contains_class(self, class: u8) -> bool {
        let kind = match class {
            b'c' => ValueKinds::CONTEXT,
            b'b' => ValueKinds::BOOLEAN,
            b'n' => ValueKinds::NUMBER,
            _ => return false,
        };
        self.0 & kind.0 != 0
    }
}

impl FlowFunction {
    /// Whether all that a slot can refer to is an object, whose only parts are
    /// its properties.
    pub(crate) fn refers_to_object(&self, slot: Slot) -> bool {
        self.classes.get(slot as usize) == Some(&b'o')
    }

    /// Whether an object in a slot can have a place at a path: it has only its own fields,
    /// and a pointer has no elements.
    pub(crate) fn can_have(&self, slot: Slot, path: &Path) -> bool {
        if !path.is_empty() && self.classes.get(slot as usize) == Some(&b't') {
            return false;
        }
        // A promise of a promise settles to what that one settles to.
        if path.steps().starts_with(&[Step::Settled, Step::Settled]) {
            return false;
        }
        if path.steps().first() == Some(&Step::Elem) && self.is_pointer(slot) {
            return false;
        }
        let first = path.steps().iter().find(|step| **step != Step::Deref);
        let Some(Step::Field(field)) = first.filter(|_| !self.has.is_empty()) else {
            return true;
        };
        *field == UNUSED_NAME || self.has.get(&slot).is_none_or(|own| own.contains(field))
    }

    /// Whether a slot is a pointer, which has no elements itself.
    pub(crate) fn is_pointer(&self, slot: Slot) -> bool {
        self.classes.get(slot as usize) == Some(&b'*')
    }

    /// Whether a slot is a list, a map or a channel, whose elements can be replaced.
    pub(crate) fn is_list(&self, slot: Slot) -> bool {
        matches!(self.classes.get(slot as usize), Some(b'p' | b'l'))
    }

    /// Whether a slot is a list whose elements point to something.
    pub(crate) fn lists_pointers(&self, slot: Slot) -> bool {
        self.classes.get(slot as usize) == Some(&b'p')
    }

    /// Whether a function that writes to what a slot refers to can reach all that is stored
    /// there: it gets a value of any type, and finds out what it is.
    pub(crate) fn is_filled_deeply(&self, slot: Slot) -> bool {
        matches!(self.classes.get(slot as usize), Some(b'a' | b'p'))
    }

    /// The names that are the body's own, for a question and for a model.
    pub(crate) fn known_names(&self) -> impl Iterator<Item = &str> {
        let written = self.written_names.iter().map(String::as_str);
        std::iter::once(self.name.as_str()).chain(written)
    }

    pub(crate) fn call_shape(&self, stmt: u32) -> CallShape {
        self.unsure.calls.get(&stmt).copied().unwrap_or_default()
    }

    /// The parameters of `callee` that argument `position` of a call can be.
    pub(crate) fn parameters_of(
        &self,
        stmt: u32,
        position: u16,
        callee: &FlowFunction,
    ) -> Range<u16> {
        let rest = callee.unsure.rest.unwrap_or(u16::MAX);
        match self.call_shape(stmt).spread {
            Some(first) if position >= first => first.min(rest)..callee.params.len() as u16,
            _ => {
                let position = position.min(rest);
                position..position + 1
            }
        }
    }

    /// The arguments of a call with `count` of them that parameter `position`
    /// of `callee` can hold.
    pub(crate) fn arguments_of(
        &self,
        stmt: u32,
        count: usize,
        callee: &FlowFunction,
        position: u16,
    ) -> Range<usize> {
        let first = self.call_shape(stmt).spread.unwrap_or(u16::MAX);
        let from = usize::from(position.min(first)).min(count);
        if position >= first || callee.unsure.rest == Some(position) {
            from..count
        } else {
            from..(from + 1).min(count)
        }
    }
}

/// Every function body of a program, with the field names their paths use.
#[derive(Clone, Debug, Default)]
pub(crate) struct FlowProgram {
    pub(crate) functions: Vec<FlowFunction>,
    pub(crate) by_name: BTreeMap<String, FnId>,
    pub(crate) symbols: Vec<String>,
    /// The name each instance of a generic function or type is declared with.
    pub(crate) declared: BTreeMap<String, String>,
    /// The interfaces of the library that the program makes objects into.
    pub(crate) made: BTreeSet<String>,
    symbol_ids: BTreeMap<String, Sym>,
}

impl FlowProgram {
    pub(crate) fn symbol(&mut self, name: &str) -> Sym {
        if let Some(id) = self.symbol_ids.get(name) {
            return *id;
        }
        let id = self.symbols.len() as Sym;
        self.symbols.push(name.to_string());
        self.symbol_ids.insert(name.to_string(), id);
        id
    }

    /// The symbol of a name some path uses.
    pub(crate) fn known_symbol(&self, name: &str) -> Option<Sym> {
        self.symbol_ids.get(name).copied()
    }

    /// The name a function is declared with, which a model knows it by.
    pub(crate) fn declared_name<'a>(&'a self, name: &'a str) -> &'a str {
        self.declared.get(name).map_or(name, String::as_str)
    }

    pub(crate) fn symbol_name(&self, sym: Sym) -> &str {
        self.symbols
            .get(sym as usize)
            .map(String::as_str)
            .unwrap_or("")
    }

    /// Adds a body; a second body with the same name keeps the first.
    pub(crate) fn add(&mut self, function: FlowFunction) -> FnId {
        if let Some(id) = self.by_name.get(&function.name) {
            return *id;
        }
        let id = self.functions.len() as FnId;
        self.by_name.insert(function.name.clone(), id);
        self.functions.push(function);
        id
    }

    pub(crate) fn function(&self, id: FnId) -> &FlowFunction {
        &self.functions[id as usize]
    }

    /// The body a place is reported in: the one a copy was made of.
    pub(crate) fn written(&self, id: FnId) -> FnId {
        self.function(id).copy_of.unwrap_or(id)
    }

    /// Callees named before their bodies were added become body references.
    pub(crate) fn link(&mut self) {
        let by_name = self.by_name.clone();
        let link = |callee: &mut Callee| {
            if let Callee::External(name) = callee
                && let Some(id) = by_name.get(name.as_str())
            {
                *callee = Callee::Body(*id);
            }
        };
        for function in &mut self.functions {
            for stmt in &mut function.stmts {
                match &mut stmt.kind {
                    StmtKind::Call { callees, .. } => callees.iter_mut().for_each(link),
                    StmtKind::Closure {
                        function: Some(callee),
                        ..
                    } => link(callee),
                    _ => {}
                }
            }
        }
    }
}
