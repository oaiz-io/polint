//! The names a question or a model finds a function by.
//!
//! A function's own name and that of the place it is written in are certain. Its
//! value is also followed through the body that writes it, and each named place it
//! reaches there gives a possible name: another value can be there instead.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::Lowering;
use crate::analysis_neutral::taint::index::ProgramIndex;
use crate::analysis_neutral::taint::ir::{Callee, FlowProgram, FnId, Slot, StmtKind, Sym};

type Names = BTreeMap<FnId, BTreeSet<String>>;

/// Gives every body the names it is written with.
pub(super) fn settle(lowering: &mut Lowering<'_>, index: &ProgramIndex) {
    let program = &lowering.program;
    let mut certain = Names::new();
    let own_names = lowering
        .own_names
        .iter()
        .map(|(function, name)| (function, name));
    for (function, name) in lowering.written_names.iter().chain(own_names) {
        if let Some(id) = program.by_name.get(function) {
            certain.entry(*id).or_default().insert(name.clone());
        }
    }
    let mut possible = Names::new();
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
                let names = possible.entry(*target).or_default();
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
        let Some(class) = program.by_name.get(class) else {
            continue;
        };
        for names in [&mut certain, &mut possible] {
            let classes = names.get(class).cloned().unwrap_or_default();
            for method in methods {
                if let Some(id) = program.by_name.get(method)
                    && let Some(member) = lowering.written_name(method).strip_prefix(written)
                {
                    let with_class = classes.iter().map(|class| format!("{class}{member}"));
                    names.entry(*id).or_default().extend(with_class);
                }
            }
        }
    }
    for (id, function) in lowering.program.functions.iter_mut().enumerate() {
        let id = id as FnId;
        let mut written = certain.remove(&id).unwrap_or_default();
        written.remove(&function.name);
        let known = |name: &String| *name == function.name || written.contains(name);
        let mut others = possible.remove(&id).unwrap_or_default();
        others.retain(|name| !known(name));
        function.written_names = written.into_iter().collect();
        function.possible_names = others.into_iter().collect();
    }
}

/// Collects the names of the places a function's value reaches in the body that
/// writes it, and gives the shared cells among them. Who reads a cell is not
/// followed: each reader of a variable that many functions are assigned to would
/// name them all.
fn follow(
    program: &FlowProgram,
    index: &ProgramIndex,
    bound: &HashMap<(FnId, Slot), Vec<Sym>>,
    (id, slot): (FnId, Slot),
    names: &mut BTreeSet<String>,
) -> BTreeSet<u32> {
    let function = &program.functions[id as usize];
    let body = &index.bodies[id as usize];
    let mut seen = HashSet::new();
    let mut cells = BTreeSet::new();
    let mut work = vec![slot];
    while let Some(slot) = work.pop() {
        // Text made with a function is no function.
        if function.unsure.text.contains(&slot) || !seen.insert(slot) {
            continue;
        }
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
                StmtKind::Copy { .. } => work.push(edge.dst),
                StmtKind::Store { .. } => cells.extend(body.global_of[edge.dst as usize]),
                _ => {}
            }
        }
    }
    cells
}
