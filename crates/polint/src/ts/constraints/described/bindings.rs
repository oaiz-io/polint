//! A hook or a property can return a bound function without returning
//! its syntactic binding. Follow those arguments to the eventual caller.

use super::*;

impl Solve<'_> {
    pub(super) fn collect_bound_inputs(
        &mut self,
        (file, index): (usize, usize),
        sources: BTreeSet<(Tok, usize)>,
    ) {
        let call = &self.files[file].calls[index];
        let mut prefixes = BTreeSet::new();
        let mut captured_callback = false;
        let mut bound = HashSet::new();
        for (id, source) in sources {
            let Some(arguments) = self.bound_results.get(&source) else {
                prefixes.insert(Vec::new());
                continue;
            };
            bound.insert(id);
            for args in arguments {
                let mut prefix = Vec::new();
                for &arg in args.iter().flatten() {
                    captured_callback |= self.sets[arg]
                        .iter()
                        .any(|id| matches!(self.tokens[id as usize], Token::Function(..)));
                    if let Some(input) = self.vars[arg] {
                        prefix.push(input);
                    }
                }
                prefixes.insert(prefix);
            }
        }
        if !captured_callback {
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
            prefixes.insert(Vec::new());
        }
        let mut inputs = BoundInputs::default();
        for prefix in prefixes {
            if let Some(spread) = call.spread_from {
                let start = prefix.len() + spread;
                inputs.spread_from = Some(inputs.spread_from.map_or(start, |old| old.min(start)));
            }
            let written = call
                .arguments
                .iter()
                .map(|&var| (Self::var_file(file, var), var));
            for (position, input) in prefix.into_iter().chain(written).enumerate() {
                if position == inputs.positions.len() {
                    inputs.positions.push(BTreeSet::new());
                }
                inputs.positions[position].insert(input);
            }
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
