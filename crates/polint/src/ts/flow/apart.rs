//! Keeps the calls into packages apart by the functions they are given.
//!
//! All calls of a package share its bodies, so a value one call hands in would come out
//! in every function any call ever gave the package. A call into a package is made on an
//! object that an earlier call into it gave (`const save = useSave({ run }); save.go(x)`),
//! or by itself (`run(f, x)`). The functions given to those calls are the ones the value
//! is for: calls with the same functions are a group.
//!
//! A group shares nothing with another. All bodies of packages its calls reach are copied
//! for it, with variables of their own, and in a copy a call that can come to functions of
//! the app comes only to those of the group. What that leaves out is reported where it is
//! left out: the call stays open, and a variable that others hold too has an unknown
//! origin and gives what is written to it to code that is not followed.
//!
//! The common bodies stay for the calls that no group is known for. They do not call the
//! functions given to an object the app goes on to use, which are called for that object.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::analysis_neutral::package_graph::install_of;
use crate::analysis_neutral::taint::index::ProgramIndex;
use crate::analysis_neutral::taint::ir::{
    Algorithm, CallMode, Callee, FlowFunction, FlowProgram, FnId, Operand, Slot, Step, Stmt,
    StmtKind, Sym,
};

/// The copies of all groups together have at most this many bodies for each body of a
/// package. A group beyond that uses the common bodies.
const COPIES: usize = 64;

/// Stands for the body a copied function gives a variable to that other calls hold too.
const SHARED_VARIABLE: &str = "a variable that other calls share";

type Call = (FnId, u32);
type Given = BTreeSet<FnId>;

/// Copies the bodies of packages for the calls that can be told apart. Gives each copy
/// with the body it was made of.
pub(super) fn settle(program: &mut FlowProgram, index: &ProgramIndex) -> Vec<(FnId, FnId)> {
    let mut finder = Finder::new(program, index);
    if !finder.inside.contains(&true) {
        return Vec::new();
    }
    finder.add_forwarding();
    let Groups { groups, mut owned } = finder.groups();
    let inside = finder.inside;

    let count = program.functions.len();
    let limit = inside.iter().filter(|it| **it).count() * COPIES;
    let owners = owners_of_variables(program, &inside);
    let mut copies: Vec<(FnId, FnId)> = Vec::new();
    for (number, (given, calls)) in groups.iter().enumerate() {
        let bodies = reached(program, &inside, calls);
        if copies.len() + bodies.len() > limit {
            // Never half a group: all its calls use the common bodies, which then call its
            // functions for any value.
            for (id, stmt) in calls {
                program.functions[*id as usize].unsure.open.insert(*stmt);
            }
            owned.retain(|it| !given.contains(it));
            continue;
        }
        let first = program.functions.len() as FnId;
        let copy_of: HashMap<FnId, FnId> = bodies.iter().copied().zip(first..).collect();
        for id in &bodies {
            let mut copy = program.functions[*id as usize].clone();
            copy.copy_of = Some(*id);
            keep_only(&mut copy, |it| inside[it as usize] || given.contains(&it));
            for stmt in &mut copy.stmts {
                redirect(&mut stmt.kind, &copy_of);
            }
            own_variables(&mut copy, number, &owners, &copy_of);
            copies.push((program.functions.len() as FnId, *id));
            program.functions.push(copy);
        }
        for (id, stmt) in calls {
            let call = &mut program.functions[*id as usize].stmts[*stmt as usize];
            redirect(&mut call.kind, &copy_of);
        }
    }
    for (function, _) in program.functions[..count]
        .iter_mut()
        .zip(&inside)
        .filter(|(_, inside)| **inside)
    {
        keep_only(function, |it| !owned.contains(&it));
    }
    copies
}

/// The calls of the app into packages, by the functions they are for.
struct Groups {
    groups: Vec<(Given, Vec<Call>)>,
    /// The functions given only to objects the app goes on to use.
    owned: Given,
}

struct Finder<'p> {
    program: &'p FlowProgram,
    index: &'p ProgramIndex,
    /// Whether each body is kept apart: those of packages, those the lowering made, and
    /// functions of the app that pass on what they are given.
    inside: Vec<bool>,
    /// What is written to the variables bodies share.
    writes: HashMap<u32, Vec<(FnId, Slot)>>,
}

/// What a value can come from.
#[derive(Default)]
struct Origins {
    calls: BTreeSet<Call>,
    functions: Given,
}

fn is_of_app(function: &FlowFunction) -> bool {
    !function.file.is_empty() && install_of(&function.file).0 == "."
}

impl<'p> Finder<'p> {
    fn new(program: &'p FlowProgram, index: &'p ProgramIndex) -> Finder<'p> {
        let mut writes: HashMap<u32, Vec<(FnId, Slot)>> = HashMap::new();
        for (id, function) in program.functions.iter().enumerate() {
            for stmt in &function.stmts {
                if let StmtKind::Store {
                    target: Operand::Slot(target),
                    path,
                    value: Operand::Slot(value),
                } = &stmt.kind
                    && path.as_slice() == [Step::Deref]
                    && let Some(variable) = index.bodies[id].global_of[*target as usize]
                {
                    writes
                        .entry(variable)
                        .or_default()
                        .push((id as FnId, *value));
                }
            }
        }
        let functions = program.functions.iter();
        let packages = functions
            .clone()
            .any(|it| install_of(&it.file).0 != "." && !it.file.is_empty());
        Finder {
            program,
            index,
            inside: functions.map(|it| packages && !is_of_app(it)).collect(),
            writes,
        }
    }

    /// The arguments a call passes to a parameter of a body.
    fn arguments(&self, (caller, stmt): Call, callee: FnId, position: u16) -> Vec<(FnId, Slot)> {
        let calling = self.program.function(caller);
        let StmtKind::Call { args, .. } = &calling.stmts[stmt as usize].kind else {
            return Vec::new();
        };
        let callee = self.program.function(callee);
        let range = calling.arguments_of(stmt, args.len(), callee, position);
        let slots = args[range].iter().filter_map(|arg| arg.slot());
        slots.map(|slot| (caller, slot)).collect()
    }

    /// Functions of the app that pass on what they are given (`useSaver(run)`) are kept
    /// apart like those of a package: the ones called from several places with different
    /// functions as an argument, and the functions written in them.
    fn add_forwarding(&mut self) {
        let mut found = Vec::new();
        for (id, function) in self.program.functions.iter().enumerate() {
            let callers = &self.index.callers[id];
            if self.inside[id] || callers.len() < 2 {
                continue;
            }
            let id = id as FnId;
            let differs = (1..function.params.len() as u16).any(|position| {
                let given = callers
                    .iter()
                    .map(|call| self.functions_of(self.arguments(*call, id, position)));
                let given: BTreeSet<Given> = given.filter(|it| !it.is_empty()).collect();
                given.len() > 1
            });
            if differs {
                found.push(id);
            }
        }
        while let Some(id) = found.pop() {
            if std::mem::replace(&mut self.inside[id as usize], true) {
                continue;
            }
            for stmt in &self.program.function(id).stmts {
                if let StmtKind::Closure {
                    function: Some(Callee::Body(inner)),
                    ..
                } = &stmt.kind
                {
                    found.push(*inner);
                }
            }
        }
    }

    /// The function a slot is made a closure of.
    fn closure(&self, id: FnId, slot: Slot) -> Option<FnId> {
        let stmt = self.index.bodies[id as usize].closure_of[slot as usize]?;
        match &self.program.function(id).stmts[stmt as usize].kind {
            StmtKind::Closure {
                function: Some(Callee::Body(target)),
                ..
            } => Some(*target),
            _ => None,
        }
    }

    /// The functions a value itself is, not those it holds.
    fn functions_of(&self, mut work: Vec<(FnId, Slot)>) -> Given {
        let mut found = Given::new();
        let mut seen = HashSet::new();
        while let Some((id, slot)) = work.pop() {
            if !seen.insert((id, slot)) {
                continue;
            }
            found.extend(self.closure(id, slot));
            let body = &self.index.bodies[id as usize];
            for edge in &body.by_dst[slot as usize] {
                let edge = &body.edges[*edge as usize];
                match &self.program.function(id).stmts[edge.stmt as usize].kind {
                    StmtKind::Copy { .. } => work.push((id, edge.src)),
                    StmtKind::Load {
                        step: Step::Deref, ..
                    } => {
                        let variable = body.global_of[edge.src as usize];
                        let writes = variable.and_then(|it| self.writes.get(&it));
                        work.extend(writes.into_iter().flatten());
                    }
                    _ => {}
                }
            }
        }
        found
    }

    /// The calls into packages and the functions the values come from, followed backwards
    /// through copies, variables, properties, parameters and results. `held` also takes
    /// what is stored below a value.
    fn origins(&self, start: impl Iterator<Item = (FnId, Slot)>, held: bool) -> Origins {
        let mut found = Origins::default();
        let mut seen: HashSet<(FnId, Slot, Option<Sym>)> = HashSet::new();
        let mut work: Vec<_> = start.map(|(id, slot)| (id, slot, None)).collect();
        while let Some((id, slot, field)) = work.pop() {
            if !seen.insert((id, slot, field)) {
                continue;
            }
            found.functions.extend(self.closure(id, slot));
            let function = self.program.function(id);
            let body = &self.index.bodies[id as usize];
            for edge in &body.by_dst[slot as usize] {
                let edge = &body.edges[*edge as usize];
                match &function.stmts[edge.stmt as usize].kind {
                    StmtKind::Load {
                        step: Step::Field(name),
                        ..
                    } => work.push((id, edge.src, Some(*name))),
                    StmtKind::Load {
                        step: Step::Deref, ..
                    } if let Some(variable) = body.global_of[edge.src as usize] => {
                        let writes = self.writes.get(&variable).into_iter().flatten();
                        work.extend(writes.map(|(id, slot)| (*id, *slot, field)));
                    }
                    StmtKind::Store { path, .. } => {
                        let stored = path.iter().rev().find_map(|step| match step {
                            Step::Field(name) => Some(*name),
                            _ => None,
                        });
                        if held || field.is_none() || stored.is_none() || field == stored {
                            work.push((id, edge.src, None));
                        }
                    }
                    _ => work.push((id, edge.src, field)),
                }
            }
            for stmt in &body.results[slot as usize] {
                let StmtKind::Call { callees, .. } = &function.stmts[*stmt as usize].kind else {
                    continue;
                };
                for target in callees.iter().filter_map(body_of) {
                    let inside = self.inside[target as usize];
                    if inside {
                        found.calls.insert((id, *stmt));
                    }
                    // A function of the app that passes on what it is given can return an
                    // object that another call made.
                    if !inside || is_of_app(self.program.function(target)) {
                        let returned = self.index.bodies[target as usize].returned.iter();
                        work.extend(returned.map(|(slot, ..)| (target, *slot, field)));
                    }
                }
            }
            if let Some(position) = body.param_of[slot as usize] {
                for call in &self.index.callers[id as usize] {
                    let arguments = self.arguments(*call, id, position).into_iter();
                    work.extend(arguments.map(|(caller, slot)| (caller, slot, field)));
                }
            }
        }
        found
    }

    /// The calls of the app into packages, each with the bodies of them it enters.
    fn entries(&self) -> Vec<(Call, Vec<FnId>)> {
        let mut entries = Vec::new();
        for (id, function) in self.program.functions.iter().enumerate() {
            if self.inside[id] {
                continue;
            }
            for (at, stmt) in function.stmts.iter().enumerate() {
                let StmtKind::Call { callees, .. } = &stmt.kind else {
                    continue;
                };
                let bodies = callees.iter().filter_map(body_of);
                let bodies: Vec<_> = bodies.filter(|it| self.inside[*it as usize]).collect();
                if !bodies.is_empty() {
                    entries.push(((id as FnId, at as u32), bodies));
                }
            }
        }
        entries
    }

    fn groups(&self) -> Groups {
        let entries = self.entries();
        let number: HashMap<Call, usize> = entries
            .iter()
            .enumerate()
            .map(|(at, (call, _))| (*call, at))
            .collect();
        // For each call: those that made its object, and the functions of the app it gives.
        let mut makers: Vec<Vec<usize>> = Vec::new();
        let mut given: Vec<Given> = Vec::new();
        for ((id, at), _) in &entries {
            let StmtKind::Call { args, closure, .. } =
                &self.program.function(*id).stmts[*at as usize].kind
            else {
                continue;
            };
            let slots = |args: &[Operand]| -> Vec<(FnId, Slot)> {
                let slots = args.iter().filter_map(|it| it.slot());
                slots.map(|slot| (*id, slot)).collect()
            };
            let (on, args) = args.split_at(args.len().min(1));
            let on = slots(on).into_iter().chain(closure.map(|slot| (*id, slot)));
            let made = self.origins(on, false).calls;
            makers.push(
                made.iter()
                    .filter_map(|it| number.get(it).copied())
                    .collect(),
            );
            let mut functions = self.origins(slots(args).into_iter(), true).functions;
            functions.retain(|it| !self.inside[*it as usize]);
            given.push(functions);
        }

        // What is given to an object counts for the call that made it.
        let mut to_object = given.clone();
        for (functions, makers) in given.iter().zip(&makers) {
            for maker in makers {
                to_object[*maker].extend(functions);
            }
        }
        let mut groups: BTreeMap<Given, Vec<Call>> = BTreeMap::new();
        for (at, (call, _)) in entries.iter().enumerate() {
            let mut all = to_object[at].clone();
            for maker in &makers[at] {
                all.extend(&to_object[*maker]);
            }
            if !all.is_empty() {
                groups.entry(all).or_default().push(*call);
            }
        }

        // What one call of a body gives is used as an object, so what its other calls give
        // is one too, also where the app does not use it.
        let used: BTreeSet<usize> = makers.iter().flatten().copied().collect();
        let making: HashSet<FnId> = used
            .iter()
            .flat_map(|it| &entries[*it].1)
            .copied()
            .collect();
        let mut owned = Given::new();
        let mut handed_over = Given::new();
        for (at, functions) in given.iter().enumerate() {
            let bodies = &entries[at].1;
            let to_object = !makers[at].is_empty() || bodies.iter().any(|it| making.contains(it));
            let to = if to_object {
                &mut owned
            } else {
                &mut handed_over
            };
            to.extend(functions);
        }
        Groups {
            groups: groups.into_iter().collect(),
            owned: &owned - &handed_over,
        }
    }
}

fn body_of(callee: &Callee) -> Option<FnId> {
    match callee {
        Callee::Body(id) => Some(*id),
        Callee::External(_) => None,
    }
}

/// Takes the other callees from the calls of a body. Such a call stays open.
fn keep_only(function: &mut FlowFunction, keeps: impl Fn(FnId) -> bool) {
    for (at, stmt) in function.stmts.iter_mut().enumerate() {
        if let StmtKind::Call { callees, .. } = &mut stmt.kind {
            let before = callees.len();
            callees.retain(|callee| body_of(callee).is_none_or(&keeps));
            if callees.len() < before {
                function.unsure.open.insert(at as u32);
            }
        }
    }
}

/// Sends a call or a closure to the copies of its bodies.
fn redirect(kind: &mut StmtKind, copy_of: &HashMap<FnId, FnId>) {
    let redirect = |callee: &mut Callee| {
        if let Callee::Body(id) = callee
            && let Some(copy) = copy_of.get(id)
        {
            *id = *copy;
        }
    };
    match kind {
        StmtKind::Call { callees, .. } => callees.iter_mut().for_each(redirect),
        StmtKind::Closure {
            function: Some(callee),
            ..
        } => redirect(callee),
        _ => {}
    }
}

/// The bodies kept apart that calls come to, or make a closure of on the way.
fn reached(program: &FlowProgram, inside: &[bool], calls: &[Call]) -> BTreeSet<FnId> {
    fn visit(kind: &StmtKind, work: &mut Vec<FnId>) {
        match kind {
            StmtKind::Call { callees, .. } => work.extend(callees.iter().filter_map(body_of)),
            StmtKind::Closure {
                function: Some(callee),
                ..
            } => work.extend(body_of(callee)),
            _ => {}
        }
    }
    let mut found = BTreeSet::new();
    let mut work = Vec::new();
    for (id, stmt) in calls {
        visit(&program.function(*id).stmts[*stmt as usize].kind, &mut work);
    }
    while let Some(id) = work.pop() {
        if inside.get(id as usize) == Some(&true) && found.insert(id) {
            for stmt in &program.function(id).stmts {
                visit(&stmt.kind, &mut work);
            }
        }
    }
    found
}

/// The body that has each variable that functions written in it share. The variables of a
/// module are not of one call.
fn owners_of_variables(program: &FlowProgram, inside: &[bool]) -> HashMap<String, FnId> {
    let mut owners = HashMap::new();
    for (function, _) in program.functions.iter().zip(inside).filter(|it| *it.1) {
        for variable in function.globals.values() {
            if let Some((owner, _)) = variable.rsplit_once('.')
                && !owner.ends_with("#<module>")
                && let Some(owner) = program.by_name.get(owner)
                && inside[*owner as usize]
            {
                owners.insert(variable.clone(), *owner);
            }
        }
    }
    owners
}

/// Gives a copy the variables of its group. Where the group does not call the body that has
/// a variable, others hold the same one: what they write is of unknown origin here, and
/// what is written here leaves by a way that is not followed.
fn own_variables(
    copy: &mut FlowFunction,
    group: usize,
    owners: &HashMap<String, FnId>,
    copy_of: &HashMap<FnId, FnId>,
) {
    let mut others = HashSet::new();
    for (slot, variable) in &mut copy.globals {
        let Some(owner) = owners.get(variable) else {
            continue;
        };
        if copy_of.contains_key(owner) {
            // Code that holds the function can call it outside of the group.
            copy.unsure.exposed = true;
        } else {
            others.insert(*slot);
        }
        variable.push_str(&format!("~{group}"));
    }
    let mut leaving = Vec::new();
    for stmt in &copy.stmts {
        match &stmt.kind {
            StmtKind::Load {
                dst,
                base: Operand::Slot(base),
                ..
            } if others.contains(base) => {
                copy.unsure.outside.insert(*dst);
            }
            StmtKind::Store {
                target: Operand::Slot(target),
                value,
                ..
            } if others.contains(target) => leaving.push((*value, stmt.pos)),
            _ => {}
        }
    }
    for (value, pos) in leaving {
        copy.unsure.open.insert(copy.stmts.len() as u32);
        let kind = StmtKind::Call {
            dst: None,
            callees: Vec::new(),
            algorithm: Algorithm::Cha,
            builtin: None,
            closure: None,
            args: vec![Operand::Const(0), value],
            mode: CallMode::Call,
            interface: Some(SHARED_VARIABLE.to_string()),
        };
        copy.stmts.push(Stmt { kind, pos });
    }
}
