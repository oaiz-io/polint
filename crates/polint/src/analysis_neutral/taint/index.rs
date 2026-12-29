//! Per-body indexes the solver reads: the moves between slots as edges, and
//! where each slot is passed, returned or bound, all indexed by slot.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{BuildHasherDefault, Hasher};

use crate::analysis_neutral::taint::ir::{
    Algorithm, Callee, FlowFunction, FlowProgram, FnId, NO_BODY, Operand, Slot, Step, StmtKind, Sym,
};
use crate::analysis_neutral::taint::path::Path;

/// A fast hasher for small integer-like keys (the hash `rustc` uses).
#[derive(Default, Clone, Copy)]
pub(crate) struct FxHasher {
    hash: u64,
}

const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

impl FxHasher {
    fn add(&mut self, value: u64) {
        self.hash = (self.hash.rotate_left(5) ^ value).wrapping_mul(SEED);
    }
}

impl Hasher for FxHasher {
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut value = 0u64;
            for (index, byte) in chunk.iter().enumerate() {
                value |= u64::from(*byte) << (8 * index);
            }
            self.add(value);
        }
    }

    fn write_u8(&mut self, value: u8) {
        self.add(u64::from(value));
    }

    fn write_u16(&mut self, value: u16) {
        self.add(u64::from(value));
    }

    fn write_u32(&mut self, value: u32) {
        self.add(u64::from(value));
    }

    fn write_u64(&mut self, value: u64) {
        self.add(value);
    }

    fn write_usize(&mut self, value: usize) {
        self.add(value as u64);
    }

    fn finish(&self) -> u64 {
        self.hash
    }
}

pub(crate) type FxBuild = BuildHasherDefault<FxHasher>;
pub(crate) type FxHashMap<K, V> = HashMap<K, V, FxBuild>;
pub(crate) type FxHashSet<K> = std::collections::HashSet<K, FxBuild>;

/// A move of values between two slot paths.
///
/// A value edge copies `src.src_path` (and everything below it) to
/// `dst.dst_path`; because both then refer to the same memory, a fact below a
/// memory step of the destination also holds at the source. An alias edge says
/// the two paths are the same place (`dst = &base.field`: `*dst` is
/// `base.field`), so facts cross it both ways.
#[derive(Clone, Debug)]
pub(crate) struct Edge {
    pub(crate) dst: Slot,
    pub(crate) dst_path: Path,
    pub(crate) src: Slot,
    pub(crate) src_path: Path,
    pub(crate) alias: bool,
    pub(crate) stmt: u32,
}

#[derive(Debug, Default)]
pub(crate) struct BodyIndex {
    pub(crate) edges: Vec<Edge>,
    /// Edges by source slot, and by destination slot.
    pub(crate) by_src: Vec<Vec<u32>>,
    pub(crate) by_dst: Vec<Vec<u32>>,
    /// Where a slot is a call argument: (call statement, argument position).
    pub(crate) arg_uses: Vec<Vec<(u32, u16)>>,
    /// Where a slot is written as an argument that the compiler puts into a list:
    /// (call statement, argument position).
    pub(crate) packed_uses: Vec<Vec<(u32, u16)>>,
    /// Where a slot is the closure value a call calls.
    pub(crate) closure_uses: Vec<Vec<u32>>,
    /// Where a slot is returned: (statement, result position).
    pub(crate) returns: Vec<Vec<(u32, u16)>>,
    /// The returned slots in order: (slot, statement, result position).
    pub(crate) returned: Vec<(Slot, u32, u16)>,
    /// The calls whose result each slot is.
    pub(crate) results: Vec<Vec<u32>>,
    /// The first slot that stands for each global.
    pub(crate) global_slots: FxHashMap<u32, Slot>,
    /// The parameter, free variable and global each slot is, if any.
    pub(crate) param_of: Vec<Option<u16>>,
    pub(crate) free_of: Vec<Option<u16>>,
    pub(crate) global_of: Vec<Option<u32>>,
    /// Whether the body makes the memory that a slot is the address of.
    pub(crate) made: Vec<bool>,
    /// The closure statement that creates a closure value.
    pub(crate) closure_of: Vec<Option<u32>>,
    /// Field loads and field addresses, by field symbol: the slot holding the
    /// loaded value or the address.
    pub(crate) field_loads: BTreeMap<u32, Vec<Slot>>,
    pub(crate) field_addrs: BTreeMap<u32, Vec<Slot>>,
}

impl BodyIndex {
    /// Leaves out the moves of statements a frontend found not to happen.
    pub(crate) fn forget(&mut self, stmts: &std::collections::HashSet<u32>) {
        let edges = &self.edges;
        for uses in self.by_src.iter_mut().chain(&mut self.by_dst) {
            uses.retain(|edge| !stmts.contains(&edges[*edge as usize].stmt));
        }
    }

    pub(crate) fn new(function: &FlowFunction, global_ids: &BTreeMap<String, u32>) -> BodyIndex {
        let slots = function.slots as usize;
        let mut index = BodyIndex {
            by_src: vec![Vec::new(); slots],
            by_dst: vec![Vec::new(); slots],
            arg_uses: vec![Vec::new(); slots],
            packed_uses: vec![Vec::new(); slots],
            closure_uses: vec![Vec::new(); slots],
            returns: vec![Vec::new(); slots],
            results: vec![Vec::new(); slots],
            param_of: vec![None; slots],
            free_of: vec![None; slots],
            global_of: vec![None; slots],
            closure_of: vec![None; slots],
            made: vec![false; slots],
            ..BodyIndex::default()
        };
        for (position, slot) in function.params.iter().enumerate() {
            index.param_of[*slot as usize] = Some(position as u16);
        }
        for (position, slot) in function.free.iter().enumerate() {
            index.free_of[*slot as usize] = Some(position as u16);
        }
        for (slot, name) in &function.globals {
            let global = global_ids.get(name).copied();
            index.global_of[*slot as usize] = global;
            if let Some(global) = global {
                index.global_slots.entry(global).or_insert(*slot);
            }
        }
        let path = |steps: &[Step]| Path::limited(steps.iter().copied(), usize::MAX);
        for (stmt_index, stmt) in function.stmts.iter().enumerate() {
            let stmt_id = stmt_index as u32;
            match &stmt.kind {
                StmtKind::Copy { dst, src } => {
                    if let Some(src) = src.slot() {
                        index.edge(*dst, Path::EMPTY, src, Path::EMPTY, false, stmt_id);
                    }
                }
                StmtKind::Load { dst, base, step } => {
                    if let Some(base) = base.slot() {
                        index.edge(*dst, Path::EMPTY, base, path(&[*step]), false, stmt_id);
                        if let Step::Field(sym) = step {
                            index.field_loads.entry(*sym).or_default().push(*dst);
                        }
                    }
                }
                StmtKind::Alias {
                    dst,
                    dst_path,
                    base,
                    path: base_path,
                } => {
                    if let Some(base) = base.slot() {
                        index.edge(*dst, path(dst_path), base, path(base_path), true, stmt_id);
                        if let (Some(Step::Field(sym)), [Step::Deref]) =
                            (base_path.last(), dst_path.as_slice())
                        {
                            index.field_addrs.entry(*sym).or_default().push(*dst);
                        }
                    }
                }
                StmtKind::Store {
                    target,
                    path: target_path,
                    value,
                } => {
                    if let (Some(target), Some(value)) = (target.slot(), value.slot()) {
                        index.edge(
                            target,
                            path(target_path),
                            value,
                            Path::EMPTY,
                            false,
                            stmt_id,
                        );
                    }
                }
                StmtKind::Alloc { dst } => index.made[*dst as usize] = true,
                StmtKind::Closure {
                    dst,
                    function: closure,
                    bindings,
                } => {
                    index.closure_of[*dst as usize] = Some(stmt_id);
                    let body = match closure {
                        Some(Callee::Body(id)) => *id,
                        _ => NO_BODY,
                    };
                    for (position, binding) in bindings.iter().enumerate() {
                        if let Some(binding) = binding.slot() {
                            index.edge(
                                *dst,
                                path(&[Step::Capture(body, position as u16)]),
                                binding,
                                Path::EMPTY,
                                false,
                                stmt_id,
                            );
                        }
                    }
                }
                StmtKind::Call {
                    dst, args, closure, ..
                } => {
                    if let Some(dst) = dst {
                        index.results[*dst as usize].push(stmt_id);
                    }
                    for (position, arg) in args.iter().enumerate() {
                        if let Operand::Slot(slot) = arg {
                            index.arg_uses[*slot as usize].push((stmt_id, position as u16));
                        }
                    }
                    if let Some(closure) = closure {
                        index.closure_uses[*closure as usize].push(stmt_id);
                    }
                }
                StmtKind::Return { values } => {
                    for (position, value) in values.iter().enumerate() {
                        if let Operand::Slot(slot) = value {
                            index.returns[*slot as usize].push((stmt_id, position as u16));
                        }
                    }
                }
            }
        }
        for (stmt, written) in &function.packed {
            let StmtKind::Call { args, .. } = &function.stmts[*stmt as usize].kind else {
                continue;
            };
            for (at, argument) in written.iter().enumerate() {
                if let Operand::Slot(slot) = argument {
                    let position = args.len().saturating_sub(1) + at;
                    index.packed_uses[*slot as usize].push((*stmt, position as u16));
                }
            }
        }
        for (slot, uses) in index.returns.iter().enumerate() {
            let slot = slot as Slot;
            index
                .returned
                .extend(uses.iter().map(|(stmt, at)| (slot, *stmt, *at)));
        }
        index
    }

    /// The properties the body uses of the object a slot refers to, or none when
    /// it can use any part of the object: it passes the object on, stores it, or
    /// names a property by a value. The slot is a call's `result` or stands for
    /// a global that holds the object.
    pub(crate) fn fields_used(&self, slot: Slot, result: bool) -> Option<BTreeSet<Sym>> {
        /// What a slot is: the global, the object's reference, the object.
        #[derive(Clone, Copy, PartialEq)]
        enum Is {
            Global,
            Reference,
            Object,
        }
        let mut fields = BTreeSet::new();
        let mut work = vec![(slot, if result { Is::Reference } else { Is::Global })];
        while let Some((slot, is)) = work.pop() {
            let at = slot as usize;
            let passed = !self.arg_uses[at].is_empty()
                || !self.closure_uses[at].is_empty()
                || !self.returns[at].is_empty()
                || self.param_of[at].is_some()
                || self.free_of[at].is_some()
                || (is != Is::Global && self.global_of[at].is_some())
                || self.results[at].len() > usize::from(result && is == Is::Reference);
            if passed {
                return None;
            }
            for edge in &self.by_src[at] {
                let edge = &self.edges[*edge as usize];
                match (is, edge.src_path.steps(), edge.dst_path.steps()) {
                    (Is::Global, [Step::Deref], []) => work.push((edge.dst, Is::Reference)),
                    (Is::Reference, [Step::Deref], []) => work.push((edge.dst, Is::Object)),
                    (Is::Reference, [], []) => work.push((edge.dst, Is::Reference)),
                    (Is::Object, [Step::Field(field)], []) => {
                        fields.insert(*field);
                    }
                    _ => return None,
                }
            }
            // A slot that also gets another value is not only this object.
            let mut values = 0;
            for edge in &self.by_dst[at] {
                let edge = &self.edges[*edge as usize];
                match (is, edge.dst_path.steps()) {
                    (Is::Reference, [Step::Deref, Step::Field(field), ..]) => {
                        fields.insert(*field);
                    }
                    (Is::Reference | Is::Object, []) if values == 0 => values += 1,
                    _ => return None,
                }
            }
            if result && values > 0 && self.results[at].len() == 1 {
                return None;
            }
        }
        Some(fields)
    }

    /// Whether a slot is the address of something that the body makes, or of a part of it.
    pub(crate) fn is_local(&self, mut slot: Slot) -> bool {
        for _ in 0..self.made.len() {
            if self.made[slot as usize] {
                return true;
            }
            let mut into = self.by_dst[slot as usize].iter();
            let base = into.find(|edge| self.edges[**edge as usize].alias);
            let Some(edge) = base else {
                return false;
            };
            slot = self.edges[*edge as usize].src;
        }
        false
    }

    /// The slots, and those whose value the body stores below them.
    pub(crate) fn stored_in(&self, mut slots: Vec<Slot>) -> Vec<Slot> {
        let mut seen = FxHashSet::default();
        let mut found = Vec::new();
        while let Some(slot) = slots.pop() {
            if seen.insert(slot) {
                found.push(slot);
                let into = self.by_dst[slot as usize].iter();
                let into = into.map(|edge| &self.edges[*edge as usize]);
                slots.extend(
                    into.filter(|edge| edge.src_path.is_empty())
                        .map(|edge| edge.src),
                );
            }
        }
        found
    }

    /// Which of the objects a body returns it makes itself and keeps nowhere
    /// else. An object that two results hold can be reached through the other one.
    fn returned_objects(&self, function: &FlowFunction) -> Returned {
        let mut made = FxHashSet::default();
        for stmt in &function.stmts {
            if let StmtKind::Alloc { dst } = &stmt.kind {
                made.insert(*dst);
            }
        }
        let mut results: BTreeMap<u16, Vec<Slot>> = BTreeMap::new();
        for (slot, _, position) in &self.returned {
            results.entry(*position).or_default().push(*slot);
        }
        let mut worst = Returned::New;
        let mut held = FxHashSet::default();
        for slots in results.into_values() {
            let mut seen = FxHashSet::default();
            let found = self.returned_object(function, &made, slots, &mut seen);
            if found == Returned::Shared || seen.iter().any(|slot| held.contains(slot)) {
                return Returned::Shared;
            }
            if found == Returned::NewOutside {
                worst = found;
            }
            held.extend(seen);
        }
        worst
    }

    /// The same for one result, which is one of some slots. `seen` gets all that it holds.
    fn returned_object(
        &self,
        function: &FlowFunction,
        made: &FxHashSet<Slot>,
        mut work: Vec<Slot>,
        seen: &mut FxHashSet<Slot>,
    ) -> Returned {
        // The value itself, or what a promise of it settles to.
        let value = |path: &Path| matches!(path.steps(), [] | [Step::Settled]);
        // The returned objects first, and then what is stored below them.
        let mut below = Vec::new();
        for kept in [Returned::Shared, Returned::NewOutside] {
            while let Some(slot) = work.pop() {
                let at = slot as usize;
                if function.unsure.text.contains(&slot) || !seen.insert(slot) {
                    continue;
                }
                if let Some(stmt) = self.closure_of[at] {
                    // Two closures can share a variable of the body.
                    match &function.stmts[stmt as usize].kind {
                        StmtKind::Closure { bindings, .. } if bindings.is_empty() => continue,
                        _ => return kept,
                    }
                }
                let edge = |id: &u32| &self.edges[*id as usize];
                let (sources, stores): (Vec<&Edge>, Vec<&Edge>) = self.by_dst[at]
                    .iter()
                    .map(edge)
                    .partition(|edge| value(&edge.dst_path));
                let (parts, uses): (Vec<&Edge>, Vec<&Edge>) = self.by_src[at]
                    .iter()
                    .map(edge)
                    .partition(|edge| edge.alias);
                let (copies, kept_in): (Vec<&Edge>, Vec<&Edge>) =
                    uses.into_iter().partition(|edge| value(&edge.dst_path));
                let passed = !self.arg_uses[at].is_empty()
                    || !self.closure_uses[at].is_empty()
                    || !self.results[at].is_empty()
                    || kept_in.iter().any(|edge| !seen.contains(&edge.dst));
                let copied = sources.iter().all(|edge| value(&edge.src_path));
                let known = made.contains(&slot) || !sources.is_empty();
                if passed || !copied || !known {
                    return kept;
                }
                let parts = parts.iter().map(|edge| edge.dst).collect();
                let Some(stored) = self.stored_through(parts, seen) else {
                    return kept;
                };
                below.extend(stored);
                work.extend(sources.iter().map(|edge| edge.src));
                work.extend(copies.iter().map(|edge| edge.dst));
                below.extend(stores.iter().map(|edge| edge.src));
            }
            work = std::mem::take(&mut below);
        }
        Returned::New
    }

    /// The results that are a tree of objects of their own: the body makes the result and all
    /// that it stores below it, at any depth, and each of these objects has one place, there.
    /// An object that is not known to be so can be reached in another way too: it goes into a
    /// call or a closure, it came from elsewhere, or it is stored a second time.
    fn own_results(&self, function: &FlowFunction) -> Vec<u16> {
        let mut results: BTreeMap<u16, Vec<Slot>> = BTreeMap::new();
        for (slot, _, position) in &self.returned {
            results.entry(*position).or_default().push(*slot);
        }
        let own = |(position, slots): &(u16, Vec<Slot>)| self.is_own(function, *position, slots);
        let own = results.into_iter().filter(own);
        own.map(|(position, _)| position).collect()
    }

    fn is_own(&self, function: &FlowFunction, position: u16, result: &[Slot]) -> bool {
        // Objects that have their place, under all the names that the body has for them.
        let mut placed = FxHashSet::default();
        for slot in result {
            self.place(*slot, &mut placed);
        }
        let mut seen = FxHashSet::default();
        // What an object holds comes after the object.
        let mut work = result.to_vec();
        let mut below = Vec::new();
        while !work.is_empty() {
            while let Some(slot) = work.pop() {
                let at = slot as usize;
                if function.unsure.text.contains(&slot) || !seen.insert(slot) {
                    continue;
                }
                let edges = |ids: &[u32]| -> Vec<&Edge> {
                    ids.iter().map(|id| &self.edges[*id as usize]).collect()
                };
                let (sources, stores): (Vec<_>, Vec<_>) = edges(&self.by_dst[at])
                    .into_iter()
                    .partition(|edge| edge.dst_path.is_empty());
                let (parts, uses): (Vec<_>, Vec<_>) = edges(&self.by_src[at])
                    .into_iter()
                    .partition(|edge| edge.alias);
                let (copies, places): (Vec<_>, Vec<_>) =
                    uses.into_iter().partition(|edge| edge.dst_path.is_empty());
                let elsewhere = !self.arg_uses[at].is_empty()
                    || !self.packed_uses[at].is_empty()
                    || !self.closure_uses[at].is_empty()
                    || !self.results[at].is_empty()
                    || self.closure_of[at].is_some()
                    || self.returns[at].iter().any(|(_, other)| *other != position)
                    || places.iter().any(|edge| !seen.contains(&edge.dst));
                let again = places.len() > 1 || (!places.is_empty() && placed.contains(&slot));
                let made = self.made[at] || !sources.is_empty();
                if elsewhere || again || !made || !sources.iter().all(|edge| self.is_copy(edge)) {
                    return false;
                }
                if !places.is_empty() {
                    self.place(slot, &mut placed);
                }
                let parts = parts.iter().map(|edge| edge.dst).collect();
                let Some(stored) = self.stored_through(parts, &mut seen) else {
                    return false;
                };
                below.extend(stored);
                work.extend(sources.iter().map(|edge| edge.src));
                work.extend(copies.iter().map(|edge| edge.dst));
                below.extend(stores.iter().map(|edge| edge.src));
            }
            work = std::mem::take(&mut below);
        }
        true
    }

    /// Whether a move gives a slot what another one is, or all that a variable of the body
    /// holds: a struct is made in a variable and then copied to its place. What is read out of
    /// a part of an object is no copy, because it is still there.
    fn is_copy(&self, edge: &Edge) -> bool {
        let whole = match edge.src_path.steps() {
            [] => true,
            [Step::Deref] => self.made[edge.src as usize],
            _ => false,
        };
        !edge.alias && whole && edge.dst_path.is_empty()
    }

    /// Notes an object as one that has its place, under every name that copies give it.
    fn place(&self, slot: Slot, placed: &mut FxHashSet<Slot>) {
        let mut names = vec![slot];
        while let Some(name) = names.pop() {
            if !placed.insert(name) {
                continue;
            }
            let edge = |id: &u32| &self.edges[*id as usize];
            let copies = |edge: &&Edge| self.is_copy(edge);
            let from = self.by_dst[name as usize].iter().map(edge).filter(copies);
            names.extend(from.map(|edge| edge.src));
            let to = self.by_src[name as usize].iter().map(edge).filter(copies);
            names.extend(to.map(|edge| edge.dst));
        }
    }

    /// What the body stores and reads through the addresses of parts of an object, or
    /// none when an address goes elsewhere.
    fn stored_through(
        &self,
        mut addresses: Vec<Slot>,
        seen: &mut FxHashSet<Slot>,
    ) -> Option<Vec<Slot>> {
        let mut stored = Vec::new();
        while let Some(address) = addresses.pop() {
            let at = address as usize;
            if !seen.insert(address) {
                continue;
            }
            if !self.arg_uses[at].is_empty()
                || !self.closure_uses[at].is_empty()
                || !self.returns[at].is_empty()
            {
                return None;
            }
            for edge in &self.by_src[at] {
                let edge = &self.edges[*edge as usize];
                match edge.src_path.steps() {
                    _ if edge.alias => addresses.push(edge.dst),
                    [] => return None,
                    _ => stored.push(edge.dst),
                }
            }
            let into = self.by_dst[at].iter().map(|id| &self.edges[*id as usize]);
            stored.extend(into.filter(|edge| !edge.alias).map(|edge| edge.src));
        }
        Some(stored)
    }

    /// Where the body stores an object below one of its parameters, or of the variables it
    /// captured, which are counted after them.
    fn storing(&self, program: &FlowProgram, id: FnId) -> Vec<Storing> {
        let function = &program.functions[id as usize];
        let mut found = Vec::new();
        let places = function.params.iter().chain(&function.free);
        for (parameter, slot) in places.enumerate() {
            let parameter = parameter as u16;
            let mut seen = FxHashSet::default();
            let mut work = vec![(*slot, None)];
            while let Some((slot, at)) = work.pop() {
                if !seen.insert((slot, at)) {
                    continue;
                }
                for edge in &self.by_src[slot as usize] {
                    let edge = &self.edges[*edge as usize];
                    if edge.alias {
                        // The address of a part of the object, or a list of it.
                        let steps = edge.src_path.steps().iter();
                        let step = steps.copied().find(|step| *step != Step::Deref);
                        let at = at.or(step.map(StoredAt::of));
                        let into = self.by_dst[edge.dst as usize].iter();
                        let mut stores = into.map(|id| &self.edges[*id as usize]);
                        if let Some(at) = at
                            && stores.any(|store| {
                                !store.alias && !function.unsure.text.contains(&store.src)
                            })
                        {
                            found.push(Storing::Here(parameter, at));
                        }
                        work.push((edge.dst, at));
                        continue;
                    }
                    if !edge.dst_path.is_empty() {
                        continue;
                    }
                    // What a copy or a read gives is the object or in it.
                    let steps = edge.src_path.steps().iter();
                    let step = steps.copied().find(|step| *step != Step::Deref);
                    work.push((edge.dst, at.or(step.map(StoredAt::of))));
                }
                for edge in &self.by_dst[slot as usize] {
                    let edge = &self.edges[*edge as usize];
                    let steps = edge.dst_path.steps().iter();
                    let step = steps.copied().find(|step| *step != Step::Deref);
                    if function.unsure.text.contains(&edge.src) || edge.dst_path.is_empty() {
                        continue;
                    }
                    let here = at.or(step.map(StoredAt::of)).unwrap_or(StoredAt::Whole);
                    found.push(Storing::Here(parameter, here));
                }
                for (stmt, position) in &self.arg_uses[slot as usize] {
                    let StmtKind::Call { callees, .. } = &function.stmts[*stmt as usize].kind
                    else {
                        continue;
                    };
                    for callee in callees {
                        if let Callee::Body(callee) = callee {
                            let target = &program.functions[*callee as usize];
                            let arguments = function.parameters_of(*stmt, *position, target);
                            found.extend(
                                arguments
                                    .map(|argument| Storing::In(parameter, at, *callee, argument)),
                            );
                        }
                    }
                }
            }
        }
        found
    }

    fn edge(
        &mut self,
        dst: Slot,
        dst_path: Path,
        src: Slot,
        src_path: Path,
        alias: bool,
        stmt: u32,
    ) {
        let id = self.edges.len() as u32;
        self.edges.push(Edge {
            dst,
            dst_path,
            src,
            src_path,
            alias,
            stmt,
        });
        self.by_src[src as usize].push(id);
        self.by_dst[dst as usize].push(id);
    }
}

/// Indexes over the whole program: each body's index, the calls of each body
/// (for returning taint to callers), globals and units.
#[derive(Debug, Default)]
pub(crate) struct ProgramIndex {
    pub(crate) bodies: Vec<BodyIndex>,
    /// For each body, the call statements that may call it: (caller, statement).
    pub(crate) callers: Vec<Vec<(FnId, u32)>>,
    /// Globals by id, and for each the bodies that address it, with the slot.
    pub(crate) globals: Vec<String>,
    pub(crate) global_users: Vec<Vec<(FnId, Slot)>>,
    /// Units (packages) by id, and each body's unit.
    pub(crate) units: Vec<String>,
    pub(crate) unit_of: Vec<u32>,
    /// For each body, the bodies that create a closure of it.
    pub(crate) creators: Vec<Vec<FnId>>,
    /// Where each body is made a closure of: (creator, statement).
    pub(crate) creations: Vec<Vec<(FnId, u32)>>,
    /// The bodies that say what a library function's calls can come to, each with
    /// one of the functions it names.
    pub(crate) guesses: Vec<(FnId, FnId)>,
    /// Some statement reads or writes a property whose name is not known, which
    /// covers those with a name.
    pub(crate) unnamed_properties: bool,
    /// Which objects more than one place can hold.
    pub(crate) shared_objects: SharedObjects,
}

/// The objects that more than one place can hold.
#[derive(Debug, Default)]
pub(crate) struct SharedObjects {
    /// Where bodies store an object below a parameter.
    stored: StoredPlaces,
    /// What each body returns.
    returned: Vec<Returned>,
    /// The results of each body that are a tree of objects of their own.
    own: FxHashSet<(FnId, u16)>,
    /// The parameters whose object, or a part of it, a body keeps elsewhere or gives back.
    kept: FxHashSet<(FnId, u16)>,
    /// The parameters whose object, or a part of it, a body gives to a library function,
    /// which can share it with another object.
    lent: FxHashSet<(FnId, u16)>,
}

/// The first step to where a value is stored below an object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum StoredAt {
    Field(Sym),
    /// An element, or a property whose name is not known.
    Element,
    /// What a pointer refers to, all of it.
    Whole,
}

impl StoredAt {
    pub(crate) fn of(step: Step) -> StoredAt {
        match step {
            Step::Field(field) => StoredAt::Field(field),
            _ => StoredAt::Element,
        }
    }
}

/// Whether the object a body returns can also be reached another way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Returned {
    Shared,
    /// The object is new, but an object stored below it need not be.
    NewOutside,
    /// The object and all below it are new.
    New,
}

/// A body's store of an object below a parameter, or a call that can make one.
enum Storing {
    Here(u16, StoredAt),
    /// Below this argument of a callee: at a known place of the caller's object,
    /// or where the callee stores one.
    In(u16, Option<StoredAt>, FnId, u16),
}

/// The places below each parameter where a body stores an object.
type StoredPlaces = FxHashMap<(FnId, u16), FxHashSet<StoredAt>>;

/// Finds where bodies store objects: follows each parameter through copies and
/// reads, and into the calls it is passed to.
fn stored_places(program: &FlowProgram, bodies: &[BodyIndex]) -> StoredPlaces {
    let mut stored = StoredPlaces::default();
    // For each parameter, the calls that pass one of their own on to it.
    type Passed = (FnId, u16, Option<StoredAt>);
    let mut waiting: FxHashMap<(FnId, u16), Vec<Passed>> = FxHashMap::default();
    let mut work = Vec::new();
    for (id, body) in bodies.iter().enumerate() {
        for storing in body.storing(program, id as FnId) {
            match storing {
                Storing::Here(parameter, at) => work.push((id as FnId, parameter, at)),
                Storing::In(parameter, at, callee, argument) => {
                    let waiting = waiting.entry((callee, argument)).or_default();
                    waiting.push((id as FnId, parameter, at));
                }
            }
        }
    }
    while let Some((id, parameter, at)) = work.pop() {
        if stored.entry((id, parameter)).or_default().insert(at) {
            let callers = waiting.get(&(id, parameter)).into_iter().flatten();
            work.extend(
                callers
                    .map(|(caller, parameter, place)| (*caller, *parameter, place.unwrap_or(at))),
            );
        }
    }
    stored
}

/// Finds the parameters, and captured variables after them, of which a body keeps the
/// object or a part of it in another place or gives it back, and those of which it gives
/// one to a library function.
fn kept_parameters(program: &FlowProgram, bodies: &[BodyIndex]) -> [FxHashSet<(FnId, u16)>; 2] {
    let mut waiting: FxHashMap<(FnId, u16), Vec<(FnId, u16)>> = FxHashMap::default();
    let (mut work, mut lent) = (Vec::new(), Vec::new());
    for (id, body) in bodies.iter().enumerate() {
        let id = id as FnId;
        let function = &program.functions[id as usize];
        let places = function.params.iter().chain(&function.free);
        for (place, slot) in places.enumerate() {
            let place = (id, place as u16);
            let mut seen = FxHashSet::default();
            let mut slots = vec![*slot];
            while let Some(slot) = slots.pop() {
                if function.unsure.text.contains(&slot) || !seen.insert(slot) {
                    continue;
                }
                let at = slot as usize;
                let from = body.by_src[at].iter();
                for edge in from.map(|edge| &body.edges[*edge as usize]) {
                    if edge.alias || edge.dst_path.is_empty() {
                        slots.push(edge.dst);
                    } else {
                        work.push(place);
                    }
                }
                if !body.returns[at].is_empty() {
                    work.push(place);
                }
                for (stmt, position) in &body.arg_uses[at] {
                    let StmtKind::Call { callees, .. } = &function.stmts[*stmt as usize].kind
                    else {
                        continue;
                    };
                    for callee in callees {
                        let Callee::Body(callee) = callee else {
                            lent.push(place);
                            continue;
                        };
                        let target = &program.functions[*callee as usize];
                        for at in function.parameters_of(*stmt, *position, target) {
                            waiting.entry((*callee, at)).or_default().push(place);
                        }
                    }
                }
            }
        }
    }
    [work, lent].map(|mut work| {
        let mut found = FxHashSet::default();
        while let Some(place) = work.pop() {
            if found.insert(place) {
                work.extend(waiting.get(&place).into_iter().flatten());
            }
        }
        found
    })
}

impl SharedObjects {
    fn new(program: &FlowProgram, bodies: &[BodyIndex]) -> SharedObjects {
        let functions = program.functions.iter().zip(bodies);
        let [kept, lent] = kept_parameters(program, bodies);
        let results = functions.clone().enumerate();
        let own = results.flat_map(|(id, (function, body))| {
            let own = body.own_results(function).into_iter();
            own.map(move |position| (id as FnId, position))
        });
        SharedObjects {
            own: own.collect(),
            stored: stored_places(program, bodies),
            kept,
            lent,
            returned: functions
                .map(|(function, body)| body.returned_objects(function))
                .collect(),
        }
    }

    /// Whether a value is or lies in a result of a body that is a tree of objects of its own.
    pub(crate) fn is_own_result(&self, body: FnId, value: &[Step]) -> bool {
        let position = match value.first() {
            Some(Step::Result(position)) => *position,
            _ => 0,
        };
        self.own.contains(&(body, position))
    }

    /// Whether the object a body returns can also be reached another way. This is asked of a
    /// write that the program makes by name (`reply.page.name = x`): what it writes is
    /// followed where it lands, and the search only goes to what lies directly below the
    /// result. What a library function writes behind a value has no name in the program, so
    /// that asks [`SharedObjects::is_own_result`].
    pub(crate) fn returned(&self, body: FnId) -> Returned {
        self.returned[body as usize]
    }

    /// Whether a body may itself store the closure that a path goes through below a
    /// parameter, or below a captured variable, counted after the parameters.
    pub(crate) fn stores_closure(&self, body: FnId, place: u16, path: &Path) -> bool {
        let steps = path.steps().iter();
        let mut outside = steps.take_while(|step| !matches!(step, Step::Capture(..)));
        let step = outside.find(|step| **step != Step::Deref);
        let at = step.map_or(StoredAt::Whole, |step| StoredAt::of(*step));
        self.stored.get(&(body, place)).is_some_and(|places| {
            places.contains(&at) || (step.is_some() && places.contains(&StoredAt::Element))
        })
    }

    /// Whether a body may store an object at a value below a parameter, or behind it, or
    /// makes it known to a place where another can. Captured variables are counted after
    /// the parameters.
    pub(crate) fn stores_below(&self, body: FnId, parameter: u16, value: &[Step]) -> bool {
        if self.kept.contains(&(body, parameter)) {
            return true;
        }
        let first = value.iter().find(|step| **step != Step::Deref);
        self.stored.get(&(body, parameter)).is_some_and(|places| {
            let any = [StoredAt::Element, StoredAt::Whole];
            first.is_none_or(|step| {
                places.contains(&StoredAt::of(*step)) || any.iter().any(|at| places.contains(at))
            })
        })
    }

    /// Whether a body gives an object of a parameter, or a part of it, to the library.
    pub(crate) fn lends(&self, body: FnId, parameter: u16) -> bool {
        self.lent.contains(&(body, parameter))
    }

    /// Whether a body may store an object at a place below a parameter. A name
    /// that is not known can be any other.
    pub(crate) fn stores_at(&self, body: FnId, parameter: u16, at: StoredAt) -> bool {
        self.stored.get(&(body, parameter)).is_some_and(|places| {
            let known = places.iter().any(|place| *place != StoredAt::Whole);
            (at == StoredAt::Element && known)
                || places.contains(&at)
                || places.contains(&StoredAt::Element)
        })
    }
}

impl ProgramIndex {
    pub(crate) fn new(program: &FlowProgram) -> ProgramIndex {
        let mut global_ids = BTreeMap::new();
        for function in &program.functions {
            for name in function.globals.values() {
                let next = global_ids.len() as u32;
                global_ids.entry(name.clone()).or_insert(next);
            }
        }
        let mut globals = vec![String::new(); global_ids.len()];
        for (name, id) in &global_ids {
            globals[*id as usize] = name.clone();
        }
        let mut unit_ids = BTreeMap::new();
        for function in &program.functions {
            let next = unit_ids.len() as u32;
            unit_ids.entry(function.unit.clone()).or_insert(next);
        }
        let mut units = vec![String::new(); unit_ids.len()];
        for (name, id) in &unit_ids {
            units[*id as usize] = name.clone();
        }
        let mut index = ProgramIndex {
            bodies: program
                .functions
                .iter()
                .map(|function| BodyIndex::new(function, &global_ids))
                .collect(),
            callers: vec![Vec::new(); program.functions.len()],
            creators: vec![Vec::new(); program.functions.len()],
            creations: vec![Vec::new(); program.functions.len()],
            guesses: Vec::new(),
            global_users: vec![Vec::new(); globals.len()],
            globals,
            unit_of: program
                .functions
                .iter()
                .map(|function| unit_ids[&function.unit])
                .collect(),
            units,
            unnamed_properties: false,
            shared_objects: SharedObjects::default(),
        };
        index.shared_objects = SharedObjects::new(program, &index.bodies);
        for (caller, function) in program.functions.iter().enumerate() {
            for (stmt_index, stmt) in function.stmts.iter().enumerate() {
                match &stmt.kind {
                    StmtKind::Call {
                        callees, algorithm, ..
                    } => {
                        for callee in callees {
                            if let Callee::Body(callee) = callee {
                                if *algorithm == Algorithm::Guess {
                                    index.guesses.push((caller as FnId, *callee));
                                    continue;
                                }
                                index.callers[*callee as usize]
                                    .push((caller as FnId, stmt_index as u32));
                            }
                        }
                    }
                    StmtKind::Load { step, .. } => {
                        index.unnamed_properties |= *step == Step::Property;
                    }
                    StmtKind::Store { path, .. } => {
                        index.unnamed_properties |= path.contains(&Step::Property);
                    }
                    StmtKind::Closure {
                        function: Some(Callee::Body(closure)),
                        ..
                    } => {
                        index.creators[*closure as usize].push(caller as FnId);
                        let made = (caller as FnId, stmt_index as u32);
                        index.creations[*closure as usize].push(made);
                    }
                    _ => {}
                }
            }
            for (slot, name) in &function.globals {
                index.global_users[global_ids[name] as usize].push((caller as FnId, *slot));
            }
        }
        index
    }
}
