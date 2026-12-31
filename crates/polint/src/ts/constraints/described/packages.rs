//! Keep the names of values from outside alongside their unknown tokens.
//! Follow the solve's existing copy, argument, return and property links.
//! These names never close a value or turn a possible call into an exact one.
use super::*;
use crate::ts::constraints::platform::{
    App, Callback, Operation, embedded, object_of_method, object_of_type,
};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum Boundary {
    Module(Rc<str>),
    Namespace(Rc<str>),
    CommonJs(Rc<str>),
    Export(Rc<str>),
    Member(Rc<str>),
    /// The last field of these two: only the data flow knows the name.
    Client(Rc<str>, usize, bool),
    Method(Rc<str>, bool),
    /// An object of the program that has a library's object as this property.
    Holder(Rc<str>, Rc<str>),
    Global(Rc<str>),
}

/// The method a computed name calls, for the rows that list it.
const ANY_METHOD: &str = "[key]";

fn valid_part(name: &str) -> bool {
    !name.is_empty()
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '$'))
}

impl Boundary {
    pub(super) fn request(specifier: &str, module: bool) -> Option<Self> {
        let path = specifier.strip_prefix('@').unwrap_or(specifier);
        if path.starts_with('.')
            || !path.split('/').all(valid_part)
            || (specifier.starts_with('@') && !path.contains('/'))
        {
            return None;
        }
        Some(if module {
            Self::Module(specifier.into())
        } else {
            Self::Namespace(specifier.into())
        })
    }

    /// What a value is by the type written for it, or for its property.
    pub(super) fn typed(property: Option<&str>, ty: &str) -> Option<Self> {
        if let Some(property) = property {
            return Some(Self::Holder(property.into(), ty.into()));
        }
        Some(Self::Client(object_of_type(ty)?.into(), usize::MAX, true))
    }

    /// Whether the name comes from a type.
    fn is_typed(&self) -> bool {
        match self {
            Self::Holder(..) => true,
            Self::Client(name, ..) => {
                object_of_method(&format!("{name}.")).is_some_and(|row| !row.types.is_empty())
            }
            Self::Method(name, _) => {
                object_of_method(name).is_some_and(|row| !row.types.is_empty())
            }
            _ => false,
        }
    }

    fn member(&self, field: &str, app: &App, flow: bool) -> Option<Self> {
        let name = match (self, field) {
            (Self::Client(..), super::super::CALLEE_ELEMENTS) => ANY_METHOD,
            _ => field.strip_prefix("exact:").filter(|p| valid_part(p))?,
        };
        // Dots in quoted exports belong to a single segment. A literal
        // percent sign is outside valid_part, so this escape is injective.
        let escaped;
        let name = if name.contains('.') {
            escaped = name.replace('.', "%2E");
            &escaped
        } else {
            name
        };
        match self {
            Self::Holder(property, ty) if property.as_ref() == name => Self::typed(None, ty),
            // CommonJS module.exports can itself be callable, unlike an
            // ESM namespace. Its named properties are package exports too.
            Self::Module(pkg) if name == "exports" => {
                Some(Self::CommonJs(format!("{pkg}#default").into()))
            }
            Self::Namespace(pkg) => Some(Self::Export(format!("{pkg}#{name}").into())),
            // The callable module.exports and its own "default" property
            // can be distinct functions.
            Self::CommonJs(path) if name == "default" => {
                Some(Self::Export(format!("{path}.default").into()))
            }
            Self::CommonJs(path) => {
                let pkg = path.strip_suffix("#default")?;
                Some(Self::Export(format!("{pkg}#{name}").into()))
            }
            // Bound generic access by the number of member steps, not by
            // punctuation in the label. A CommonJS default property is an
            // export even though its label already contains a dot.
            Self::Export(path) => Some(Self::Member(format!("{path}.{name}").into())),
            Self::Client(base, instance, hidden) => {
                let full = format!("{base}.{name}");
                for factory in app.factories.iter().filter(|it| flow || !it.flow) {
                    let hidden = *hidden || factory.flow;
                    let Some(path) = full
                        .strip_prefix(&factory.result)
                        .and_then(|s| s.strip_prefix('.'))
                    else {
                        continue;
                    };
                    if factory.methods.iter().any(|m| m == path) {
                        return Some(Self::Method(full.into(), hidden));
                    }
                    if factory
                        .methods
                        .iter()
                        .any(|m| m.strip_prefix(path).is_some_and(|s| s.starts_with('.')))
                    {
                        return Some(Self::Client(full.into(), *instance, hidden));
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn label(&self) -> Option<(&str, ExternalOrigin)> {
        match self {
            Self::CommonJs(name) | Self::Export(name) | Self::Member(name) => {
                Some((name, ExternalOrigin::Import))
            }
            Self::Method(name, _) | Self::Global(name) => Some((name, ExternalOrigin::Model)),
            _ => None,
        }
    }

    /// Whether the call graph must not show the name, nor anything that comes from it.
    fn hidden(&self) -> bool {
        matches!(
            self,
            Self::Client(_, _, true) | Self::Method(_, true) | Self::Holder(..)
        )
    }
}

/// A wrapper can forward arguments to an already wrapped function. Keep
/// the binding site until the inner function's argument position is known.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Forwarder {
    Bound,
    Call,
    Apply,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Binding {
    kind: Forwarder,
    origin: (usize, usize),
    first: usize,
}

impl Call {
    pub(super) fn link_bound(
        &self,
        target: usize,
        first: usize,
        kind: Forwarder,
        links: &mut BTreeSet<(usize, usize, Binding)>,
    ) {
        links.insert((
            target,
            self.result,
            Binding {
                kind,
                origin: self.origin,
                first,
            },
        ));
    }
}

// Bound the selector even when wrappers flow back into their own inputs.
// An unsupported position cannot supply a callback or an identity result.
type ListPath = [Option<u8>; 2];
const VALUE: ListPath = [None, None];

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Prefix {
    Direct,
    Argument(usize, ListPath),
    Captured(usize, ListPath),
    Unknown,
}

impl Prefix {
    fn forward(self, kind: Forwarder) -> Self {
        let (position, path) = match self {
            Self::Direct => (0, VALUE),
            Self::Argument(position, path) => (position, path),
            Self::Captured(..) | Self::Unknown => return self,
        };
        match kind {
            Forwarder::Bound => Self::Argument(position, path),
            Forwarder::Call if position < 2 => Self::Argument(position + 1, path),
            Forwarder::Apply if path[1].is_none() => {
                Self::Argument(1, [Some(position as u8), path[0]])
            }
            _ => Self::Unknown,
        }
    }

    fn bind(
        self,
        solve: &Solve<'_>,
        file: usize,
        args: &[FlowVar],
        spread: Option<usize>,
        start: usize,
        mut emit: impl FnMut(Prefix),
    ) {
        let Self::Argument(position, path) = self else {
            emit(self);
            return;
        };
        let fixed = spread.unwrap_or(args.len());
        let at = start + position;
        let captured = |var| Self::Captured(solve.index[&(Solve::var_file(file, var), var)], path);
        if at < fixed {
            emit(captured(args[at]));
            return;
        }
        let remaining = position - fixed.saturating_sub(start);
        emit(Self::Argument(remaining, path));
        if spread.is_some() {
            // The spread can supply the selected argument or any
            // number of preceding positions, including none.
            for offset in 0..remaining {
                emit(Self::Argument(offset, path));
            }
            for &var in &args[fixed..] {
                emit(captured(var));
            }
        }
    }
}

/// The names a walk met, each with the variables it reached. A name reaches
/// many variables, so the walk hands on its number.
#[derive(Default)]
struct Names {
    numbers: HashMap<(Boundary, Prefix), usize>,
    list: Vec<(Boundary, Prefix)>,
    reached: Vec<TokenSet>,
}

impl Names {
    fn number(&mut self, value: &Boundary, prefix: Prefix) -> usize {
        let name = (value.clone(), prefix);
        if let Some(&number) = self.numbers.get(&name) {
            return number;
        }
        #[cfg(test)]
        work::count("names kept", 1);
        let number = self.list.len();
        self.numbers.insert(name.clone(), number);
        self.list.push(name);
        self.reached.push(TokenSet::default());
        number
    }
}

/// The label of the list a state hook gives: the state and the function that sets it.
const STATE: &str = "react#state";

/// What the hooks of a program with the code of packages give back, by the rows that say
/// so. The call graph needs the values there: a package keeps its objects in them.
#[derive(Default)]
struct HookValues {
    /// By the result of each call of a state hook: what the state begins with.
    states: HashMap<usize, Vec<usize>>,
    /// Reads of a state: the hook's result, and where the state goes.
    reads: Vec<(usize, usize)>,
    /// What a hook gives back as it is, and where that goes.
    results: Vec<(usize, usize)>,
}

impl HookValues {
    fn links(self) -> Vec<(usize, usize)> {
        let mut links = self.results;
        for (hook, dst) in self.reads {
            let states = self.states.get(&hook).into_iter().flatten();
            links.extend(states.map(|&src| (src, dst)));
        }
        links
    }
}

impl Solve<'_> {
    /// Adds what a call of a hook gives back of the function or value in `slot`.
    fn add_hook_value(
        &self,
        hooks: &mut HookValues,
        callback: &Callback,
        slot: usize,
        result: usize,
    ) {
        let Some(model) = &callback.value else {
            return;
        };
        let state = matches!(model.operation, Some(Operation::State));
        let gives = |value: &String| {
            let call = value.strip_prefix("$call");
            let call = call.and_then(|number| model.calls.get(number.parse::<usize>().ok()?));
            call.is_some_and(|call| call.param == callback.param)
        };
        if !state && !model.returns.iter().any(gives) {
            return;
        }
        let returned = self.sets[slot].iter().filter_map(|token| {
            let Token::Function(file, span) = self.tokens[token as usize] else {
                return None;
            };
            let key = (file as usize, FlowVar::Return(span));
            self.index.get(&key).copied()
        });
        let mut values: Vec<usize> = returned.collect();
        if state {
            // Without a function to begin with, a state begins with the value itself.
            if values.is_empty() {
                values.push(slot);
            }
            hooks.states.entry(result).or_default().extend(values);
        } else {
            let values = values.into_iter().map(|value| (value, result));
            hooks.results.extend(values);
        }
    }

    /// Keep a visited pair per name and place. Access paths are bounded by
    /// the namespace, export, and member steps or by a declared factory path.
    /// Returns whether a new link can carry names on another pass.
    pub(super) fn package_calls(&mut self, maps: &HashMap<Tok, Vec<usize>>) -> bool {
        let Some(app) = embedded().and_then(|p| p.app.as_ref()) else {
            return false;
        };
        let mut names = Names::default();
        let mut pending = self
            .boundary
            .iter()
            .map(|(node, value)| (*node, names.number(value, Prefix::Direct)))
            .collect::<Vec<_>>();
        if pending.is_empty() {
            return false;
        }
        let typed = self.boundary.iter().any(|(_, value)| value.is_typed());
        let unnamed = typed.then(|| self.unnamed(app));
        // Another object or function there can be what is called.
        let other = |node: usize, value: &Boundary| {
            unnamed.as_ref().is_some_and(|it| it[node]) && value.is_typed()
        };
        let universe = self.sets.len();
        let mut links = Vec::new();
        let follows_packages = !self.reads.links.is_empty();
        let mut hooks = HookValues::default();
        let mut writes = HashMap::<(Boundary, usize), Vec<usize>>::new();
        let mut reads = Vec::new();
        let mut scheduled = HashMap::<usize, Vec<(usize, usize)>>::new();
        while let Some((node, name)) = pending.pop() {
            if node == self.sink
                || node == self.export
                || !names.reached[name].insert(node as Tok, universe)
            {
                continue;
            }
            let (value, prefix) = names.list[name].clone();
            for &dst in &self.successors[node] {
                if let Some(&(file, binding)) = self.bound_results.get(&dst) {
                    prefix.forward(Forwarder::Bound).bind(
                        self,
                        file,
                        &binding.prefix,
                        binding.spread_from,
                        0,
                        |next| pending.push((dst, names.number(&value, next))),
                    );
                } else if !names.reached[name].contains(dst as Tok) {
                    pending.push((dst, name));
                }
            }
            if let Some(results) = self.bound_links.get(&node) {
                for &(dst, binding) in results {
                    let (file, index) = binding.origin;
                    let call = &self.files[file].calls[index];
                    prefix.forward(binding.kind).bind(
                        self,
                        file,
                        &call.arguments,
                        call.spread_from,
                        binding.first,
                        |next| pending.push((dst, names.number(&value, next))),
                    );
                }
            }
            // The unknown token cannot distinguish packages. Match writes
            // by the imported path or the producing factory call instead.
            // Keep the outside value too, since the write may not execute.
            for store in &self.stores_by_base[node] {
                if !self.internal[store.field] && store.field != self.proto {
                    writes
                        .entry((value.clone(), store.field))
                        .or_default()
                        .push(store.src);
                }
            }
            for load in &self.loads_by_base[node] {
                let FlowRow::Load { field, .. } = &self.files[load.file].rows[load.row] else {
                    continue;
                };
                if other(node, &value) {
                    continue;
                }
                if let Boundary::Client(name, own, _) = &value
                    && follows_packages
                    && name.as_ref() == STATE
                    && field.as_ref() == "exact:0"
                {
                    hooks.reads.push((*own, load.dst));
                }
                if let Some(member) = value.member(field, app, self.reads.names) {
                    if !member.hidden() {
                        reads.push(((value.clone(), load.field), load.dst));
                    }
                    pending.push((load.dst, names.number(&member, Prefix::Direct)));
                }
            }
            for call in &self.calls_by_callee[node] {
                let Some((label, origin)) = value.label().filter(|_| !other(node, &value)) else {
                    continue;
                };
                let (file, index) = call.origin;
                let flow = &self.files[file].calls[index];
                let hidden = value.hidden();
                if hidden {
                    // A call that is given the function, as `then(set)`, is no call of
                    // it, and the arguments of a bound one stand at other positions.
                    if flow.model.is_some() || prefix != Prefix::Direct {
                        continue;
                    }
                    let library = self.descriptions[file].library.entry(index).or_default();
                    library.insert((label.to_owned(), None));
                }
                // Imported handlers at an event prop or an asynchronous
                // platform call keep their label and scheduling role.
                if flow
                    .model
                    .as_deref()
                    .is_some_and(|model| model == app.jsx_event || model.starts_with("callback:"))
                {
                    scheduled.entry(node).or_default().push(call.origin);
                    continue;
                }
                if let Some(model) = flow.model.as_deref()
                    && model != app.jsx_component
                {
                    // A synchronous invocation has its own argument list.
                    // The ordinary bound path already carries its package label.
                    if model != app.jsx_factory && model != "member:bind" {
                        self.descriptions[file]
                            .external
                            .entry(index)
                            .or_default()
                            .entry((label.to_owned(), ExternalOrigin::Invocation))
                            .or_default();
                    }
                    continue;
                }
                if !hidden {
                    let description = &mut self.descriptions[file];
                    let paths = description
                        .external
                        .entry(index)
                        .or_default()
                        .entry((label.to_owned(), origin))
                        .or_default();
                    let bound = prefix != Prefix::Direct;
                    paths.bound |= bound;
                    paths.direct |= !bound;
                }
                for factory in app
                    .factories
                    .iter()
                    .filter(|it| self.reads.names || !it.flow)
                {
                    if factory.names.iter().any(|name| name == label) {
                        let result = factory.result.as_str().into();
                        let client = if factory.methods.is_empty() {
                            Boundary::Method(result, factory.flow)
                        } else {
                            // Nothing asks which object a hidden name is of, but for the
                            // hooks.
                            let own = if factory.flow && !follows_packages {
                                usize::MAX
                            } else {
                                call.result
                            };
                            Boundary::Client(result, own, factory.flow)
                        };
                        pending.push((call.result, names.number(&client, Prefix::Direct)));
                    }
                }
                for callback in &app.callbacks {
                    if !callback.names.iter().any(|n| n == label)
                        || (callback.flow && !self.reads.names)
                    {
                        continue;
                    }
                    let (inputs, path) = match &prefix {
                        Prefix::Direct => (call.candidates(callback.param), VALUE),
                        // A wrapper is only followed to the first argument.
                        _ if callback.param > 0 => continue,
                        Prefix::Argument(position, path) => (call.candidates(*position), *path),
                        Prefix::Captured(arg, path) => (std::slice::from_ref(arg), *path),
                        Prefix::Unknown => continue,
                    };
                    let mut captures = BTreeSet::new();
                    let mut slots = std::borrow::Cow::Borrowed(inputs);
                    for index in path.into_iter().flatten() {
                        let field = ["exact:0", "exact:1", "exact:2"][usize::from(index)];
                        // Only the final load supplies the identity result.
                        captures.clear();
                        slots = self
                            .list_arguments(&slots, field, &mut captures, maps)
                            .into();
                    }
                    let candidates = slots.as_ref();
                    for &arg in candidates {
                        for slot in self.callback_slots(arg, callback) {
                            if follows_packages {
                                self.add_hook_value(&mut hooks, callback, slot, call.result);
                            }
                            if callback.flow {
                                let run = self.sets[slot].iter();
                                let run = run.map(|token| self.tokens[token as usize]);
                                let run = run.filter(|it| matches!(it, Token::Function(..)));
                                let run = run.map(|it| (label.to_owned(), Some(it)));
                                let library = &mut self.descriptions[file].library;
                                library.entry(index).or_default().extend(run);
                                continue;
                            }
                            scheduled.entry(slot).or_default().push(call.origin);
                            if !self.bound_links.is_empty() {
                                self.callback_uses.entry(slot).or_default().insert((
                                    file,
                                    index,
                                    label.to_owned(),
                                ));
                            }
                            for token in self.sets[slot].iter() {
                                if let function @ Token::Function(..) = self.tokens[token as usize]
                                {
                                    self.descriptions[file]
                                        .callbacks
                                        .entry(index)
                                        .or_default()
                                        .insert((label.to_owned(), function));
                                }
                            }
                        }
                    }
                    if callback.identity {
                        // Project the same input links as the name solver.
                        // Copying a function token would erase spread evidence.
                        if matches!(prefix, Prefix::Direct | Prefix::Argument(0, [None, None])) {
                            self.descriptions[file].identities.insert(index);
                        } else {
                            for &arg in candidates {
                                if let Some((origin, var)) = self.vars[arg]
                                    && origin != usize::MAX
                                {
                                    if origin != file {
                                        self.descriptions[origin].capture_sources.insert(var);
                                    }
                                    captures.insert(Capture::Variable(origin, var));
                                }
                            }
                            self.descriptions[file]
                                .captured_identities
                                .entry(index)
                                .or_default()
                                .extend(captures);
                        }
                        links.extend(candidates.iter().map(|&arg| (arg, call.result)));
                    }
                }
            }
        }
        // The import and the framework call can arrive in either order.
        // Join them after propagation so callbacks imported from packages
        // get the same scheduling tier as callbacks defined in the app.
        if !scheduled.is_empty() {
            for (reached, (value, _)) in names.reached.iter().zip(&names.list) {
                let Some((label, _)) = value.label().filter(|_| !value.hidden()) else {
                    continue;
                };
                for sites in reached
                    .iter()
                    .filter_map(|slot| scheduled.get(&(slot as usize)))
                {
                    for &(file, index) in sites {
                        // Only suppress the package runtime after resolving
                        // imports. Local implementations still receive the
                        // tag, props and children through ordinary flow.
                        if self.files[file].calls[index].model.as_deref() == Some(&app.jsx_factory)
                            && app.jsx_runtime.iter().any(|name| name == label)
                        {
                            continue;
                        }
                        self.descriptions[file]
                            .external
                            .entry(index)
                            .or_default()
                            .entry((label.to_owned(), ExternalOrigin::Callback))
                            .or_default();
                    }
                }
            }
        }
        let before = self.edges.len();
        for (key, dst) in reads {
            if let Some(sources) = writes.get(&key) {
                links.extend(sources.iter().map(|&src| (src, dst)));
            }
        }
        for (src, dst) in links {
            self.edge(src, dst);
        }
        for (src, dst) in hooks.links() {
            // The graph gets the value by the same way.
            if let (Some((from, source)), Some((file, value))) = (self.vars[src], self.vars[dst])
                && file != usize::MAX
            {
                let sources = &mut self.descriptions[file].element_sources;
                sources.insert((value, Capture::Variable(from, source)));
                if from != file && from != usize::MAX {
                    self.descriptions[from].capture_sources.insert(source);
                }
            }
            self.edge(src, dst);
        }
        self.edges.len() != before
    }

    /// The nodes that get what a load reads. The rows join what a computed name calls
    /// with an unknown value, whatever object it is read from.
    fn read_by<'b>(&'b self, load: &'b Load) -> &'b [usize] {
        if load.field == self.callee_elements {
            &self.successors[load.dst]
        } else {
            std::slice::from_ref(&load.dst)
        }
    }

    /// The nodes that can hold an unknown value which no written type names. Another
    /// object can be there than the types of the values beside it say.
    fn unnamed(&self, app: &App) -> Vec<bool> {
        let unknown = |node: usize| self.sets[node].contains(UNKNOWN);
        let results = |node: usize| {
            let results = self.calls_by_callee[node].iter().map(|call| call.result);
            self.successors[node].iter().copied().chain(results)
        };
        let mut given = vec![false; self.sets.len()];
        let mut joined = HashSet::<usize>::new();
        for node in 0..self.sets.len() {
            let loads = &self.loads_by_base[node];
            let computed = loads.iter().filter(|it| it.field == self.callee_elements);
            joined.extend(computed.flat_map(|load| self.read_by(load)));
            if unknown(node) {
                let read = loads.iter().flat_map(|load| self.read_by(load)).copied();
                results(node).chain(read).for_each(|dst| given[dst] = true);
            }
        }
        // Code outside the program calls a function with any value.
        let called = self.outside_inputs.iter().copied().filter(|node| {
            let var = self.vars[*node].map(|(_, var)| var);
            matches!(
                var,
                Some(FlowVar::Param(..) | FlowVar::Rest(_) | FlowVar::This(_))
            )
        });
        let first = (0..self.sets.len()).filter(|node| !given[*node]);
        let mut work: Vec<usize> = first.chain(called).collect();
        let mut typed = HashMap::<usize, Vec<&Boundary>>::new();
        for (node, value) in self.boundary.iter().filter(|(_, value)| value.is_typed()) {
            typed.entry(*node).or_default().push(value);
        }
        let mut seen = vec![false; self.sets.len()];
        // Every read of an unknown value also reads the instances outside code can make
        // of the program's classes. What is read from is followed itself.
        self.outside_fields
            .values()
            .for_each(|node| seen[*node] = true);
        while let Some(node) = work.pop() {
            if !unknown(node) || std::mem::replace(&mut seen[node], true) {
                continue;
            }
            // The type says what its own properties are, and nothing of the others.
            let types = typed.get(&node).map(Vec::as_slice).unwrap_or_default();
            let named = |load: &&Load| {
                let row = &self.files[load.file].rows[load.row];
                let FlowRow::Load { field, .. } = row else {
                    return false;
                };
                types.iter().any(|ty| ty.member(field, app, true).is_some())
            };
            let loads = self.loads_by_base[node].iter();
            let others = loads.filter(|load| !named(load));
            work.extend(others.flat_map(|load| self.read_by(load)));
            if types.is_empty() {
                work.extend(results(node).filter(|dst| !joined.contains(dst)));
            }
        }
        typed.keys().for_each(|node| seen[*node] = false);
        seen
    }

    /// Apply reads a positional argument from a list. A list without
    /// known positions can still contribute its possible elements.
    fn list_arguments(
        &self,
        lists: &[usize],
        key: &'static str,
        captures: &mut BTreeSet<Capture>,
        maps: &HashMap<Tok, Vec<usize>>,
    ) -> Vec<usize> {
        let position = self.fields.get(key).copied();
        let getter = self
            .fields
            .get(format!("{}{key}", super::super::GETTER_PREFIX).as_str());
        let mut pending: Vec<_> = lists.iter().map(|&node| (node, false, true)).collect();
        let mut visited = HashSet::new();
        let mut sources = Vec::new();
        let mut descriptors = Vec::new();
        while let Some((node, reordered, inherited)) = pending.pop() {
            for token in self.sets[node].iter() {
                if token <= PRIM || !visited.insert((token, reordered, inherited)) {
                    continue;
                }
                // A getter supplies its return value, not the function
                // object stored in the accessor slot.
                let keyed_getter = self.accessors.get(&self.keyed);
                let mut has_getter = false;
                for field in [getter, keyed_getter].into_iter().flatten() {
                    if let Some(&slot) = self.slots.get(&(token, *field)) {
                        has_getter = true;
                        sources.extend(self.getter_results(slot));
                    }
                }
                // A getter on an array-like object does not move its other
                // numeric fields. A rewritten array can still be reordered.
                let array = self.is_array(token);
                // Generic array methods can move the numeric properties
                // of an ordinary array-like object as well.
                let reordered_here = self.reordered_indices(token);
                // Shrinking a list allows an append to reuse an index.
                // Unlike a reorder, that does not copy inherited indices.
                let resized = self
                    .array_resizes
                    .iter()
                    .any(|&node| self.sets[node].contains(token));
                let moved = reordered
                    || resized
                    || (self.inserted.contains(&token) && !self.has_array_elements(token))
                    || reordered_here
                    || (array && self.rewritten_objects[token as usize]);
                if moved {
                    self.indexed_getter_results(token, false, &mut sources);
                    if let Some(inputs) = maps.get(&token) {
                        for (owner, slot) in
                            self.descriptor_values(inputs.clone(), None, &mut sources)
                        {
                            captures
                                .insert(Capture::Field(self.tokens[owner as usize], "exact:value"));
                            sources.push(slot);
                        }
                    }
                } else {
                    descriptors.extend(maps.get(&token).into_iter().flatten());
                }
                let indexed = position.and_then(|field| self.slots.get(&(token, field)));
                if let Some(&slot) = indexed {
                    captures.insert(Capture::Field(self.tokens[token as usize], key));
                    sources.push(slot);
                }
                let (elements, key) = if self.collections.contains(&token) {
                    (self.numeric_elements, super::super::NUMERIC_ELEMENTS)
                } else {
                    (self.elements, "$elements")
                };
                if (moved || (indexed.is_none() && (array || !has_getter)))
                    && let Some(&slot) = self.slots.get(&(token, elements))
                {
                    captures.insert(Capture::Field(self.tokens[token as usize], key));
                    sources.push(slot);
                }
                // Computed stores are absent from the projected field
                // graph. Capture their original variables instead.
                sources.extend(self.keyed_sources.get(&token).into_iter().flatten());
                // Reordering reads other indices through the receiver's
                // prototype even if the requested position is an own field.
                // Reordering on a copy source can materialize inherited
                // indices as own properties before they are copied.
                if (inherited || reordered_here)
                    && (moved || position.is_none_or(|field| self.may_inherit(token, field)))
                    && let Some(&next) = self.slots.get(&(token, self.proto))
                {
                    pending.push((next, moved, true));
                }
                // A copy can overwrite an own index, but cannot supply
                // properties inherited by the source.
                for link in [self.copied, self.snapshot] {
                    if let Some(&next) = self.slots.get(&(token, link)) {
                        pending.push((next, moved, false));
                    }
                }
            }
        }
        if !descriptors.is_empty() {
            for (token, slot) in self.descriptor_values(
                descriptors,
                Some(position.unwrap_or(self.keyed)),
                &mut sources,
            ) {
                captures.insert(Capture::Field(self.tokens[token as usize], "exact:value"));
                sources.push(slot);
            }
        }
        sources
    }

    fn callback_slots(
        &self,
        arg: usize,
        callback: &super::super::platform::Callback,
    ) -> BTreeSet<usize> {
        let mut roots = BTreeSet::from([arg]);
        if let Some(descend) = &callback.descend {
            // Route trees can be cyclic through aliases or a flow-insensitive
            // join. Follow each array once, regardless of nesting depth.
            let mut work = vec![arg];
            while let Some(node) = work.pop() {
                for child in self.follow(node, descend) {
                    if roots.insert(child) {
                        work.push(child);
                    }
                }
            }
        }
        roots
            .into_iter()
            .flat_map(|root| {
                callback
                    .paths
                    .iter()
                    .flat_map(move |path| self.follow(root, path))
            })
            .collect()
    }

    fn follow(&self, arg: usize, path: &str) -> BTreeSet<usize> {
        let mut nodes = BTreeSet::from([arg]);
        for part in path.split('.').filter(|p| !p.is_empty()) {
            let field = if part == "$elements" {
                self.elements
            } else if let Some(&field) = self.fields.get(format!("exact:{part}").as_str()) {
                field
            } else {
                return BTreeSet::new();
            };
            nodes = nodes
                .into_iter()
                .flat_map(|node| self.sets[node].iter())
                .filter_map(|tok| self.slots.get(&(tok, field)).copied())
                .collect();
        }
        nodes
    }
}
