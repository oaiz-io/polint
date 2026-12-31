//! Resolve reads through computed values for mutation effects. These
//! aliases must not become ordinary points-to candidates at unrelated calls.

use super::{
    BTreeMap, BTreeSet, HashMap, HashMapExt, HashSet, HashSetExt, PRIM, Solve, Tok, TokenSet,
    VecDeque,
};

/// Keep sparse aliases cheap even for a token numbered near the end of
/// a large package. Once the set becomes dense, forward a word at a time.
#[derive(Default)]
pub(super) struct Aliases {
    pub(super) values: TokenSet,
    delta: Vec<(usize, u64)>,
}

impl Aliases {
    /// Replay aliases when a new projection is discovered. A dense
    /// source can be shared by thousands of reads. Compare entire words
    /// before recording any new bits in the destination's delta.
    fn extend(&mut self, source: &TokenSet, universe: usize) -> bool {
        let empty = self.delta.is_empty();
        // The first word also holds the unknown and primitive tokens.
        let objects = |word, bits: u64| {
            if word == 0 {
                bits & (u64::MAX << (PRIM + 1))
            } else {
                bits
            }
        };
        match source {
            TokenSet::Bits { words, .. } => {
                for (word, &bits) in words.iter().enumerate() {
                    let bits = objects(word, bits);
                    if bits != 0
                        && !matches!(&self.values, TokenSet::Bits { words, .. } if bits & !words[word] == 0)
                    {
                        self.add(word, bits, universe);
                    }
                }
            }
            TokenSet::Sparse { chunks, .. } => {
                for &(word, bits) in chunks {
                    let word = word as usize;
                    self.add(word, objects(word, bits), universe);
                }
            }
            TokenSet::Few(tokens) => {
                for &token in tokens {
                    if token > PRIM {
                        self.add(token as usize / 64, 1 << (token % 64), universe);
                    }
                }
            }
        }
        empty && !self.delta.is_empty()
    }

    /// Many paths reach the same dense receiver set. Most of the
    /// incoming words then add nothing, so leave those words untouched.
    fn forward(&mut self, delta: &[(usize, u64)], universe: usize) -> bool {
        let empty = self.delta.is_empty();
        if let TokenSet::Bits { words, len } = &mut self.values {
            for &(word, bits) in delta {
                let fresh = bits & !words[word];
                if fresh != 0 {
                    words[word] |= fresh;
                    *len += fresh.count_ones() as usize;
                    self.delta.push((word, fresh));
                }
            }
        } else {
            for &(word, bits) in delta {
                self.add(word, bits, universe);
            }
        }
        empty && !self.delta.is_empty()
    }

    fn add(&mut self, word: usize, bits: u64, universe: usize) -> bool {
        let fresh = if let TokenSet::Bits { words, len } = &mut self.values {
            let fresh = bits & !words[word];
            words[word] |= bits;
            *len += fresh.count_ones() as usize;
            fresh
        } else {
            let mut remaining = bits;
            let mut fresh = 0;
            while remaining != 0 {
                let bit = remaining.trailing_zeros();
                if self.values.insert(word as Tok * 64 + bit, universe) {
                    fresh |= 1 << bit;
                }
                remaining &= remaining - 1;
            }
            fresh
        };
        if fresh == 0 {
            return false;
        }
        let enqueue = self.delta.is_empty();
        if let Some((last, mask)) = self.delta.last_mut()
            && *last == word
        {
            *mask |= fresh;
        } else {
            self.delta.push((word, fresh));
        }
        enqueue
    }
}

fn combine_delta(delta: &mut Vec<(usize, u64)>, combined: &mut Vec<u64>, words: usize) {
    if delta.len() > words {
        combined.resize(words, 0u64);
        for (word, bits) in delta.drain(..) {
            combined[word] |= bits;
        }
        for (word, bits) in combined.iter_mut().enumerate() {
            if *bits != 0 {
                delta.push((word, std::mem::take(bits)));
            }
        }
    }
}

/// Many fields on the same objects feed identical computed reads. Forward
/// each intrinsic to that set once, even if it occurs on multiple fields.
/// A single destination costs less to enqueue directly than to group.
pub(super) fn read_groups(dynamic: &[Vec<usize>]) -> Vec<usize> {
    let mut groups = HashMap::<&[usize], usize>::new();
    dynamic
        .iter()
        .enumerate()
        .map(|(node, reads)| {
            if reads.len() < 2 {
                node
            } else {
                *groups.entry(reads).or_insert(node)
            }
        })
        .collect()
}

struct Read {
    field: usize,
    dst: usize,
    inherit: bool,
    receivers: Vec<Tok>,
}

/// Several receivers can share the same prototype or the same set of
/// spread sources. Expand each such set once per property and destination.
#[derive(Default)]
struct Links {
    by_receiver: HashMap<Tok, Vec<(bool, usize)>>,
    groups: HashMap<Vec<Tok>, usize>,
    slots: Vec<usize>,
    visited: HashSet<(usize, usize, bool, usize)>,
}

impl Links {
    fn follow(&mut self, solve: &Solve<'_>, receiver: Tok, read: &Read, reads: &mut Vec<Read>) {
        let links = self.by_receiver.entry(receiver).or_insert_with(|| {
            let mut links = Vec::new();
            for key in [solve.proto, solve.copied, solve.snapshot] {
                if let Some(&slot) = solve.slots.get(&(receiver, key)) {
                    let tokens = solve.sets[slot]
                        .iter()
                        .filter(|&t| t > PRIM)
                        .collect::<Vec<_>>();
                    if !tokens.is_empty() {
                        let group = *self.groups.entry(tokens).or_insert_with(|| {
                            self.slots.push(slot);
                            self.slots.len() - 1
                        });
                        links.push((key == solve.proto, group));
                    }
                }
            }
            links
        });
        for &(inherit, group) in links.iter() {
            if (!inherit || read.inherit)
                && self.visited.insert((read.dst, read.field, inherit, group))
            {
                reads.push(Read {
                    field: read.field,
                    dst: read.dst,
                    inherit,
                    receivers: solve.sets[self.slots[group]]
                        .iter()
                        .filter(|&t| t > PRIM)
                        .collect(),
                });
            }
        }
    }
}

/// Keep the solved effect relation between passes. Ordinary sets, slots
/// and successor lists only grow, so a change can be replayed without
/// re-expanding every previously resolved computed read.
#[derive(Default)]
pub(super) struct Projections {
    pub(super) dynamic: Vec<Vec<usize>>,
    pub(super) aliases: HashMap<usize, Aliases>,
    visited: HashMap<(usize, usize, bool), TokenSet>,
    counts: Vec<(usize, usize)>,
    shapes: Vec<usize>,
}

fn cardinality(set: &TokenSet) -> usize {
    match set {
        TokenSet::Few(tokens) => tokens.len(),
        TokenSet::Sparse { len, .. } | TokenSet::Bits { len, .. } => *len,
    }
}

impl Projections {
    fn refresh(&mut self, solve: &Solve<'_>, pending: &mut VecDeque<usize>) -> Vec<Read> {
        let universe = solve.tokens.len();
        self.dynamic.resize_with(solve.sets.len(), Vec::new);
        let initial = self.counts.is_empty();
        self.counts.resize(solve.sets.len(), (0, 0));
        for (src, (values, edges)) in self.counts.iter_mut().enumerate() {
            let count = cardinality(&solve.sets[src]);
            // Old projections gain the receiver's newly stored values.
            if count != *values {
                *values = count;
                for &dst in &self.dynamic[src] {
                    if self
                        .aliases
                        .entry(dst)
                        .or_default()
                        .extend(&solve.sets[src], universe)
                    {
                        pending.push_back(dst);
                    }
                }
            }
            // New ordinary copies also carry previously propagated aliases.
            let added = &solve.successors[src][*edges..];
            *edges += added.len();
            if !added.is_empty()
                && let Some(previous) = self.aliases.remove(&src)
            {
                for &dst in added {
                    if dst != solve.sink
                        && dst != solve.export
                        && self
                            .aliases
                            .entry(dst)
                            .or_default()
                            .extend(&previous.values, universe)
                    {
                        pending.push_back(dst);
                    }
                }
                self.aliases.insert(src, previous);
            }
        }
        // A new own slot or new getter/prototype/copy target can change
        // which sources an old read sees. Every traversed object is in
        // visited, so subsequent hops are refreshed independently.
        self.shapes.resize(universe, 0);
        let mut changed = Vec::new();
        for (token, slots) in solve.slots_of.iter().enumerate() {
            let shape = slots.len()
                + slots
                    .iter()
                    .filter(|&&slot| solve.chain_link[slot])
                    .map(|&slot| cardinality(&solve.sets[slot]))
                    .sum::<usize>()
                + solve
                    .getter_slots
                    .get(&(token as Tok))
                    .into_iter()
                    .flatten()
                    .map(|&slot| solve.getter_results(slot).count())
                    .sum::<usize>();
            if std::mem::replace(&mut self.shapes[token], shape) != shape {
                changed.push(token as Tok);
            }
        }
        let mut refresh = Vec::new();
        if !initial && !changed.is_empty() {
            for (&(dst, field, inherit), seen) in &self.visited {
                let receivers: Vec<_> = if cardinality(seen) < changed.len() {
                    seen.iter()
                        .filter(|t| changed.binary_search(t).is_ok())
                        .collect()
                } else {
                    changed
                        .iter()
                        .copied()
                        .filter(|&t| seen.contains(t))
                        .collect()
                };
                if !receivers.is_empty() {
                    refresh.push(Read {
                        dst,
                        field,
                        inherit,
                        receivers,
                    });
                }
            }
        }
        refresh
    }
}

/// A group of callback targets acts like a single function for mutation
/// effects. Each argument position has its own union, including rest.
#[derive(Default)]
pub(super) struct SetterTargets {
    result: Option<usize>,
    receiver: Option<usize>,
    params: Vec<Option<usize>>,
    rest: Option<usize>,
}

impl SetterTargets {
    fn connect(&mut self, solve: &mut Solve<'_>, functions: &[Tok]) {
        use super::{FlowVar, Token};

        for &token in functions {
            let Token::Function(file, span) = solve.tokens[token as usize] else {
                continue;
            };
            let arity = solve.functions.get(&(file, span)).copied().unwrap_or(0);
            let mut input = |var, join: &mut Option<usize>| {
                if let Some(&dst) = solve.index.get(&(file as usize, var)) {
                    let src = *join.get_or_insert_with(|| solve.node(None));
                    solve.accessor_effects.insert((src, dst));
                }
            };
            input(FlowVar::This(span), &mut self.receiver);
            input(FlowVar::Rest(span), &mut self.rest);
            for pos in 0..arity {
                if self.params.len() == usize::from(pos) {
                    self.params.push(None);
                }
                input(
                    FlowVar::Param(span, pos),
                    &mut self.params[usize::from(pos)],
                );
            }
            if let Some(&ret) = solve.index.get(&(file as usize, FlowVar::Return(span))) {
                let dst = *self.result.get_or_insert_with(|| solve.node(None));
                solve.accessor_effects.insert((ret, dst));
            }
        }
    }

    fn link(&self, call: &super::Call, edges: &mut BTreeSet<(usize, usize)>) {
        if let Some(ret) = self.result {
            edges.insert((ret, call.result));
        }
        if let (Some(receiver), Some(this)) = (call.receiver, self.receiver) {
            edges.insert((receiver, this));
        }
        for (pos, param) in self.params.iter().enumerate() {
            if let Some(param) = *param {
                edges.extend(call.candidates(pos).iter().map(|&arg| (arg, param)));
            }
        }
        if let Some(rest) = self.rest {
            edges.extend(call.arguments.iter().map(|&arg| (arg, rest)));
        }
    }
}

impl Solve<'_> {
    /// A runtime can hand nested props or fields of a yielded object to
    /// a mutator. Traverse the heap once across all such inputs, including
    /// cycles, without merging the inputs into the same points-to set.
    pub(super) fn link_consumer_writes(
        &self,
        aliases: &HashMap<usize, Aliases>,
        targets: &mut BTreeSet<usize>,
    ) {
        if self.consumed.is_empty() {
            return;
        }
        let mut pending = self.consumed.clone();
        let mut copies = Vec::new();
        let mut seen = vec![false; self.tokens.len()];
        let mut seen_fields = vec![false; self.tokens.len()];
        loop {
            // A shallow copy exposes its source's own values. The consumer
            // cannot replace fields on the source or reach its prototype
            // merely by receiving the copy.
            let (node, fields_only) = if let Some(node) = pending.pop() {
                (node, false)
            } else if let Some(node) = copies.pop() {
                (node, true)
            } else {
                break;
            };
            for token in self.sets[node]
                .iter()
                .chain(aliases.get(&node).into_iter().flat_map(|a| a.values.iter()))
            {
                if token <= PRIM {
                    continue;
                }
                if !fields_only && self.has_array_elements(token) {
                    targets.insert(node);
                }
                if !std::mem::replace(&mut seen_fields[token as usize], true) {
                    self.effect_slots(token, self.dynamic_value, &mut pending);
                    for key in [self.copied, self.snapshot] {
                        copies.extend(self.slots.get(&(token, key)).copied());
                    }
                }
                if fields_only || std::mem::replace(&mut seen[token as usize], true) {
                    continue;
                }
                pending.extend(self.slots.get(&(token, self.proto)));
                if let super::Token::Function(file, span) = self.tokens[token as usize] {
                    pending.extend(
                        self.index
                            .get(&(file as usize, super::FlowVar::Return(span))),
                    );
                }
            }
        }
    }

    /// An assignment can invoke a setter on the receiver or one of its
    /// prototypes. Propagate both inputs for mutation effects only. A
    /// setter on an implicit prototype has no allocation token, so it
    /// can receive any assignment that matches its key.
    pub(super) fn link_setter_writes(
        &mut self,
        prototypes: &BTreeSet<usize>,
        dynamic: &[Vec<usize>],
        aliases: &HashMap<usize, Aliases>,
    ) {
        use super::super::{ANY_SETTER, SETTER_PREFIX};
        use super::{FlowVar, Token};
        if !self.fields.contains_key(ANY_SETTER) {
            return;
        }
        let keys = self
            .fields
            .iter()
            .filter_map(|(name, &field)| {
                let key = name.strip_prefix(SETTER_PREFIX)?;
                Some((field, self.fields.get(key).copied()))
            })
            .collect::<HashMap<_, _>>();

        // One computed descriptor can supply many functions. Join the
        // assignments once per source before forwarding to each setter.
        // Expanding every (owner, function, assignment) combination can
        // make a single unknown property dominate the whole solve.
        if self.setter_inputs.is_empty() {
            let sources = self
                .stores_by_base
                .iter()
                .flatten()
                .filter(|store| keys.contains_key(&store.field))
                .map(|store| store.src)
                .collect::<BTreeSet<_>>();
            for src in sources {
                let inputs = (self.node(None), self.node(None));
                self.setter_inputs.insert(src, inputs);
            }
        }
        let receivers = |base: usize| {
            self.sets[base]
                .iter()
                .chain(aliases.get(&base).into_iter().flat_map(|a| a.values.iter()))
                .filter(|&token| token > PRIM)
        };
        let mut active = HashSet::new();
        let mut inputs = Vec::new();
        for (&src, &(this, value)) in &self.setter_inputs {
            // A projected set on an unknown descriptor need not contain
            // any setters. Only bind inputs to identified function values.
            if self.sets[src].contains(super::UNKNOWN) && self.sets[src].multiple_receivers() {
                continue;
            }
            for token in self.sets[src].iter().filter(|&t| t > PRIM) {
                let Token::Function(file, span) = self.tokens[token as usize] else {
                    continue;
                };
                for (input, param) in [
                    (this, FlowVar::This(span)),
                    (value, FlowVar::Param(span, 0)),
                ] {
                    if let Some(&dst) = self.index.get(&(file as usize, param)) {
                        self.accessor_effects.insert((input, dst));
                        inputs.push(dst);
                        active.insert(src);
                    }
                }
            }
        }
        if active.is_empty() {
            return;
        }
        let mut implicit = BTreeSet::new();
        let mut pending = Vec::new();
        for (base, stores) in self.stores_by_base.iter().enumerate() {
            for store in stores {
                let Some(&key) = keys.get(&store.field) else {
                    continue;
                };
                if !active.contains(&store.src) {
                    continue;
                }
                // A computed setter on an unresolved receiver cannot
                // identify which assignments to other objects it handles.
                // Keep explicit prototype installations and local receivers.
                if key == Some(self.keyed)
                    && self.sets[base].contains(super::UNKNOWN)
                    && !prototypes.contains(&base)
                {
                    continue;
                }
                let setter = (key, self.setter_inputs[&store.src]);
                if prototypes.contains(&base) {
                    implicit.insert(setter);
                } else {
                    pending.extend(receivers(base).map(|receiver| (receiver, setter)));
                }
            }
        }
        let mut inherited = HashMap::<_, BTreeSet<_>>::new();
        while let Some((receiver, setter)) = pending.pop() {
            if inherited.entry(receiver).or_default().insert(setter)
                && let Some(children) = self.prototype_children.get(&receiver)
            {
                pending.extend(children.iter().map(|&child| (child, setter)));
            }
        }
        if implicit.is_empty() && inherited.is_empty() {
            return;
        }
        for (base, stores) in self.stores_by_base.iter().enumerate() {
            for store in stores {
                if store.field != self.keyed
                    && (self.internal[store.field]
                        || store.field == self.proto
                        || (!store.possible
                            && matches!(self.vars[base], Some((_, FlowVar::Temp(_))))))
                {
                    continue;
                }
                let local = receivers(base)
                    .filter_map(|token| inherited.get(&token))
                    .flatten();
                for &(key, (this, value)) in implicit.iter().chain(local) {
                    if store.field != self.keyed
                        && key != Some(self.keyed)
                        && key != Some(store.field)
                    {
                        continue;
                    }
                    self.accessor_effects.insert((base, this));
                    self.accessor_effects.insert((store.src, value));
                }
            }
        }
        self.link_setter_calls(inputs, dynamic, aliases);
    }

    /// The setter can invoke the supplied value or a method on its
    /// receiver. Follow local copies, projections and chained calls.
    /// These links carry effects only, never a proven call target.
    fn link_setter_calls(
        &mut self,
        mut inputs: Vec<usize>,
        dynamic: &[Vec<usize>],
        aliases: &HashMap<usize, Aliases>,
    ) {
        use super::Token;
        let mut visited = HashSet::new();
        // Reconnect once per pass. New calls can introduce a previously
        // absent parameter or return variable between passes.
        let mut previous = std::mem::take(&mut self.setter_targets);
        while let Some(node) = inputs.pop() {
            if !visited.insert(node) {
                continue;
            }
            // The input can be stored in a local container and reloaded
            // as a callee. Follow the same slot and copy links as the
            // alias propagation, excluding the shared escape nodes.
            inputs.extend(
                self.successors[node]
                    .iter()
                    .chain(dynamic.get(node).into_iter().flatten())
                    .chain(self.snapshot_copies.get(&node).into_iter().flatten())
                    .copied()
                    .filter(|&dst| {
                        dst != self.sink && dst != self.export && aliases.contains_key(&dst)
                    }),
            );
            inputs.extend(self.loads_by_base[node].iter().map(|load| load.dst));
            let Some(values) = aliases.get(&node) else {
                continue;
            };
            if self.calls_by_callee[node].is_empty() || values.values.multiple_receivers() {
                continue;
            }
            inputs.extend(self.calls_by_callee[node].iter().map(|call| call.result));
            // Partition by token range so a single additional function
            // does not prevent sharing the rest of a large set.
            let functions = values
                .values
                .iter()
                .filter(|&t| matches!(self.tokens[t as usize], Token::Function(..)))
                .collect::<Vec<_>>();
            for group in functions.chunk_by(|a, b| a / 256 == b / 256) {
                if !self.setter_targets.contains_key(group) {
                    let mut targets = previous.remove(group).unwrap_or_default();
                    targets.connect(self, group);
                    self.setter_targets.insert(group.to_vec(), targets);
                }
                let targets = &self.setter_targets[group];
                for call in &self.calls_by_callee[node] {
                    targets.link(call, &mut self.accessor_effects);
                }
            }
        }
    }

    /// An unknown key can name any own field, or an inherited field for
    /// ordinary property reads. Subsequent reads use their own keys.
    pub(super) fn effect_slots(&self, receiver: Tok, field: usize, slots: &mut Vec<usize>) {
        if field == self.dynamic_value {
            slots.extend(
                self.slots_of[receiver as usize]
                    .iter()
                    .copied()
                    .filter(|&slot| !self.chain_link[slot]),
            );
            for &getter in self.getter_slots.get(&receiver).into_iter().flatten() {
                slots.extend(self.getter_results(getter));
            }
        } else {
            slots.extend(self.slots.get(&(receiver, field)));
            if self.numeric[field] {
                slots.extend(self.slots.get(&(receiver, self.elements)));
            }
            if !self.dynamic_members[receiver as usize] {
                return;
            }
            let named = !self.internal[field] && field != self.proto;
            if field == self.keyed || named {
                slots.extend(self.slots.get(&(receiver, self.descriptor_entries)));
                if let Some(&getter) = self.accessors.get(&self.descriptor_entries)
                    && let Some(&slot) = self.slots.get(&(receiver, getter))
                {
                    slots.extend(self.getter_results(slot));
                }
            }
            if named {
                slots.extend(self.slots.get(&(receiver, self.keyed)));
                if let Some(&getter) = self.accessors.get(&self.keyed)
                    && let Some(&slot) = self.slots.get(&(receiver, getter))
                {
                    slots.extend(self.getter_results(slot));
                }
            }
            if let Some(&getter) = self.accessors.get(&field)
                && let Some(&slot) = self.slots.get(&(receiver, getter))
            {
                slots.extend(self.getter_results(slot));
            }
        }
    }

    /// Only start an unknown-key lookup where a keyed property could
    /// be visible. A shallow copy takes own fields, then a prototype
    /// walk can expose those fields on objects inheriting the copy.
    fn keyed_receivers(&self) -> Vec<bool> {
        let getter = self.accessors.get(&self.keyed).copied();
        let mut pending = Vec::new();
        for &(token, field) in &self.stored {
            if field == self.keyed || field == self.descriptor_entries || Some(field) == getter {
                pending.push(token);
            }
        }
        if pending.is_empty() {
            return Vec::new();
        }
        let mut dependents = vec![Vec::new(); self.tokens.len()];
        for &(token, field) in &self.stored {
            if field == self.proto || field == self.copied || field == self.snapshot {
                let slot = self.slots[&(token, field)];
                for source in self.sets[slot].iter().filter(|&t| t > PRIM) {
                    dependents[source as usize].push((token, field == self.proto));
                }
            }
        }
        let mut visible = vec![false; self.tokens.len()];
        let mut inherited = Vec::new();
        for inherit in [false, true] {
            while let Some(token) = pending.pop() {
                if std::mem::replace(&mut visible[token as usize], true) {
                    continue;
                }
                for &(target, prototype) in &dependents[token as usize] {
                    if inherit == prototype {
                        pending.push(target);
                    } else if prototype {
                        inherited.push(target);
                    }
                }
            }
            pending = std::mem::take(&mut inherited);
        }
        visible
    }

    /// Resolve effects of a shared read only on locally identified
    /// receivers. A parameter supplied from outside can otherwise join
    /// the fields of every escaped instance at each read.
    pub(super) fn local_holder(&self, load: super::Load) -> Option<&super::TokenSet> {
        if load.file == super::OUTSIDE_FIELD || load.outside {
            return None;
        }
        let super::FlowRow::Load { base, .. } = self.files[load.file].rows[load.row] else {
            return None;
        };
        let holder = &self.sets[self.index[&(Self::var_file(load.file, base), base)]];
        (!holder.contains(super::UNKNOWN)).then_some(holder)
    }

    pub(super) fn dynamic_sources(&self, state: &mut Projections) {
        let mut initial = BTreeMap::<usize, Vec<Tok>>::new();
        let callees = self
            .indexed_reads
            .iter()
            .filter_map(|&(token, field, dst)| {
                (field == self.callee_elements).then_some((token, dst))
            });
        for (token, dst) in callees.chain(self.indirect_reads.iter().copied()) {
            initial.entry(dst).or_default().push(token);
        }
        let mut reads = initial
            .into_iter()
            // Project an unknown key only when the read identifies its
            // holder. Pooling every field of unrelated input objects
            // creates new aliases between independent calls.
            .filter(|(_, receivers)| receivers.len() == 1)
            .map(|(dst, receivers)| Read {
                field: self.dynamic_value,
                dst,
                inherit: !self.enumerated.contains(&dst),
                receivers,
            })
            .collect::<Vec<_>>();
        // A named load can select a value stored under an unknown
        // key. Reuse the same effect relation as for unknown reads.
        let keyed = self.keyed_receivers();
        if !keyed.is_empty() {
            for lookup in &self.lookups {
                let field = lookup.load.field;
                if keyed[lookup.token as usize]
                    && (!self.escaped[lookup.token as usize]
                        || self
                            .local_holder(lookup.load)
                            .is_some_and(|holder| !holder.multiple_receivers()))
                    && !self.internal[field]
                    && field != self.proto
                {
                    reads.push(Read {
                        field: self.keyed,
                        dst: lookup.load.dst,
                        inherit: true,
                        receivers: vec![lookup.token],
                    });
                }
            }
        }
        if reads.is_empty() && self.accessor_effects.is_empty() {
            return;
        }
        let mut pending = VecDeque::new();
        let mut refresh = state.refresh(self, &mut pending);
        let Projections {
            dynamic,
            visited,
            aliases,
            ..
        } = state;
        let mut links = Links::default();
        let sorted = dynamic.iter().map(Vec::len).collect::<Vec<_>>();
        for &(src, dst) in &self.accessor_effects {
            if dynamic[src][..sorted[src]].binary_search(&dst).is_ok() {
                continue;
            }
            dynamic[src].push(dst);
            if aliases
                .entry(dst)
                .or_default()
                .extend(&self.sets[src], self.tokens.len())
            {
                pending.push_back(dst);
            }
            if src != dst
                && let Some(prior) = aliases.remove(&src)
            {
                if aliases
                    .entry(dst)
                    .or_default()
                    .extend(&prior.values, self.tokens.len())
                {
                    pending.push_back(dst);
                }
                aliases.insert(src, prior);
            }
        }
        let mut slots = Vec::new();
        let mut delta = Vec::new();
        let mut combined = Vec::new();
        loop {
            while let Some((read, repeat)) = refresh
                .pop()
                .map(|r| (r, true))
                .or_else(|| reads.pop().map(|r| (r, false)))
            {
                let seen = visited
                    .entry((read.dst, read.field, read.inherit))
                    .or_default();
                for &receiver in &read.receivers {
                    if repeat || seen.insert(receiver, self.tokens.len()) {
                        self.effect_slots(receiver, read.field, &mut slots);
                        // An unknown key can select the inherited __proto__
                        // getter. Own-field enumeration skips that accessor.
                        if read.inherit && read.field == self.dynamic_value {
                            slots.extend(self.slots.get(&(receiver, self.proto)));
                        }
                        links.follow(self, receiver, &read, &mut reads);
                    }
                }
                if slots.is_empty() {
                    continue;
                }
                let mut values = std::mem::take(aliases.entry(read.dst).or_default());
                for slot in slots.drain(..) {
                    dynamic[slot].push(read.dst);
                    // A computed result can itself be stored and read
                    // through another computed key. Replay prior aliases
                    // on a new link and forward later deltas below.
                    if values.extend(&self.sets[slot], self.tokens.len()) {
                        pending.push_back(read.dst);
                    }
                    if let Some(prior) = aliases.get(&slot)
                        && values.extend(&prior.values, self.tokens.len())
                    {
                        pending.push_back(read.dst);
                    }
                }
                aliases.insert(read.dst, values);
            }
            let Some(node) = pending.pop_front() else {
                break;
            };
            // Forward each new receiver only once per alias. Enumerations
            // pass through array slots, sometimes via an entry pair.
            delta.clear();
            std::mem::swap(&mut aliases.entry(node).or_default().delta, &mut delta);
            // A word can gain bits from many inputs before the node
            // runs. Merge repeated words once before a large fan-out.
            combine_delta(&mut delta, &mut combined, self.tokens.len().div_ceil(64));
            for &next in self.successors[node]
                .iter()
                .chain(&dynamic[node])
                .chain(self.snapshot_copies.get(&node).into_iter().flatten())
            {
                if next == self.sink || next == self.export {
                    continue;
                }
                let values = aliases.entry(next).or_default();
                if values.forward(&delta, self.tokens.len()) {
                    pending.push_back(next);
                }
            }
            // The receiver of an inherited accessor can be any of
            // its descendants. Its body reads from those descendants.
            if aliases[&node].values.multiple_receivers()
                && !matches!(self.vars[node], Some((_, super::FlowVar::This(_))))
            {
                continue;
            }
            for load in &self.loads_by_base[node] {
                let field =
                    if load.field == self.callee_elements || load.field == self.enumerated_value {
                        self.dynamic_value
                    } else {
                        load.field
                    };
                let mut receivers = Vec::new();
                for &(word, mut bits) in &delta {
                    while bits != 0 {
                        receivers.push((word as Tok) * 64 + bits.trailing_zeros());
                        bits &= bits - 1;
                    }
                }
                reads.push(Read {
                    field,
                    dst: load.dst,
                    inherit: load.field != self.enumerated_value,
                    receivers,
                });
            }
        }
        for (reads, prior) in dynamic.iter_mut().zip(sorted) {
            if reads.len() == prior {
                continue;
            }
            reads.sort_unstable();
            reads.dedup();
        }
    }

    pub(super) fn computed_mutations(
        &self,
        dynamic: &[Vec<usize>],
        targets: &BTreeSet<usize>,
    ) -> (Vec<usize>, BTreeSet<usize>, Vec<usize>) {
        let mut indexed = Vec::new();
        let mut aliases = Vec::new();
        let mut fields = BTreeSet::new();
        let mut demanded = HashMap::new();
        for (src, reads) in dynamic.iter().enumerate() {
            for &dst in reads {
                let Some((keys, seen)) = demanded.entry(dst).or_insert_with(|| {
                    self.computed_writes(dst, targets, dynamic)
                        .map(|keys| (keys, TokenSet::default()))
                }) else {
                    aliases.push(src);
                    break;
                };
                if keys.contains(&self.rewritten_indices) {
                    indexed.push(src);
                    if keys.len() == 1 {
                        continue;
                    }
                }
                if !keys.is_empty() {
                    // The same receiver can occur in many slots. A named
                    // store only needs to open each affected field once.
                    for token in self.sets[src].iter() {
                        if token > PRIM && seen.insert(token, self.tokens.len()) {
                            fields.extend(
                                keys.iter()
                                    .filter_map(|&key| self.slots.get(&(token, key)).copied()),
                            );
                        }
                    }
                }
            }
        }
        (aliases, fields, indexed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ts::constraints::described::FlowReads;

    #[test]
    fn new_projections_and_aliases_match_a_fresh_solve_after_each_change() {
        use super::super::{FlowVar, Token};

        let mut solve = Solve::new(&[], &[], FlowReads::default());
        for i in 0..8 {
            solve.functions.insert((0, (i, i + 1)), 0);
        }
        solve.number_tokens();
        let token = |i| solve.tok(Token::Function(0, (i, i + 1)));
        let [root, a, b, parent, source, getter, returned, extra] =
            std::array::from_fn(|i| token(i as u32));
        let key = solve.field("exact:k");
        let slot = solve.slot(root, key);
        solve.add(slot, a);
        let read = solve.node(None);
        solve.indirect_reads.insert((root, read));
        let mut state = Projections::default();
        let verify = |state: &mut Projections, solve: &Solve<'_>, dst: usize, token| {
            solve.dynamic_sources(state);
            let mut fresh = Projections::default();
            solve.dynamic_sources(&mut fresh);
            assert_eq!(state.dynamic, fresh.dynamic);
            assert_eq!(state.aliases.len(), fresh.aliases.len());
            for (node, values) in &fresh.aliases {
                assert!(values.values.iter().eq(state.aliases[node].values.iter()));
            }
            assert!(state.aliases[&dst].values.contains(token));
        };
        verify(&mut state, &solve, read, a);
        solve.add(slot, b);
        verify(&mut state, &solve, read, b);
        let copy = solve.node(None);
        solve.edge(read, copy);
        verify(&mut state, &solve, copy, a);
        let result = solve.node(None);
        solve.accessor_effects.insert((copy, result));
        verify(&mut state, &solve, result, b);
        let prototype = solve.slot(root, solve.proto);
        solve.add(prototype, parent);
        let inherited = solve.slot(parent, key);
        solve.add(inherited, source);
        verify(&mut state, &solve, result, source);
        let snapshot = solve.slot(parent, solve.snapshot);
        solve.add(snapshot, source);
        let get = solve.field("$get:exact:k");
        let accessor = solve.slot(source, get);
        let ret = solve.var(0, FlowVar::Return((5, 6)));
        solve.add(ret, returned);
        verify(&mut state, &solve, result, a);
        solve.add(accessor, getter);
        verify(&mut state, &solve, result, returned);
        let more = solve.field("exact:another");
        let another = solve.slot(source, more);
        solve.add(another, extra);
        verify(&mut state, &solve, result, extra);
        verify(&mut state, &solve, result, extra);
    }

    #[test]
    fn grouped_callbacks_keep_receivers_positions_results_and_rest_separate() {
        use super::super::{Call, FlowVar, Token};
        let mut solve = Solve::new(&[], &[], FlowReads::default());
        for i in 0..8 {
            solve.functions.insert((0, (i, i + 1)), 2);
        }
        solve.number_tokens();
        let [first, second, receiver, left, right, tail, a, b] =
            std::array::from_fn(|i| solve.tok(Token::Function(0, (i as u32, i as u32 + 1))));
        let mut group = SetterTargets::default();
        for (span, value) in [((0, 1), a), ((1, 2), b)] {
            let result = solve.var(0, FlowVar::Return(span));
            solve.add(result, value);
            solve.var(0, FlowVar::This(span));
            solve.var(0, FlowVar::Param(span, 0));
            solve.var(0, FlowVar::Param(span, 1));
        }
        group.connect(&mut solve, &[first, second]);
        let mut input = |value| {
            let src = solve.node(None);
            solve.add(src, value);
            src
        };
        let call = Call {
            local_inputs: None,
            origin: (0, 0),
            receiver: Some(input(receiver)),
            member_call: None,
            arguments: vec![input(left), input(right), input(tail)],
            result: solve.node(None),
            copies: Vec::new(),
            spread_from: None,
        };
        group.link(&call, &mut solve.accessor_effects);
        let mut state = Projections::default();
        solve.dynamic_sources(&mut state);
        let rest = solve.var(0, FlowVar::Rest((1, 2)));
        group.connect(&mut solve, &[first, second]);
        group.link(&call, &mut solve.accessor_effects);
        solve.dynamic_sources(&mut state);
        let values = |node| state.aliases[&node].values.iter().collect::<Vec<_>>();
        assert_eq!(values(call.result), [a, b]);
        assert_eq!(values(rest), [left, right, tail]);
        for span in [(0, 1), (1, 2)] {
            for (var, expected) in [
                (FlowVar::This(span), receiver),
                (FlowVar::Param(span, 0), left),
                (FlowVar::Param(span, 1), right),
            ] {
                assert_eq!(values(solve.index[&(0, var)]), [expected]);
            }
        }
        assert!(solve.sets[call.result].is_empty());
    }

    #[test]
    fn merging_interleaved_updates_preserves_only_new_bits_across_replays() {
        let mut combined = Vec::new();
        let mut aliases = Aliases::default();
        let mut delta = vec![(1, 1), (0, 0xfffc), (1, 2), (0, u64::MAX << 16)];
        combine_delta(&mut delta, &mut combined, 2);
        assert_eq!(delta, [(0, u64::MAX << 2), (1, 3)]);
        assert!(aliases.forward(&delta, 128));
        assert!(matches!(aliases.values, TokenSet::Bits { .. }));
        aliases.delta.clear();
        assert!(!aliases.forward(&delta, 128));
        delta = vec![(1, 2), (0, 4), (1, 4)];
        combine_delta(&mut delta, &mut combined, 2);
        assert_eq!(delta, [(0, 4), (1, 6)]);
        assert!(aliases.forward(&delta, 128));
        assert_eq!(aliases.delta, [(1, 4)]);
        assert!(aliases.values.iter().eq((2..64).chain(64..67)));
    }

    #[test]
    fn replay_excludes_non_objects_and_records_only_new_values() {
        for universe in [128, 8192] {
            let mut source = TokenSet::default();
            let mut aliases = Aliases::default();
            for token in 0..=65 {
                source.insert(token, universe);
                if token == 2 {
                    assert!(aliases.extend(&source, universe));
                    assert_eq!(aliases.delta, [(0, 4)]);
                    aliases.delta.clear();
                }
            }
            assert!(aliases.extend(&source, universe));
            assert_eq!(aliases.delta, [(0, u64::MAX << 3), (1, 3)]);
            aliases.delta.clear();
            assert!(!aliases.extend(&source, universe));
            assert!(aliases.values.iter().eq(2..=65));
        }
    }

    #[test]
    fn only_new_aliases_enqueue_a_read_across_sparse_and_dense_sets() {
        let mut aliases = Aliases::default();
        assert!(aliases.add(1, 1 << 63, 128));
        assert!(!aliases.add(1, 1 << 63, 128));
        assert!(!aliases.add(0, u64::MAX, 128));
        assert!(matches!(aliases.values, TokenSet::Bits { .. }));
        assert_eq!(aliases.delta, [(1, 1 << 63), (0, u64::MAX)]);
        aliases.delta.clear();
        assert!(!aliases.add(0, u64::MAX, 128));
        assert!(aliases.add(1, u64::MAX, 128));
        assert_eq!(aliases.delta, [(1, u64::MAX >> 1)]);
        assert_eq!(aliases.values.iter().count(), 128);
    }
}
