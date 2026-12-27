//! Which closures a slot can hold, and which the variables hold that those captured. A
//! write to a captured variable goes back to every place that can have passed the
//! closure. In a program that wraps many functions in the same way, only this tells the
//! places apart.

use std::collections::BTreeSet;

use crate::analysis_neutral::taint::index::{FxHashMap, FxHashSet, ProgramIndex};
use crate::analysis_neutral::taint::ir::{Callee, FlowProgram, FnId, Slot, Step, StmtKind};
use crate::analysis_neutral::taint::path::Path;

/// How many closures in closures are told apart: as many as an access path names.
const LEVELS: usize = 3;

/// The most calls a value is followed out of.
const MAX_CALLS: usize = 6;

/// The most slots looked at for one level.
const MAX_SLOTS: usize = 256;

/// The bodies of the closures a path goes through one inside the other, up to the first
/// step that is of an object.
pub(crate) fn captures(path: &Path) -> Vec<FnId> {
    let mut found = Vec::new();
    for step in path.steps() {
        match step {
            Step::Capture(body, _) => found.push(*body),
            Step::Deref => {}
            _ => break,
        }
    }
    found
}

/// The closures a slot can hold, those in their variables, and so on. A level is none
/// when it can have one that is not known.
#[derive(Clone, Debug)]
pub(crate) struct HeldClosures {
    levels: [Option<BTreeSet<FnId>>; LEVELS],
}

/// A slot of a body, with the calls that led into the body, the last one last.
type Place = (FnId, Slot, Vec<(FnId, u32)>);

impl HeldClosures {
    pub(crate) fn new(
        program: &FlowProgram,
        index: &ProgramIndex,
        id: FnId,
        slot: Slot,
    ) -> HeldClosures {
        let mut levels = [None, None, None];
        let mut places = vec![(id, slot, Vec::new())];
        for level in &mut levels {
            let Some((bodies, inside)) = closures_at(program, index, places) else {
                break;
            };
            *level = Some(bodies);
            places = inside;
        }
        HeldClosures { levels }
    }

    /// Whether it can hold these closures, each in a variable of the one before.
    pub(crate) fn allows(&self, captures: &[FnId]) -> bool {
        let known = captures.iter().zip(&self.levels);
        known
            .take_while(|(_, level)| level.is_some())
            .all(|(body, level)| level.as_ref().is_some_and(|level| level.contains(body)))
    }
}

/// The closures some places can hold, and the places their variables are filled from.
fn closures_at(
    program: &FlowProgram,
    index: &ProgramIndex,
    mut work: Vec<Place>,
) -> Option<(BTreeSet<FnId>, Vec<Place>)> {
    let mut bodies = BTreeSet::new();
    let mut inside = Vec::new();
    let mut seen: FxHashSet<Place> = FxHashSet::default();
    while let Some(place) = work.pop() {
        if !seen.insert(place.clone()) {
            continue;
        }
        if seen.len() > MAX_SLOTS {
            return None;
        }
        let (id, slot, calls) = place;
        let function = program.function(id);
        let body = &index.bodies[id as usize];
        let at = slot as usize;
        if function.unsure.text.contains(&slot) {
            continue;
        }
        if let Some(position) = body.param_of[at] {
            let given = |edge: &u32| body.edges[*edge as usize].dst_path.is_empty();
            if body.by_dst[at].iter().any(given) {
                return None;
            }
            // Of the call that led here, and of no other.
            let mut outer = calls.clone();
            let (caller, stmt) = outer.pop()?;
            let calling = program.function(caller);
            let StmtKind::Call { args, .. } = &calling.stmts[stmt as usize].kind else {
                return None;
            };
            let args = &args[calling.arguments_of(stmt, args.len(), function, position)];
            let args = args.iter().filter_map(|arg| arg.slot());
            work.extend(args.map(|slot| (caller, slot, outer.clone())));
            continue;
        }
        if body.free_of[at].is_some() || body.global_of[at].is_some() {
            return None;
        }
        let mut known = false;
        if let Some(stmt) = body.closure_of[at] {
            let StmtKind::Closure {
                function: Some(Callee::Body(made)),
                bindings,
                ..
            } = &function.stmts[stmt as usize].kind
            else {
                return None;
            };
            bodies.insert(*made);
            for binding in bindings.iter().filter_map(|binding| binding.slot()) {
                inside.push((id, binding, calls.clone()));
            }
            known = true;
        }
        for edge in &body.by_dst[at] {
            let edge = &body.edges[*edge as usize];
            let kind = &function.stmts[edge.stmt as usize].kind;
            if matches!(kind, StmtKind::Closure { .. }) {
                continue; // What it captured is a level below.
            }
            if matches!(kind, StmtKind::Copy { .. }) {
                work.push((id, edge.src, calls.clone()));
                known = true;
            } else if edge.dst_path.steps() == [Step::Deref] && !edge.alias && body.made[at] {
                // The value of a variable, where the slot is its address.
                work.push((id, edge.src, calls.clone()));
            } else {
                return None;
            }
        }
        for stmt in &body.results[at] {
            let StmtKind::Call {
                callees, builtin, ..
            } = &function.stmts[*stmt as usize].kind
            else {
                return None;
            };
            let open = builtin.is_some() || function.unsure.open.contains(stmt);
            if open || callees.is_empty() || calls.len() >= MAX_CALLS {
                return None;
            }
            for callee in callees {
                let Callee::Body(callee) = callee else {
                    return None;
                };
                if program.function(*callee).results > 1 {
                    return None;
                }
                let mut inner = calls.clone();
                inner.push((id, *stmt));
                let returned = &index.bodies[*callee as usize].returned;
                work.extend(
                    returned
                        .iter()
                        .map(|(slot, _, _)| (*callee, *slot, inner.clone())),
                );
            }
            known = true;
        }
        if body.made[at] {
            // Only the body that makes a variable is seen to write to it.
            if !body.arg_uses[at].is_empty()
                || !body.returns[at].is_empty()
                || written(index, body, slot, program, id)
            {
                return None;
            }
            known = true;
        }
        if !known {
            return None;
        }
    }
    Some((bodies, inside))
}

/// Where a body has a function value from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FunctionFrom {
    Param(u16),
    Free(u16),
}

/// The parameter or the captured variable that a slot has its value from, when it can be
/// no other: a variable that gets one value and no more.
pub(crate) fn function_from(
    program: &FlowProgram,
    index: &ProgramIndex,
    id: FnId,
    mut slot: Slot,
) -> Option<FunctionFrom> {
    let body = &index.bodies[id as usize];
    for _ in 0..MAX_CALLS {
        let at = slot as usize;
        if let Some(position) = body.param_of[at] {
            return body.by_dst[at]
                .is_empty()
                .then_some(FunctionFrom::Param(position));
        }
        let [edge] = body.by_dst[at].as_slice() else {
            return None;
        };
        let edge = &body.edges[*edge as usize];
        if edge.alias || !edge.dst_path.is_empty() || !body.results[at].is_empty() {
            return None;
        }
        match edge.src_path.steps() {
            [] => slot = edge.src,
            [Step::Deref] => {
                let position = body.free_of[edge.src as usize]?;
                let creations = &index.creations[id as usize];
                let once = |(creator, stmt): &(FnId, u32)| {
                    filled_once(program, index, *creator, *stmt, position)
                };
                let fixed = !creations.is_empty() && creations.iter().all(once);
                return fixed.then_some(FunctionFrom::Free(position));
            }
            _ => return None,
        }
    }
    None
}

/// Whether the variable that a closure captures at a position gets one value only.
fn filled_once(
    program: &FlowProgram,
    index: &ProgramIndex,
    id: FnId,
    stmt: u32,
    position: u16,
) -> bool {
    let StmtKind::Closure { bindings, .. } = &program.function(id).stmts[stmt as usize].kind else {
        return false;
    };
    let binding = bindings.get(usize::from(position));
    let Some(slot) = binding.and_then(|binding| binding.slot()) else {
        return false;
    };
    let body = &index.bodies[id as usize];
    let at = slot as usize;
    body.made[at]
        && body.by_dst[at].len() == 1
        && body.arg_uses[at].is_empty()
        && body.returns[at].is_empty()
        && !written(index, body, slot, program, id)
}

/// Whether a closure writes to a variable that it captured.
fn written(
    index: &ProgramIndex,
    body: &crate::analysis_neutral::taint::index::BodyIndex,
    slot: Slot,
    program: &FlowProgram,
    id: FnId,
) -> bool {
    body.by_src[slot as usize].iter().any(|edge| {
        let edge = &body.edges[*edge as usize];
        match &program.function(id).stmts[edge.stmt as usize].kind {
            StmtKind::Load { .. } => false,
            StmtKind::Closure {
                function: Some(Callee::Body(made)),
                ..
            } => {
                let Some(Step::Capture(_, position)) = edge.dst_path.steps().first() else {
                    return true;
                };
                let inner = &index.bodies[*made as usize];
                let free = program.function(*made).free.get(usize::from(*position));
                free.is_none_or(|free| {
                    let at = *free as usize;
                    let kept = |edge: &u32| {
                        let edge = &inner.edges[*edge as usize];
                        edge.alias || edge.src_path.is_empty()
                    };
                    !inner.by_dst[at].is_empty()
                        || !inner.arg_uses[at].is_empty()
                        || !inner.returns[at].is_empty()
                        || inner.by_src[at].iter().any(kept)
                })
            }
            _ => true,
        }
    })
}

/// The callers of a body, by the closures each of them can hold.
#[derive(Clone, Debug, Default)]
pub(crate) struct Holders {
    held: Vec<Vec<HeldClosures>>,
    /// For each level, the callers that hold a body there, and those that can hold any.
    by_body: [FxHashMap<FnId, Vec<u32>>; LEVELS],
    any: [Vec<u32>; LEVELS],
}

impl Holders {
    /// Adds the next caller with what its slots can hold.
    pub(crate) fn add(&mut self, at: u32, held: &[HeldClosures]) {
        for (level, (by_body, any)) in self.by_body.iter_mut().zip(&mut self.any).enumerate() {
            let mut bodies = BTreeSet::new();
            let mut open = false;
            for held in held {
                match &held.levels[level] {
                    Some(held) => bodies.extend(held.iter().copied()),
                    None => open = true,
                }
            }
            if open {
                any.push(at);
                continue;
            }
            for body in bodies {
                by_body.entry(body).or_default().push(at);
            }
        }
        self.held.push(held.to_vec());
    }

    /// The callers that can hold these closures, each in a variable of the one before.
    pub(crate) fn of(&self, captures: &[FnId]) -> Vec<u32> {
        let levels = captures.iter().zip(self.by_body.iter().zip(&self.any));
        let lists = levels.map(|(body, (by_body, any))| (by_body.get(body), any));
        let size =
            |(some, any): &(Option<&Vec<u32>>, &Vec<u32>)| some.map_or(0, Vec::len) + any.len();
        let Some((some, any)) = lists.min_by_key(size) else {
            return Vec::new();
        };
        let mut found: Vec<u32> = some.into_iter().flatten().chain(any).copied().collect();
        found.sort_unstable();
        found.retain(|at| {
            let mut held = self.held[*at as usize].iter();
            held.any(|held| held.allows(captures))
        });
        found
    }
}
