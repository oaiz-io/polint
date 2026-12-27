//! Which receiver each function of a call runs on.
//!
//! `x.m()` with several objects in `x` can reach several methods, but each
//! object runs only the method its own lookup finds. Passing all of `x` to
//! every method would make each of them call the others' members.

use super::answers::Answers;
use super::*;

/// A direct member call and the functions that reached it.
pub(super) struct MemberCall {
    origin: (usize, usize),
    /// The load of the callee: its row, its field and the variable read.
    read: (usize, usize, FlowVar),
    receiver: usize,
    /// By function at the call: the signature that runs and its `this`.
    targets: BTreeMap<Tok, (usize, FlowSpan, usize)>,
    /// Whether the lookups do not explain the functions, so that every
    /// receiver reaches each of them.
    merged: bool,
    /// The sizes of both sets and the lookup pass when last routed.
    routed: Option<(usize, usize, u32)>,
}

/// The functions a member read finds, for all receivers it finds them on.
struct Lookup {
    receivers: Vec<Tok>,
    /// In order.
    methods: Vec<Tok>,
}

impl Solve<'_> {
    /// Passes the receiver written at a call to `this` of a function that
    /// reaches the call unbound.
    pub(super) fn written_receiver(&mut self, call: &Call, function: Tok) {
        let Token::Function(file, span) = self.tokens[call.runs(function) as usize] else {
            return;
        };
        let this = self.var(file as usize, FlowVar::This(span));
        let Some(receiver) = call.receiver else {
            self.add_unknown(this);
            return;
        };
        let Some(read) = call.member_call else {
            self.edge(receiver, this);
            return;
        };
        let at = *self
            .member_call_at
            .entry(call.origin)
            .or_insert(self.member_calls.len());
        if at == self.member_calls.len() {
            self.member_calls.push(MemberCall {
                origin: call.origin,
                read,
                receiver,
                targets: BTreeMap::new(),
                merged: false,
                routed: None,
            });
        }
        let member = &mut self.member_calls[at];
        member.targets.insert(function, (file as usize, span, this));
        if member.merged {
            self.edge(receiver, this);
        }
    }

    /// The functions among `targets` that reading `field` of each of
    /// `receivers` finds. Many receivers inherit from the same objects, so
    /// those that do are answered together.
    fn methods_of(
        &mut self,
        receivers: &[Tok],
        field: usize,
        targets: &BTreeMap<Tok, (usize, FlowSpan, usize)>,
    ) -> Vec<Lookup> {
        #[cfg(test)]
        work::count("receivers of calls", receivers.len());
        let found: Vec<_> = receivers
            .iter()
            .map(|&receiver| self.walk(receiver, field, 0, &mut HashSet::new()))
            .collect();
        let mut lookups = Vec::<Lookup>::new();
        let mut by_methods = HashMap::<Vec<Tok>, usize>::new();
        let mut by_holders = HashMap::<&[Tok], usize>::new();
        // Most receivers share the very list, which is cheaper to compare.
        let mut by_list = HashMap::<*const Vec<Tok>, usize>::new();
        for (&receiver, found) in receivers.iter().zip(&found) {
            #[cfg(test)]
            if work::afresh() {
                by_list.clear();
            }
            let keyed = self
                .keyed_sources
                .get(&receiver)
                .filter(|_| self.rewritten_objects[receiver as usize]);
            if keyed.is_none()
                && let Some(&at) = by_list.get(&Rc::as_ptr(&found.holders))
            {
                lookups[at].receivers.push(receiver);
                continue;
            }
            if keyed.is_none()
                && let Some(&at) = by_holders.get(found.holders.as_slice())
            {
                by_list.insert(Rc::as_ptr(&found.holders), at);
                lookups[at].receivers.push(receiver);
                continue;
            }
            let own = found
                .holders
                .iter()
                .filter_map(|&holder| self.slots.get(&(holder, field)));
            let held: Vec<&TokenSet> = own
                .chain(keyed.into_iter().flatten())
                .map(|&slot| &self.sets[slot])
                .collect();
            let methods = if held.iter().map(|set| set.len()).sum::<usize>() < targets.len() {
                let mut methods: Vec<Tok> = held
                    .iter()
                    .flat_map(|set| set.iter())
                    .filter(|token| targets.contains_key(token))
                    .collect();
                methods.sort_unstable();
                methods.dedup();
                methods
            } else {
                let found = |token: &Tok| held.iter().any(|set| set.contains(*token));
                targets.keys().copied().filter(found).collect()
            };
            let at = *by_methods.entry(methods).or_insert_with_key(|methods| {
                lookups.push(Lookup {
                    receivers: Vec::new(),
                    methods: methods.clone(),
                });
                lookups.len() - 1
            });
            lookups[at].receivers.push(receiver);
            if keyed.is_none() {
                by_holders.insert(&found.holders, at);
                by_list.insert(Rc::as_ptr(&found.holders), at);
            }
        }
        lookups
    }

    /// Passes each receiver of a member call to the methods its lookup finds.
    /// Once the solve has `settled`, a function no lookup explains gets every
    /// receiver.
    pub(super) fn route_receivers(&mut self, settled: bool) {
        // Calls on the same receivers, for one field and with the same
        // functions, have one answer until any set grows.
        let mut answered = Answers::<_, BTreeSet<Tok>>::new();
        let mut growth = self.growth;
        for at in 0..self.member_calls.len() {
            let MemberCall {
                origin,
                read: (row, field, var),
                receiver,
                merged,
                routed,
                ..
            } = self.member_calls[at];
            let size = (
                self.sets[receiver].len(),
                self.member_calls[at].targets.len(),
                self.pass,
            );
            if merged || (!settled && routed == Some(size)) {
                continue;
            }
            let targets = std::mem::take(&mut self.member_calls[at].targets);
            let open = self.sets[receiver].contains(UNKNOWN);
            let receivers = self.concrete(receiver);
            let getter = !self.getters_read(origin.0, row, var).is_empty();
            let unexplained = if getter {
                targets.keys().copied().collect()
            } else {
                if std::mem::replace(&mut growth, self.growth) != self.growth {
                    answered.forget();
                }
                let functions: Vec<_> = targets.iter().map(|(&f, &(.., this))| (f, this)).collect();
                let question = (receivers.clone(), open, field, functions);
                if let Some(answer) = answered.get(&question) {
                    BTreeSet::clone(answer)
                } else {
                    let answer = self.route_call(&receivers, open, field, &targets);
                    if self.growth == growth {
                        let size = receivers.len() + targets.len() + answer.len();
                        answered.keep(question, answer.clone(), size, self.edges.len());
                    }
                    answer
                }
            };
            let merged =
                getter || (settled && !open && !receivers.is_empty() && !unexplained.is_empty());
            if merged {
                for function in &unexplained {
                    self.edge(receiver, targets[function].2);
                }
            }
            let member = &mut self.member_calls[at];
            member.targets = targets;
            member.merged = merged;
            member.routed = Some(size);
        }
    }

    /// Passes each of `receivers` to the methods its lookup finds. Returns the
    /// functions no lookup explains.
    fn route_call(
        &mut self,
        receivers: &[Tok],
        open: bool,
        field: usize,
        targets: &BTreeMap<Tok, (usize, FlowSpan, usize)>,
    ) -> BTreeSet<Tok> {
        let mut unexplained: BTreeSet<Tok> = targets.keys().copied().collect();
        if open {
            for &(.., this) in targets.values() {
                self.add_unknown(this);
            }
        }
        let lookups = if receivers.len() == 1 && !open {
            vec![Lookup {
                receivers: receivers.to_vec(),
                methods: std::mem::take(&mut unexplained).into_iter().collect(),
            }]
        } else {
            self.methods_of(receivers, field, targets)
        };
        for Lookup { receivers, methods } in lookups {
            for method in methods {
                unexplained.remove(&method);
                self.add_slice(targets[&method].2, &receivers);
            }
        }
        unexplained
    }

    /// Records the receivers of each method where the call as written would
    /// pass it a receiver that never runs it.
    pub(super) fn describe_receivers(&mut self) {
        for file in 0..self.descriptions.len() {
            let bound = self.descriptions[file].bound_inputs.iter();
            let bound: Vec<usize> = bound
                .filter(|(_, inputs)| !inputs.receivers.is_empty())
                .map(|(&index, _)| index)
                .collect();
            for index in bound {
                self.describe_unbound((file, index));
            }
        }
        for at in 0..self.member_calls.len() {
            let MemberCall {
                origin: (file, index),
                read: (_, field, _),
                receiver,
                merged,
                ..
            } = self.member_calls[at];
            let bound = self.descriptions[file]
                .bound_inputs
                .get(&index)
                .is_some_and(|inputs| !inputs.receivers.is_empty());
            let open = self.sets[receiver].contains(UNKNOWN);
            let receivers = self.concrete(receiver);
            if merged || bound || receivers.len() + usize::from(open) < 2 {
                continue;
            }
            let targets = std::mem::take(&mut self.member_calls[at].targets);
            let mut found: BTreeMap<Tok, BTreeSet<Tok>> = targets
                .keys()
                .map(|&function| (function, BTreeSet::new()))
                .collect();
            for Lookup { receivers, methods } in self.methods_of(&receivers, field, &targets) {
                for method in methods {
                    found.entry(method).or_default().extend(&receivers);
                }
            }
            if !found
                .values()
                .any(|objects| !objects.is_empty() && objects.len() < receivers.len())
            {
                continue;
            }
            self.descriptions[file].paired_member_calls.insert(index);
            for (function, mut objects) in found {
                let (file, span, _) = targets[&function];
                let reads = &mut self.descriptions[file].receiver_token_reads;
                if open {
                    reads.insert((span, Token::Unknown));
                } else if objects.is_empty() {
                    objects.extend(&receivers);
                }
                reads.extend(
                    objects
                        .iter()
                        .map(|&object| (span, self.tokens[object as usize])),
                );
            }
        }
    }

    /// Records the written receiver of each function that reaches a call
    /// beside functions bound to receivers of their own.
    fn describe_unbound(&mut self, (file, index): (usize, usize)) {
        let call = self.call_at((file, index)).clone();
        let inputs = &self.descriptions[file].bound_inputs[&index];
        let unbound: Vec<Tok> = self
            .called_functions((file, index))
            .into_iter()
            .filter(|&function| inputs.takes_written_receiver(self.tokens[function as usize]))
            .collect();
        let member = self
            .member_call_at
            .get(&call.origin)
            .filter(|&&at| !self.member_calls[at].merged)
            .copied();
        let (Some(at), Some(receiver)) = (member, call.receiver) else {
            let receiver = call.receiver.unwrap_or_else(|| self.var(0, FlowVar::Open));
            for function in unbound {
                if let Token::Function(target, span) = self.tokens[call.runs(function) as usize] {
                    self.record_receiver(target as usize, span, receiver);
                }
            }
            return;
        };
        let targets = std::mem::take(&mut self.member_calls[at].targets);
        let field = self.member_calls[at].read.1;
        let lookups = self.methods_of(&self.concrete(receiver), field, &targets);
        self.member_calls[at].targets = targets;
        let open = self.sets[receiver].contains(UNKNOWN);
        for function in unbound {
            let Token::Function(target, span) = self.tokens[call.runs(function) as usize] else {
                continue;
            };
            let found = lookups
                .iter()
                .filter(|lookup| lookup.methods.binary_search(&function).is_ok())
                .flat_map(|lookup| &lookup.receivers)
                .map(|&object| self.tokens[object as usize])
                .chain(open.then_some(Token::Unknown));
            self.descriptions[target as usize]
                .receiver_token_reads
                .extend(found.map(|object| (span, object)));
        }
    }

    /// The functions the solve found at a call.
    pub(super) fn called_functions(&self, (file, index): (usize, usize)) -> Vec<Tok> {
        let callee = self.files[file].calls[index].callee;
        let node = self.index[&(Self::var_file(file, callee), callee)];
        self.sets[node]
            .iter()
            .filter(|&token| matches!(self.tokens[token as usize], Token::Function(..)))
            .collect()
    }

    fn concrete(&self, node: usize) -> Vec<Tok> {
        self.sets[node]
            .iter()
            .filter(|&token| token > PRIM)
            .collect()
    }
}
