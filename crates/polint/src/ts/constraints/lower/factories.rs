//! The functions of a file that make closures over their own bindings.
//!
//! A function that defines a function reading one of its bindings makes a
//! closure that keeps the values of one call. Every call shares the
//! function's one body in the rows, so every closure it makes holds what any
//! call gave it. Such a function can be copied for one call (see
//! [`super::super::copies`]) when its extent is self-contained: the bindings
//! declared in it and the temporaries its lowering made are read and written
//! in the extent alone.

use std::collections::{BTreeMap, BTreeSet};

use oxc_semantic::{ScopeId, Scoping, SymbolId};

use super::super::copies::{call_vars, row_vars};
use super::super::{FlowSpan, FlowVar, FunctionExtent, TsValueFlows};

/// Where a variable is read or written: a row, a call, a requirement or a
/// rewritten object, by its index in the file's list.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum At {
    Row(usize),
    Call(usize),
    Required(usize),
    Rewritten(usize),
}

impl At {
    fn within(self, extent: &FunctionExtent) -> bool {
        match self {
            Self::Row(at) => extent.rows.contains(&at),
            Self::Call(at) => extent.calls.contains(&at),
            Self::Required(at) => extent.required.contains(&at),
            Self::Rewritten(at) => extent.rewritten.contains(&at),
        }
    }
}

/// The copyable functions of the file that make closures over their own
/// bindings, outermost only, each with the bindings declared in it.
pub(super) fn factories(
    flows: &TsValueFlows,
    extents: &[(FunctionExtent, ScopeId)],
    scoping: &Scoping,
) -> Vec<FunctionExtent> {
    if extents.is_empty() {
        return Vec::new();
    }
    let mut locals = BTreeMap::<u32, Vec<At>>::new();
    let mut temps = BTreeMap::<u32, Vec<At>>::new();
    let mut note = |var: FlowVar, at: At| match var {
        FlowVar::Local(symbol) => locals.entry(symbol).or_default().push(at),
        FlowVar::Temp(temp) => temps.entry(temp).or_default().push(at),
        _ => {}
    };
    for (index, row) in flows.rows.iter().enumerate() {
        row_vars(row, |var| note(var, At::Row(index)));
    }
    for (index, call) in flows.calls.iter().enumerate() {
        call_vars(call, |var| note(var, At::Call(index)));
    }
    for (index, (var, _)) in flows.required.iter().enumerate() {
        note(*var, At::Required(index));
    }
    for (index, (var, _)) in flows.rewritten.iter().enumerate() {
        note(*var, At::Rewritten(index));
    }

    // The bindings each extent reads or writes.
    let referenced = extents
        .iter()
        .map(|(extent, _)| {
            let mut symbols = BTreeSet::new();
            let mut add = |var: FlowVar| {
                if let FlowVar::Local(symbol) = var {
                    symbols.insert(symbol);
                }
            };
            for row in &flows.rows[extent.rows.clone()] {
                row_vars(row, &mut add);
            }
            for call in &flows.calls[extent.calls.clone()] {
                call_vars(call, &mut add);
            }
            symbols
        })
        .collect::<Vec<_>>();
    let declared_in = |symbol: u32, scope: ScopeId| {
        scoping
            .scope_ancestors(scoping.symbol_scope_id(SymbolId::from_usize(symbol as usize)))
            .any(|ancestor| ancestor == scope)
    };
    let inside = |inner: FlowSpan, outer: FlowSpan| {
        inner != outer && outer.0 <= inner.0 && inner.1 <= outer.1
    };

    let mut found = Vec::new();
    for (index, (extent, scope)) in extents.iter().enumerate() {
        let declared = referenced[index]
            .iter()
            .copied()
            .filter(|&symbol| declared_in(symbol, *scope))
            .collect::<BTreeSet<_>>();
        // A function inside it calls one of its bindings: the closure calls
        // what the factory's call gave it, so the arguments it passes reach
        // that one function.
        let captures = extents.iter().any(|(inner, inner_scope)| {
            inside(inner.span, extent.span)
                && calls_a_capture(flows, inner, |symbol| {
                    declared.contains(&symbol) && !declared_in(symbol, *inner_scope)
                })
        });
        if !captures || !keeps_a_closure(flows, extent) {
            continue;
        }
        let contained = declared
            .iter()
            .flat_map(|symbol| locals.get(symbol).into_iter().flatten())
            .chain(
                extent
                    .temps
                    .clone()
                    .flat_map(|temp| temps.get(&temp).into_iter().flatten()),
            )
            .all(|at| at.within(extent));
        if contained {
            found.push(FunctionExtent {
                locals: declared.into_iter().collect(),
                ..extent.clone()
            });
        }
    }
    // A factory inside another is copied with it.
    let mut outermost = found
        .iter()
        .filter(|extent| !found.iter().any(|outer| inside(extent.span, outer.span)))
        .cloned()
        .collect::<Vec<_>>();
    outermost.sort_by_key(|extent| extent.span);
    outermost
}

/// Whether the function returns a function it defines, through copies in
/// its body. A closure it only stores into an object is not followed: the
/// object is shared by every copy, so the closures would meet again there.
fn keeps_a_closure(flows: &TsValueFlows, extent: &FunctionExtent) -> bool {
    let rows = &flows.rows[extent.rows.clone()];
    let mut holders = flows.functions[extent.functions.clone()]
        .iter()
        .filter(|function| function.span != extent.span)
        .map(|function| FlowVar::Function(function.span))
        .collect::<BTreeSet<_>>();
    loop {
        let before = holders.len();
        for row in rows {
            if let super::super::FlowRow::Copy { dst, src } = row
                && holders.contains(src)
            {
                holders.insert(*dst);
            }
        }
        if holders.len() == before {
            break;
        }
    }
    holders.contains(&FlowVar::Return(extent.span))
}

/// Whether the function of `extent` calls a value it reads from a binding
/// `captured` accepts, directly or through a copy in its body.
fn calls_a_capture(
    flows: &TsValueFlows,
    extent: &FunctionExtent,
    captured: impl Fn(u32) -> bool,
) -> bool {
    let rows = &flows.rows[extent.rows.clone()];
    let calls = &flows.calls[extent.calls.clone()];
    let mut holders = BTreeSet::new();
    let mut note = |var: FlowVar| {
        if let FlowVar::Local(symbol) = var
            && captured(symbol)
        {
            holders.insert(var);
        }
    };
    for row in rows {
        row_vars(row, &mut note);
    }
    for call in calls {
        call_vars(call, &mut note);
    }
    if holders.is_empty() {
        return false;
    }
    loop {
        let before = holders.len();
        for row in rows {
            if let super::super::FlowRow::Copy { dst, src } = row
                && holders.contains(src)
            {
                holders.insert(*dst);
            }
        }
        if holders.len() == before {
            break;
        }
    }
    calls.iter().any(|call| holders.contains(&call.callee))
}
