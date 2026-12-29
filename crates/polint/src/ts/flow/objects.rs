//! Calls of the methods of an object a library gives: the client of an SDK, a step
//! of a query, the function that sets a state.
//!
//! The model names the calls that give such an object and its methods. Here the
//! object is followed through the flow program, and a call the call graph left open
//! gets the method's name. The call graph itself does not do this: a rule that asks
//! no flow question would pay for it.
//!
//! A property is one place for all objects, by its name. Where anything else can
//! arrive too, the call keeps its name and stays open.

use std::collections::{HashMap, HashSet};

use super::Lowering;
use crate::analysis_neutral::taint::ir::{
    Algorithm, CallMode, Callee, FlowFunction, FlowProgram, FnId, Operand, Slot, Step, Stmt,
    StmtKind, Sym,
};
use crate::ts::constraints::platform::{self, LibraryObject};
use crate::ts::flow::body::STATE;

/// What can be in a place: one bit for each name of the model, and these two.
type Kinds = u128;
/// A value the model does not name.
const OTHER: Kinds = 1;
/// An object or a list the program makes.
const OWN: Kinds = 2;
/// The first bit of a name.
const NAMED: usize = 2;

/// The names of the model: objects, their methods, and what leads to a method.
struct Names {
    list: Vec<String>,
    /// What a call of the name gives.
    gives: HashMap<String, usize>,
    /// Names of functions, not of objects.
    methods: Vec<bool>,
    /// The name writes the value of a state.
    sets: Vec<bool>,
    /// Names of values that are read.
    values: Vec<bool>,
}

impl Names {
    fn new(objects: &[LibraryObject]) -> Names {
        let mut names = Names {
            list: Vec::new(),
            gives: HashMap::new(),
            methods: Vec::new(),
            sets: Vec::new(),
            values: Vec::new(),
        };
        for object in objects {
            let result = names.number(&object.result);
            names.methods[result] |= object.methods.is_empty() && object.values.is_empty();
            for value in &object.values {
                let value = names.number(&format!("{}.{value}", object.result));
                names.values[value] = true;
            }
            for giver in &object.names {
                names.gives.insert(giver.clone(), result);
            }
            for method in &object.methods {
                let mut path = object.result.clone();
                for part in method.split('.') {
                    path = format!("{path}.{part}");
                    names.number(&path);
                }
                let method = names.number(&path);
                names.methods[method] = true;
                names.sets[method] |= object.sets;
            }
        }
        names
    }

    fn number(&mut self, name: &str) -> usize {
        if let Some(at) = self.list.iter().position(|known| known == name) {
            return at;
        }
        self.list.push(name.to_string());
        self.methods.push(false);
        self.sets.push(false);
        self.values.push(false);
        self.list.len() - 1
    }

    fn bit(at: usize) -> Kinds {
        1 << (NAMED + at)
    }

    /// The names in a set.
    fn of(&self, kinds: Kinds) -> impl Iterator<Item = usize> + '_ {
        (0..self.list.len()).filter(move |at| kinds & Names::bit(*at) != 0)
    }

    /// What a property of any of these can be.
    fn member(&self, kinds: Kinds, field: &str) -> Kinds {
        let mut found = kinds & OTHER;
        if kinds & OWN != 0 && is_number(field) {
            found |= OTHER; // Positions of the program's own lists are not followed.
        }
        for at in self.of(kinds) {
            let name = format!("{}.{field}", self.list[at]);
            let member = self.list.iter().position(|known| *known == name);
            found |= member.map_or(OTHER, Names::bit);
        }
        found
    }

    /// What a call of any of these gives.
    fn given(&self, kinds: Kinds) -> Kinds {
        let mut found = if kinds & (OTHER | OWN) != 0 { OTHER } else { 0 };
        for at in self.of(kinds) {
            let given = self.gives.get(&self.list[at]);
            found |= given.map_or(OTHER, |given| Names::bit(*given));
        }
        found
    }
}

fn is_number(field: &str) -> bool {
    field.starts_with(|first: char| first.is_ascii_digit())
}

/// The places values move between, as numbers: every slot, then the shared
/// variables, the properties by name and the results of the bodies.
#[derive(Default)]
struct Places {
    /// Where each body's slots begin.
    base: Vec<u32>,
    count: u32,
    cells: HashMap<String, u32>,
    fields: HashMap<Sym, u32>,
    results: Vec<u32>,
    moves: Vec<(u32, u32)>,
    /// `dst` is a property of `base`: (base, property, dst).
    members: Vec<(u32, Sym, u32)>,
    /// `dst` is what a call of a value gives: (value, dst).
    calls: Vec<(u32, u32)>,
    start: Vec<(u32, Kinds)>,
}

impl Places {
    fn slot(&self, function: usize, slot: Slot) -> u32 {
        self.base[function] + slot
    }

    fn cell(&mut self, name: &str) -> u32 {
        if let Some(place) = self.cells.get(name) {
            return *place;
        }
        self.count += 1;
        self.cells.insert(name.to_string(), self.count - 1);
        self.count - 1
    }

    fn field(&mut self, field: Sym) -> u32 {
        let next = self.count;
        let place = *self.fields.entry(field).or_insert(next);
        self.count += u32::from(place == next);
        place
    }
}

/// Names the open calls of the methods the model knows.
pub(super) fn settle(lowering: &mut Lowering<'_>) {
    let Some(app) = platform::embedded().and_then(|platform| platform.app.as_ref()) else {
        return;
    };
    let names = Names::new(&app.objects);
    let program = &lowering.program;
    let gives = |callee: &Callee| match callee {
        Callee::External(name) => names.gives.get(name).copied(),
        Callee::Body(_) => None,
    };
    let any = program.functions.iter().flat_map(|it| &it.stmts).any(
        |stmt| matches!(&stmt.kind, StmtKind::Call { callees, .. } if callees.iter().any(|it| gives(it).is_some())),
    );
    if !any {
        return;
    }
    let places = read(program, &names);
    let kinds = follow(&places, &names, program);
    name_values(lowering, &names, |id, slot| {
        kinds[places.slot(id, slot) as usize]
    });
    let value = lowering.program.symbol(STATE);
    for (id, function) in lowering.program.functions.iter_mut().enumerate() {
        let open: Vec<u32> = function.unsure.open.iter().copied().collect();
        for stmt in open {
            let call = OpenCall {
                id: id as FnId,
                stmt,
                value,
                functions: &lowering.functions,
            };
            name_call(function, &call, &names, |slot| {
                kinds[places.slot(id, slot) as usize]
            });
        }
        set_by_page(function, value, &names, |slot| {
            kinds[places.slot(id, slot) as usize]
        });
    }
}

/// `<input onChange={setText}/>`: the page gives the state an event.
fn set_by_page(
    function: &mut FlowFunction,
    value: Sym,
    names: &Names,
    kinds: impl Fn(Slot) -> Kinds,
) {
    let handlers = function.stmts.iter().filter_map(|stmt| match &stmt.kind {
        StmtKind::Call { callees, args, .. } => {
            let handles = |it: &Callee| matches!(it, Callee::External(name) if name.starts_with("jsx#") && name.contains(".on"));
            let given = args.get(1).and_then(|arg| arg.slot())?;
            let sets = names.of(kinds(given)).any(|at| names.sets[at]);
            (sets && callees.iter().any(handles)).then_some((given, stmt.pos))
        }
        _ => None,
    });
    let handlers: Vec<_> = handlers.collect();
    for (state, pos) in handlers {
        let event = function.slots;
        function.slots += 1;
        function.classes.push(b'o');
        function.unsure.outside.insert(event);
        let at = function.stmts.len() as u32;
        function.unsure.may.insert(at);
        let kind = StmtKind::Store {
            target: Operand::Slot(state),
            path: vec![Step::Deref, Step::Field(value)],
            value: Operand::Slot(event),
        };
        function.stmts.push(Stmt { kind, pos });
    }
}

/// Gives the values that are read from an object a name a source model can use, as if
/// each were a call.
fn name_values(lowering: &mut Lowering<'_>, names: &Names, kinds: impl Fn(usize, Slot) -> Kinds) {
    for (id, function) in lowering.program.functions.iter_mut().enumerate() {
        for at in 0..function.stmts.len() {
            let Stmt {
                kind:
                    StmtKind::Load {
                        dst,
                        step: Step::Field(_),
                        ..
                    },
                pos,
            } = function.stmts[at]
            else {
                continue;
            };
            let values = names.of(kinds(id, dst)).filter(|name| names.values[*name]);
            let callees: Vec<Callee> = values
                .map(|name| Callee::External(names.list[name].clone()))
                .collect();
            if callees.is_empty() {
                continue;
            }
            let call = function.stmts.len() as u32;
            function.unsure.calls.entry(call).or_default().receiver = true;
            function.stmts.push(Stmt {
                kind: StmtKind::Call {
                    dst: Some(dst),
                    callees,
                    algorithm: Algorithm::Cha,
                    builtin: None,
                    closure: None,
                    args: Vec::new(),
                    mode: CallMode::Call,
                    interface: None,
                },
                pos,
            });
        }
    }
}

/// Reads every statement as moves between places.
fn read(program: &FlowProgram, names: &Names) -> Places {
    let mut places = Places::default();
    for function in &program.functions {
        places.base.push(places.count);
        places.count += function.slots;
    }
    for _ in &program.functions {
        places.results.push(places.count);
        places.count += 1;
    }
    let called = passed_on(program);
    for (id, function) in program.functions.iter().enumerate() {
        let unsure = &function.unsure;
        let other = |places: &mut Places, slot: Slot| {
            let place = places.slot(id, slot);
            places.start.push((place, OTHER));
        };
        for slot in &unsure.outside {
            other(&mut places, *slot);
        }
        for (position, slot) in function.params.iter().enumerate() {
            let rest = unsure.rest.is_some_and(|rest| position >= rest as usize);
            if !called[id] || rest {
                other(&mut places, *slot);
            }
        }
        // The list of a state is the library's.
        let given: Vec<Slot> = function
            .stmts
            .iter()
            .filter_map(|stmt| match &stmt.kind {
                StmtKind::Call {
                    dst: Some(dst),
                    callees,
                    ..
                } => callees
                    .iter()
                    .any(|callee| matches!(callee, Callee::External(name) if names.gives.contains_key(name)))
                    .then_some(*dst),
                _ => None,
            })
            .collect();
        for (at, stmt) in function.stmts.iter().enumerate() {
            let at = at as u32;
            match &stmt.kind {
                StmtKind::Copy {
                    dst,
                    src: Operand::Slot(src),
                } if !unsure.awaited.contains(&at) => {
                    let (src, dst) = (places.slot(id, *src), places.slot(id, *dst));
                    places.moves.push((src, dst));
                }
                StmtKind::Load {
                    dst,
                    base: Operand::Slot(base),
                    step,
                } => {
                    let (from, to) = (places.slot(id, *base), places.slot(id, *dst));
                    match (step, function.globals.get(base)) {
                        (Step::Deref, Some(cell)) => {
                            let cell = places.cell(cell);
                            places.moves.push((cell, to));
                        }
                        (Step::Deref, None) => places.moves.push((from, to)),
                        (Step::Field(field), _) => {
                            places.members.push((from, *field, to));
                            if !is_number(program.symbol_name(*field)) {
                                let field = places.field(*field);
                                places.moves.push((field, to));
                            }
                        }
                        _ => places.start.push((to, OTHER)),
                    }
                }
                StmtKind::Store {
                    target: Operand::Slot(target),
                    path,
                    value: Operand::Slot(value),
                } => {
                    let from = places.slot(id, *value);
                    let to = match (path.as_slice(), function.globals.get(target)) {
                        ([Step::Deref], Some(cell)) => Some(places.cell(cell)),
                        ([.., Step::Field(field)], _)
                            if !is_number(program.symbol_name(*field)) =>
                        {
                            Some(places.field(*field))
                        }
                        _ => None,
                    };
                    places.moves.extend(to.map(|to| (from, to)));
                }
                StmtKind::Alloc { dst } if !given.contains(dst) => {
                    let place = places.slot(id, *dst);
                    places.start.push((place, OWN));
                }
                StmtKind::Closure { dst, .. } => other(&mut places, *dst),
                StmtKind::Return { values } => {
                    if let Some(Operand::Slot(value)) = values.first() {
                        let move_ = (places.slot(id, *value), places.results[id]);
                        places.moves.push(move_);
                    }
                }
                StmtKind::Call { .. } => read_call(&mut places, program, names, (id, at)),
                _ => {}
            }
        }
    }
    places
}

fn read_call(places: &mut Places, program: &FlowProgram, names: &Names, (id, at): (usize, u32)) {
    let function = &program.functions[id];
    let StmtKind::Call {
        dst,
        callees,
        closure,
        args,
        ..
    } = &function.stmts[at as usize].kind
    else {
        return;
    };
    let to = dst.map(|dst| places.slot(id, dst));
    for callee in callees {
        match callee {
            Callee::Body(target) => {
                let callee = &program.functions[*target as usize];
                for (position, arg) in args.iter().enumerate() {
                    let Operand::Slot(arg) = arg else {
                        continue;
                    };
                    for position in function.parameters_of(at, position as u16, callee) {
                        if let Some(param) = callee.params.get(position as usize) {
                            let to = places.slot(*target as usize, *param);
                            places.moves.push((places.slot(id, *arg), to));
                        }
                    }
                }
                let result = places.results[*target as usize];
                places.moves.extend(to.map(|to| (result, to)));
            }
            Callee::External(name) => {
                let given = names.gives.get(name);
                let kind = given.map_or(OTHER, |given| Names::bit(*given));
                places.start.extend(to.map(|to| (to, kind)));
            }
        }
    }
    if function.unsure.open.contains(&at)
        && let Some(to) = to
    {
        match closure {
            Some(value) => places.calls.push((places.slot(id, *value), to)),
            None => places.start.push((to, OTHER)),
        }
    }
}

/// The bodies all of whose calls the program shows: some call reaches the body, and
/// its function is only kept in a variable of its own, never handed on.
fn passed_on(program: &FlowProgram) -> Vec<bool> {
    let mut called = vec![false; program.functions.len()];
    let mut holders: HashMap<&str, Vec<FnId>> = HashMap::new();
    let mut held: HashMap<(usize, Slot), FnId> = HashMap::new();
    for (id, function) in program.functions.iter().enumerate() {
        for stmt in &function.stmts {
            match &stmt.kind {
                StmtKind::Call { callees, .. } => {
                    for callee in callees {
                        if let Callee::Body(target) = callee {
                            called[*target as usize] = true;
                        }
                    }
                }
                StmtKind::Closure {
                    dst,
                    function: Some(Callee::Body(target)),
                    ..
                } => {
                    held.insert((id, *dst), *target);
                }
                _ => {}
            }
        }
    }
    for (id, function) in program.functions.iter().enumerate() {
        for stmt in &function.stmts {
            if let StmtKind::Store {
                target: Operand::Slot(target),
                path,
                value: Operand::Slot(value),
            } = &stmt.kind
                && path.as_slice() == [Step::Deref]
                && let Some(cell) = function.globals.get(target)
                && let Some(kept) = held.get(&(id, *value))
            {
                holders.entry(cell.as_str()).or_default().push(*kept);
            }
        }
    }
    // Who has a function's value other than to call it can hand it to anybody.
    for (id, function) in program.functions.iter().enumerate() {
        let mut loaded: HashMap<Slot, &[FnId]> = HashMap::new();
        for stmt in &function.stmts {
            if let StmtKind::Load {
                dst,
                base: Operand::Slot(base),
                step: Step::Deref,
            } = &stmt.kind
                && let Some(kept) = function
                    .globals
                    .get(base)
                    .and_then(|cell| holders.get(cell.as_str()))
            {
                loaded.insert(*dst, kept);
            }
        }
        let mut hand_on = |operand: &Operand| {
            if let Operand::Slot(slot) = operand {
                let own = held.get(&(id, *slot)).into_iter();
                let shared = loaded.get(slot).copied().unwrap_or_default().iter();
                for target in own.chain(shared) {
                    called[*target as usize] = false;
                }
            }
        };
        for stmt in &function.stmts {
            match &stmt.kind {
                StmtKind::Call { args, .. } => args.iter().for_each(&mut hand_on),
                StmtKind::Copy { src, .. } => hand_on(src),
                StmtKind::Return { values } => values.iter().for_each(&mut hand_on),
                StmtKind::Store {
                    target: Operand::Slot(target),
                    path,
                    value,
                } if path.as_slice() != [Step::Deref] || !function.globals.contains_key(target) => {
                    hand_on(value);
                }
                _ => {}
            }
        }
    }
    called
}

/// What can be in each place.
fn follow(places: &Places, names: &Names, program: &FlowProgram) -> Vec<Kinds> {
    let mut moves = places.moves.clone();
    moves.sort_unstable();
    let mut members = places.members.clone();
    members.sort_unstable();
    let mut calls = places.calls.clone();
    calls.sort_unstable();
    let mut kinds: Vec<Kinds> = vec![0; places.count as usize];
    let mut work = Vec::new();
    let add = |kinds: &mut Vec<Kinds>, work: &mut Vec<u32>, place: u32, new: Kinds| {
        let held = &mut kinds[place as usize];
        if *held | new != *held {
            *held |= new;
            work.push(place);
        }
    };
    for (place, kind) in &places.start {
        add(&mut kinds, &mut work, *place, *kind);
    }
    while let Some(place) = work.pop() {
        let held = kinds[place as usize];
        let first = moves.partition_point(|(from, _)| *from < place);
        for (_, to) in moves[first..].iter().take_while(|(from, _)| *from == place) {
            add(&mut kinds, &mut work, *to, held);
        }
        let first = members.partition_point(|(base, ..)| *base < place);
        for (_, field, to) in members[first..]
            .iter()
            .take_while(|(base, ..)| *base == place)
        {
            let member = names.member(held, program.symbol_name(*field));
            add(&mut kinds, &mut work, *to, member);
        }
        let first = calls.partition_point(|(value, _)| *value < place);
        for (_, to) in calls[first..]
            .iter()
            .take_while(|(value, _)| *value == place)
        {
            add(&mut kinds, &mut work, *to, names.given(held));
        }
    }
    kinds
}

/// An open call, with the property a state holds its value in and the slots that hold
/// the function of a shared variable.
struct OpenCall<'l> {
    id: FnId,
    stmt: u32,
    value: Sym,
    functions: &'l HashSet<(FnId, Slot)>,
}

/// Gives an open call the names of the methods it can be of, and closes it when it
/// can be nothing else.
fn name_call(
    function: &mut FlowFunction,
    call: &OpenCall<'_>,
    names: &Names,
    kinds: impl Fn(Slot) -> Kinds,
) {
    let stmt = call.stmt;
    let StmtKind::Call {
        callees,
        closure,
        args,
        interface,
        ..
    } = &mut function.stmts[stmt as usize].kind
    else {
        return;
    };
    let Some(called) = *closure else {
        return;
    };
    let held = kinds(called);
    let methods: Vec<usize> = names.of(held).filter(|at| names.methods[*at]).collect();
    if methods.is_empty() {
        return;
    }
    for method in &methods {
        let name = Callee::External(names.list[*method].clone());
        if !callees.contains(&name) {
            callees.push(name);
        }
    }
    let only = callees.len() == 1 && held == Names::bit(methods[0]);
    let modelled = callees.iter().all(|it| matches!(it, Callee::External(_)));
    *interface = None;
    let args = args.clone();
    let shape = function.unsure.calls.entry(stmt).or_default();
    shape.by_name = false;
    shape.by_model = modelled;
    if only {
        *closure = None;
        function.unsure.open.remove(&stmt);
    }
    if methods.iter().any(|at| names.sets[*at]) {
        let followed = set_state(function, call, called, &args);
        let shape = function.unsure.calls.entry(stmt).or_default();
        shape.translated = only && followed;
        if only && !followed {
            function.unsure.open.insert(stmt);
        }
    }
}

/// Writes a state: the value the function gets, or what a function makes of the
/// value before. Says whether that is known.
fn set_state(
    function: &mut FlowFunction,
    call: &OpenCall<'_>,
    state: Slot,
    args: &[Operand],
) -> bool {
    let pos = function.stmts[call.stmt as usize].pos;
    let field = Step::Field(call.value);
    let push = |function: &mut FlowFunction, kind: StmtKind| {
        let at = function.stmts.len() as u32;
        if !matches!(kind, StmtKind::Load { .. }) {
            function.unsure.may.insert(at);
        }
        if matches!(kind, StmtKind::Call { .. }) {
            function.unsure.calls.entry(at).or_default().receiver = true;
        }
        function.stmts.push(Stmt { kind, pos });
    };
    let slot = |function: &mut FlowFunction| {
        function.slots += 1;
        function.classes.push(b'o');
        function.slots - 1
    };
    let mut known = true;
    for given in args.iter().skip(1).filter_map(|arg| arg.slot()) {
        let mut stored = given;
        match function_in(function, call, given) {
            Given::Value => {}
            Given::Unknown => known = false,
            Given::Function(update) => {
                let (object, before) = (slot(function), slot(function));
                stored = slot(function);
                for (dst, base, step) in [(object, state, Step::Deref), (before, object, field)] {
                    let base = Operand::Slot(base);
                    push(function, StmtKind::Load { dst, base, step });
                }
                let call = StmtKind::Call {
                    dst: Some(stored),
                    callees: vec![update],
                    algorithm: Algorithm::Cha,
                    builtin: None,
                    closure: None,
                    args: vec![Operand::Const(0), Operand::Slot(before)],
                    mode: CallMode::Call,
                    interface: None,
                };
                push(function, call);
            }
        }
        let store = StmtKind::Store {
            target: Operand::Slot(state),
            path: vec![Step::Deref, field],
            value: Operand::Slot(stored),
        };
        push(function, store);
    }
    known
}

enum Given {
    Value,
    Function(Callee),
    /// A function of a shared variable.
    Unknown,
}

/// Whether a slot holds a function: one written in the body, or one of a shared
/// variable.
fn function_in(function: &FlowFunction, call: &OpenCall<'_>, slot: Slot) -> Given {
    let mut slot = slot;
    for _ in 0..8 {
        let mut from = None;
        for stmt in &function.stmts {
            match &stmt.kind {
                StmtKind::Closure {
                    dst,
                    function: Some(update),
                    ..
                } if *dst == slot => return Given::Function(update.clone()),
                StmtKind::Copy {
                    dst,
                    src: Operand::Slot(src),
                } if *dst == slot => from = Some(*src),
                _ => {}
            }
        }
        match from {
            Some(src) => slot = src,
            None => break,
        }
    }
    if call.functions.contains(&(call.id, slot)) {
        return Given::Unknown;
    }
    Given::Value
}
