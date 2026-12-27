//! Functions an object or array supplies to a read with an unknown key.

use super::*;

/// Values on their way from variable to variable. Each value passes a variable
/// once, together with the others that wait there.
struct Passing {
    /// By node: whether it takes values at all.
    takes: Vec<bool>,
    /// The number of tokens of the program.
    universe: usize,
    reached: HashMap<usize, TokenSet>,
    waiting: HashMap<usize, Vec<Tok>>,
    queue: VecDeque<usize>,
}

impl Passing {
    fn new(takes: Vec<bool>, universe: usize) -> Self {
        Self {
            takes,
            universe,
            reached: HashMap::new(),
            waiting: HashMap::new(),
            queue: VecDeque::new(),
        }
    }

    fn pass(&mut self, node: usize, tokens: impl Iterator<Item = Tok>) {
        if !self.takes[node] {
            return;
        }
        let held = self.reached.entry(node).or_default();
        let waiting = self.waiting.entry(node).or_default();
        let idle = waiting.is_empty();
        waiting.extend(tokens.filter(|&token| token > PRIM && held.insert(token, self.universe)));
        if idle && !waiting.is_empty() {
            self.queue.push_back(node);
        }
    }

    fn next(&mut self) -> Option<(usize, Vec<Tok>)> {
        let node = self.queue.pop_front()?;
        Some((node, self.waiting.remove(&node).unwrap_or_default()))
    }
}

impl Solve<'_> {
    /// Links each read with an unknown key to the own properties and elements
    /// of its receiver. The site stays open, since the key may name none.
    ///
    /// The links are added once the solve has settled and are not propagated:
    /// the graph solve follows them. Every such read also holds an unknown
    /// value here, so whatever it reaches is already described as open.
    pub(super) fn link_tables(&mut self, maps: &HashMap<Tok, Vec<usize>>) {
        let keyed = [
            self.dynamic_value,
            self.enumerated_value,
            self.callee_elements,
        ];
        let reads: Vec<_> = self
            .loads_by_base
            .iter()
            .enumerate()
            .flat_map(|(base, loads)| loads.iter().map(move |load| (base, load)))
            .filter(|(_, load)| keyed.contains(&load.field))
            .map(|(base, load)| (base, load.field, load.dst))
            .collect();
        let functions = |solve: &Self, node: usize| -> BTreeSet<Tok> {
            solve.sets[node]
                .iter()
                .filter(|&token| matches!(solve.tokens[token as usize], Token::Function(..)))
                .collect()
        };
        // After `if (!Array.isArray(a)) a = [..]` a read of `a` sees arrays only.
        let arrays: HashSet<usize> = self
            .files
            .iter()
            .enumerate()
            .flat_map(|(file, flows)| flows.intrinsic_roots.iter().map(move |root| (file, root)))
            .filter(|(_, (_, kind))| {
                matches!(
                    kind,
                    Intrinsic::ComputedArray {
                        arrays_only: true,
                        ..
                    }
                )
            })
            .filter_map(|(file, (var, _))| self.index.get(&(file, *var)).copied())
            .collect();
        let mut untabled = HashMap::new();
        let mut found = Vec::new();
        // Reads of one table have one answer: the first collects its members
        // and the others copy what it holds.
        let mut first_reads = HashMap::<(Vec<Tok>, usize, bool), usize>::new();
        for (base, field, dst) in reads {
            let receivers: Vec<Tok> = self.sets[base]
                .iter()
                .filter(|&token| {
                    // Methods of a class are no table, also when outside code
                    // may have made the instance.
                    token > PRIM
                        && !matches!(
                            self.tokens[token as usize],
                            Token::Outside(..)
                                | Token::Object(_, Obj::Prototype(_) | Obj::Instance(_))
                        )
                        && (!arrays.contains(&dst) || self.has_array_elements(token))
                })
                .collect();
            let open = self.sets[base].contains(UNKNOWN);
            untabled.entry(dst).or_insert_with(|| functions(self, dst));
            if receivers.is_empty() {
                let (Some((file, value)), Some((_, base))) = (self.vars[dst], self.vars[base])
                else {
                    continue;
                };
                self.descriptions[file].table_reads.insert((value, base));
            } else if open && receivers.len() > 1 {
                // An unknown value beside several unrelated objects does not
                // say which of them this read is about.
                continue;
            }
            if let Some((file, value)) = self.vars[dst]
                && !receivers.is_empty()
            {
                let table = (receivers.clone(), field, arrays.contains(&dst));
                let first = *first_reads.entry(table).or_insert(dst);
                if first != dst
                    && let Some((origin, var)) = self.vars[first]
                {
                    self.edge(first, dst);
                    self.descriptions[file]
                        .element_sources
                        .insert((value, Capture::Variable(origin, var)));
                    if origin != file {
                        self.descriptions[origin].capture_sources.insert(var);
                    }
                    continue;
                }
            }
            for receiver in receivers {
                self.link_array_members(receiver, dst, maps, true, false);
                if self.has_array_elements(receiver)
                    && let Some(&slot) = self.slots.get(&(receiver, self.elements))
                    && let Some((file, value)) = self.vars[dst]
                {
                    self.edge(slot, dst);
                    let elements = Capture::Field(self.tokens[receiver as usize], "$elements");
                    self.descriptions[file]
                        .element_sources
                        .insert((value, elements));
                }
            }
            found.push(dst);
        }
        found.sort_unstable();
        found.dedup();
        self.invoke_members(&found);
        self.unpositioned_calls(found, &untabled);
    }

    /// Names the functions a table supplies at the modeled calls they reach,
    /// such as `f.call(..)`, also when the table holds records that hold them,
    /// as in `t[k].go.call(..)`.
    fn invoke_members(&mut self, reads: &[usize]) {
        let mut passing = Passing::new(self.reaching_models(), self.tokens.len());
        for &dst in reads {
            passing.pass(dst, self.sets[dst].iter());
        }
        while let Some((node, new)) = passing.next() {
            #[cfg(test)]
            work::count("values towards modeled calls", new.len());
            for &dst in &self.successors[node] {
                passing.pass(dst, new.iter().copied());
            }
            let (functions, objects): (Vec<Tok>, Vec<Tok>) = new
                .into_iter()
                .partition(|&token| matches!(self.tokens[token as usize], Token::Function(..)));
            for load in &self.loads_by_base[node] {
                if self.internal[load.field] {
                    continue;
                }
                for &token in &objects {
                    if let Some(&slot) = self.slots.get(&(token, load.field)) {
                        passing.pass(load.dst, self.sets[slot].iter());
                    }
                }
            }
            for call in &self.calls_by_callee[node] {
                let (file, index) = call.origin;
                let Some(model) = self.files[file].calls[index].model.as_deref() else {
                    continue;
                };
                // An own property hides the method every function inherits.
                let own = model
                    .strip_prefix("member:")
                    .and_then(|name| self.fields.get(format!("exact:{name}").as_str()));
                for &token in &functions {
                    if !own.is_some_and(|&field| self.stored.contains(&(token, field))) {
                        self.descriptions[file]
                            .model_targets
                            .entry(index)
                            .or_default()
                            .insert(self.tokens[token as usize]);
                    }
                }
            }
        }
    }

    /// By node: whether its value, or one read from it, can reach the callee
    /// of a modeled call.
    fn reaching_models(&self) -> Vec<bool> {
        #[cfg(test)]
        if work::afresh() {
            let everywhere = |node| node != self.sink && node != self.export;
            return (0..self.sets.len()).map(everywhere).collect();
        }
        let mut before = vec![Vec::new(); self.sets.len()];
        let mut pending = Vec::new();
        for (node, calls) in self.calls_by_callee.iter().enumerate() {
            for &next in &self.successors[node] {
                before[next].push(node);
            }
            for load in &self.loads_by_base[node] {
                before[load.dst].push(node);
            }
            if calls.iter().any(|call| {
                let (file, index) = call.origin;
                self.files[file].calls[index].model.is_some()
            }) {
                pending.push(node);
            }
        }
        let mut reaching = vec![false; self.sets.len()];
        while let Some(node) = pending.pop() {
            if node != self.sink
                && node != self.export
                && !std::mem::replace(&mut reaching[node], true)
            {
                pending.append(&mut before[node]);
            }
        }
        reaching
    }

    fn unpositioned_calls(&mut self, found: Vec<usize>, untabled: &HashMap<usize, BTreeSet<Tok>>) {
        for node in self.reached_from(found, true) {
            for call in &self.calls_by_callee[node] {
                let (file, index) = call.origin;
                if call.spread_from.is_none() {
                    continue;
                }
                let known = untabled.get(&node).cloned().unwrap_or_else(|| {
                    self.sets[node]
                        .iter()
                        .filter(|&t| matches!(self.tokens[t as usize], Token::Function(..)))
                        .collect()
                });
                self.descriptions[file].table_calls.insert(
                    index,
                    known
                        .into_iter()
                        .map(|token| self.tokens[call.runs(token) as usize])
                        .collect(),
                );
            }
        }
    }

    /// The nodes `roots` flow to, and with `fields` also what is read from
    /// the values they hold.
    fn reached_from(&self, mut pending: Vec<usize>, fields: bool) -> HashSet<usize> {
        let mut seen = HashSet::new();
        while let Some(node) = pending.pop() {
            if node == self.sink || node == self.export || !seen.insert(node) {
                continue;
            }
            pending.extend(&self.successors[node]);
            if fields {
                pending.extend(self.loads_by_base[node].iter().map(|load| load.dst));
            }
        }
        seen
    }
}
