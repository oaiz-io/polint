//! A hook or a property can return a bound function without returning
//! its syntactic binding. Follow those arguments to the eventual caller.

use super::*;

/// A direct path has no previous bind. Each function can reach the same
/// wrapper by more than one path.
pub(super) type Previous = HashMap<(Tok, usize), BTreeSet<Option<usize>>>;

impl BoundInputs {
    fn spread(&mut self, start: usize) {
        self.spread_from = Some(self.spread_from.map_or(start, |old| old.min(start)));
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
    pub(super) fn collect_bound_inputs(
        &mut self,
        (file, index): (usize, usize),
        sources: BTreeSet<(Tok, usize)>,
        previous: &Previous,
    ) {
        let call = &self.files[file].calls[index];
        let mut lengths = BTreeSet::new();
        let mut bound = HashSet::new();
        let mut inputs = BoundInputs::default();
        for (id, source) in sources {
            if !self.bound_results.contains_key(&source) {
                lengths.insert(0);
                continue;
            }
            bound.insert(id);
            // Walk back to the earliest bind. If the chain branches
            // or cycles, keep every value but leave positions open.
            let mut chain = Vec::new();
            let mut pending = vec![source];
            let mut visited = HashSet::new();
            while let Some(node) = pending.pop() {
                if !visited.insert(node) {
                    inputs.spread(0);
                    continue;
                }
                let Some(&binding) = self.bound_results.get(&node) else {
                    inputs.spread(0);
                    continue;
                };
                chain.push(binding);
                if let Some(parents) = previous.get(&(id, node)) {
                    if parents.len() > 1 {
                        inputs.spread(0);
                    }
                    pending.extend(parents.iter().flatten());
                }
            }
            let mut offset = 0;
            for (file, binding) in chain.into_iter().rev() {
                inputs.add(offset, file, &binding.prefix, binding.spread_from);
                offset += binding.prefix.len();
            }
            lengths.insert(offset);
        }
        if inputs.positions.is_empty() {
            return;
        }
        // A direct alternative may pass its written arguments unchanged.
        let callee = self.index[&(Self::var_file(file, call.callee), call.callee)];
        if self.sets[callee].iter().any(|id| {
            matches!(self.tokens[id as usize], Token::Function(..)) && !bound.contains(&id)
        }) || self.descriptions[file].bound_targets[&index]
            .values()
            .any(|paths| paths.direct)
        {
            lengths.insert(0);
        }
        for offset in lengths {
            inputs.add(offset, file, &call.arguments, call.spread_from);
        }
        self.descriptions[file].bound_inputs.insert(index, inputs);
    }

    /// The invocation can be discovered only after the wrapper and its
    /// target have propagated. Replace the provisional parameter links
    /// before projecting the graph. Keeping them would pass a written
    /// argument to a parameter already filled by bind.
    pub(super) fn resolve(
        self,
        has_node: impl Fn(usize, FlowSpan) -> bool,
        request_target: impl Fn(usize, u32) -> Option<usize>,
    ) -> Vec<Described> {
        let (files, substitutions) = (self.files, self.substitutions);
        let mut descriptions = self.finish();
        if descriptions.iter().all(|d| d.bound_inputs.is_empty()) {
            return descriptions;
        }
        let mut solve = Self::new(files, substitutions);
        solve.seed(has_node, request_target);
        for (file, description) in descriptions.iter().enumerate() {
            for (&index, inputs) in &description.bound_inputs {
                let callee = files[file].calls[index].callee;
                let node = solve.index[&(Self::var_file(file, callee), callee)];
                let mut arguments = Vec::new();
                for sources in &inputs.positions {
                    let mut nodes = sources.iter().map(|source| solve.index[source]);
                    let first = nodes.next().expect("each argument has a source");
                    if nodes.len() == 0 {
                        arguments.push(first);
                    } else {
                        let sources = nodes.collect::<Vec<_>>();
                        let joint = solve.node(None);
                        solve.edge(first, joint);
                        for src in sources {
                            solve.edge(src, joint);
                        }
                        arguments.push(joint);
                    }
                }
                if let Some(call) = solve.calls_by_callee[node]
                    .iter_mut()
                    .find(|call| call.origin == (file, index))
                {
                    call.arguments = arguments;
                    call.spread_from = inputs.spread_from;
                }
            }
        }
        solve.run();
        let mut result = solve.finish();
        for (file, previous) in descriptions.iter_mut().enumerate() {
            for sources in previous
                .bound_inputs
                .values()
                .flat_map(|args| &args.positions)
            {
                for &(origin, var) in sources {
                    if origin != file && origin != usize::MAX {
                        result[origin].capture_sources.insert(var);
                    }
                }
            }
            result[file].bound_inputs = std::mem::take(&mut previous.bound_inputs);
        }
        result
    }
}
