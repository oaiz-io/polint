//! Copies of closure-making functions, one per call site that runs them.
//!
//! The rows describe a function once, so every call of it shares one body:
//! its parameters hold every caller's arguments, and a closure it makes reads
//! them all. A function that makes closures over its own bindings (a
//! *factory*, see [`TsValueFlows::factories`]) is instead copied for each
//! call site the solve finds it called from. The copy is the function's rows
//! with every binding, temporary, nested function, parameter and object of
//! its body renamed, and the call site binds its arguments to the copy. A
//! closure the copy makes is a function value of its own, which remembers
//! the call that made it: its captured bindings hold what that call gave.
//!
//! A copy is no new function of the program. A call that reaches a copied
//! function reaches the function the copy was made of, so the call graph
//! names that function. The function itself keeps its body: it still answers
//! every call the copies do not, such as one from code outside the package.
//!
//! Copies are keyed by call site alone, so a site inside a copied function
//! runs one copy for every copy of its own function. Copies are made for the
//! outermost factories only, for those called from two sites or more, and
//! only while the rows they add stay within half the rows of the factory's
//! own package. The caller decides which sites may run copies: a package's
//! graph knows its own calls alone, so only those do. The budget is the
//! package's too, so a package copies the same factories whether it is solved
//! alone or with the rest of the program.

use std::collections::{BTreeMap, BTreeSet};

use super::{
    BoundValue, FlowCall, FlowObject, FlowRow, FlowSpan, FlowVar, FunctionExtent, Intrinsic,
    TsValueFlows,
};

/// One call site's copy of one function: when the call reaches the function
/// of `file` at `function`, it runs the copy at `copy` instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Substitution {
    pub(crate) file: u32,
    pub(crate) function: FlowSpan,
    pub(crate) copy: FlowSpan,
}

/// The copies the calls of one file run, by call site.
pub(crate) type Substitutions = BTreeMap<FlowSpan, Vec<Substitution>>;

/// Whether `span` names a copy, or an object or function inside one, rather
/// than a range of the source. A copy's span ends before it starts.
pub(crate) fn is_copy(span: FlowSpan) -> bool {
    span.0 > span.1
}

/// The span that names the `n`th copied span of a file.
fn copy_span(n: u32) -> FlowSpan {
    (u32::MAX - n, 0)
}

/// Calls `visit` with every variable `row` reads or writes.
pub(crate) fn row_vars(row: &FlowRow, mut visit: impl FnMut(FlowVar)) {
    match row {
        FlowRow::Copy { dst, src } => {
            visit(*dst);
            visit(*src);
        }
        FlowRow::Alloc { dst, .. } => visit(*dst),
        FlowRow::Load { dst, base, .. } => {
            visit(*dst);
            visit(*base);
        }
        FlowRow::Store { base, src, .. } => {
            visit(*base);
            visit(*src);
        }
    }
}

/// Calls `visit` with every variable `call` reads or writes.
pub(crate) fn call_vars(call: &FlowCall, mut visit: impl FnMut(FlowVar)) {
    visit(call.callee);
    if let Some(receiver) = call.receiver {
        visit(receiver);
    }
    for argument in &call.arguments {
        visit(*argument);
    }
    visit(call.result);
}

/// A call site found to reach a factory: the file and site of the call, the
/// file and span of the factory, and the function tokens passed at each
/// argument position (including receiver at index `0` when present, positional
/// arguments shifted by `1`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Reaching {
    pub(crate) file: usize,
    pub(crate) site: FlowSpan,
    pub(crate) factory_file: usize,
    pub(crate) factory: FlowSpan,
    pub(crate) callable_args: Vec<(usize, u32, FlowSpan)>,
}

/// The program with its copies: for each file, the flows with the copies made
/// in it (`None` where none are), and the copies its calls run.
pub(crate) struct Copied {
    pub(crate) flows: Vec<Option<TsValueFlows>>,
    pub(crate) substitutions: Vec<Substitutions>,
}

impl Copied {
    /// No copies, for a program of `files` files.
    pub(crate) fn none(files: usize) -> Self {
        Self {
            flows: vec![None; files],
            substitutions: vec![Substitutions::new(); files],
        }
    }

    /// Whether any copy was made.
    pub(crate) fn any(&self) -> bool {
        self.flows.iter().any(Option::is_some)
    }
}

/// Copies each factory once for every call site `reaching` finds it called
/// from, when there are at least two sites passing at least two distinct
/// callable-argument sets. A factory is copied for all its sites or for none:
/// taken from the one called from the most sites, those whose copies would add
/// more than half the rows of the factory's package are left out. `packages`
/// names the package of each file.
pub(crate) fn copy_factories<P: Ord>(
    files: &[&TsValueFlows],
    reaching: &[Reaching],
    packages: &[P],
) -> Copied {
    let mut copied = Copied::none(files.len());
    let mut sites = BTreeMap::<
        (usize, FlowSpan),
        BTreeMap<(usize, FlowSpan), BTreeSet<(usize, u32, FlowSpan)>>,
    >::new();
    for reach in reaching {
        sites
            .entry((reach.factory_file, reach.factory))
            .or_default()
            .entry((reach.file, reach.site))
            .or_default()
            .extend(reach.callable_args.iter().copied());
    }
    // A factory called from one site alone, or whose call sites never pass
    // distinct callable arguments, gains no call-target separation from copies.
    let mut factories = sites
        .into_iter()
        .filter(|(_, site_args)| {
            if site_args.len() <= 1 {
                return false;
            }
            let distinct: BTreeSet<&BTreeSet<(usize, u32, FlowSpan)>> =
                site_args.values().collect();
            distinct.len() >= 2
        })
        .filter_map(|((file, span), site_args)| {
            let extent = files[file]
                .factories
                .iter()
                .find(|extent| extent.span == span)?;
            let sites: BTreeSet<(usize, FlowSpan)> = site_args.into_keys().collect();
            Some((
                extent.rows.len().saturating_mul(sites.len()),
                file,
                extent,
                sites,
            ))
        })
        .collect::<Vec<_>>();
    // The factories called from the most sites first: they merge the most
    // callers' values.
    factories.sort_by_key(|&(cost, file, extent, ref sites)| {
        (std::cmp::Reverse(sites.len()), cost, file, extent.span)
    });
    // Copies add at most half their package's rows: each copy is solved as
    // much as the rows it copies.
    let mut budgets = BTreeMap::<&P, usize>::new();
    for (flows, package) in files.iter().zip(packages) {
        *budgets.entry(package).or_default() += flows.rows.len();
    }
    for budget in budgets.values_mut() {
        *budget /= 2;
    }
    let mut next_span = vec![0u32; files.len()];
    for (cost, file, extent, sites) in factories {
        let Some(budget) = budgets.get_mut(&packages[file]) else {
            continue;
        };
        if cost > *budget {
            continue;
        }
        *budget -= cost;
        let span = extent.span;
        let flows = copied.flows[file].get_or_insert_with(|| files[file].clone());
        for (site_file, site) in sites {
            let copy = copy_function(flows, extent, &mut next_span[file]);
            copied.substitutions[site_file]
                .entry(site)
                .or_default()
                .push(Substitution {
                    file: file as u32,
                    function: span,
                    copy,
                });
        }
    }
    copied
}

/// Appends a copy of the function of `extent` to `flows` and returns the span
/// that names it.
fn copy_function(
    flows: &mut TsValueFlows,
    extent: &FunctionExtent,
    next_span: &mut u32,
) -> FlowSpan {
    // The objects a copy allocates for itself: the arrays that hold its
    // arguments, and what a function hands back as its result. Any other
    // object the body allocates is shared with the function and its other
    // copies, as one allocation site.
    let rows = &flows.rows[extent.rows.clone()];
    let holders = rows
        .iter()
        .filter_map(|row| match row {
            FlowRow::Store {
                base,
                src: FlowVar::Param(..) | FlowVar::Rest(..),
                ..
            } => Some(*base),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    let own = rows
        .iter()
        .filter_map(|row| match row {
            FlowRow::Alloc {
                dst,
                object: FlowObject::Site(span),
            } if holders.contains(dst) || matches!(dst, FlowVar::Return(_)) => Some(*span),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    let mut temps = flows.temps;
    let mut renaming = Renaming {
        extent,
        own,
        spans: BTreeMap::new(),
        vars: BTreeMap::new(),
        next_span,
        next_temp: &mut temps,
    };
    let rows = flows.rows[extent.rows.clone()]
        .iter()
        .map(|row| renaming.row(row))
        .collect::<Vec<_>>();
    let calls = flows.calls[extent.calls.clone()]
        .iter()
        .map(|call| FlowCall {
            site: call.site,
            callee: renaming.var(call.callee),
            receiver: call.receiver.map(|var| renaming.var(var)),
            arguments: call
                .arguments
                .iter()
                .map(|&var| renaming.var(var))
                .collect(),
            spread_from: call.spread_from,
            result: renaming.var(call.result),
            constructs: call.constructs,
            construct: call.construct,
            model: call.model.clone(),
        })
        .collect::<Vec<_>>();
    let functions = flows.functions[extent.functions.clone()]
        .iter()
        .map(|function| super::LoweredFunction {
            span: renaming.span(function.span),
            ..*function
        })
        .collect::<Vec<_>>();
    let rests = flows.rests[extent.rests.clone()]
        .iter()
        .map(|&span| renaming.span(span))
        .collect::<Vec<_>>();
    let required = flows.required[extent.required.clone()]
        .iter()
        .map(|(var, methods)| (renaming.var(*var), methods.clone()))
        .collect::<Vec<_>>();
    let rewritten = flows.rewritten[extent.rewritten.clone()]
        .iter()
        .map(|&(var, kind)| (renaming.var(var), kind))
        .collect::<Vec<_>>();
    let spread_positions = flows
        .spread_positions
        .range(FlowVar::Temp(extent.temps.start)..FlowVar::Temp(extent.temps.end))
        .map(|(&key, (width, vars))| {
            (
                renaming.var(key),
                (*width, vars.iter().map(|&v| renaming.var(v)).collect()),
            )
        })
        .collect::<Vec<_>>();
    let bound_values = flows
        .bound_values
        .range(FlowVar::Temp(extent.temps.start)..FlowVar::Temp(extent.temps.end))
        .map(|(&result, binding)| {
            (
                renaming.var(result),
                BoundValue {
                    target: renaming.var(binding.target),
                    receiver: renaming.var(binding.receiver),
                    prefix: binding
                        .prefix
                        .iter()
                        .map(|&arg| renaming.var(arg))
                        .collect(),
                    spread_from: binding.spread_from,
                },
            )
        })
        .collect::<Vec<_>>();
    let intrinsic_roots = flows.intrinsic_roots[extent.intrinsic_roots.clone()]
        .iter()
        .map(|&(var, kind)| {
            let kind = match kind {
                Intrinsic::ComputedArray { base, arrays_only } => Intrinsic::ComputedArray {
                    base: renaming.var(base),
                    arrays_only,
                },
                Intrinsic::IndexedSource(list) => Intrinsic::IndexedSource(renaming.var(list)),
                Intrinsic::IterationSource(list) => Intrinsic::IterationSource(renaming.var(list)),
                Intrinsic::ReadProperties { method } => Intrinsic::ReadProperties {
                    method: renaming.var(method),
                },
                Intrinsic::DescriptorMap(map) => Intrinsic::DescriptorMap(renaming.var(map)),
                Intrinsic::DescriptorValue(descriptor) => {
                    Intrinsic::DescriptorValue(renaming.var(descriptor))
                }
                Intrinsic::DescriptorGetter { target, getter } => Intrinsic::DescriptorGetter {
                    target: renaming.var(target),
                    getter: renaming.var(getter),
                },
                Intrinsic::ApplySource(list) => Intrinsic::ApplySource(renaming.var(list)),
                Intrinsic::DescriptorSource { target, plural } => Intrinsic::DescriptorSource {
                    target: renaming.var(target),
                    plural,
                },
                _ => kind,
            };
            (renaming.var(var), kind)
        })
        .collect::<Vec<_>>();
    let copy = renaming.span(extent.span);
    let spans = renaming.spans;
    flows.temps = temps;
    for (original, copied) in &spans {
        if flows.functions[extent.functions.clone()]
            .iter()
            .any(|function| function.span == *original)
        {
            flows.copied_functions.insert(*copied, *original);
        }
    }
    flows.rows.extend(rows);
    flows.first_copied_call.get_or_insert(flows.calls.len());
    flows.calls.extend(calls);
    flows.functions.extend(functions);
    flows.rests.extend(rests);
    flows.required.extend(required);
    flows.rewritten.extend(rewritten);
    flows.intrinsic_roots.extend(intrinsic_roots);
    flows.spread_positions.extend(spread_positions);
    flows.bound_values.extend(bound_values);
    copy
}

/// The renaming of one copy: every span inside the copied function and every
/// variable of its own gets a fresh name, once.
struct Renaming<'e, 'n> {
    extent: &'e FunctionExtent,
    /// The allocation sites the copy keeps apart.
    own: BTreeSet<FlowSpan>,
    spans: BTreeMap<FlowSpan, FlowSpan>,
    vars: BTreeMap<FlowVar, FlowVar>,
    next_span: &'n mut u32,
    next_temp: &'n mut u32,
}

impl Renaming<'_, '_> {
    fn within(&self, span: FlowSpan) -> bool {
        self.extent.span.0 <= span.0 && span.1 <= self.extent.span.1
    }

    fn span(&mut self, span: FlowSpan) -> FlowSpan {
        if !self.within(span) {
            return span;
        }
        *self.spans.entry(span).or_insert_with(|| {
            let copy = copy_span(*self.next_span);
            *self.next_span += 1;
            copy
        })
    }

    fn var(&mut self, var: FlowVar) -> FlowVar {
        match var {
            FlowVar::Local(symbol) if self.extent.locals.binary_search(&symbol).is_ok() => {
                self.fresh(var)
            }
            FlowVar::Temp(temp) if self.extent.temps.contains(&temp) => self.fresh(var),
            // The function's own object is itself in every copy: a copy is
            // no value of the program.
            FlowVar::Function(span) if span != self.extent.span => {
                FlowVar::Function(self.span(span))
            }
            FlowVar::Param(span, position) => FlowVar::Param(self.span(span), position),
            FlowVar::This(span) => FlowVar::This(self.span(span)),
            FlowVar::Return(span) => FlowVar::Return(self.span(span)),
            FlowVar::Rest(span) => FlowVar::Rest(self.span(span)),
            _ => var,
        }
    }

    fn fresh(&mut self, var: FlowVar) -> FlowVar {
        *self.vars.entry(var).or_insert_with(|| {
            let temp = FlowVar::Temp(*self.next_temp);
            *self.next_temp = self.next_temp.saturating_add(1);
            temp
        })
    }

    fn row(&mut self, row: &FlowRow) -> FlowRow {
        match row {
            FlowRow::Copy { dst, src } => FlowRow::Copy {
                dst: self.var(*dst),
                src: self.var(*src),
            },
            FlowRow::Alloc { dst, object } => FlowRow::Alloc {
                dst: self.var(*dst),
                object: match object {
                    FlowObject::Site(span) if self.own.contains(span) => {
                        FlowObject::Site(self.span(*span))
                    }
                    other => *other,
                },
            },
            FlowRow::Load { dst, base, field } => FlowRow::Load {
                dst: self.var(*dst),
                base: self.var(*base),
                field: field.clone(),
            },
            FlowRow::Store {
                base,
                field,
                src,
                possible,
            } => FlowRow::Store {
                possible: *possible,
                base: self.var(*base),
                field: field.clone(),
                src: self.var(*src),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn single_factory_flows() -> TsValueFlows {
        TsValueFlows {
            rows: vec![
                FlowRow::Copy {
                    dst: FlowVar::Return((10, 40)),
                    src: FlowVar::Param((10, 40), 0),
                },
                FlowRow::Copy {
                    dst: FlowVar::Temp(0),
                    src: FlowVar::Temp(1),
                },
                FlowRow::Copy {
                    dst: FlowVar::Temp(2),
                    src: FlowVar::Temp(3),
                },
                FlowRow::Copy {
                    dst: FlowVar::Temp(4),
                    src: FlowVar::Temp(5),
                },
            ],
            factories: vec![FunctionExtent {
                span: (10, 40),
                locals: Vec::new(),
                temps: 0..0,
                rows: 0..1,
                calls: 0..0,
                functions: 0..0,
                rests: 0..0,
                required: 0..0,
                rewritten: 0..0,
                intrinsic_roots: 0..0,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn skips_factory_without_distinct_callable_arguments() {
        let flows = single_factory_flows();
        let files = [&flows];
        let no_callables = [
            Reaching {
                file: 0,
                site: (50, 60),
                factory_file: 0,
                factory: (10, 40),
                callable_args: Vec::new(),
            },
            Reaching {
                file: 0,
                site: (70, 80),
                factory_file: 0,
                factory: (10, 40),
                callable_args: Vec::new(),
            },
        ];
        assert!(!copy_factories(&files, &no_callables, &[0]).any());

        let same_callable = [
            Reaching {
                file: 0,
                site: (50, 60),
                factory_file: 0,
                factory: (10, 40),
                callable_args: vec![(1, 0, (100, 120))],
            },
            Reaching {
                file: 0,
                site: (70, 80),
                factory_file: 0,
                factory: (10, 40),
                callable_args: vec![(1, 0, (100, 120))],
            },
        ];
        assert!(!copy_factories(&files, &same_callable, &[0]).any());

        let distinct_callables = [
            Reaching {
                file: 0,
                site: (50, 60),
                factory_file: 0,
                factory: (10, 40),
                callable_args: vec![(1, 0, (100, 120))],
            },
            Reaching {
                file: 0,
                site: (70, 80),
                factory_file: 0,
                factory: (10, 40),
                callable_args: vec![(1, 0, (130, 150))],
            },
        ];
        let copied = copy_factories(&files, &distinct_callables, &[0]);
        assert!(copied.any());
        assert_eq!(copied.substitutions[0].len(), 2);
    }

    /// A package's graph is solved from its own files, so its copies cannot
    /// depend on how many rows other packages bring to a whole-program solve.
    #[test]
    fn a_package_copies_the_same_factories_alone_and_beside_a_larger_one() {
        let small = single_factory_flows();
        let large = TsValueFlows {
            rows: (0..100)
                .map(|n| FlowRow::Copy {
                    dst: FlowVar::Temp(n),
                    src: FlowVar::Temp(n + 1),
                })
                .collect(),
            ..Default::default()
        };
        let site = |site, callable| Reaching {
            file: 0,
            site,
            factory_file: 0,
            factory: (10, 40),
            callable_args: vec![(1, 0, callable)],
        };
        // Three sites of a one-row factory cost three rows, over half the
        // small package's three rows.
        let reaching = [
            site((50, 60), (100, 120)),
            site((70, 80), (130, 150)),
            site((90, 95), (160, 170)),
        ];
        let alone = copy_factories(&[&small], &reaching, &["small"]);
        let beside = copy_factories(&[&small, &large], &reaching, &["small", "large"]);
        assert!(!alone.any(), "over the small package's own budget");
        assert_eq!(
            alone.substitutions[0], beside.substitutions[0],
            "the whole-program solve copies what the package's own graph copies"
        );
        assert!(beside.flows[0].is_none());
    }
}
