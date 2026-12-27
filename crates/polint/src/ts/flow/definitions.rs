//! Which assignments of a variable reach a use, over a body's MIR blocks.
//!
//! The flow program keeps one slot per assignment, so a use reads the slot of
//! the assignment that dominates it. Where several arrive, a slot at the join
//! copies each of them; it is made when a use first asks for it, so a body with
//! many joins pays only for the variables that change across them.

use std::collections::{BTreeMap, HashMap};

use crate::analysis_neutral::mir_body::{JumpKind, MirBlock, MirTerminatorKind};
use crate::analysis_neutral::taint::ir::Slot;

/// A variable's index in its body.
pub(super) type Var = usize;

/// The blocks of a body as a graph from its first block.
pub(super) struct Blocks {
    /// Each block's predecessors that can run, each with whether the edge is
    /// taken without an operation throwing.
    before: Vec<Vec<(usize, bool)>>,
    /// Whether the block runs in a pass in which nothing throws implicitly.
    pub(super) certain: Vec<bool>,
    pub(super) reachable: Vec<bool>,
    /// The straight run of blocks each belongs to, and its position there.
    run: Vec<(usize, usize)>,
    /// The first block of each run.
    heads: Vec<usize>,
    /// The place every path to a run's head passes last, and the run's number
    /// in reverse postorder.
    above: Vec<Option<(usize, usize)>>,
    order: Vec<usize>,
}

impl Blocks {
    pub(super) fn new(blocks: &[(&MirBlock, &MirTerminatorKind)]) -> Blocks {
        let index: HashMap<_, _> = blocks
            .iter()
            .enumerate()
            .map(|(at, (block, _))| (block.id, at))
            .collect();
        let after: Vec<Vec<(usize, bool)>> = blocks
            .iter()
            .map(|(_, terminator)| {
                successors(terminator)
                    .into_iter()
                    .filter_map(|(target, certain)| Some((*index.get(&target)?, certain)))
                    .collect()
            })
            .collect();
        let reach = |only_certain: bool| {
            let mut reached = vec![false; blocks.len()];
            let mut work = Vec::new();
            if let Some(first) = reached.first_mut() {
                *first = true;
                work.push(0);
            }
            while let Some(at) = work.pop() {
                for (next, certain) in &after[at] {
                    if (*certain || !only_certain) && !reached[*next] {
                        reached[*next] = true;
                        work.push(*next);
                    }
                }
            }
            reached
        };
        let reachable = reach(false);
        let certain = reach(true);
        let mut before = vec![Vec::new(); blocks.len()];
        for (at, targets) in after.iter().enumerate().filter(|(at, _)| reachable[*at]) {
            for (next, certain) in targets {
                before[*next].push((at, *certain));
            }
        }
        let mut result = Blocks {
            before,
            certain,
            reachable,
            run: vec![(usize::MAX, 0); blocks.len()],
            heads: Vec::new(),
            above: Vec::new(),
            order: Vec::new(),
        };
        result.lay_out_runs(&after);
        result.find_dominators(&after);
        result
    }

    /// The one block control certainly comes from.
    fn only_before(&self, block: usize) -> Option<usize> {
        match self.before[block].as_slice() {
            [(before, true)] if block != 0 => Some(*before),
            _ => None,
        }
    }

    fn lay_out_runs(&mut self, after: &[Vec<(usize, bool)>]) {
        for start in 0..self.before.len() {
            while self.reachable[start] && self.run[start].0 == usize::MAX {
                // The run this block continues, or its other branch, comes first.
                let mut head = start;
                while let Some(before) = self.only_before(head)
                    && self.run[before].0 == usize::MAX
                {
                    head = before;
                }
                let id = self.heads.len();
                self.heads.push(head);
                let mut next = Some(head);
                let mut position = 0;
                while let Some(at) = next {
                    self.run[at] = (id, position);
                    position += 1;
                    next = after[at].iter().map(|(next, _)| *next).find(|next| {
                        self.run[*next].0 == usize::MAX && self.only_before(*next) == Some(at)
                    });
                }
            }
        }
    }

    /// Immediate dominators over the runs, by the iteration of Cooper, Harvey
    /// and Kennedy. A run is one straight line, so a handler every operation of
    /// it can reach costs one step and not one per operation.
    fn find_dominators(&mut self, after: &[Vec<(usize, bool)>]) {
        let runs = self.heads.len();
        self.above = vec![None; runs];
        self.order = vec![usize::MAX; runs];
        let Some(first) = self
            .run
            .first()
            .map(|(run, _)| *run)
            .filter(|run| *run < runs)
        else {
            return;
        };
        let mut next = vec![Vec::new(); runs];
        for (block, targets) in after
            .iter()
            .enumerate()
            .filter(|(at, _)| self.reachable[*at])
        {
            for (target, _) in targets {
                if self.heads[self.run[*target].0] == *target {
                    next[self.run[block].0].push(self.run[*target].0);
                }
            }
        }
        let mut postorder = Vec::with_capacity(runs);
        let mut seen = vec![false; runs];
        seen[first] = true;
        let mut stack = vec![(first, 0)];
        while let Some((run, child)) = stack.pop() {
            match next[run].get(child) {
                Some(target) => {
                    stack.push((run, child + 1));
                    if !std::mem::replace(&mut seen[*target], true) {
                        stack.push((*target, 0));
                    }
                }
                None => postorder.push(run),
            }
        }
        postorder.reverse();
        for (number, run) in postorder.iter().enumerate() {
            self.order[*run] = number;
        }
        let mut before = vec![Vec::new(); runs];
        for run in &postorder {
            let head = self.heads[*run];
            let places: &mut Vec<(usize, usize)> = &mut before[*run];
            places.extend(self.before[head].iter().map(|(block, _)| self.run[*block]));
            places.sort_unstable();
            places.dedup_by_key(|(run, _)| *run);
        }
        let mut changed = true;
        while changed {
            changed = false;
            for run in postorder.iter().skip(1) {
                let mut found: Option<(usize, usize)> = None;
                for place in &before[*run] {
                    if place.0 != first && self.above[place.0].is_none() {
                        continue;
                    }
                    found = Some(match found {
                        Some(found) => self.common(found, *place),
                        None => *place,
                    });
                }
                if found.is_some() && self.above[*run] != found {
                    self.above[*run] = found;
                    changed = true;
                }
            }
        }
    }

    /// The last place every path to both places passes.
    fn common(&self, mut left: (usize, usize), mut right: (usize, usize)) -> (usize, usize) {
        while left.0 != right.0 {
            let later = if self.order[left.0] > self.order[right.0] {
                &mut left
            } else {
                &mut right
            };
            match self.above[later.0] {
                Some(above) => *later = above,
                None => return *later,
            }
        }
        (left.0, left.1.min(right.1))
    }

    /// Whether every path to block `below` first passes block `above`.
    fn dominates(&self, above: usize, below: usize) -> bool {
        let wanted = self.run[above];
        let mut at = self.run[below];
        while at.0 != wanted.0 {
            match self.above[at.0] {
                Some(next) if self.order[at.0] > self.order[wanted.0] => at = next,
                _ => return false,
            }
        }
        above != below && wanted.1 <= at.1
    }
}

/// Where a block's control goes, and whether it does so without an operation
/// throwing implicitly.
fn successors(
    terminator: &MirTerminatorKind,
) -> Vec<(crate::analysis_neutral::mir_body::MirBlockId, bool)> {
    use MirTerminatorKind as T;
    match terminator {
        T::Goto { target } => vec![(*target, true)],
        T::Branch {
            then_target,
            else_target,
            ..
        } => vec![(*then_target, true), (*else_target, true)],
        T::Switch {
            cases, otherwise, ..
        } => cases
            .iter()
            .map(|(_, target)| (*target, true))
            .chain([(*otherwise, true)])
            .collect(),
        T::Throw { unwind, .. } => vec![(*unwind, true)],
        T::Call { normal, unwind, .. } => [(*normal, true)]
            .into_iter()
            .chain(unwind.map(|unwind| (unwind, false)))
            .collect(),
        T::Suspend { resume, .. } => vec![(*resume, true)],
        T::Jump {
            kind,
            target,
            fallthrough,
        } => [(*target, *kind != JumpKind::ImplicitThrow)]
            .into_iter()
            .chain(fallthrough.map(|next| (next, true)))
            .collect(),
        T::Return { .. } | T::Unreachable | T::Unsupported { .. } => Vec::new(),
    }
}

/// An assignment: its block, its operation there, and the slot it fills.
#[derive(Clone, Copy, Debug)]
struct Definition {
    block: usize,
    at: usize,
    slot: Slot,
}

/// The slot a use reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reaching {
    Slot(Slot),
    /// No assignment reaches the use.
    Undefined,
}

/// A slot at a join, whose incoming values are still to be copied.
struct Join {
    var: Var,
    head: usize,
    slot: Slot,
}

/// Every assignment of every variable of a body.
#[derive(Default)]
pub(super) struct Definitions {
    /// A variable's only assignment, or none for one with several.
    only: HashMap<Var, Option<Definition>>,
    /// The assignments of each variable in each run, by position there: the
    /// block's, then the operation's.
    in_run: HashMap<(Var, usize), BTreeMap<(usize, usize), Slot>>,
    joins: HashMap<(Var, usize), Slot>,
    pending: Vec<Join>,
}

impl Definitions {
    /// Records that `var` gets `slot` at operation `at` of `block`.
    pub(super) fn define(
        &mut self,
        blocks: &Blocks,
        var: Var,
        block: usize,
        at: usize,
        slot: Slot,
    ) {
        self.only
            .entry(var)
            .and_modify(|only| *only = None)
            .or_insert(Some(Definition { block, at, slot }));
        let (run, position) = blocks.run[block];
        self.in_run
            .entry((var, run))
            .or_default()
            .insert((position, at), slot);
    }

    /// The slot holding `var` before operation `at` of `block`; `fresh` makes a
    /// slot for a join.
    pub(super) fn reaching(
        &mut self,
        blocks: &Blocks,
        var: Var,
        block: usize,
        at: usize,
        fresh: &mut impl FnMut() -> Slot,
    ) -> Reaching {
        let Some(only) = self.only.get(&var) else {
            return Reaching::Undefined;
        };
        if let Some(only) = only
            && (blocks.dominates(only.block, block) || (only.block == block && only.at < at))
        {
            return Reaching::Slot(only.slot);
        }
        let (mut run, mut position) = blocks.run[block];
        let mut at = at;
        loop {
            let before = self
                .in_run
                .get(&(var, run))
                .and_then(|definitions| definitions.range(..(position, at)).next_back());
            if let Some((_, slot)) = before {
                return Reaching::Slot(*slot);
            }
            let head = blocks.heads[run];
            if let Some(before) = blocks.only_before(head) {
                (run, position) = blocks.run[before];
                at = usize::MAX;
                continue;
            }
            if blocks.before[head].is_empty() {
                return Reaching::Undefined;
            }
            let pending = &mut self.pending;
            let slot = *self.joins.entry((var, head)).or_insert_with(|| {
                let slot = fresh();
                pending.push(Join { var, head, slot });
                slot
            });
            return Reaching::Slot(slot);
        }
    }

    /// The copies into the joins made so far: the join's slot, an incoming
    /// slot, and whether it arrives without an operation throwing.
    pub(super) fn settle_joins(
        &mut self,
        blocks: &Blocks,
        fresh: &mut impl FnMut() -> Slot,
    ) -> Vec<(Slot, Slot, bool)> {
        let mut copies = Vec::new();
        while let Some(join) = self.pending.pop() {
            for (before, certain) in blocks.before[join.head].clone() {
                let reaching = self.reaching(blocks, join.var, before, usize::MAX, fresh);
                if let Reaching::Slot(slot) = reaching {
                    copies.push((join.slot, slot, certain));
                }
            }
        }
        copies
    }
}
