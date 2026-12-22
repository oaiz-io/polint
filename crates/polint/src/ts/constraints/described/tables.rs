//! Functions an object or array supplies to a read with an unknown key.

use super::*;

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
            .map(|(base, load)| (base, load.dst))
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
        for (base, dst) in reads {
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
        for &dst in &found {
            let members = functions(self, dst);
            if !members.is_empty() {
                self.invoke_members(dst, &members);
            }
        }
        self.unpositioned_calls(found, &untabled);
    }

    /// Names the functions of a table at the modeled calls the value read
    /// from it reaches, such as `f.call(..)`.
    fn invoke_members(&mut self, dst: usize, members: &BTreeSet<Tok>) {
        for node in self.reached_from(vec![dst], false) {
            for call in &self.calls_by_callee[node] {
                let (file, index) = call.origin;
                let Some(model) = self.files[file].calls[index].model.as_deref() else {
                    continue;
                };
                // An own property hides the method every function inherits.
                let own = model
                    .strip_prefix("member:")
                    .and_then(|name| self.fields.get(format!("exact:{name}").as_str()));
                let targets = members
                    .iter()
                    .filter(|&&token| !own.is_some_and(|&f| self.stored.contains(&(token, f))))
                    .map(|&token| self.tokens[token as usize]);
                self.descriptions[file]
                    .model_targets
                    .entry(index)
                    .or_default()
                    .extend(targets);
            }
        }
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
