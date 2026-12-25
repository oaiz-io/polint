//! Which calls a bound function reaches, and through which binds.
//!
//! Past a bind, every function takes the same links. Each bind is followed
//! once for all functions it holds, so the work does not multiply the
//! functions by the binds and the size of the program.

use super::*;

#[cfg(test)]
thread_local! {
    /// The links followed on this thread, for tests of how the work grows.
    pub(crate) static LINKS_FOLLOWED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How each function that was bound reaches the calls it runs at.
#[derive(Default)]
pub(super) struct BoundPaths {
    /// By call: the functions a bind supplies, each with its last wrapper.
    pub(super) bound: BTreeMap<(usize, usize), BTreeSet<(Tok, usize)>>,
    /// The calls such a function also reaches without passing a bind.
    pub(super) direct: HashSet<((usize, usize), Tok)>,
    pub(super) previous: Previous,
    pub(super) unbound_slots: UnboundSlots,
    /// Modeled uses of a bound function as a callback.
    pub(super) callbacks: Vec<(usize, usize, String, Tok)>,
}

/// The binds a function passed before it reached a wrapper. Each function can
/// reach the same wrapper by more than one path.
#[derive(Default)]
pub(super) struct Previous {
    /// By wrapper: the wrappers whose result is bound again there.
    wrappers: HashMap<usize, BTreeSet<usize>>,
    /// The wrappers each function reaches.
    reached: HashSet<(Tok, usize)>,
    /// The wrappers each function reaches without passing another bind.
    first: HashSet<(Tok, usize)>,
}

impl Previous {
    /// The wrappers `function` passed right before `wrapper`.
    pub(super) fn wrappers(&self, function: Tok, wrapper: usize) -> impl Iterator<Item = usize> {
        self.wrappers
            .get(&wrapper)
            .into_iter()
            .flatten()
            .copied()
            .filter(move |&before| self.reached.contains(&(function, before)))
    }

    /// Whether `function` reaches `wrapper` without passing another bind.
    pub(super) fn is_first(&self, function: Tok, wrapper: usize) -> bool {
        self.first.contains(&(function, wrapper))
    }
}

/// The slots each bound function is in without passing a bind.
#[derive(Default)]
pub(super) struct UnboundSlots {
    /// The group of each function and its bit there.
    bits: HashMap<Tok, (usize, u64)>,
    slots: HashMap<(usize, usize), u64>,
}

impl UnboundSlots {
    pub(super) fn contains(&self, slot: usize, function: Tok) -> bool {
        self.bits.get(&function).is_some_and(|&(group, bit)| {
            self.slots
                .get(&(slot, group))
                .is_some_and(|bits| bits & bit != 0)
        })
    }
}

/// What up to 64 starts reach, one bit each.
struct Flood {
    marks: Vec<u64>,
    fresh: Vec<u64>,
    visited: Vec<usize>,
    /// The binds each start reaches. No path continues past one.
    binds: BTreeMap<usize, u64>,
}

impl Flood {
    const WIDTH: usize = u64::BITS as usize;

    fn new(nodes: usize) -> Self {
        Self {
            marks: vec![0; nodes],
            fresh: vec![0; nodes],
            visited: Vec::new(),
            binds: BTreeMap::new(),
        }
    }

    fn mark(&mut self, node: usize, bits: u64, pending: &mut VecDeque<usize>) {
        let new = bits & !self.marks[node];
        if new == 0 {
            return;
        }
        if self.marks[node] == 0 {
            self.visited.push(node);
        }
        self.marks[node] |= new;
        if self.fresh[node] == 0 {
            pending.push_back(node);
        }
        self.fresh[node] |= new;
    }

    fn run(&mut self, solve: &Solve<'_>, starts: impl Iterator<Item = usize>) {
        for node in self.visited.drain(..) {
            self.marks[node] = 0;
        }
        self.binds.clear();
        let mut pending = VecDeque::new();
        for (at, start) in starts.enumerate() {
            if start != solve.sink && start != solve.export {
                self.mark(start, 1 << at, &mut pending);
            }
        }
        while let Some(node) = pending.pop_front() {
            let bits = std::mem::take(&mut self.fresh[node]);
            #[cfg(test)]
            LINKS_FOLLOWED.set(LINKS_FOLLOWED.get() + solve.successors[node].len());
            for &dst in &solve.successors[node] {
                if solve.bind_result[dst] {
                    *self.binds.entry(dst).or_default() |= bits;
                } else if dst != solve.sink && dst != solve.export {
                    self.mark(dst, bits, &mut pending);
                }
            }
        }
    }
}

/// The starts whose bit is set in `bits`.
fn starts<T: Copy>(group: &[T], bits: u64) -> impl Iterator<Item = T> {
    group
        .iter()
        .enumerate()
        .filter(move |(at, _)| bits & (1 << at) != 0)
        .map(|(_, &start)| start)
}

/// What the result of one bind reaches before the next bind.
#[derive(Default)]
struct Wrapper {
    calls: Vec<(usize, usize)>,
    callbacks: Vec<(usize, usize, String)>,
    next: BTreeSet<usize>,
}

impl Solve<'_> {
    /// Follow the propagated links from each bind result and from the
    /// original function separately. A wrapper is a cut point on direct
    /// paths. Visit only functions that were actually bound.
    pub(super) fn bound_paths(&self) -> BoundPaths {
        let mut paths = BoundPaths::default();
        let mut functions = BTreeMap::<Tok, usize>::new();
        // By function: the wrappers it enters from outside any wrapper.
        let mut entered = BTreeMap::<Tok, BTreeSet<usize>>::new();
        for &source in self.bound_results.keys().chain(self.bound_links.keys()) {
            for id in self.sets[source].iter() {
                let Token::Function(file, span) = self.tokens[id as usize] else {
                    continue;
                };
                let entered = entered.entry(id).or_default();
                if self.bind_result[source] {
                    entered.insert(source);
                }
                entered.extend(self.linked_wrappers(source));
                if let Some(&start) = self.index.get(&(file as usize, FlowVar::Function(span)))
                    && !self.bind_result[start]
                {
                    functions.insert(id, start);
                }
            }
        }
        if entered.is_empty() {
            return paths;
        }
        let mut flood = Flood::new(self.sets.len());
        let functions: Vec<(Tok, usize)> = functions.into_iter().collect();
        for (group, functions) in functions.chunks(Flood::WIDTH).enumerate() {
            flood.run(self, functions.iter().map(|&(_, start)| start));
            for (at, &(id, _)) in functions.iter().enumerate() {
                paths.unbound_slots.bits.insert(id, (group, 1 << at));
            }
            for &node in &flood.visited {
                let bits = flood.marks[node];
                if self.vars[node].is_none() {
                    paths.unbound_slots.slots.insert((node, group), bits);
                }
                for call in &self.calls_by_callee[node] {
                    let functions = starts(functions, bits);
                    paths
                        .direct
                        .extend(functions.map(|(id, _)| (call.origin, id)));
                }
                for wrapper in self.linked_wrappers(node) {
                    for (id, _) in starts(functions, bits) {
                        entered.entry(id).or_default().insert(wrapper);
                    }
                }
            }
            for (&wrapper, &bits) in &flood.binds {
                for (id, _) in starts(functions, bits) {
                    paths.previous.first.insert((id, wrapper));
                    entered.entry(id).or_default().insert(wrapper);
                }
            }
        }
        let wrappers = self.wrappers(&entered, &mut flood, &mut paths.previous);
        for (id, entered) in entered {
            let mut pending: Vec<usize> = entered.into_iter().collect();
            while let Some(node) = pending.pop() {
                if !paths.previous.reached.insert((id, node)) {
                    continue;
                }
                let wrapper = &wrappers[&node];
                for &origin in &wrapper.calls {
                    paths.bound.entry(origin).or_default().insert((id, node));
                }
                paths.callbacks.extend(
                    wrapper
                        .callbacks
                        .iter()
                        .map(|(file, index, label)| (*file, *index, label.clone(), id)),
                );
                pending.extend(&wrapper.next);
            }
        }
        paths
    }

    /// The wrappers a bound forwarder makes of what `node` holds.
    fn linked_wrappers(&self, node: usize) -> impl Iterator<Item = usize> {
        let links = self.bound_links.get(&node).into_iter().flatten();
        links.map(|&(wrapper, _)| wrapper)
    }

    /// Follows each wrapper that a function enters, or that such a wrapper
    /// leads to, up to the next one.
    fn wrappers(
        &self,
        entered: &BTreeMap<Tok, BTreeSet<usize>>,
        flood: &mut Flood,
        previous: &mut Previous,
    ) -> HashMap<usize, Wrapper> {
        let mut pending: Vec<usize> = entered.values().flatten().copied().collect();
        pending.sort_unstable();
        pending.dedup();
        let mut found: HashMap<usize, Wrapper> = pending
            .iter()
            .map(|&node| (node, Wrapper::default()))
            .collect();
        while !pending.is_empty() {
            let group = pending.split_off(pending.len().saturating_sub(Flood::WIDTH));
            flood.run(self, group.iter().copied());
            let mut next = Vec::new();
            for &node in &flood.visited {
                let bits = flood.marks[node];
                let calls = &self.calls_by_callee[node];
                // A forwarded function can be the callback itself. Its
                // wrapper may carry no ordinary function token at all.
                let callbacks = self.callback_uses.get(&node);
                if !calls.is_empty() || callbacks.is_some() {
                    for start in starts(&group, bits) {
                        let wrapper = found.entry(start).or_default();
                        wrapper.calls.extend(calls.iter().map(|call| call.origin));
                        wrapper
                            .callbacks
                            .extend(callbacks.into_iter().flatten().cloned());
                    }
                }
                next.extend(self.linked_wrappers(node).map(|wrapper| (wrapper, bits)));
            }
            for (&wrapper, &bits) in &flood.binds {
                // Start a new prefix at the wrapper, preserving the
                // previous bind as an earlier part of the same call.
                previous
                    .wrappers
                    .entry(wrapper)
                    .or_default()
                    .extend(starts(&group, bits));
                next.push((wrapper, bits));
            }
            for (wrapper, bits) in next {
                for start in starts(&group, bits) {
                    found.entry(start).or_default().next.insert(wrapper);
                }
                found.entry(wrapper).or_insert_with(|| {
                    pending.push(wrapper);
                    Wrapper::default()
                });
            }
        }
        found
    }
}
