//! Keep the names of values from outside alongside their unknown tokens.
//! Follow the solve's existing copy, argument, return and property links.
//! These names never close a value or turn a possible call into an exact one.
use super::*;
use crate::ts::constraints::platform::{App, embedded};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum Boundary {
    Module(Rc<str>),
    Namespace(Rc<str>),
    CommonJs(Rc<str>),
    Export(Rc<str>),
    Member(Rc<str>),
    Client(Rc<str>, usize),
    Method(Rc<str>),
    Global(Rc<str>),
}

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

    fn member(&self, field: &str, app: &App) -> Option<Self> {
        let name = field.strip_prefix("exact:").filter(|p| valid_part(p))?;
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
            Self::Client(base, instance) => {
                let full = format!("{base}.{name}");
                for factory in &app.factories {
                    let Some(path) = full
                        .strip_prefix(&factory.result)
                        .and_then(|s| s.strip_prefix('.'))
                    else {
                        continue;
                    };
                    if factory.methods.iter().any(|m| m == path) {
                        return Some(Self::Method(full.into()));
                    }
                    if factory
                        .methods
                        .iter()
                        .any(|m| m.strip_prefix(path).is_some_and(|s| s.starts_with('.')))
                    {
                        return Some(Self::Client(full.into(), *instance));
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
            Self::Method(name) | Self::Global(name) => Some((name, ExternalOrigin::Model)),
            _ => None,
        }
    }
}

/// How to obtain the first package argument. A call or apply wrapper
/// consumes its receiver before the first argument or argument list.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Prefix {
    Direct,
    Bound,
    Call,
    Apply,
    List,
    Captured(usize),
    CapturedList(usize),
}

impl Prefix {
    fn capture(self, arg: usize) -> Self {
        match self {
            Self::Direct | Self::Bound => Self::Captured(arg),
            Self::Call => Self::Bound,
            Self::Apply => Self::List,
            Self::List => Self::CapturedList(arg),
            Self::Captured(_) | Self::CapturedList(_) => self,
        }
    }

    fn bind(self, args: [Option<usize>; 2]) -> Self {
        args.into_iter().flatten().fold(self, Self::capture)
    }
}

impl Call {
    pub(super) fn link_bound(
        &self,
        target: usize,
        first: usize,
        prefix: Prefix,
        links: &mut BTreeSet<(usize, usize, Prefix)>,
    ) {
        let fixed = self.spread_from.unwrap_or(self.arguments.len());
        if fixed <= first {
            links.insert((target, self.result, prefix));
        }
        let (position, prefix) = match prefix {
            Prefix::Call | Prefix::Apply => {
                let Some(&receiver) = self.candidates(first).first() else {
                    return;
                };
                let after_receiver = prefix.capture(receiver);
                if fixed <= first + 1 {
                    links.insert((target, self.result, after_receiver));
                }
                (first + 1, after_receiver)
            }
            _ => (first, prefix),
        };
        for &arg in self.candidates(position) {
            links.insert((target, self.result, prefix.capture(arg)));
        }
    }
}

impl Solve<'_> {
    /// Keep a visited pair per name and place. Access paths are bounded by
    /// the namespace, export, and member steps or by a declared factory path.
    /// Returns whether a new link can carry names on another pass.
    pub(super) fn package_calls(&mut self) -> bool {
        let Some(app) = embedded().and_then(|p| p.app.as_ref()) else {
            return false;
        };
        let mut pending = self
            .boundary
            .iter()
            .map(|(node, value)| (*node, value.clone(), Prefix::Direct))
            .collect::<Vec<_>>();
        if pending.is_empty() {
            return false;
        }
        let mut seen = HashSet::new();
        let mut links = Vec::new();
        let mut writes = HashMap::<(Boundary, usize), Vec<usize>>::new();
        let mut reads = Vec::new();
        let mut scheduled = HashMap::<usize, Vec<(usize, usize)>>::new();
        while let Some((node, value, prefix)) = pending.pop() {
            if node == self.sink
                || node == self.export
                || !seen.insert((node, value.clone(), prefix))
            {
                continue;
            }
            for &dst in &self.successors[node] {
                if let Some(arguments) = self.bound_results.get(&dst) {
                    let bound = if prefix == Prefix::Direct {
                        Prefix::Bound
                    } else {
                        prefix
                    };
                    for &args in arguments {
                        pending.push((dst, value.clone(), bound.bind(args)));
                    }
                } else {
                    pending.push((dst, value.clone(), prefix));
                }
            }
            if let Some(results) = self.bound_links.get(&node) {
                for &(dst, forwarded) in results {
                    // A target already bound to its callback ignores any
                    // later receiver and prefix supplied by a forwarder.
                    let next = match prefix {
                        Prefix::Captured(_) | Prefix::CapturedList(_) => prefix,
                        _ => forwarded,
                    };
                    pending.push((dst, value.clone(), next));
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
                if let Some(member) = value.member(field, app) {
                    reads.push(((value.clone(), load.field), load.dst));
                    pending.push((load.dst, member, Prefix::Direct));
                }
            }
            for call in &self.calls_by_callee[node] {
                let Some((label, origin)) = value.label() else {
                    continue;
                };
                let (file, index) = call.origin;
                let flow = &self.files[file].calls[index];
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
                for factory in &app.factories {
                    if factory.name == label {
                        pending.push((
                            call.result,
                            Boundary::Client(factory.result.as_str().into(), call.result),
                            Prefix::Direct,
                        ));
                    }
                }
                for callback in &app.callbacks {
                    if !callback.names.iter().any(|n| n == label) {
                        continue;
                    }
                    let slots;
                    let mut captures = BTreeSet::new();
                    let candidates = match &prefix {
                        Prefix::Direct | Prefix::Bound => call.candidates(0),
                        Prefix::Captured(arg) => std::slice::from_ref(arg),
                        Prefix::Call => call.candidates(1),
                        Prefix::List | Prefix::Apply | Prefix::CapturedList(_) => {
                            let lists = match &prefix {
                                Prefix::CapturedList(list) => std::slice::from_ref(list),
                                _ => call.candidates(usize::from(prefix == Prefix::Apply)),
                            };
                            slots = self.first_list_arguments(lists, &mut captures);
                            &slots
                        }
                    };
                    for &arg in candidates {
                        for slot in self.callback_slots(arg, callback) {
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
                        if matches!(prefix, Prefix::Direct | Prefix::Bound) {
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
            for (slot, value, _) in seen {
                if let Some(sites) = scheduled.get(&slot)
                    && let Some((label, _)) = value.label()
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
        self.edges.len() != before
    }

    /// Apply reads its first argument from index zero. A list without
    /// known positions can still contribute its possible elements.
    fn first_list_arguments(
        &self,
        lists: &[usize],
        captures: &mut BTreeSet<Capture>,
    ) -> Vec<usize> {
        let first = self.fields.get("exact:0");
        lists
            .iter()
            .flat_map(|&list| self.sets[list].iter())
            .filter_map(|token| {
                let (slot, field) = first
                    .filter(|_| !self.rewritten_objects[token as usize])
                    .and_then(|&field| self.slots.get(&(token, field)))
                    .map(|slot| (slot, "exact:0"))
                    .or_else(|| {
                        self.slots
                            .get(&(token, self.elements))
                            .map(|slot| (slot, "$elements"))
                    })?;
                captures.insert(Capture::Field(self.tokens[token as usize], field));
                Some(*slot)
            })
            .collect()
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
