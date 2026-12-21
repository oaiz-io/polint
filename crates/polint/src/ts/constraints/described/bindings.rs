//! A hook or a property can return a bound function without returning
//! its syntactic binding. Follow those arguments to the eventual caller.

use super::*;

/// A direct path has no previous bind. Each function can reach the same
/// wrapper by more than one path.
pub(super) type Previous = HashMap<(Tok, usize), BTreeSet<Option<usize>>>;

impl BoundInputs {
    fn receiver(&mut self, target: Token, file: usize, var: FlowVar) {
        self.receivers
            .insert((target, Solve::var_file(file, var), var));
    }

    fn spread(&mut self, start: usize) {
        self.spread_from = Some(self.spread_from.map_or(start, |old| old.min(start)));
    }

    /// Each source and position comes from a finite chain of bind sites.
    /// Joining their alternatives also terminates for recursive dispatch.
    fn include(&mut self, other: Self) -> bool {
        let old_open = self.open_from;
        if let Some(start) = other.open_from {
            self.open_from = Some(self.open_from.map_or(start, |old| old.min(start)));
        }
        let old_spread = self.spread_from;
        if let Some(start) = other.spread_from {
            self.spread(start);
        }
        let mut changed = self.spread_from != old_spread || self.open_from != old_open;
        let count = self.receivers.len();
        self.receivers.extend(other.receivers);
        changed |= self.receivers.len() != count;
        for (index, sources) in other.positions.into_iter().enumerate() {
            if index == self.positions.len() {
                self.positions.push(sources);
                changed = true;
            } else {
                let position = &mut self.positions[index];
                let count = position.len();
                position.extend(sources);
                changed |= position.len() != count;
            }
        }
        changed
    }

    /// Keep the ordinary iterator order as evidence for local parameter
    /// binding. Effects and package calls still see the full spread union.
    fn append(
        &mut self,
        start: usize,
        file: usize,
        solve: &Solve<'_>,
        args: &[FlowVar],
        spread: Option<usize>,
    ) -> usize {
        let Some(at) = spread else {
            self.add(start, file, args, None);
            return start + args.len();
        };
        let Some((width, values)) = args
            .get(at)
            .filter(|_| !solve.iterator_replaced)
            .and_then(|v| solve.files[file].spread_positions.get(v))
        else {
            self.add(start, file, args, spread);
            return start + args.len();
        };
        self.add(start, file, &args[..at], None);
        let first = start + at;
        self.open_from = Some(self.open_from.map_or(first, |old| old.min(first)));
        self.add(first, file, values, None);
        let rest = &args[(at + width).min(args.len())..];
        self.add(first + values.len(), file, rest, None);
        first + values.len() + rest.len()
    }

    fn finish(&mut self) {
        if let Some(start) = self.open_from {
            // A replacement iterator may change the values, shift later
            // arguments, or supply additional arguments beyond the tail.
            for sources in &mut self.positions[start..] {
                sources.insert((usize::MAX, FlowVar::Open));
            }
            self.spread(self.positions.len());
            self.positions
                .push(BTreeSet::from([(usize::MAX, FlowVar::Open)]));
        }
    }

    fn add(&mut self, start: usize, file: usize, args: &[FlowVar], spread: Option<usize>) {
        if let Some(offset) = spread {
            self.spread(start + offset);
        }
        for (offset, &var) in args.iter().enumerate() {
            if start + offset == self.positions.len() {
                self.positions.push(BTreeSet::new());
            }
            self.positions[start + offset].insert((Solve::var_file(file, var), var));
        }
    }
}

impl Solve<'_> {
    pub(super) fn spread_inputs(&mut self) {
        if self.iterator_replaced {
            return;
        }
        for (file, flows) in self.files.iter().enumerate() {
            if flows.spread_positions.is_empty() {
                continue;
            }
            for (index, call) in flows.calls.iter().enumerate() {
                if call.spread_from.is_none()
                    || self.descriptions[file].bound_inputs.contains_key(&index)
                {
                    continue;
                }
                let mut inputs = BoundInputs::default();
                inputs.append(0, file, self, &call.arguments, call.spread_from);
                if inputs.open_from.is_some() {
                    inputs.finish();
                    self.descriptions[file].bound_inputs.insert(index, inputs);
                }
            }
        }
    }

    pub(super) fn collect_bound_inputs(
        &mut self,
        (file, index): (usize, usize),
        sources: BTreeSet<(Tok, usize)>,
        previous: &Previous,
        direct: &HashSet<((usize, usize), Tok)>,
    ) {
        let call = &self.files[file].calls[index];
        let written_receiver = call.receiver.unwrap_or(FlowVar::Open);
        let mut lengths = BTreeSet::new();
        let mut bound = HashSet::new();
        let mut inputs = BoundInputs::default();
        for (id, source) in sources {
            let target = self.tokens[id as usize];
            if !self.bound_results.contains_key(&source) {
                lengths.insert(0);
                inputs.receiver(target, file, written_receiver);
                continue;
            }
            bound.insert(id);
            // Walk back to the earliest bind. If the chain branches
            // or cycles, keep every value but leave positions open.
            let mut chain = Vec::new();
            let mut uncertain_order = false;
            let mut pending = vec![source];
            let mut visited = HashSet::new();
            while let Some(node) = pending.pop() {
                if !visited.insert(node) {
                    uncertain_order = true;
                    continue;
                }
                let Some(&binding) = self.bound_results.get(&node) else {
                    inputs.spread(0);
                    continue;
                };
                // Rebinding appends arguments but cannot replace the original
                // receiver. Construction always supplies a fresh instance.
                if !call.construct
                    && previous
                        .get(&(id, node))
                        .is_none_or(|parents| parents.contains(&None))
                {
                    inputs.receiver(target, binding.0, binding.1.receiver);
                }
                chain.push(binding);
                if let Some(parents) = previous.get(&(id, node)) {
                    uncertain_order |= parents.len() > 1;
                    pending.extend(parents.iter().flatten());
                }
            }
            let mut offset = 0;
            for (file, binding) in chain.into_iter().rev() {
                offset = inputs.append(offset, file, self, &binding.prefix, binding.spread_from);
            }
            // Rebinding just the receiver cannot shift arguments, even
            // if a wrapper feeds back into the method that created it.
            if uncertain_order && offset != 0 {
                inputs.spread(0);
            }
            lengths.insert(offset);
        }
        if bound.is_empty()
            || (inputs.positions.is_empty()
                && inputs.open_from.is_none()
                && inputs.receivers.is_empty())
        {
            return;
        }
        // A direct alternative may pass its written arguments unchanged.
        let callee = self.index[&(Self::var_file(file, call.callee), call.callee)];
        for &id in &bound {
            if direct.contains(&((file, index), id)) {
                lengths.insert(0);
                inputs.receiver(self.tokens[id as usize], file, written_receiver);
            }
        }
        if self.sets[callee].iter().any(|id| {
            matches!(self.tokens[id as usize], Token::Function(..)) && !bound.contains(&id)
        }) {
            lengths.insert(0);
        }
        for offset in lengths {
            inputs.append(offset, file, self, &call.arguments, call.spread_from);
        }
        inputs.finish();
        self.descriptions[file].bound_inputs.insert(index, inputs);
    }

    /// The invocation can be discovered only after the wrapper and its
    /// target have propagated. Replace the provisional parameter links
    /// before projecting the graph. Keeping them would pass a written
    /// argument to a parameter already filled by bind.
    pub(super) fn resolve(
        mut self,
        has_node: impl Fn(usize, FlowSpan) -> bool,
        request_target: impl Fn(usize, u32) -> Option<usize>,
    ) -> Vec<Described> {
        let (files, substitutions) = (self.files, self.substitutions);
        let projections = self.settle_and_bound_calls();
        // A binding that only changes an unused receiver cannot affect
        // propagation. Preserve its evidence for the projected call without
        // rebuilding all of the local parameter links.
        let reconnect =
            self.descriptions
                .iter()
                .enumerate()
                .any(|(file, description)| {
                    description.bound_inputs.iter().any(|(&index, inputs)| {
                        let call = &files[file].calls[index];
                        let callee = self.index[&(Self::var_file(file, call.callee), call.callee)];
                        let same_arguments = inputs.open_from.is_none()
                            && inputs.spread_from == call.spread_from
                            && inputs.positions.len() == call.arguments.len()
                            && inputs.positions.iter().zip(&call.arguments).all(
                                |(sources, &arg)| {
                                    sources.len() == 1
                                        && sources.contains(&(Self::var_file(file, arg), arg))
                                },
                            );
                        if same_arguments {
                            return inputs.receivers.iter().any(|&(target, _, _)| {
                                let Token::Function(origin, span) = target else {
                                    return true;
                                };
                                let Some(&node) =
                                    self.index.get(&(origin as usize, FlowVar::This(span)))
                                else {
                                    return true;
                                };
                                !self.successors[node].is_empty()
                                    || !self.loads_by_base[node].is_empty()
                                    || !self.stores_by_base[node].is_empty()
                                    || !self.calls_by_callee[node].is_empty()
                                    || !self.calls_by_callee[callee]
                                        .iter()
                                        .all(|c| c.copies.is_empty())
                            });
                        }
                        !inputs.receivers.is_empty()
                            || inputs.open_from.is_none()
                            || inputs
                                .positions
                                .iter()
                                .flatten()
                                .any(|&(origin, _)| origin != file && origin != usize::MAX)
                            || self.sets[callee]
                                .iter()
                                .any(|id| matches!(self.tokens[id as usize], Token::Function(..)))
                    })
                });
        if !reconnect {
            return self.finalize_descriptions(projections);
        }
        // A captured callback can itself be a bound dispatcher. Rebuild
        // parameter links until no further argument sources appear, and
        // finalize descriptions only once the loop converges.
        let mut recovered: Vec<_> = self
            .descriptions
            .iter_mut()
            .map(|description| std::mem::take(&mut description.bound_inputs))
            .collect();
        drop(projections);
        drop(self);
        let mut revised = HashSet::new();
        let mut result = loop {
            let mut solve = Self::new(files, substitutions);
            solve.seed(&has_node, &request_target);
            for (file, bindings) in recovered.iter().enumerate() {
                for (&index, inputs) in bindings {
                    let callee = files[file].calls[index].callee;
                    let node = solve.index[&(Self::var_file(file, callee), callee)];
                    let mut receivers = HashMap::<_, Vec<_>>::new();
                    for &(target, source, var) in &inputs.receivers {
                        receivers
                            .entry(target)
                            .or_default()
                            .push(solve.index[&(source, var)]);
                    }
                    let mut arguments = Vec::new();
                    let shifted = inputs.open_from.map(|_| solve.node(None));
                    for (position, sources) in inputs.positions.iter().enumerate() {
                        let mut nodes = sources.iter().map(|source| solve.index[source]);
                        let first = nodes.next().expect("each argument has a source");
                        let shift = shifted
                            .filter(|_| inputs.open_from.is_some_and(|start| start <= position));
                        if nodes.len() == 0 && shift.is_none() {
                            arguments.push(first);
                        } else {
                            let sources = nodes.collect::<Vec<_>>();
                            let joint = solve.node(None);
                            solve.edge(first, joint);
                            for src in sources {
                                solve.edge(src, joint);
                            }
                            if let Some(union) = shift {
                                // A replacement iterator can shift a written
                                // argument to any later parameter. Retain all
                                // possible mutation aliases without calling
                                // every function in the union at each slot.
                                solve.accessor_effects.insert((joint, union));
                                solve.accessor_effects.insert((union, joint));
                            }
                            arguments.push(joint);
                        }
                    }
                    if let Some(call) = solve.calls_by_callee[node]
                        .iter_mut()
                        .find(|call| call.origin == (file, index))
                    {
                        call.local_inputs = Some(Rc::new(LocalInputs {
                            receivers,
                            arguments,
                            spread_from: inputs.spread_from,
                        }));
                    }
                }
            }
            solve.run();
            let projections = solve.settle_and_bound_calls();
            let mut changed = false;
            for (file, description) in solve.descriptions.iter_mut().enumerate() {
                let bindings = &mut recovered[file];
                // A provisional prefix can belong to a different callee.
                // Discard it on the first revision. If the same site keeps
                // changing, join alternatives to terminate even on cycles.
                bindings.retain(|&index, inputs| {
                    if description.bound_inputs.contains_key(&index) {
                        return true;
                    }
                    if revised.insert((file, index)) {
                        changed = true;
                        return false;
                    }
                    let call = &files[file].calls[index];
                    let mut written = BoundInputs::default();
                    for &(target, _, _) in &inputs.receivers {
                        written.receiver(target, file, call.receiver.unwrap_or(FlowVar::Open));
                    }
                    written.add(0, file, &call.arguments, call.spread_from);
                    changed |= inputs.include(written);
                    true
                });
                for (index, args) in std::mem::take(&mut description.bound_inputs) {
                    if let Some(old) = bindings.get_mut(&index) {
                        if *old != args && revised.insert((file, index)) {
                            *old = args;
                            changed = true;
                        } else {
                            changed |= old.include(args);
                        }
                    } else {
                        bindings.insert(index, args);
                        changed = true;
                    }
                }
            }
            if !changed {
                break solve.finalize_descriptions(projections);
            }
        };
        for (file, bindings) in recovered.into_iter().enumerate() {
            for sources in bindings.values().flat_map(|args| &args.positions) {
                for &(origin, var) in sources {
                    if origin != file && origin != usize::MAX {
                        result[origin].capture_sources.insert(var);
                    }
                }
            }
            result[file].bound_inputs = bindings;
        }
        result
    }
}
