//! Keep the names of values from outside alongside their unknown tokens.
//! Follow the solve's existing copy, argument, return and property links.
//! These names never close a value or turn a possible call into an exact one.
use super::*;
use crate::ts::constraints::platform::{App, embedded};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum Boundary {
    Module(Rc<str>),
    Namespace(Rc<str>),
    Export(Rc<str>),
    Client(Rc<str>),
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
        match self {
            // CommonJS module.exports can itself be callable, unlike an
            // ESM namespace. Its named properties are package exports too.
            Self::Module(pkg) if name == "exports" => {
                Some(Self::Export(format!("{pkg}#default").into()))
            }
            Self::Namespace(pkg) => Some(Self::Export(format!("{pkg}#{name}").into())),
            Self::Export(path) => {
                let (pkg, export) = path.split_once('#')?;
                if export == "default" {
                    Some(Self::Export(format!("{pkg}#{name}").into()))
                } else if !export.contains('.') {
                    Some(Self::Export(format!("{path}.{name}").into()))
                } else {
                    None
                }
            }
            Self::Client(base) => {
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
                        return Some(Self::Client(full.into()));
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn label(&self) -> Option<(&str, bool)> {
        match self {
            Self::Export(name) => Some((name, true)),
            Self::Method(name) | Self::Global(name) => Some((name, false)),
            _ => None,
        }
    }
}

impl Solve<'_> {
    /// Keep a visited pair per name and place. Access paths are bounded by
    /// the namespace, export, and member steps or by a declared factory path.
    pub(super) fn package_calls(&mut self) {
        let Some(app) = embedded().and_then(|p| p.app.as_ref()) else {
            return;
        };
        let mut pending = self.boundary.clone();
        if pending.is_empty() {
            return;
        }
        let mut seen = HashSet::new();
        let mut identities = Vec::new();
        while let Some((node, value)) = pending.pop() {
            if node == self.sink || node == self.export || !seen.insert((node, value.clone())) {
                continue;
            }
            for &dst in &self.successors[node] {
                pending.push((dst, value.clone()));
            }
            for load in &self.loads_by_base[node] {
                let FlowRow::Load { field, .. } = &self.files[load.file].rows[load.row] else {
                    continue;
                };
                if let Some(member) = value.member(field, app) {
                    pending.push((load.dst, member));
                }
            }
            for call in &self.calls_by_callee[node] {
                let Some((label, import)) = value.label() else {
                    continue;
                };
                let (file, index) = call.origin;
                let flow = &self.files[file].calls[index];
                // A platform callback is not the package export written at
                // the call. JSX, in contrast, calls the tag itself.
                if flow
                    .model
                    .as_deref()
                    .is_some_and(|m| m != app.jsx_component)
                {
                    continue;
                }
                let description = &mut self.descriptions[file];
                description
                    .external
                    .entry(index)
                    .or_default()
                    .insert((label.to_owned(), import));
                for factory in &app.factories {
                    if factory.name == label {
                        pending.push((
                            call.result,
                            Boundary::Client(factory.result.as_str().into()),
                        ));
                    }
                }
                let Some(&arg) = call
                    .arguments
                    .first()
                    .filter(|_| call.spread_from != Some(0))
                else {
                    continue;
                };
                for callback in &app.callbacks {
                    if !callback.names.iter().any(|n| n == label) {
                        continue;
                    }
                    for token in self.callback_targets(arg, callback) {
                        self.descriptions[file]
                            .callbacks
                            .entry(index)
                            .or_default()
                            .insert((label.to_owned(), token));
                    }
                    if callback.identity {
                        // Retain the open return as well as the supplied function.
                        if self.descriptions[file].identities.insert(index) {
                            identities.push((arg, call.result));
                        }
                    }
                }
            }
        }
        for (src, dst) in identities {
            self.edge(src, dst);
        }
    }

    fn callback_targets(
        &self,
        arg: usize,
        callback: &super::super::platform::Callback,
    ) -> BTreeSet<Token> {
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
            .flat_map(|node| self.sets[node].iter())
            .filter_map(|tok| match self.tokens[tok as usize] {
                function @ Token::Function(..) => Some(function),
                _ => None,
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
