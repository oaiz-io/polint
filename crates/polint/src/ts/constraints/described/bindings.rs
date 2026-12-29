//! A hook or a property can return a bound function without returning
//! its syntactic binding. Follow those arguments to the eventual caller.

use super::bound_paths::BoundPaths;
use super::*;

impl BoundInputs {
    fn receiver(&mut self, target: Token, file: usize, var: FlowVar) {
        self.receivers
            .insert((target, Solve::var_file(file, var), var));
    }

    /// Whether `target` reaches the call without a bind that fixes `this`.
    pub(super) fn takes_written_receiver(&self, target: Token) -> bool {
        self.unbound.contains(&target) || self.receivers_of(target).next().is_none()
    }

    /// The receivers `target` was bound with.
    fn receivers_of(&self, target: Token) -> impl Iterator<Item = (usize, FlowVar)> {
        self.receivers
            .range((target, 0, FlowVar::Local(0))..)
            .take_while(move |(bound, ..)| *bound == target)
            .map(|&(_, file, var)| (file, var))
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
        let count = self.unbound.len();
        self.unbound.extend(other.unbound);
        changed |= self.unbound.len() != count;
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

    /// A bound function keeps the receiver it was bound with, whatever
    /// receiver a call writes. Values only accumulate during the solve, so a
    /// written receiver waits until the propagated links show which functions
    /// reach the call without passing a bind.
    pub(super) fn bind_receivers(&mut self) {
        let held = self
            .bound_results
            .keys()
            .map(|&result| self.sets[result].len())
            .sum();
        let size = (self.edges.len(), held);
        if self.held_receivers.is_empty() && (held == 0 || self.bound_paths_read == size) {
            return;
        }
        self.bound_paths_read = size;
        let mut paths = self.bound_paths();
        self.unbound_slots = std::mem::take(&mut paths.unbound_slots);
        let held = std::mem::take(&mut self.held_receivers);
        let mut bound = HashSet::new();
        for &(file, index) in paths.bound.keys() {
            let Some(inputs) = self
                .bound_inputs((file, index), &paths)
                .filter(|inputs| !inputs.receivers.is_empty())
            else {
                continue;
            };
            bound.insert((file, index));
            let call = self.call_at((file, index)).clone();
            if call
                .local_inputs
                .as_ref()
                .is_some_and(|local| !local.receivers.is_empty())
            {
                continue;
            }
            for function in self.called_functions((file, index)) {
                let Token::Function(target, span) = self.tokens[call.runs(function) as usize]
                else {
                    continue;
                };
                let this = self.var(target as usize, FlowVar::This(span));
                let token = self.tokens[function as usize];
                for (file, var) in inputs.receivers_of(token) {
                    let src = self.var(file, var);
                    self.bind_receiver(target as usize, span, this, src);
                }
                if inputs.takes_written_receiver(token) {
                    self.written_receiver(&call, function);
                }
            }
        }
        for (origin, function) in held {
            if bound.contains(&origin) {
                continue;
            }
            let call = self.call_at(origin).clone();
            self.written_receiver(&call, function);
        }
    }

    /// The seeded call at row `index` of `file`.
    pub(super) fn call_at(&self, (file, index): (usize, usize)) -> &Call {
        let callee = self.files[file].calls[index].callee;
        let node = self.index[&(Self::var_file(file, callee), callee)];
        self.calls_by_callee[node]
            .iter()
            .find(|call| call.origin == (file, index))
            .expect("every call is seeded at its callee")
    }

    /// The binds behind `sources`, back to the earliest one, and whether the
    /// chain branches or cycles. Adds the receivers they fix to `inputs`.
    fn bind_chain(
        &self,
        id: Tok,
        sources: &[usize],
        paths: &BoundPaths,
        construct: bool,
        inputs: &mut BoundInputs,
    ) -> (Vec<(usize, &super::super::BoundValue)>, bool) {
        let mut chain = Vec::new();
        let mut uncertain_order = false;
        let mut pending = sources.to_vec();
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
            let first = paths.previous.is_first(id, node);
            let before = pending.len();
            pending.extend(paths.previous.wrappers(id, node));
            let parents = pending.len() - before + usize::from(first);
            uncertain_order |= parents > 1;
            // Rebinding appends arguments but cannot replace the original
            // receiver. Construction always supplies a fresh instance.
            if !construct && (first || parents == 0) {
                inputs.receiver(self.tokens[id as usize], binding.0, binding.1.receiver);
            }
            chain.push(binding);
        }
        (chain, uncertain_order)
    }

    /// The receivers and arguments of the bound functions `paths` finds at
    /// a call, or nothing when no bind supplies any of them.
    pub(super) fn bound_inputs(
        &self,
        (file, index): (usize, usize),
        paths: &BoundPaths,
    ) -> Option<BoundInputs> {
        let sources = paths.bound.get(&(file, index))?;
        let call = &self.files[file].calls[index];
        let callee = self.index[&(Self::var_file(file, call.callee), call.callee)];
        let mut lengths = BTreeSet::new();
        let mut bound = HashSet::new();
        let mut inputs = BoundInputs::default();
        let mut wrappers = BTreeMap::<Tok, Vec<usize>>::new();
        for &(id, source) in sources {
            if self.bound_results.contains_key(&source) {
                wrappers.entry(id).or_default().push(source);
            } else {
                lengths.insert(0);
                inputs.unbound.insert(self.tokens[id as usize]);
            }
        }
        for (id, sources) in wrappers {
            bound.insert(id);
            // Binds that fix no argument shift none, in whatever order they
            // ran, so one walk covers all of them.
            let (chain, _) = self.bind_chain(id, &sources, paths, call.construct, &mut inputs);
            if chain
                .iter()
                .all(|(_, binding)| binding.prefix.is_empty() && binding.spread_from.is_none())
            {
                lengths.insert(0);
                continue;
            }
            for source in sources {
                let (chain, uncertain_order) =
                    self.bind_chain(id, &[source], paths, call.construct, &mut inputs);
                let mut offset = 0;
                for (file, binding) in chain.into_iter().rev() {
                    offset =
                        inputs.append(offset, file, self, &binding.prefix, binding.spread_from);
                }
                // Rebinding just the receiver cannot shift arguments, even
                // if a wrapper feeds back into the method that created it.
                if uncertain_order && offset != 0 {
                    inputs.spread(0);
                }
                lengths.insert(offset);
            }
        }
        if bound.is_empty()
            || (inputs.positions.is_empty()
                && inputs.open_from.is_none()
                && inputs.receivers.is_empty())
        {
            return None;
        }
        // A direct alternative may pass its written arguments unchanged.
        for &id in &bound {
            if paths.direct.contains(&((file, index), id)) {
                lengths.insert(0);
                inputs.unbound.insert(self.tokens[id as usize]);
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
        Some(inputs)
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
        // Only a bind that changes the arguments of a call leaves parameter
        // links behind that a further solve has to replace.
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
                        // The solve gave each bound function its own
                        // receiver already.
                        if same_arguments {
                            return false;
                        }
                        !inputs.receivers.is_empty()
                            || !inputs.unbound.is_empty()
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
        let flow_names = self.flow_names;
        drop(projections);
        drop(self);
        let mut revised = HashSet::new();
        let mut result = loop {
            let mut solve = Self::new(files, substitutions, flow_names);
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
                            unbound: inputs.unbound.clone(),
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
                    let mut written = BoundInputs {
                        unbound: inputs.receivers.iter().map(|&(f, ..)| f).collect(),
                        ..BoundInputs::default()
                    };
                    written.unbound.extend(&inputs.unbound);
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
                for (description, bindings) in solve.descriptions.iter_mut().zip(&mut recovered) {
                    description.bound_inputs = std::mem::take(bindings);
                }
                break solve.finalize_descriptions(projections);
            }
        };
        for file in 0..result.len() {
            let sources = result[file]
                .bound_inputs
                .values()
                .flat_map(|args| args.positions.iter().flatten().copied())
                .filter(|&(origin, _)| origin != file && origin != usize::MAX)
                .collect::<Vec<_>>();
            for (origin, var) in sources {
                result[origin].capture_sources.insert(var);
            }
        }
        result
    }
}
