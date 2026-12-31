//! Which values code outside the program gets hold of.
//!
//! A function it gets can be called with any argument, also when the program
//! calls the function itself. An object it gets can be changed, so what a later
//! read of a property gives is only possible. The same holds for a property
//! some statement assigns.
//!
//! Values are followed backwards from where they leave: through copies, shared
//! cells, arguments and results, and through a property to every write of a
//! property of that name.

use std::collections::{HashMap, HashSet};

use super::Lowering;
use crate::analysis_neutral::taint::index::ProgramIndex;
use crate::analysis_neutral::taint::ir::{
    Callee, FlowProgram, FnId, Operand, Slot, Step, StmtKind, Sym,
};

/// Marks the bodies outside code can call and the reads that are only possible, and
/// keeps the elements of the lists it does not get at their positions. Gives the
/// statements of each body that do not count for that.
pub(super) fn settle(
    lowering: &mut Lowering<'_>,
    index: &mut ProgramIndex,
) -> HashMap<FnId, HashSet<u32>> {
    let methods = methods_of(lowering);
    let anywhere = std::mem::take(&mut lowering.anywhere);
    let skipped: HashSet<(FnId, u32)> = anywhere.iter().map(|(id, _, at)| (*id, *at)).collect();
    let mut exposure = Exposure::new(&lowering.program, index, &methods, &skipped);
    exposure.seed();
    // Code that lists or copies an object's properties runs its accessors.
    for name in &lowering.outside_calls {
        if let Some(body) = lowering.program.by_name.get(name) {
            exposure.called(*body);
        }
    }
    exposure.run();
    let Exposure {
        slots,
        functions,
        base,
        ..
    } = exposure;
    let mut unused: HashMap<FnId, HashSet<u32>> = HashMap::new();
    for (id, list, stmt) in anywhere {
        if !slots[base[id as usize] + list as usize] {
            unused.entry(id).or_default().insert(stmt);
        }
    }
    for (id, stmts) in &unused {
        index.bodies[*id as usize].forget(stmts);
    }
    for (id, exposed) in functions.into_iter().enumerate() {
        lowering.program.functions[id].unsure.exposed = exposed;
    }
    for read in &lowering.reads {
        let changed = match read.field {
            Some(field) => lowering.assigned.contains(&field),
            None => false,
        };
        let exposed = read
            .base
            .slot()
            .is_some_and(|slot| slots[base[read.function as usize] + slot as usize]);
        if changed || exposed {
            lowering.program.functions[read.function as usize]
                .unsure
                .may
                .insert(read.stmt);
        }
    }
    unused
}

/// Each class's methods, by the body of the class's function.
fn methods_of(lowering: &Lowering<'_>) -> HashMap<FnId, Vec<FnId>> {
    let id = |name: &String| lowering.program.by_name.get(name).copied();
    lowering
        .methods
        .iter()
        .filter_map(|(class, methods)| Some((id(class)?, methods.iter().filter_map(id).collect())))
        .collect()
}

/// A write of a value below an object, by the property written.
#[derive(Default)]
struct Writes {
    by_field: HashMap<Sym, Vec<(FnId, Slot)>>,
    /// Writes to an element or to a property whose name is not known.
    elements: Vec<(FnId, Slot)>,
}

struct Exposure<'p> {
    program: &'p FlowProgram,
    index: &'p ProgramIndex,
    methods: &'p HashMap<FnId, Vec<FnId>>,
    /// Writes that only count when the list they are to is exposed.
    skipped: &'p HashSet<(FnId, u32)>,
    /// Where each body's slots begin in `slots`.
    base: Vec<usize>,
    slots: Vec<bool>,
    functions: Vec<bool>,
    fields: HashSet<Sym>,
    /// The calls that give each slot, and the slots a literal creates.
    given_by: HashMap<(FnId, Slot), Vec<u32>>,
    created: HashSet<(FnId, Slot)>,
    elements: bool,
    cells: Vec<bool>,
    writes: Writes,
    work: Vec<(FnId, Slot)>,
}

impl<'p> Exposure<'p> {
    fn new(
        program: &'p FlowProgram,
        index: &'p ProgramIndex,
        methods: &'p HashMap<FnId, Vec<FnId>>,
        skipped: &'p HashSet<(FnId, u32)>,
    ) -> Exposure<'p> {
        let mut base = Vec::with_capacity(program.functions.len());
        let mut count = 0;
        for function in &program.functions {
            base.push(count);
            count += function.slots as usize;
        }
        let mut writes = Writes::default();
        let mut given_by: HashMap<_, Vec<u32>> = HashMap::new();
        let mut created = HashSet::new();
        for (id, function) in program.functions.iter().enumerate() {
            let id = id as FnId;
            for (at, stmt) in function.stmts.iter().enumerate() {
                if skipped.contains(&(id, at as u32)) {
                    continue;
                }
                match &stmt.kind {
                    StmtKind::Store {
                        path,
                        value: Operand::Slot(value),
                        ..
                    } => match path.last() {
                        Some(Step::Field(field)) => {
                            let writes = writes.by_field.entry(*field).or_default();
                            writes.push((id, *value));
                        }
                        Some(Step::Property) => writes.elements.push((id, *value)),
                        _ => {}
                    },
                    StmtKind::Call { dst: Some(dst), .. } => {
                        given_by.entry((id, *dst)).or_default().push(at as u32);
                    }
                    StmtKind::Alloc { dst } => {
                        created.insert((id, *dst));
                    }
                    _ => {}
                }
            }
        }
        Exposure {
            program,
            index,
            methods,
            skipped,
            base,
            slots: vec![false; count],
            functions: vec![false; program.functions.len()],
            fields: HashSet::new(),
            given_by,
            created,
            elements: false,
            cells: vec![false; index.globals.len()],
            writes,
            work: Vec::new(),
        }
    }

    fn seed(&mut self) {
        for (id, function) in self.program.functions.iter().enumerate() {
            let id = id as FnId;
            for slot in &function.unsure.outside {
                self.expose(id, *slot);
            }
            if self.index.callers[id as usize].is_empty() && !function.file.is_empty() {
                self.called(id);
            }
            for (at, stmt) in function.stmts.iter().enumerate() {
                if self.skipped.contains(&(id, at as u32)) {
                    continue;
                }
                match &stmt.kind {
                    StmtKind::Call {
                        callees,
                        args,
                        closure,
                        builtin: None,
                        ..
                    } => {
                        let shape = function.call_shape(at as u32);
                        if shape.translated && !shape.kept {
                            continue;
                        }
                        let known = !callees.is_empty()
                            && callees
                                .iter()
                                .all(|callee| matches!(callee, Callee::Body(_)))
                            && !function.unsure.open.contains(&(at as u32));
                        if !known {
                            args.iter()
                                .filter_map(|arg| arg.slot())
                                .chain(*closure)
                                .for_each(|slot| self.expose(id, slot));
                        }
                    }
                    // A write to a property whose name is not known can replace
                    // any of the object's.
                    StmtKind::Store {
                        target: Operand::Slot(target),
                        path,
                        ..
                    } if path.last() == Some(&Step::Property)
                        && !self.created.contains(&(id, *target)) =>
                    {
                        self.expose(id, *target);
                    }
                    _ => {}
                }
            }
        }
    }

    fn expose(&mut self, function: FnId, slot: Slot) {
        let at = self.base[function as usize] + slot as usize;
        if !std::mem::replace(&mut self.slots[at], true) {
            self.work.push((function, slot));
        }
    }

    /// Outside code calls a body: it passes the arguments and gets the results.
    fn called(&mut self, id: FnId) {
        if std::mem::replace(&mut self.functions[id as usize], true) {
            return;
        }
        let function = &self.program.functions[id as usize];
        for slot in &function.params {
            self.expose(id, *slot);
        }
        for (slot, uses) in self.index.bodies[id as usize].returns.iter().enumerate() {
            if !uses.is_empty() {
                self.expose(id, slot as Slot);
            }
        }
        for method in self.methods.get(&id).into_iter().flatten() {
            self.called(*method);
        }
    }

    fn run(&mut self) {
        while let Some((id, slot)) = self.work.pop() {
            self.follow(id, slot);
        }
    }

    fn follow(&mut self, id: FnId, slot: Slot) {
        let program = self.program;
        let index = self.index;
        let function = &program.functions[id as usize];
        let body = &index.bodies[id as usize];
        for edge in &body.by_dst[slot as usize] {
            let edge = &body.edges[*edge as usize];
            match &function.stmts[edge.stmt as usize].kind {
                StmtKind::Load { step, base, .. } => match step {
                    Step::Field(field) => {
                        self.expose_field(*field);
                        self.expose_elements();
                    }
                    Step::Deref if body.global_of[edge.src as usize].is_some() => {
                        self.expose_cell(body.global_of[edge.src as usize]);
                    }
                    _ => {
                        if let Some(base) = base.slot() {
                            self.expose(id, base);
                        }
                    }
                },
                // A copy, or a part of the exposed object.
                _ => self.expose(id, edge.src),
            }
        }
        for edge in &body.by_src[slot as usize] {
            let edge = &body.edges[*edge as usize];
            match &function.stmts[edge.stmt as usize].kind {
                StmtKind::Copy { .. } => self.expose(id, edge.dst),
                StmtKind::Store { .. } => {
                    let cell = body.global_of[edge.dst as usize];
                    self.expose_cell(cell);
                }
                _ => {}
            }
        }
        if let Some(closure) = body.closure_of[slot as usize]
            && let StmtKind::Closure {
                function: Some(Callee::Body(target)),
                ..
            } = &function.stmts[closure as usize].kind
        {
            self.called(*target);
        }
        for (stmt, position) in &body.arg_uses[slot as usize] {
            let StmtKind::Call { callees, .. } = &function.stmts[*stmt as usize].kind else {
                continue;
            };
            for callee in callees {
                let Callee::Body(target) = callee else {
                    continue;
                };
                // The object a class creates has the class's methods.
                if *position == 0 {
                    for method in self.methods.get(target).into_iter().flatten() {
                        self.called(*method);
                    }
                }
                let callee = &program.functions[*target as usize];
                for position in function.parameters_of(*stmt, *position, callee) {
                    if let Some(parameter) = callee.params.get(position as usize) {
                        self.expose(*target, *parameter);
                    }
                }
            }
        }
        if let Some(position) = body.param_of[slot as usize] {
            for (caller, stmt) in &index.callers[id as usize] {
                let calling = &program.functions[*caller as usize];
                let StmtKind::Call { args, .. } = &calling.stmts[*stmt as usize].kind else {
                    continue;
                };
                for arg in &args[calling.arguments_of(*stmt, args.len(), function, position)] {
                    if let Some(arg) = arg.slot() {
                        self.expose(*caller, arg);
                    }
                }
            }
        }
        self.expose_results(id, slot);
    }

    /// What a call that gives the slot returns.
    fn expose_results(&mut self, id: FnId, slot: Slot) {
        let program = self.program;
        for stmt in self.given_by.remove(&(id, slot)).unwrap_or_default() {
            let StmtKind::Call { callees, .. } =
                &program.functions[id as usize].stmts[stmt as usize].kind
            else {
                continue;
            };
            for callee in callees {
                if let Callee::Body(target) = callee {
                    let returns = &self.index.bodies[*target as usize].returns;
                    let returned: Vec<Slot> = returns
                        .iter()
                        .enumerate()
                        .filter(|(_, uses)| !uses.is_empty())
                        .map(|(slot, _)| slot as Slot)
                        .collect();
                    for slot in returned {
                        self.expose(*target, slot);
                    }
                }
            }
        }
    }

    fn expose_field(&mut self, field: Sym) {
        if self.fields.insert(field) {
            for (function, value) in self.writes.by_field.remove(&field).unwrap_or_default() {
                self.expose(function, value);
            }
        }
    }

    fn expose_elements(&mut self) {
        if !std::mem::replace(&mut self.elements, true) {
            for (function, value) in std::mem::take(&mut self.writes.elements) {
                self.expose(function, value);
            }
        }
    }

    /// Every body that reads or writes the cell shares its value.
    fn expose_cell(&mut self, cell: Option<u32>) {
        let Some(cell) = cell else {
            return;
        };
        if std::mem::replace(&mut self.cells[cell as usize], true) {
            return;
        }
        for (function, address) in &self.index.global_users[cell as usize] {
            let body = &self.index.bodies[*function as usize];
            for edge in &body.by_src[*address as usize] {
                self.expose(*function, body.edges[*edge as usize].dst);
            }
            for edge in &body.by_dst[*address as usize] {
                self.expose(*function, body.edges[*edge as usize].src);
            }
        }
    }
}
