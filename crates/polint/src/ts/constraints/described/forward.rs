//! Mutation effects of calls that pass a method and its receiver through
//! other functions. A stored argument list retains elements, but loses
//! positions. Keep its effects separate from ordinary call targets.

use std::collections::hash_map::Entry;

use super::{
    BTreeSet, Call, Capture, HashMap, HashMapExt, HashSet, HashSetExt, Intrinsic, PRIM, Rc, Solve,
    Tok, effects::Aliases,
};

/// The variables that hold the members of an object, and the descriptor maps
/// that supply more of them.
type Members = (Vec<usize>, Vec<usize>);

#[derive(Clone)]
enum Arguments {
    /// Offset in the original call, including any unknown-length spread.
    Direct(usize),
    /// Keep all sources together. A getter can supply the method while
    /// another element of the same list supplies its receiver.
    List(usize, Rc<[usize]>),
}

impl Arguments {
    fn at<'a>(&'a self, call: &'a Call, position: usize) -> &'a [usize] {
        match self {
            Self::Direct(first) => call.candidates(first + position),
            Self::List(_, slots) => slots,
        }
    }

    fn tail(&self, call: &Call) -> Self {
        match self {
            // Once inside a spread the remaining positions all have the
            // same candidates. Saturating here also bounds cyclic wrappers.
            Self::Direct(first) => {
                Self::Direct((first + 1).min(call.spread_from.unwrap_or(call.arguments.len())))
            }
            Self::List(..) => self.clone(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Invocation<'a> {
    pub(super) method: usize,
    pub(super) call: &'a Call,
    pub(super) start: usize,
    pub(super) apply: bool,
    pub(super) receiver: Option<usize>,
}

#[derive(Default)]
pub(super) struct Effects {
    pub(super) accessors: BTreeSet<usize>,
    pub(super) arrays: BTreeSet<usize>,
    pub(super) properties: BTreeSet<usize>,
    pub(super) reads: BTreeSet<(usize, usize)>,
    pub(super) insertions: BTreeSet<(usize, usize)>,
}

pub(super) fn destinations(
    seen: &HashSet<(usize, Intrinsic)>,
    method: usize,
) -> impl Iterator<Item = usize> + '_ {
    let set = seen.contains(&(method, Intrinsic::Set));
    let writer = seen.contains(&(method, Intrinsic::PropertyWrite));
    (0..=3).filter(move |&position| {
        position == 0 && (writer || set)
            || position == 3 && set
            || seen.contains(&(method, Intrinsic::SetReceiver(position)))
    })
}

impl Call {
    /// Binding call to Reflect.apply can also capture the inner method
    /// and receiver. Keep the remaining list argument for a later call.
    pub(super) fn bind_writer(
        &self,
        target: usize,
        first: usize,
        seen: &HashSet<(usize, Intrinsic)>,
        targets: &mut BTreeSet<usize>,
        pending: &mut Vec<(usize, Intrinsic)>,
    ) {
        // Binding call to another call or apply can capture the inner
        // method as the outer receiver and a separate receiver for it.
        for kind in [Intrinsic::Call, Intrinsic::Apply] {
            if seen.contains(&(target, kind)) {
                for &method in self.candidates(first) {
                    self.bind_forwarder(method, first + 1, kind == Intrinsic::Apply, pending);
                    if kind == Intrinsic::Call {
                        for position in destinations(seen, method) {
                            self.bind_destination(first + 1, position, targets, pending);
                        }
                    }
                }
            }
        }
        if seen.contains(&(target, Intrinsic::ReflectApply)) {
            for &method in self.candidates(first + 1) {
                self.bind_forwarder(method, first + 2, true, pending);
            }
        }
        for position in destinations(seen, target) {
            self.bind_destination(first, position, targets, pending);
        }
    }

    pub(super) fn bind_forwarder(
        &self,
        method: usize,
        first: usize,
        apply: bool,
        pending: &mut Vec<(usize, Intrinsic)>,
    ) {
        let captured = self.candidates(first);
        let unbound = captured.is_empty() || self.spread_from.is_some_and(|start| start <= first);
        for receiver in captured
            .iter()
            .copied()
            .map(Some)
            .chain(unbound.then_some(None))
        {
            pending.push((
                self.result,
                Intrinsic::BoundForward {
                    method,
                    apply,
                    receiver,
                },
            ));
        }
    }
}

impl Solve<'_> {
    pub(super) fn indexed_getter_results(
        &self,
        token: Tok,
        computed: bool,
        results: &mut Vec<usize>,
    ) {
        if self.getter_slots.contains_key(&token) {
            let keyed = self.accessors.get(&self.keyed).filter(|_| computed);
            for &field in self.indexed_getters.iter().chain(keyed) {
                if let Some(&slot) = self.slots.get(&(token, field)) {
                    results.extend(self.getter_results(slot));
                }
            }
        }
    }

    /// Only own indices of the map define elements. The descriptor itself,
    /// however, can inherit its value or supply it through an accessor.
    pub(super) fn descriptor_values(
        &self,
        mut maps: Vec<usize>,
        position: Option<usize>,
        results: &mut Vec<usize>,
    ) -> Vec<(Tok, usize)> {
        let mut visited = HashSet::new();
        let mut descriptors = Vec::new();
        while let Some(node) = maps.pop() {
            for token in self.sets[node].iter() {
                if token <= PRIM || !visited.insert(token) {
                    continue;
                }
                if let Some(&source) = self.reflected_maps.get(&token) {
                    self.reflected_values(source, position, results);
                }
                if let Some(field) = position {
                    descriptors.extend(self.slots.get(&(token, field)));
                    let getter = self.accessors.get(&field);
                    for &field in getter.into_iter().chain(self.accessors.get(&self.keyed)) {
                        if let Some(&slot) = self.slots.get(&(token, field)) {
                            descriptors.extend(self.getter_results(slot));
                        }
                    }
                } else {
                    descriptors.extend(self.slots.get(&(token, self.elements)));
                    self.indexed_getter_results(token, true, &mut descriptors);
                }
                if !self.reflected_maps.contains_key(&token) {
                    descriptors.extend(self.slots.get(&(token, self.keyed)));
                }
                for link in [self.copied, self.snapshot] {
                    maps.extend(self.slots.get(&(token, link)));
                }
            }
        }
        self.descriptor_fields(descriptors, results)
    }

    /// Reading a reflected descriptor map installs own getters without
    /// invoking them. Only a subsequent read consumes their results.
    fn reflected_values(&self, source: usize, position: Option<usize>, results: &mut Vec<usize>) {
        for token in self.sets[source].iter() {
            results.extend(self.keyed_sources.get(&token).into_iter().flatten());
            for &(field, src) in self.member_sources.get(&token).into_iter().flatten() {
                if field == self.numeric_elements
                    || (self.numeric[field] && position.is_none_or(|key| key == field))
                {
                    results.push(src);
                }
            }
            if let Some(field) = position {
                for getter in [self.accessors.get(&field), self.accessors.get(&self.keyed)]
                    .into_iter()
                    .flatten()
                {
                    if let Some(&slot) = self.slots.get(&(token, *getter)) {
                        results.extend(self.getter_results(slot));
                    }
                }
            } else {
                self.indexed_getter_results(token, true, results);
            }
        }
    }

    pub(super) fn link_descriptor_value(&mut self, dst: usize, descriptor: usize) {
        let mut results = Vec::new();
        // Ordinary value loads already follow named data fields.
        self.descriptor_fields(vec![descriptor], &mut results);
        self.link_element_sources(dst, Vec::new(), results, None);
    }

    fn descriptor_fields(
        &self,
        mut descriptors: Vec<usize>,
        results: &mut Vec<usize>,
    ) -> Vec<(Tok, usize)> {
        let mut visited = HashSet::new();
        let mut fields = Vec::new();
        // A program using only accessors may never intern a data key.
        let value = self.fields.get("exact:value").copied();
        while let Some(node) = descriptors.pop() {
            for token in self.sets[node].iter() {
                if token <= PRIM || !visited.insert(token) {
                    continue;
                }
                if let Some(value) = value
                    && let Some(&slot) = self.slots.get(&(token, value))
                {
                    fields.push((token, slot));
                }
                // A computed field may supply either the value or the
                // installed getter. Reading either can invoke an accessor
                // on the descriptor before the property is installed.
                results.extend(self.keyed_sources.get(&token).into_iter().flatten());
                for field in self
                    .fields
                    .get("exact:get")
                    .copied()
                    .into_iter()
                    .chain([self.keyed])
                {
                    if let Some(&slot) = self.slots.get(&(token, field)) {
                        results.extend(self.getter_results(slot));
                    }
                    if let Some(&accessor) = self.accessors.get(&field)
                        && let Some(&slot) = self.slots.get(&(token, accessor))
                    {
                        for getter in self.getter_results(slot) {
                            results.extend(self.getter_results(getter));
                        }
                    }
                }
                for field in value.into_iter().chain([self.keyed]) {
                    if let Some(&getter) = self.accessors.get(&field)
                        && let Some(&slot) = self.slots.get(&(token, getter))
                    {
                        results.extend(self.getter_results(slot));
                    }
                }
                for link in [self.proto, self.copied, self.snapshot] {
                    descriptors.extend(self.slots.get(&(token, link)));
                }
            }
        }
        fields
    }

    /// Binding a getter supplies arguments only if a read can invoke it.
    /// A read through a derived object also consults its prototype.
    pub(super) fn link_descriptor_getters(&mut self, getters: &[(usize, usize, usize)]) {
        if getters.is_empty() {
            return;
        }
        let mut read = HashSet::new();
        let mut pending = Vec::new();
        pending.extend(self.lookups.iter().filter_map(|lookup| {
            let field = lookup.load.field;
            (!self.internal[field] || field == self.elements).then_some(lookup.token)
        }));
        pending.extend(self.indirect_reads.iter().map(|&(token, _)| token));
        pending.extend(self.indexed_reads.iter().map(|&(token, _, _)| token));
        while let Some(token) = pending.pop() {
            if token > PRIM && read.insert(token) {
                for link in [self.proto, self.copied, self.snapshot] {
                    if let Some(&slot) = self.slots.get(&(token, link)) {
                        pending.extend(self.sets[slot].iter());
                    }
                }
            }
        }
        // A descriptor installation can itself mark the holder as
        // rewritten. Require a separate operation that can read it.
        read.extend(self.nested_property_reads(self.outside_arguments.iter().copied(), true));
        let serialized = self.nested_property_reads(self.serialized.iter().copied(), false);
        let to_json = self.inherited_json_getters(&serialized);
        read.extend(serialized);
        for &node in &self.copy_inputs {
            read.extend(self.sets[node].iter().filter(|&token| token > PRIM));
        }
        for &(target, source, invoked) in getters {
            if self.sets[target].iter().any(|id| {
                read.contains(&id)
                    || self.exported[id as usize]
                    || to_json.get(&id).is_some_and(|slots| {
                        slots.iter().any(|&slot| {
                            self.sets[source]
                                .iter()
                                .any(|getter| getter > PRIM && self.sets[slot].contains(getter))
                        })
                    })
            }) {
                self.edge(source, invoked);
            }
        }
    }

    /// Only the toJSON lookup can activate an inherited method. A
    /// general read of the prototype would activate unrelated getters.
    pub(super) fn link_serializer(&mut self, object: usize, method: usize) {
        let data = self.fields.get("exact:toJSON").copied();
        let getter = self.fields.get("$get:exact:toJSON").copied();
        let keyed = self.accessors.get(&self.keyed).copied();
        let mut pending = vec![object];
        let mut visited = HashSet::new();
        let mut sources = Vec::new();
        while let Some(node) = pending.pop() {
            for token in self.sets[node].iter() {
                if token <= PRIM || !visited.insert(token) {
                    continue;
                }
                if let Some(field) = data {
                    sources.extend(self.slots.get(&(token, field)).copied());
                }
                for field in [getter, keyed].into_iter().flatten() {
                    if let Some(&slot) = self.slots.get(&(token, field)) {
                        sources.extend(self.getter_results(slot));
                    }
                }
                for link in [self.proto, self.copied, self.snapshot] {
                    pending.extend(self.slots.get(&(token, link)));
                }
            }
        }
        for source in sources {
            self.edge(source, method);
        }
    }

    // JSON serialization looks up toJSON through the prototype chain
    // before visiting own enumerable properties. Only that getter is
    // eligible on an object reached exclusively as a prototype.
    fn inherited_json_getters(&self, serialized: &HashSet<Tok>) -> HashMap<Tok, Vec<usize>> {
        let mut getters = HashMap::<Tok, Vec<usize>>::new();
        let fields = [
            self.fields.get("$get:exact:toJSON"),
            self.accessors.get(&self.keyed),
        ];
        let mut visited = HashSet::new();
        let mut pending = serialized.iter().copied().collect::<Vec<_>>();
        while let Some(token) = pending.pop() {
            if token <= PRIM || !visited.insert(token) {
                continue;
            }
            for &field in fields.into_iter().flatten() {
                if let Some(&slot) = self.slots.get(&(token, field)) {
                    getters.entry(token).or_default().push(slot);
                }
            }
            if let Some(&slot) = self.slots.get(&(token, self.proto)) {
                pending.extend(self.sets[slot].iter());
            }
        }
        getters
    }

    fn nested_property_reads(
        &self,
        roots: impl Iterator<Item = usize>,
        inherited: bool,
    ) -> HashSet<Tok> {
        let mut pending = roots.collect::<Vec<_>>();
        let mut inspected = HashSet::new();
        while let Some(node) = pending.pop() {
            for token in self.sets[node].iter() {
                if token > PRIM && inspected.insert(token) {
                    self.effect_slots(token, self.dynamic_value, &mut pending);
                    for link in [self.copied, self.snapshot] {
                        pending.extend(self.slots.get(&(token, link)));
                    }
                    if inherited {
                        pending.extend(self.slots.get(&(token, self.proto)));
                    }
                }
            }
        }
        inspected
    }

    /// Dynamic reads of known arrays and objects can select indexed and named
    /// public properties. Numeric data of arrays already travels through the
    /// element union. Without `inherited`, only own properties and shallow
    /// copies count, as in `Object.entries`.
    pub(super) fn link_array_members(
        &mut self,
        token: Tok,
        dst: usize,
        maps: &HashMap<Tok, Vec<usize>>,
        include_alternatives: bool,
        inherited: bool,
    ) {
        // Even if several parameter paths obscure the eventual call, a member
        // can supply another binding of a function already present in the
        // array. Keep both argument paths.
        let every = include_alternatives
            || self.has_array_elements(token)
            || self.collections.contains(&token);
        let (results, descriptors) = self.members_of(
            token,
            maps,
            inherited,
            (!every).then_some(dst),
            &mut HashSet::new(),
        );
        if !results.is_empty() || !descriptors.is_empty() {
            self.link_element_sources(dst, descriptors, results, None);
        }
    }

    /// Links each read with an unknown key, given as receiver and variable, to
    /// the members of its receivers. A read in `alternatives` can select every
    /// member of each receiver.
    ///
    /// Where a program mixes objects, thousands of reads have the same hundreds
    /// of receivers. A link gives a read more values, but no object another
    /// member, so what was listed for one read holds for the next.
    pub(super) fn link_member_reads(
        &mut self,
        reads: Vec<(Tok, usize)>,
        maps: &HashMap<Tok, Vec<usize>>,
        alternatives: &HashSet<usize>,
    ) {
        let mut order = Vec::new();
        let mut receivers = HashMap::<usize, Vec<Tok>>::new();
        for (token, dst) in reads {
            receivers
                .entry(dst)
                .or_insert_with(|| {
                    order.push(dst);
                    Vec::new()
                })
                .push(token);
        }
        // Each list has a read that is linked to all of it, so the lists take
        // less memory than the links.
        let mut listed = HashMap::<(Vec<Tok>, bool), Option<Rc<Vec<usize>>>>::new();
        for dst in order {
            let tokens = receivers.remove(&dst).unwrap_or_default();
            let inherited = !self.enumerated.contains(&dst);
            let every = alternatives.contains(&dst);
            #[cfg(test)]
            let shared = every && !super::work::afresh();
            #[cfg(not(test))]
            let shared = every;
            let sources = if shared {
                let mut key = tokens.clone();
                key.sort_unstable();
                key.dedup();
                match listed.entry((key, inherited)) {
                    Entry::Occupied(sources) => sources.get().clone(),
                    Entry::Vacant(entry) => {
                        let sources = self.shared_members(&entry.key().0, maps, inherited);
                        entry.insert(sources.map(Rc::new)).clone()
                    }
                }
            } else {
                None
            };
            #[cfg(test)]
            super::work::keep(
                "kept with lists of members",
                listed
                    .iter()
                    .map(|((receivers, _), sources)| {
                        receivers.len() + sources.as_ref().map_or(0, |sources| sources.len())
                    })
                    .sum(),
            );
            if let Some(sources) = sources {
                if !sources.is_empty() {
                    self.link_element_sources(dst, Vec::new(), sources.to_vec(), None);
                }
                continue;
            }
            // Some members depend on what the read holds by then, or come from
            // a descriptor map.
            for token in tokens {
                self.link_array_members(token, dst, maps, every, inherited);
            }
        }
    }

    /// The members a read with an unknown key can select from any of
    /// `receivers`, each once. None if a descriptor map supplies some: such
    /// inputs can be many and supply nothing, so they are read for one
    /// receiver at a time.
    ///
    /// An object that several receivers inherit from is visited once. What an
    /// array visits does not count for the others, since its own numbered
    /// members are left out there.
    fn shared_members(
        &self,
        receivers: &[Tok],
        maps: &HashMap<Tok, Vec<usize>>,
        inherited: bool,
    ) -> Option<Vec<usize>> {
        let mut all = Vec::new();
        let mut known = HashSet::new();
        let mut visited = HashSet::new();
        for &receiver in receivers {
            let mut visited_alone = HashSet::new();
            let visited = if self.has_array_elements(receiver) {
                &mut visited_alone
            } else {
                &mut visited
            };
            let (sources, descriptors) = self.members_of(receiver, maps, inherited, None, visited);
            if !descriptors.is_empty() {
                return None;
            }
            all.extend(sources.into_iter().filter(|&source| known.insert(source)));
        }
        Some(all)
    }

    /// The members a read with an unknown key can select from `root`, without
    /// what it shares with the objects in `seen`. With `dst`, only those that
    /// share a function with it.
    fn members_of(
        &self,
        root: Tok,
        maps: &HashMap<Tok, Vec<usize>>,
        inherited: bool,
        dst: Option<usize>,
        seen: &mut HashSet<(Tok, bool)>,
    ) -> Members {
        #[cfg(test)]
        super::work::count("lists of members", 1);
        let mut results = Vec::new();
        let mut descriptors = Vec::new();
        // A computed read can also select a named property of another
        // receiver. Keep its original variable and any bound arguments.
        let array = self.has_array_elements(root);
        let mut pending = vec![(root, inherited)];
        while let Some((token, inherited)) = pending.pop() {
            if token <= PRIM || !seen.insert((token, inherited)) {
                continue;
            }
            results.extend(self.keyed_sources.get(&token).into_iter().flatten());
            for &(field, source) in self.member_sources.get(&token).into_iter().flatten() {
                if self.numeric[field] && token == root && array {
                    continue;
                }
                if dst.is_none_or(|dst| {
                    self.sets[source].iter().any(|id| {
                        self.sets[dst].contains(id)
                            && matches!(self.tokens[id as usize], super::Token::Function(..))
                    })
                }) {
                    results.push(source);
                }
            }
            descriptors.extend(maps.get(&token).into_iter().flatten());
            for &slot in self.getter_slots.get(&token).into_iter().flatten() {
                results.extend(self.getter_results(slot));
            }
            // Object.assign and spreads can copy an enumerable property
            // whose key was unavailable during lowering.
            for link in [self.copied, self.snapshot] {
                if let Some(&slot) = self.slots.get(&(token, link)) {
                    pending.extend(self.sets[slot].iter().map(|id| (id, false)));
                }
            }
            if inherited && let Some(&slot) = self.slots.get(&(token, self.proto)) {
                pending.extend(self.sets[slot].iter().map(|id| (id, true)));
            }
        }
        (results, descriptors)
    }

    // An iterator override alone stores an open value in the same slot.
    // Only the primitive marker establishes an array's indexed contents.
    pub(super) fn has_array_elements(&self, token: Tok) -> bool {
        self.slots
            .get(&(token, self.array_marker))
            .is_some_and(|&slot| self.sets[slot].contains(PRIM))
    }

    /// Link the source variables so bound callbacks keep their captured
    /// arguments, whether read through a getter or a computed data property.
    pub(super) fn link_list_values(
        &mut self,
        list: usize,
        dst: usize,
        maps: Option<&HashMap<Tok, Vec<usize>>>,
        arrays_only: bool,
    ) {
        // Iteration visits every element. For an apply spread, propagating
        // a getter of unknown key to every parameter would also pass
        // unrelated named properties into every callee. Keep its effects.
        if self.indexed_getters.is_empty()
            && maps.is_none_or(|m| {
                m.is_empty()
                    && self.keyed_sources.is_empty()
                    && self.member_sources.is_empty()
                    && !self.accessors.contains_key(&self.keyed)
            })
        {
            return;
        }
        let mut pending = vec![(list, true)];
        let mut visited = HashSet::new();
        let mut results = Vec::new();
        let mut descriptors = Vec::new();
        while let Some((node, inherited)) = pending.pop() {
            for token in self.sets[node].iter() {
                // Copies and prototypes of an array can be plain objects.
                // Restrict only the original iterable, before following them.
                if token <= PRIM
                    || (arrays_only && node == list && !self.has_array_elements(token))
                    || !visited.insert((token, inherited))
                {
                    continue;
                }
                if let Some(maps) = maps {
                    results.extend(self.keyed_sources.get(&token).into_iter().flatten());
                    if node != list {
                        results.extend(
                            self.member_sources
                                .get(&token)
                                .into_iter()
                                .flatten()
                                .filter_map(|&(field, src)| {
                                    (self.numeric[field] || field == self.numeric_elements)
                                        .then_some(src)
                                }),
                        );
                    }
                    descriptors.extend(maps.get(&token).into_iter().flatten());
                }
                self.indexed_getter_results(token, maps.is_some(), &mut results);
                if inherited && let Some(&next) = self.slots.get(&(token, self.proto)) {
                    pending.push((next, true));
                }
                for link in [self.copied, self.snapshot] {
                    if let Some(&next) = self.slots.get(&(token, link)) {
                        pending.push((next, false));
                    }
                }
            }
        }
        self.link_element_sources(dst, descriptors, results, None);
    }

    pub(super) fn link_element_sources(
        &mut self,
        dst: usize,
        descriptors: Vec<usize>,
        mut results: Vec<usize>,
        position: Option<usize>,
    ) {
        // A shared read from instances constructed outside the package
        // needs points-to links but has no source variable to project.
        if !descriptors.is_empty() {
            for (token, slot) in self.descriptor_values(descriptors, position, &mut results) {
                self.edge(slot, dst);
                if let Some((file, values)) = self.vars[dst] {
                    let field = Capture::Field(self.tokens[token as usize], "exact:value");
                    self.descriptions[file]
                        .element_sources
                        .insert((values, field));
                }
            }
        }
        for src in results {
            self.edge(src, dst);
            let Some((file, values)) = self.vars[dst] else {
                continue;
            };
            let (origin, var) = self.vars[src].expect("element source");
            self.descriptions[file]
                .element_sources
                .insert((values, Capture::Variable(origin, var)));
            if file != origin && origin != usize::MAX {
                self.descriptions[origin].capture_sources.insert(var);
            }
        }
    }

    /// CreateListFromArrayLike uses ordinary property reads. Indexed
    /// values may come from a getter or an inherited property.
    pub(super) fn list_sources(
        &self,
        list: usize,
        aliases: &HashMap<usize, Aliases>,
    ) -> Vec<usize> {
        let mut sources = Vec::new();
        let mut visited = HashSet::new();
        let mut pending = vec![list];
        while let Some(node) = pending.pop() {
            // A computed read may only identify the list for mutation
            // effects. Keep these alternatives out of ordinary calls.
            let extra = aliases.get(&node).into_iter().flat_map(|a| a.values.iter());
            for token in self.sets[node].iter().chain(extra) {
                if token <= PRIM || !visited.insert(token) {
                    continue;
                }
                // Even a numeric key may be stored as a computed property.
                for field in [self.elements, self.keyed, self.descriptor_entries] {
                    sources.extend(self.slots.get(&(token, field)));
                }
                for &getter in self.getter_slots.get(&token).into_iter().flatten() {
                    sources.extend(self.getter_results(getter));
                }
                for link in [self.proto, self.copied, self.snapshot] {
                    pending.extend(self.slots.get(&(token, link)));
                }
            }
        }
        sources.sort_unstable();
        sources.dedup();
        sources
    }

    /// Resolve forwarded invocations only once both the wrapper and its
    /// method have propagated. Each step consumes a receiver, and apply
    /// also replaces the remaining arguments with the supplied list.
    pub(super) fn forwarded_effects(
        &self,
        seen: &HashSet<(usize, Intrinsic)>,
        aliases: &HashMap<usize, Aliases>,
        forwarded: &mut [Invocation<'_>],
        bindings: &mut Vec<(usize, Intrinsic)>,
    ) -> Effects {
        let mut writes = Effects::default();
        if forwarded.is_empty() {
            return writes;
        }
        let mut effects = HashMap::<_, Vec<_>>::new();
        for &(method, kind) in seen {
            // Descriptor projections can carry a distinct source for each
            // property read. Only the resulting methods can be invoked.
            if matches!(
                kind,
                Intrinsic::Descriptor { .. } | Intrinsic::ComputedAccessor(_)
            ) {
                continue;
            }
            effects.entry(method).or_default().push(kind);
        }
        let mut lists = HashMap::<_, Rc<[usize]>>::new();
        let mut pending = Vec::new();
        let mut visited = HashSet::new();
        // Different wrappers at a single site can reach the same nested
        // invocation. Share its work within that call only. Another call
        // has different arguments and a different result binding.
        forwarded.sort_unstable_by_key(|invocation| invocation.call.origin);
        let mut origin = None;
        for &Invocation {
            method,
            call,
            start,
            apply,
            receiver,
        } in forwarded.iter()
        {
            if origin != Some(call.origin) {
                visited.clear();
                origin = Some(call.origin);
            }
            let mut dispatch =
                |pending: &mut Vec<_>, target, captured: Option<usize>, args: &Arguments, apply| {
                    if !effects.contains_key(&target) {
                        return;
                    }
                    let (receivers, rest) = if captured.is_some() {
                        (captured.as_slice(), args.clone())
                    } else {
                        (args.at(call, 0), args.tail(call))
                    };
                    for &this in receivers {
                        if apply {
                            // An omitted or empty list still invokes the method.
                            pending.push((target, this, Arguments::Direct(call.arguments.len())));
                            for &list in rest.at(call, 0) {
                                let slots = lists
                                    .entry(list)
                                    .or_insert_with(|| self.list_sources(list, aliases).into());
                                if !slots.is_empty() {
                                    pending.push((
                                        target,
                                        this,
                                        Arguments::List(list, Rc::clone(slots)),
                                    ));
                                }
                            }
                        } else {
                            pending.push((target, this, rest.clone()));
                        }
                    }
                };
            dispatch(
                &mut pending,
                method,
                receiver,
                &Arguments::Direct(start),
                apply,
            );
            while let Some((method, receiver, args)) = pending.pop() {
                // The list cache is immutable for this pass. Its node
                // identifies every slot without hashing the whole list.
                let key = match args {
                    Arguments::Direct(first) => (false, first),
                    Arguments::List(list, _) => (true, list),
                };
                if !visited.insert((method, receiver, key)) {
                    continue;
                }
                for &kind in effects.get(&method).into_iter().flatten() {
                    let arg = |index| args.at(call, index);
                    match kind {
                        Intrinsic::DefineGetter | Intrinsic::DefineSetter => {
                            writes.accessors.insert(receiver);
                        }
                        Intrinsic::ArrayMutation => {
                            writes.arrays.insert(receiver);
                        }
                        Intrinsic::ArrayInsert(first) => match args {
                            Arguments::Direct(start) => {
                                let start =
                                    (start + first).min(call.spread_from.unwrap_or(usize::MAX));
                                writes.insertions.extend(
                                    call.arguments
                                        .iter()
                                        .skip(start)
                                        .map(|&src| (receiver, src)),
                                );
                            }
                            Arguments::List(_, ref slots) => {
                                writes
                                    .insertions
                                    .extend(slots.iter().map(|&slot| (receiver, slot)));
                            }
                        },
                        Intrinsic::PropertyWrite | Intrinsic::Set => {
                            writes.properties.extend(arg(0));
                            if kind == Intrinsic::Set {
                                writes.properties.extend(arg(3));
                            }
                        }
                        Intrinsic::SetReceiver(position) => writes.properties.extend(arg(position)),
                        Intrinsic::GetPrototype => {
                            bindings.push((call.result, Intrinsic::InstancePrototype));
                        }
                        Intrinsic::ReflectGet | Intrinsic::BoundGet(_) => {
                            for &src in arg(0).iter().chain(arg(2)) {
                                writes.reads.insert((src, call.result));
                            }
                            if let Intrinsic::BoundGet(src) = kind {
                                writes.reads.insert((src, call.result));
                            }
                        }
                        Intrinsic::Bind | Intrinsic::BoundBind(_) => {
                            let bound = match kind {
                                Intrinsic::BoundBind(captured) => captured,
                                _ => receiver,
                            };
                            // A later call can supply a writer's destination or
                            // the optional fourth argument of Reflect.set.
                            for position in destinations(seen, bound) {
                                match &args {
                                    Arguments::Direct(first) => call.bind_destination(
                                        *first,
                                        position,
                                        &mut writes.properties,
                                        bindings,
                                    ),
                                    Arguments::List(_, slots) => {
                                        // Unknown prefix length. Any remaining
                                        // position up to this one can be the target.
                                        writes.properties.extend(slots.iter());
                                        bindings.extend((0..=position).map(|index| {
                                            (call.result, Intrinsic::SetReceiver(index))
                                        }));
                                    }
                                }
                            }
                            for &target in arg(0) {
                                if seen.contains(&(bound, Intrinsic::Bind)) {
                                    bindings.push((call.result, Intrinsic::BoundBind(target)));
                                }
                                for wrapper in [Intrinsic::Call, Intrinsic::Apply] {
                                    if !seen.contains(&(bound, wrapper)) {
                                        continue;
                                    }
                                    let apply = wrapper == Intrinsic::Apply;
                                    match args {
                                        Arguments::Direct(first) => {
                                            call.bind_forwarder(target, first + 1, apply, bindings);
                                        }
                                        // The list might supply just the method or
                                        // both the method and its receiver.
                                        Arguments::List(_, ref slots) => {
                                            for receiver in
                                                slots.iter().copied().map(Some).chain([None])
                                            {
                                                bindings.push((
                                                    call.result,
                                                    Intrinsic::BoundForward {
                                                        method: target,
                                                        apply,
                                                        receiver,
                                                    },
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                            // A captured receiver can escape with the bound method.
                            dispatch(&mut pending, bound, None, &args, false);
                        }
                        Intrinsic::Call | Intrinsic::Apply => {
                            dispatch(
                                &mut pending,
                                receiver,
                                None,
                                &args,
                                kind == Intrinsic::Apply,
                            );
                        }
                        Intrinsic::BoundForward {
                            method,
                            apply,
                            receiver,
                        } => {
                            dispatch(&mut pending, method, receiver, &args, apply);
                        }
                        Intrinsic::ReflectApply => {
                            for &target in arg(0) {
                                dispatch(&mut pending, target, None, &args.tail(call), true);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        writes
    }
}
