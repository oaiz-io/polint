//! Iteration consults symbol methods and then reads the iterator's next
//! result. Neither change affects an ordinary numeric property load.

use std::collections::hash_map::Entry;

use super::*;

#[derive(Default)]
struct Methods {
    changed: bool,
    iterators: BTreeSet<usize>,
    next: BTreeSet<usize>,
}

impl Solve<'_> {
    fn iterator_property(&self, field: usize, src: usize, instance: bool, methods: &mut Methods) {
        let sources = if self.fields.get("$symbol") == Some(&field)
            || self.fields.get("$get:$symbol") == Some(&field)
        {
            &mut methods.iterators
        } else if instance
            && (self.fields.get("exact:next") == Some(&field)
                || self.fields.get("$get:exact:next") == Some(&field))
        {
            &mut methods.next
        } else {
            return;
        };
        methods.changed = true;
        if self.getter[field] {
            sources.extend(self.getter_results(src));
        } else {
            sources.insert(src);
        }
    }

    /// Object.assign can install a symbol from a copy of a copy. Inspect
    /// the actual source fields so a named data property such as "tag"
    /// leaves the ordinary iteration order intact.
    fn iterator_methods(
        &self,
        source: usize,
        instance: bool,
        inherited: bool,
        methods: &mut Methods,
    ) {
        let mut pending = vec![source];
        let mut visited = HashSet::new();
        while let Some(node) = pending.pop() {
            for token in self.sets[node].iter() {
                if token == UNKNOWN && !inherited {
                    methods.changed = true;
                }
                if token <= PRIM || !visited.insert(token) {
                    continue;
                }
                for name in ["$symbol", "$get:$symbol", "exact:next", "$get:exact:next"] {
                    if let Some(&field) = self.fields.get(name)
                        && self.stored.contains(&(token, field))
                        && let Some(&slot) = self.slots.get(&(token, field))
                    {
                        self.iterator_property(field, slot, instance, methods);
                    }
                }
                if !inherited
                    && (self.stored.contains(&(token, self.keyed))
                        || self.stored.contains(&(token, self.descriptor_entries)))
                {
                    methods.changed = true;
                }
                for link in [self.snapshot, self.copied] {
                    pending.extend(self.slots.get(&(token, link)));
                }
                if inherited {
                    pending.extend(self.slots.get(&(token, self.proto)));
                }
            }
        }
    }

    /// A named function, import or property can supply the method long
    /// after lowering the assignment. Its receiver is the iterated object,
    /// even when the method itself was inherited or copied.
    fn iterator_receivers(&mut self, methods: &Methods, base: usize) {
        for &method in &methods.iterators {
            let functions = self.sets[method]
                .iter()
                .filter_map(|id| {
                    let Token::Function(file, span) = self.tokens[id as usize] else {
                        return None;
                    };
                    let this = self.index.get(&(file as usize, FlowVar::This(span)))?;
                    Some((file as usize, span, *this))
                })
                .collect::<Vec<_>>();
            for (file, span, this) in functions {
                self.bind_receiver(file, span, this, base);
            }
        }
    }

    fn yielded_fields(
        &self,
        iterators: &BTreeSet<usize>,
        next: &BTreeSet<usize>,
    ) -> BTreeSet<(Tok, usize, &'static str)> {
        #[cfg(test)]
        work::count("iterator methods", iterators.len() + next.len());
        let mut fields = BTreeSet::new();
        let mut next = next.clone();
        for &method in iterators {
            for result in self.getter_results(method) {
                for token in self.sets[result].iter() {
                    // A generator or a modeled iterator carries its
                    // yields in the element union. An ordinary array
                    // returned by a method has no such next operation.
                    let generator = matches!(self.tokens[token as usize],
                        Token::Object(file, Obj::Site(span)) if self.functions.contains_key(&(file, span)));
                    let iterator = self
                        .fields
                        .get("$iterator")
                        .is_some_and(|&field| self.stored.contains(&(token, field)));
                    if (generator || iterator)
                        && self.stored.contains(&(token, self.elements))
                        && let Some(&slot) = self.slots.get(&(token, self.elements))
                    {
                        fields.insert((token, slot, "$elements"));
                    }
                    if let Some(&field) = self.fields.get("exact:next")
                        && self.stored.contains(&(token, field))
                    {
                        next.extend(self.slots.get(&(token, field)));
                    }
                }
            }
        }
        if let Some(&value) = self.fields.get("exact:value") {
            for method in next {
                for result in self.getter_results(method) {
                    for token in self.sets[result].iter() {
                        if self.stored.contains(&(token, value))
                            && let Some(&slot) = self.slots.get(&(token, value))
                        {
                            fields.insert((token, slot, "exact:value"));
                        }
                    }
                }
            }
        }
        fields
    }

    pub(super) fn link_iteration(
        &mut self,
        prototypes: &BTreeSet<usize>,
        seen: &HashSet<(usize, Intrinsic)>,
        open: usize,
    ) {
        if self.iteration_reads.is_empty() {
            return;
        }
        let mut shared = Methods::default();
        // A call through an alias can lack the direct copy rows.
        // Look up those sources only when prototype mutation is possible.
        if !prototypes.is_empty() {
            for &(callee, kind) in seen {
                if kind != Intrinsic::Assign {
                    continue;
                }
                for call in &self.calls_by_callee[callee] {
                    for &target in call.candidates(0) {
                        if prototypes.contains(&target) {
                            let instance = seen.contains(&(target, Intrinsic::InstancePrototype));
                            for &source in call.arguments.iter().skip(1) {
                                self.iterator_methods(source, instance, false, &mut shared);
                            }
                        }
                    }
                }
            }
        }
        for &node in prototypes {
            let instance = seen.contains(&(node, Intrinsic::InstancePrototype));
            let mut copied = false;
            for store in &self.stores_by_base[node] {
                if [self.copied, self.snapshot].contains(&store.field) {
                    copied = true;
                    self.iterator_methods(store.src, instance, false, &mut shared);
                } else if [self.keyed, self.descriptor_entries].contains(&store.field) {
                    // An unknown key can invalidate order. It does not
                    // identify a method whose return values should flow
                    // into every iterator consumer in the program.
                    shared.changed = true;
                } else {
                    self.iterator_property(store.field, store.src, instance, &mut shared);
                }
            }
            if !copied && self.computed_stores.contains(&node) {
                shared.changed = true;
            }
        }
        self.iterator_replaced |= shared.changed;
        let symbols =
            self.fields.contains_key("$symbol") || self.fields.contains_key("$get:$symbol");
        if !self.iterator_replaced && !symbols {
            return;
        }
        let common = self.yielded_fields(&shared.iterators, &shared.next);
        // Loops over the same objects have the same methods. The links made
        // below add nothing to what a method returns.
        let mut yielded = HashMap::<_, Rc<BTreeSet<_>>>::new();
        for index in 0..self.iteration_reads.len() {
            let (base, dst) = self.iteration_reads[index];
            let mut own = Methods::default();
            if symbols {
                self.iterator_methods(base, false, true, &mut own);
            }
            if !self.iterator_replaced && !own.changed {
                continue;
            }
            self.iterator_receivers(&shared, base);
            self.iterator_receivers(&own, base);
            self.edge(open, dst);
            let (file, values) = self.vars[dst].expect("iterator read");
            #[cfg(test)]
            if work::afresh() {
                yielded.clear();
            }
            let own = match yielded.entry((own.iterators, own.next)) {
                Entry::Occupied(fields) => Rc::clone(fields.get()),
                Entry::Vacant(entry) => {
                    let (iterators, next) = entry.key();
                    let fields = Rc::new(self.yielded_fields(iterators, next));
                    Rc::clone(entry.insert(fields))
                }
            };
            for &(token, slot, name) in common.iter().chain(&*own) {
                self.edge(slot, dst);
                self.descriptions[file]
                    .element_sources
                    .insert((values, Capture::Field(self.tokens[token as usize], name)));
            }
        }
    }
}
