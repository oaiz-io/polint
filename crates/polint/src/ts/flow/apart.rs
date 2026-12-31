//! Keeps the calls into packages apart by the functions they are given.
//!
//! All calls of a package share its bodies, so a value one call hands in would come out
//! in every function any call ever gave the package. A call into a package is made on an
//! object that an earlier call into it gave (`const save = useSave({ run }); save.go(x)`),
//! or by itself (`run(f, x)`). The functions given to those calls are the ones the value
//! is for: calls with the same functions are a group.
//!
//! A group shares nothing with another. All bodies of packages its calls reach are copied
//! for it, with variables of their own, and in a copy a call does not come to the functions
//! only other groups are given. What that leaves out is reported where it is left out: the
//! call stays open, and a variable that others hold too has an unknown origin and gives
//! what is written to it to code that is not followed.
//!
//! A function of the app that passes what it is given on to a package (`useSaver(run)`) is
//! copied too. The app still calls the function itself, as it is: all that the app does
//! without a package is found there, and the copy only adds what goes through the package.
//!
//! The common bodies stay for the calls that no group is known for. Those of packages do
//! not call the functions given to an object the app goes on to use, which are called for
//! that object.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::analysis_neutral::package_graph::install_of;
use crate::analysis_neutral::taint::index::ProgramIndex;
use crate::analysis_neutral::taint::ir::{
    Algorithm, CallMode, CallShape, Callee, FlowFunction, FlowProgram, FnId, Operand, Slot, Step,
    Stmt, StmtKind, Sym,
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
    if !finder.package.contains(&true) {
        return Vec::new();
    }
    finder.add_forwarding();
    let Groups {
        groups,
        mut alone,
        mut owned,
    } = finder.groups();
    let from_packages = finder.called_by_packages();
    let Finder {
        inside, package, ..
    } = finder;

    let all_given: Given = groups
        .iter()
        .flat_map(|(given, _)| given)
        .copied()
        .collect();
    let count = program.functions.len();
    let of_app: Vec<bool> = program.functions.iter().map(is_of_app).collect();
    let limit = inside.iter().filter(|it| **it).count() * COPIES;
    let owners = owners_of_variables(program, &inside);
    let mut copies: Vec<(FnId, FnId)> = Vec::new();
    for (number, (given, calls)) in groups.iter().enumerate() {
        let bodies = reached(program, &inside, calls);
        if copies.len() + bodies.len() > limit {
            // Never half a group: all its calls use the common bodies, which then call its
            // functions for any value.
            for (id, stmt) in calls {
                let function = &mut program.functions[*id as usize];
                let mut callees = callees_of(&function.stmts[*stmt as usize].kind);
                if callees.any(|it| package[it as usize]) {
                    function.unsure.open.insert(*stmt);
                }
            }
            owned.retain(|it| !given.contains(it) && !bodies.contains(it));
            alone.extend(calls);
            continue;
        }
        let first = program.functions.len() as FnId;
        let copy_of: HashMap<FnId, FnId> = bodies.iter().copied().zip(first..).collect();
        for id in &bodies {
            let mut copy = program.functions[*id as usize].clone();
            copy.copy_of = Some(*id);
            // What only the app gives to a function of its own also goes to the function
            // itself, which calls them all.
            let says = !of_app[*id as usize] || from_packages.contains(id);
            keep_only(&mut copy, says, |it| {
                given.contains(&it) || !all_given.contains(&it)
            });
            for stmt in &mut copy.stmts {
                redirect(&mut stmt.kind, &copy_of);
            }
            own_variables(&mut copy, number, &owners, &copy_of);
            copies.push((program.functions.len() as FnId, *id));
            program.functions.push(copy);
        }
        for (id, stmt) in calls {
            call_copies(
                &mut program.functions[*id as usize],
                *stmt,
                &copy_of,
                &of_app,
            );
        }
    }
    // A call of the app that no group is known for can come to a function a copy made and
    // the app kept.
    let mut copies_of: HashMap<FnId, Vec<Callee>> = HashMap::new();
    for (copy, original) in copies.iter().filter(|(_, it)| of_app[*it as usize]) {
        let copies = copies_of.entry(*original).or_default();
        copies.push(Callee::Body(*copy));
    }
    for (id, stmt) in alone {
        let function = &mut program.functions[id as usize];
        let callees = callees_of(&function.stmts[stmt as usize].kind);
        let copies = callees.filter_map(|it| copies_of.get(&it)).flatten();
        let copies = copies.cloned().collect();
        call_beside(function, stmt, copies);
    }
    for (function, _) in program.functions[..count]
        .iter_mut()
        .zip(&package)
        .filter(|(_, package)| **package)
    {
        keep_only(function, true, |it| !owned.contains(&it));
    }
    copies
}

/// The calls of the app into packages, by the functions they are for.
struct Groups {
    groups: Vec<(Given, Vec<Call>)>,
    /// The calls that no function is known for.
    alone: Vec<Call>,
    /// The functions given only to objects the app goes on to use.
    owned: Given,
}

struct Finder<'p> {
    program: &'p FlowProgram,
    index: &'p ProgramIndex,
    /// Whether each body is one of a package.
    package: Vec<bool>,
    /// Whether each body is copied: those of packages, those the lowering made, and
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
    is_of_app_file(&function.file)
}

/// Whether a file is one of the app. A body the lowering made has none.
fn is_of_app_file(file: &str) -> bool {
    !file.is_empty() && install_of(file).0 == "."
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
        Finder {
            program,
            index,
            package: functions
                .clone()
                .map(|it| install_of(&it.file).0 != ".")
                .collect(),
            inside: functions.map(|it| !is_of_app(it)).collect(),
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

    /// The functions of the app that call a package, by themselves or by a function they
    /// call or that is written in them.
    fn leading_to_packages(&self) -> Vec<bool> {
        let mut leads = vec![false; self.program.functions.len()];
        let packages = (0..leads.len()).filter(|id| self.package[*id]);
        let mut work: Vec<usize> = packages.collect();
        while let Some(id) = work.pop() {
            let callers = self.index.callers[id].iter().map(|(caller, _)| caller);
            // A package that makes a closure of its own says nothing of who has it.
            let creators = self.index.creators[id].iter().filter(|_| !self.package[id]);
            for from in callers.chain(creators) {
                let from = *from as usize;
                if !self.inside[from] && !std::mem::replace(&mut leads[from], true) {
                    work.push(from);
                }
            }
        }
        leads
    }

    /// The copied functions of the app that a package calls, by itself or by another one.
    fn called_by_packages(&self) -> HashSet<FnId> {
        let mut found = HashSet::new();
        let packages = (0..self.package.len()).filter(|id| self.package[*id]);
        let mut work: Vec<usize> = packages.collect();
        while let Some(id) = work.pop() {
            for stmt in &self.program.functions[id].stmts {
                for callee in callees_of(&stmt.kind) {
                    let copied = self.inside[callee as usize] && !self.package[callee as usize];
                    if copied && found.insert(callee) {
                        work.push(callee as usize);
                    }
                }
            }
        }
        found
    }

    /// Functions of the app that pass on to a package what they are given
    /// (`useSaver(run)`) are kept apart like those of a package: the ones called from
    /// several places with different functions as an argument, and the functions written in
    /// them.
    fn add_forwarding(&mut self) {
        let leads = self.leading_to_packages();
        let mut found = Vec::new();
        for (id, function) in self.program.functions.iter().enumerate() {
            let callers = &self.index.callers[id];
            if !leads[id] || callers.len() < 2 {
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

    /// The calls of the app into packages, each with the bodies of them it enters. Those
    /// in the functions that are copied are the last.
    fn entries(&self) -> Vec<(Call, Vec<FnId>)> {
        let mut entries = Vec::new();
        let functions = self.program.functions.iter().enumerate();
        let own = functions.clone().filter(|(id, _)| !self.inside[*id]);
        let copied = functions.filter(|(id, it)| self.inside[*id] && is_of_app(it));
        for (id, function) in own.chain(copied) {
            let copied = self.inside[id];
            for (at, stmt) in function.stmts.iter().enumerate() {
                let bodies = callees_of(&stmt.kind).filter(|it| {
                    let forwards =
                        || self.inside[*it as usize] && is_of_app(self.program.function(*it));
                    self.package[*it as usize] || (!copied && forwards())
                });
                let bodies: Vec<_> = bodies.collect();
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
            // A copied function gives those written in it.
            let copied = self.inside[*id as usize];
            functions.retain(|it| {
                let function = self.program.function(*it);
                is_of_app(function) && self.inside[*it as usize] == copied
            });
            given.push(functions);
        }
        let own = |at: &usize| !self.inside[entries[*at].0.0 as usize];

        // What is given to an object counts for the call that made it.
        let mut to_object = given.clone();
        for (at, functions) in given.iter().enumerate().filter(|(at, _)| own(at)) {
            for maker in makers[at].iter().filter(|it| own(it)) {
                to_object[*maker].extend(functions);
            }
        }
        // An object that an object gave also has what the calls before it were given
        // (`connect(run).child().send(x)`). What the other objects of these calls are given
        // is not for it.
        let before = |at: usize| {
            let mut found = BTreeSet::new();
            let mut work = makers[at].clone();
            while let Some(maker) = work.pop() {
                if own(&maker) && maker != at && found.insert(maker) {
                    work.extend(&makers[maker]);
                }
            }
            found
        };
        let mut groups: BTreeMap<Given, Vec<Call>> = BTreeMap::new();
        let mut alone = Vec::new();
        for (at, (call, _)) in entries.iter().enumerate().filter(|(at, _)| own(at)) {
            let mut all = to_object[at].clone();
            for maker in makers[at].iter().filter(|it| own(it)) {
                all.extend(&to_object[*maker]);
            }
            for maker in before(at) {
                all.extend(&given[maker]);
            }
            if all.is_empty() {
                alone.push(*call);
            } else {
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
            alone,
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

/// The bodies a call can come to.
fn callees_of(kind: &StmtKind) -> impl Iterator<Item = FnId> + '_ {
    let callees = match kind {
        StmtKind::Call { callees, .. } => callees.as_slice(),
        _ => &[],
    };
    callees.iter().filter_map(body_of)
}

/// Takes the other callees from the calls of a body. If it `says` so, such a call stays
/// open.
fn keep_only(function: &mut FlowFunction, says: bool, keeps: impl Fn(FnId) -> bool) {
    for (at, stmt) in function.stmts.iter_mut().enumerate() {
        if let StmtKind::Call { callees, .. } = &mut stmt.kind {
            let before = callees.len();
            callees.retain(|callee| body_of(callee).is_none_or(&keeps));
            if says && callees.len() < before {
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

/// Sends a call of the app to the copies of the bodies of packages it comes to. For a
/// function of the app that is copied it still calls the function itself, and beside it, by
/// a call that is not written, the copy.
fn call_copies(
    function: &mut FlowFunction,
    stmt: u32,
    copy_of: &HashMap<FnId, FnId>,
    of_app: &[bool],
) {
    let callees = callees_of(&function.stmts[stmt as usize].kind);
    let copies = callees.filter(|it| of_app[*it as usize]);
    let copies = copies.filter_map(|it| copy_of.get(&it).copied());
    let copies = copies.map(Callee::Body).collect();
    call_beside(function, stmt, copies);
    let in_package = |it: &&mut Callee| matches!(it, Callee::Body(id) if of_app.get(*id as usize) == Some(&false));
    if let StmtKind::Call { callees, .. } = &mut function.stmts[stmt as usize].kind {
        for callee in callees.iter_mut().filter(in_package) {
            if let Callee::Body(id) = callee
                && let Some(copy) = copy_of.get(id)
            {
                *id = *copy;
            }
        }
    }
}

/// Adds a call that is not written: what a call passes also goes to other callees, and what
/// these give is also its result.
fn call_beside(function: &mut FlowFunction, stmt: u32, others: Vec<Callee>) {
    let Stmt { mut kind, pos } = function.stmts[stmt as usize].clone();
    let StmtKind::Call { callees, .. } = &mut kind else {
        return;
    };
    if others.is_empty() {
        return;
    }
    *callees = others;
    let at = function.stmts.len() as u32;
    let shape = CallShape {
        implied: true,
        ..function.call_shape(stmt)
    };
    function.unsure.calls.insert(at, shape);
    if function.unsure.may.contains(&stmt) {
        function.unsure.may.insert(at);
    }
    function.stmts.push(Stmt { kind, pos });
}

/// The copied bodies that calls come to, or make a closure of on the way.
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
            // Code that holds a function of a package can call it outside of the group. For
            // one of the app that calls the function itself.
            copy.unsure.exposed |= !is_of_app_file(&copy.file);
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
