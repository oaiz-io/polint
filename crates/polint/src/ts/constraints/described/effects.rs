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
                targets.insert(node);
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
            for token in receivers(src) {
                let Token::Function(file, span) = self.tokens[token as usize] else {
                    continue;
                };
                for (input, param) in [
                    (this, FlowVar::This(span)),
                    (value, FlowVar::Param(span, 0)),
                ] {
                    if let Some(&dst) = self.index.get(&(file as usize, param)) {
                        self.accessor_effects.insert((input, dst));
                        // Follow calls inside identified setter bodies. The
                        // effect-only set can include arbitrary functions
                        // from a computed descriptor.
                        if self.sets[src].contains(token) {
                            inputs.push(dst);
                        }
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
        use super::{FlowVar, Token};
        let mut visited = HashSet::new();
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
            for call in &self.calls_by_callee[node] {
                inputs.push(call.result);
                for token in values.values.iter() {
                    let Token::Function(file, span) = self.tokens[token as usize] else {
                        continue;
                    };
                    let var = |v| self.index.get(&(file as usize, v)).copied();
                    if let Some(ret) = var(FlowVar::Return(span)) {
                        self.accessor_effects.insert((ret, call.result));
                    }
                    if let (Some(receiver), Some(this)) = (call.receiver, var(FlowVar::This(span)))
                    {
                        self.accessor_effects.insert((receiver, this));
                    }
                    for pos in 0..self.functions.get(&(file, span)).copied().unwrap_or(0) {
                        if let Some(param) = var(FlowVar::Param(span, pos)) {
                            self.accessor_effects.extend(
                                call.candidates(usize::from(pos))
                                    .iter()
                                    .map(|&arg| (arg, param)),
                            );
                        }
                    }
                    if let Some(rest) = var(FlowVar::Rest(span)) {
                        self.accessor_effects
                            .extend(call.arguments.iter().map(|&arg| (arg, rest)));
                    }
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

    pub(super) fn dynamic_sources(&self) -> (Vec<Vec<usize>>, HashMap<usize, Aliases>) {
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
                if keyed[lookup.token as usize] && !self.internal[field] && field != self.proto {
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
            return (Vec::new(), HashMap::new());
        }
        let mut dynamic = vec![Vec::new(); self.sets.len()];
        let mut visited = HashMap::<(usize, usize, bool), TokenSet>::new();
        let mut links = Links::default();
        let mut aliases = HashMap::<usize, Aliases>::new();
        let mut pending = VecDeque::new();
        for &(src, dst) in &self.accessor_effects {
            dynamic[src].push(dst);
            if aliases
                .entry(dst)
                .or_default()
                .extend(&self.sets[src], self.tokens.len())
            {
                pending.push_back(dst);
            }
        }
        let mut slots = Vec::new();
        let mut delta = Vec::new();
        let mut combined = Vec::new();
        loop {
            while let Some(read) = reads.pop() {
                let seen = visited
                    .entry((read.dst, read.field, read.inherit))
                    .or_default();
                for &receiver in &read.receivers {
                    if seen.insert(receiver, self.tokens.len()) {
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
        for reads in &mut dynamic {
            reads.sort_unstable();
            reads.dedup();
        }
        (dynamic, aliases)
    }

    pub(super) fn computed_mutations(
        &self,
        dynamic: &[Vec<usize>],
        targets: &BTreeSet<usize>,
    ) -> (Vec<usize>, BTreeSet<usize>) {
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
        (aliases, fields)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
