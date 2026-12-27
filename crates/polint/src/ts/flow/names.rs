//! The names a question or a model finds a function by.
//!
//! A function is known by its own name and by every name it is bound to: a
//! variable, a property, an export. Its value is followed from where it is
//! written through copies and shared cells, and each place it reaches that has
//! a name gives it one.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::Lowering;
use crate::analysis_neutral::taint::index::ProgramIndex;
use crate::analysis_neutral::taint::ir::{Callee, FlowProgram, FnId, Operand, Slot, StmtKind, Sym};

type Names = BTreeMap<FnId, BTreeSet<String>>;

/// Gives every body the names it is written with.
pub(super) fn settle(lowering: &mut Lowering<'_>, index: &ProgramIndex) {
    let program = &lowering.program;
    let mut names = Names::new();
    let own_names = lowering
        .own_names
        .iter()
        .map(|(function, name)| (function, name));
    for (function, name) in lowering.written_names.iter().chain(own_names) {
        if let Some(id) = program.by_name.get(function) {
            names.entry(*id).or_default().insert(name.clone());
        }
    }
    // The name an import takes a declaration by can be another one than its own.
    let mut exported: HashMap<String, BTreeSet<String>> = HashMap::new();
    for import in lowering.imports.values() {
        if let (Some((path, name)), Some(file)) = (import.declaration, import.module.file) {
            let names = exported
                .entry(format!("{path}#<module>.{name}"))
                .or_default();
            names.insert(format!("{file}#{}", import.name));
        }
    }
    let mut bound: HashMap<(FnId, Slot), Vec<Sym>> = HashMap::new();
    for (function, slot, name) in &lowering.bindings {
        bound.entry((*function, *slot)).or_default().push(*name);
    }
    for (id, function) in program.functions.iter().enumerate() {
        for stmt in &function.stmts {
            if let StmtKind::Closure {
                dst,
                function: Some(Callee::Body(target)),
                ..
            } = &stmt.kind
            {
                let names = names.entry(*target).or_default();
                let start = (id as FnId, *dst);
                for cell in follow(program, index, &bound, start, names) {
                    let exported = exported.get(&index.globals[cell as usize]);
                    names.extend(exported.into_iter().flatten().cloned());
                }
            }
        }
    }
    // A method is named with its class.
    for (class, methods) in &lowering.methods {
        let written = lowering.written_name(class);
        let others = program.by_name.get(class).and_then(|id| names.get(id));
        let others: Vec<String> = others.into_iter().flatten().cloned().collect();
        for method in methods {
            if let Some(id) = program.by_name.get(method)
                && let Some(member) = lowering.written_name(method).strip_prefix(written)
            {
                let with_class = others.iter().map(|class| format!("{class}{member}"));
                names.entry(*id).or_default().extend(with_class);
            }
        }
    }
    for (id, names) in names {
        let function = &mut lowering.program.functions[id as usize];
        function.written_names = names
            .into_iter()
            .filter(|name| *name != function.name)
            .collect();
    }
}

/// Collects the names of the places a function's value reaches from a slot, and
/// gives the shared cells among them.
fn follow(
    program: &FlowProgram,
    index: &ProgramIndex,
    bound: &HashMap<(FnId, Slot), Vec<Sym>>,
    start: (FnId, Slot),
    names: &mut BTreeSet<String>,
) -> HashSet<u32> {
    let mut seen = HashSet::new();
    let mut cells = HashSet::new();
    let mut work = vec![start];
    while let Some((id, slot)) = work.pop() {
        if !seen.insert((id, slot)) {
            continue;
        }
        let function = &program.functions[id as usize];
        let body = &index.bodies[id as usize];
        let properties = bound.get(&(id, slot)).into_iter().flatten();
        let properties = properties.map(|name| program.symbol_name(*name));
        let variable = function.names.get(&slot).map(String::as_str);
        names.extend(
            properties
                .chain(variable)
                .map(|name| format!("{}#{name}", function.file)),
        );
        for edge in &body.by_src[slot as usize] {
            let edge = &body.edges[*edge as usize];
            match &function.stmts[edge.stmt as usize].kind {
                StmtKind::Copy { .. } => work.push((id, edge.dst)),
                StmtKind::Store {
                    target: Operand::Slot(target),
                    ..
                } => {
                    if let Some(cell) = body.global_of[*target as usize]
                        && cells.insert(cell)
                    {
                        for (user, address) in &index.global_users[cell as usize] {
                            let body = &index.bodies[*user as usize];
                            let reads = body.by_src[*address as usize].iter();
                            work.extend(reads.map(|edge| (*user, body.edges[*edge as usize].dst)));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    cells
}
