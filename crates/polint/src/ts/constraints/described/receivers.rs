//! Which receiver each function of a call runs on.
//!
//! `x.m()` with several objects in `x` can reach several methods, but each
//! object runs only the method its own lookup finds. Passing all of `x` to
//! every method would make each of them call the others' members.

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

    /// The functions among `targets` that reading `field` of `receiver` finds.
    fn methods_of(
        &mut self,
        receiver: Tok,
        field: usize,
        targets: &BTreeMap<Tok, (usize, FlowSpan, usize)>,
    ) -> BTreeSet<Tok> {
        let found = self.walk(receiver, field, 0, &mut HashSet::new());
        let own = found
            .holders
            .iter()
            .filter_map(|&holder| self.slots.get(&(holder, field)));
        let keyed = self
            .keyed_sources
            .get(&receiver)
            .filter(|_| self.rewritten_objects[receiver as usize]);
        own.chain(keyed.into_iter().flatten())
            .flat_map(|&slot| self.sets[slot].iter())
            .filter(|function| targets.contains_key(function))
            .collect()
    }

    /// Passes each receiver of a member call to the methods its lookup finds.
    /// Once the solve has `settled`, a function no lookup explains gets every
    /// receiver.
    pub(super) fn route_receivers(&mut self, settled: bool) {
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
            let mut unexplained: BTreeSet<Tok> = targets.keys().copied().collect();
            let getter = !self.getters_read(origin.0, row, var).is_empty();
            if !getter {
                if open {
                    for &(.., this) in targets.values() {
                        self.add_unknown(this);
                    }
                }
                for &object in &receivers {
                    let methods = if receivers.len() == 1 && !open {
                        std::mem::take(&mut unexplained)
                    } else {
                        self.methods_of(object, field, &targets)
                    };
                    for method in methods {
                        unexplained.remove(&method);
                        self.add(targets[&method].2, object);
                    }
                }
            }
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
            for &object in &receivers {
                for method in self.methods_of(object, field, &targets) {
                    found.entry(method).or_default().insert(object);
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
        let member = self
            .member_call_at
            .get(&call.origin)
            .filter(|&&at| !self.member_calls[at].merged)
            .copied();
        for function in self.called_functions((file, index)) {
            let token = self.tokens[function as usize];
            if !self.descriptions[file].bound_inputs[&index].takes_written_receiver(token) {
                continue;
            }
            let Token::Function(target, span) = self.tokens[call.runs(function) as usize] else {
                continue;
            };
            let (Some(at), Some(receiver)) = (member, call.receiver) else {
                let open = self.var(0, FlowVar::Open);
                self.record_receiver(target as usize, span, call.receiver.unwrap_or(open));
                continue;
            };
            let targets = std::mem::take(&mut self.member_calls[at].targets);
            let field = self.member_calls[at].read.1;
            let mut found = Vec::new();
            for object in self.concrete(receiver) {
                if self.methods_of(object, field, &targets).contains(&function) {
                    found.push(self.tokens[object as usize]);
                }
            }
            self.member_calls[at].targets = targets;
            if self.sets[receiver].contains(UNKNOWN) {
                found.push(Token::Unknown);
            }
            self.descriptions[target as usize]
                .receiver_token_reads
                .extend(found.into_iter().map(|object| (span, object)));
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
