//! TypeScript and JavaScript functions as flow programs: one body at a time,
//! from MIR lowered with its value moves, with callees from the refined call
//! graph.
//!
//! A value the translation cannot follow is never dropped. Where it goes in, it
//! is passed to an open call or a named construct; where it can come out, the
//! slot is marked as coming from outside. The solver reports both.

mod apart;
mod body;
mod definitions;
mod exposure;
mod names;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use rayon::prelude::*;

use crate::analysis_api::{ReferenceKind, SourceFile, is_synthetic_ts_js_module_function};
use crate::analysis_neutral::AnalysisHost;
use crate::analysis_neutral::entrypoints::facts::{EntrypointKind, EntrypointPrecision};
use crate::analysis_neutral::ids::CallSiteId;
use crate::analysis_neutral::lowering_index::LoweringIndex;
use crate::analysis_neutral::package_graph::install_of;
use crate::analysis_neutral::refined_calls::facts::RefinedCallEdgeFact;
use crate::analysis_neutral::semantic_graph::store::LibraryCall;
use crate::analysis_neutral::taint::index::ProgramIndex;
use crate::analysis_neutral::taint::ir::{
    Algorithm, CallMode, Callee, FlowFunction, FlowProgram, FnId, Operand, Pos, Slot, Step, Stmt,
    StmtKind, Sym, ValueKinds,
};
use crate::analysis_neutral::taint::solver::{Matcher, Query, SinkSpec, Unknown};
use crate::internal_core::{FileId, FunctionId};
use crate::ts::PARSER_RECOVERY_CONSTRUCT;
use crate::ts::mir::{Bytes, ValueMir, lower_ts_value_mir};

/// Files lowered at once; their MIR is dropped before the next ones.
const FILES_AT_ONCE: usize = 32;

/// The flow program of every scanned TypeScript and JavaScript file.
pub(crate) struct TsFlowProgram {
    program: FlowProgram,
    index: ProgramIndex,
    unread: Vec<Unread>,
    origins: Mutex<Vec<(OriginsQuestion, Arc<UnknownOrigins>)>>,
}

/// What decides where values of unknown origin go: all of a question but its sources.
#[derive(PartialEq)]
struct OriginsQuestion {
    sinks: Vec<SinkSpec>,
    sanitizers: Vec<Matcher>,
    k: usize,
    untracked: ValueKinds,
}

/// The sinks that get a value whose origin the program does not show, and what cut the
/// search for them short.
pub(crate) struct UnknownOrigins {
    pub(crate) sinks: Vec<(FnId, Pos)>,
    pub(crate) cut: Vec<Unknown>,
}

/// Source no body of the program covers.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Unread {
    pub(crate) file: String,
    pub(crate) line: u32,
    pub(crate) construct: String,
}

impl std::fmt::Debug for TsFlowProgram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TsFlowProgram")
            .field("bodies", &self.program.functions.len())
            .field("unread", &self.unread)
            .finish()
    }
}

impl TsFlowProgram {
    pub(crate) fn program(&self) -> &FlowProgram {
        &self.program
    }

    pub(crate) fn index(&self) -> &ProgramIndex {
        &self.index
    }

    pub(crate) fn unread(&self) -> &[Unread] {
        &self.unread
    }

    /// Where values of unknown origin go for a query, worked out once for all questions
    /// that differ only in their sources. A search the time cut short is not kept: another
    /// question can have more of it left.
    pub(crate) fn unknown_origins(
        &self,
        query: &Query,
        solve: impl FnOnce() -> UnknownOrigins,
    ) -> Arc<UnknownOrigins> {
        let question = OriginsQuestion {
            sinks: query.sinks.clone(),
            sanitizers: query.sanitizers.clone(),
            k: query.k,
            untracked: query.untracked,
        };
        let known = |kept: &[(OriginsQuestion, Arc<UnknownOrigins>)]| {
            let known = kept.iter().find(|(asked, _)| *asked == question);
            known.map(|(_, origins)| Arc::clone(origins))
        };
        let kept = || self.origins.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(origins) = known(&kept()) {
            return origins;
        }
        let origins = Arc::new(solve());
        let mut kept = kept();
        if known(&kept).is_none() && !origins.cut.contains(&Unknown::Deadline) {
            kept.push((question, Arc::clone(&origins)));
        }
        origins
    }

    #[cfg(test)]
    pub(crate) fn origins_asked(&self) -> usize {
        self.origins.lock().expect("no test panicked").len()
    }
}

/// What a slot holds, where it is written there.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Held {
    /// A constant that is written out, or a variable of the environment.
    Plain,
    Function,
}

/// What every body's translation reads, and what it leaves for the end.
struct Lowering<'db> {
    program: FlowProgram,
    /// Each function's name in the flow program.
    names: HashMap<FunctionId, String>,
    /// The written name of each function whose name in the flow program also
    /// says where it is, because the file has another one of that name.
    written_names: HashMap<String, String>,
    /// The names functions and classes have of themselves and of where they are
    /// written.
    own_names: Vec<(String, String)>,
    /// The properties and shared variables that hold a value.
    bindings: Vec<(FnId, Slot, Sym)>,
    by_span: HashMap<(FileId, Bytes), FunctionId>,
    /// The call graph's rows for each call, by where the call is written.
    edges: HashMap<(FileId, Bytes, FunctionId), Vec<&'db RefinedCallEdgeFact>>,
    /// The library functions a call can be that the call graph does not show.
    library: HashMap<(FileId, Bytes), Vec<&'db LibraryCall>>,
    /// The modules a file requests, by where the specifier is written.
    requests: HashMap<(FileId, u32), Module<'db>>,
    /// The names a file imports.
    imports: HashMap<(FileId, &'db str), Import<'db>>,
    /// The names a file declares at module level or exports, and the types.
    declared: HashSet<(FileId, &'db str)>,
    exported: HashMap<&'db str, BTreeSet<&'db str>>,
    /// Reads of what another file exports, with the cell.
    loaded: Vec<(FnId, Slot, String)>,
    handlers: HashMap<FunctionId, Handler>,
    /// The functions a plain tag runs with an event.
    handled: Vec<String>,
    accessors: Accessors,
    /// Bodies code outside the program can always call.
    outside_calls: Vec<String>,
    reads: Vec<PropertyRead>,
    writes: Vec<PropertyWrite>,
    lengths: Vec<(FnId, Length)>,
    /// Array patterns' reads: the object, the result, and where it is written.
    positions: Vec<(FnId, (Operand, Slot, Pos))>,
    /// Slots that hold a constant or a function written there.
    held: HashMap<(FnId, Slot), Held>,
    /// Writes of an element to any position of a list, which count only when code the
    /// program does not show gets the list.
    anywhere: Vec<(FnId, Slot, u32)>,
    /// Writes of an unknown value to a state, by the call that gives it, and the states
    /// whose function is used other than to call it.
    /// A call site is only told apart from the others of its file.
    states: Vec<(FnId, (FileId, CallSiteId), u32)>,
    used_states: HashSet<(FileId, CallSiteId)>,
    /// Slots with text only, below which nothing can be written.
    plain: HashSet<(FnId, Slot)>,
    /// The functions given to hooks, each with the slot for what the hook gives if
    /// it is another function than the call graph names.
    others: Vec<(FnId, Slot, Slot)>,
    /// The components of tags, each with the call for what else the tag can be.
    tags: Vec<(FnId, Slot, u32)>,
    created: Vec<(FnId, Created)>,
    /// Properties some statement assigns, so a read may see the new value.
    assigned: BTreeSet<Sym>,
    /// Each class's methods, by the class's name.
    methods: BTreeMap<String, Vec<String>>,
    unread: Vec<Unread>,
    /// Some object of the program can say itself what iterating it gives.
    iterates: bool,
    /// The files with code that is run from text, which can write any variable.
    unseen_writers: HashSet<String>,
    /// The code of packages is part of the program.
    follows_packages: bool,
}

/// A requested module: its specifier without `node:`, and the scanned file it
/// resolves to.
#[derive(Clone, Copy)]
struct Module<'db> {
    name: &'db str,
    file: Option<&'db str>,
    /// The file is one of a package that a file of the app requests. The module stays
    /// code from outside, with the name models know it by, and what the file has comes
    /// beside that: a list of packages only adds to what is known of the app.
    package: bool,
}

/// An imported name.
#[derive(Clone, Copy)]
struct Import<'db> {
    module: Module<'db>,
    /// The exported name: `default`, or `*` for the module itself.
    name: &'db str,
    /// The file and name of the declaration the symbol graph binds it to.
    declaration: Option<(&'db str, &'db str)>,
}

/// A function a web framework is known to call with a request.
struct Handler {
    request: String,
    certain: bool,
}

/// The bodies that run when a property of a name is read or written. One whose
/// name is computed can be behind any name.
#[derive(Default)]
struct Accessors {
    getters: Bodies,
    setters: Bodies,
}

type Bodies = BTreeMap<Option<Sym>, Vec<String>>;

/// `dst` gets property `step` of `base`.
struct PropertyRead {
    function: FnId,
    stmt: u32,
    base: Operand,
    dst: Slot,
    field: Option<Sym>,
}

/// A read of `length`: the object, a slot for what it refers to, the result.
type Length = (Operand, Slot, Slot, Pos);

/// An object `new` creates, and the class or function it is created with.
type Created = (Slot, Operand, Pos);

struct PropertyWrite {
    function: FnId,
    base: Operand,
    value: Operand,
    pos: Pos,
    field: Option<Sym>,
}

/// The built-in TypeScript and JavaScript models and a repository's own.
pub(crate) fn load_flow_models(root: &std::path::Path) -> crate::flow_models::FlowModels {
    crate::flow_models::load(root, include_str!("flow_models.toml"), "ts_flow_")
}

/// Translates every scanned TypeScript and JavaScript file.
pub(crate) fn lower_ts_flow_program(db: &(impl AnalysisHost + Sync)) -> TsFlowProgram {
    let index = LoweringIndex::build(db);
    let mut files: Vec<&SourceFile> = db
        .files()
        .iter()
        .filter(|file| file.language.is_ts_family())
        .collect();
    files.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    let mut lowering = Lowering::new(db);
    for files in files.chunks(FILES_AT_ONCE) {
        let lowered: Vec<ValueMir> = files
            .par_iter()
            .map(|file| lower_ts_value_mir(db, &index, file))
            .collect();
        for (file, mir) in files.iter().zip(&lowered) {
            lowering.read_unlowered(file, mir);
            body::lower_file(&mut lowering, file, mir);
        }
    }
    lowering.finish()
}

impl<'db> Lowering<'db> {
    fn new(db: &'db impl AnalysisHost) -> Lowering<'db> {
        let paths: HashMap<FileId, &str> = db
            .files()
            .iter()
            .map(|file| (file.id, file.relative_path.as_str()))
            .collect();
        let mut names = HashMap::new();
        let mut by_span = HashMap::new();
        let mut taken = BTreeSet::new();
        let mut written_names = HashMap::new();
        for function in db.functions() {
            if !function.language.is_ts_family() {
                continue;
            }
            let Some(path) = paths.get(&function.file) else {
                continue;
            };
            let short = if is_synthetic_ts_js_module_function(function) {
                "<module>"
            } else {
                &function.name
            };
            let written = format!("{path}#{short}");
            let mut name = written.clone();
            while !taken.insert(name.clone()) {
                name = format!("{name}@{}", function.span.start_byte);
            }
            if name != written {
                written_names.insert(name.clone(), written);
            }
            names.insert(function.id, name);
            by_span
                .entry((
                    function.file,
                    (function.span.start_byte, function.span.end_byte),
                ))
                .or_insert(function.id);
        }
        let sites: HashMap<_, _> = db
            .call_sites()
            .iter()
            .filter(|site| site.language.is_ts_family())
            .map(|site| {
                let span = (site.span.start_byte, site.span.end_byte);
                (site.id, (site.file, span, site.caller))
            })
            .collect();
        let mut edges: HashMap<_, Vec<_>> = HashMap::new();
        for edge in db.refined_call_edges() {
            if let Some(site) = sites.get(&edge.site) {
                edges.entry(*site).or_default().push(edge);
            }
        }
        let mut library: HashMap<_, Vec<_>> = HashMap::new();
        for call in db.library_calls() {
            library
                .entry((call.file, call.span))
                .or_default()
                .push(call);
        }
        let scripts: HashMap<_, _> = db
            .module_nodes()
            .iter()
            .filter_map(|node| {
                let file = node.file?;
                let ts = db.file(file)?.language.is_ts_family();
                Some((node.id, *paths.get(&file).filter(|_| ts)?))
            })
            .collect();
        let targets: HashMap<_, _> = db
            .resolved_imports()
            .iter()
            .filter_map(|import| Some((import.import, *scripts.get(&import.target_node?)?)))
            .collect();
        // The one build of a package that is read, where an import may load others.
        let builds: HashMap<_, _> = db
            .resolved_imports()
            .iter()
            .filter_map(|import| match import.alternatives[..] {
                [build] => Some((import.import, *scripts.get(&build)?)),
                _ => None,
            })
            .filter(|(_, path)| install_of(path).0 != ".")
            .collect();
        let mut requests = HashMap::new();
        let mut modules = HashMap::new();
        let follows_packages = db.follows_packages();
        let of_app = |path: &str| install_of(path).0 == ".";
        for import in db.imports() {
            let builds = builds.get(&import.id).copied().filter(|_| follows_packages);
            let file = targets.get(&import.id).copied().or(builds);
            let from_app = paths.get(&import.file).is_some_and(|path| of_app(path));
            let module = Module {
                name: import.path.strip_prefix("node:").unwrap_or(&import.path),
                file,
                package: follows_packages && from_app && file.is_some_and(|path| !of_app(path)),
            };
            requests.insert((import.file, import.span.start_byte), module);
            modules
                .entry((import.file, import.path.as_str()))
                .or_insert(module);
        }
        let mut declared = HashSet::new();
        let mut exported: HashMap<_, BTreeSet<_>> = HashMap::new();
        let mut symbols = HashMap::new();
        for symbol in db.symbols() {
            let Some(path) = symbol
                .file
                .and_then(|file| Some((file, *paths.get(&file)?)))
            else {
                continue;
            };
            let name = symbol.name.as_str();
            declared.insert((path.0, name));
            symbols.insert(symbol.id, (path.1, name));
            if symbol.is_exported {
                exported.entry(path.1).or_default().insert(name);
            }
        }
        let mut declarations = HashMap::new();
        for reference in db.references() {
            if reference.kind == ReferenceKind::Import
                && let (Some(file), Some(target)) = (reference.file, reference.target)
                && let Some(symbol) = symbols.get(&target)
            {
                declarations.insert((file, reference.name.as_str()), *symbol);
            }
        }
        let mut imports = HashMap::new();
        for import in db.semantic_imports() {
            if let (Some(file), Some(local), Some(name)) =
                (import.file, &import.local_name, &import.imported_name)
                && let Some(module) = modules.get(&(file, import.import_path.as_str()))
            {
                let local = local.as_str();
                imports.insert(
                    (file, local),
                    Import {
                        module: *module,
                        name,
                        declaration: declarations.get(&(file, local)).copied(),
                    },
                );
            }
        }
        let handlers = db
            .entrypoint_facts()
            .iter()
            .filter(|entry| {
                entry.language.is_ts_family()
                    && matches!(
                        entry.kind,
                        EntrypointKind::HttpRoute | EntrypointKind::HttpMiddleware
                    )
            })
            .map(|entry| {
                let framework = entry.framework_id.trim_start_matches("ts.");
                (
                    entry.target_function,
                    Handler {
                        request: format!("{framework}#Request"),
                        certain: matches!(
                            entry.precision,
                            EntrypointPrecision::ResolvedStatic | EntrypointPrecision::SetupAware
                        ),
                    },
                )
            })
            .collect();
        Lowering {
            program: FlowProgram::default(),
            names,
            written_names,
            own_names: Vec::new(),
            bindings: Vec::new(),
            by_span,
            edges,
            library,
            requests,
            imports,
            declared,
            exported,
            loaded: Vec::new(),
            handlers,
            handled: Vec::new(),
            accessors: Accessors::default(),
            outside_calls: Vec::new(),
            reads: Vec::new(),
            writes: Vec::new(),
            lengths: Vec::new(),
            positions: Vec::new(),
            held: HashMap::new(),
            anywhere: Vec::new(),
            states: Vec::new(),
            used_states: HashSet::new(),
            plain: HashSet::new(),
            others: Vec::new(),
            tags: Vec::new(),
            created: Vec::new(),
            assigned: BTreeSet::new(),
            methods: BTreeMap::new(),
            unread: Vec::new(),
            iterates: false,
            unseen_writers: HashSet::new(),
            follows_packages,
        }
    }

    /// A function's name without what tells it from others of that name.
    fn written_name<'n>(&'n self, name: &'n str) -> &'n str {
        self.written_names.get(name).map_or(name, String::as_str)
    }

    /// Reports the parts of a file no body holds: what did not parse, and the
    /// calls and functions the lowering has no rule for.
    fn read_unlowered(&mut self, file: &SourceFile, mir: &ValueMir) {
        let mut unread = |line: u32, construct: &str| {
            self.unread.push(Unread {
                file: file.relative_path.clone(),
                line,
                construct: construct.to_string(),
            });
        };
        for row in &mir.output.unsupported {
            if row.construct == PARSER_RECOVERY_CONSTRUCT {
                unread(row.span.start_line, "syntax error");
            }
        }
        let line = |start: u32| {
            file.span_from_byte_range(start as usize, start as usize)
                .start_line
        };
        let lowered: BTreeSet<CallSiteId> = mir
            .output
            .operations
            .iter()
            .filter_map(|operation| match &operation.kind {
                crate::analysis_neutral::mir_op::MirOperationKind::Call { site, .. } => Some(*site),
                _ => None,
            })
            .collect();
        for (site, span) in &mir.syntax.calls {
            if !lowered.contains(site) {
                unread(line(span.start), "call");
            }
        }
        for key in mir.syntax.bodies.keys() {
            if !mir.bodies.contains_key(key) {
                unread(line(key.0), "function");
            }
        }
    }

    /// Takes the unknown value from the states that only calls polint follows set.
    fn close_states(&mut self) {
        for (id, call, stmt) in std::mem::take(&mut self.states) {
            let function = &mut self.program.functions[id as usize];
            let kind = &mut function.stmts[stmt as usize].kind;
            if let StmtKind::Store {
                value: Operand::Slot(unknown),
                ..
            } = *kind
                && !self.used_states.contains(&call)
            {
                function.unsure.outside.remove(&unknown);
                let (dst, src) = (unknown, Operand::Const(0));
                *kind = StmtKind::Copy { dst, src };
            }
        }
    }

    fn finish(mut self) -> TsFlowProgram {
        self.mark_unwritten();
        self.settle_variables();
        self.read_positions();
        self.read_lengths();
        self.name_constructors();
        self.call_accessors();
        self.close_states();
        self.state_facts();
        self.type_events();
        self.program.link();
        let mut index = ProgramIndex::new(&self.program);
        names::settle(&mut self, &index);
        let unused = exposure::settle(&mut self, &mut index);
        if self.follows_packages {
            let copies = apart::settle(&mut self.program, &index);
            index = ProgramIndex::new(&self.program);
            for (id, stmts) in &unused {
                index.bodies[*id as usize].forget(stmts);
            }
            for (copy, original) in copies {
                if let Some(stmts) = unused.get(&original) {
                    index.bodies[copy as usize].forget(stmts);
                }
            }
        }
        self.unread.sort();
        self.unread.dedup();
        TsFlowProgram {
            program: self.program,
            index,
            unread: self.unread,
            origins: Mutex::default(),
        }
    }

    /// What is true of every function: `this` is its first parameter and the first
    /// argument of each call, and a value refers to an object. The language has no
    /// address of a variable; only the cells of shared variables hold one here.
    fn state_facts(&mut self) {
        for (id, function) in self.program.functions.iter_mut().enumerate() {
            function.receiver = true;
            for (at, stmt) in function.stmts.iter().enumerate() {
                if matches!(stmt.kind, StmtKind::Call { .. }) {
                    let shape = function.unsure.calls.entry(at as u32).or_default();
                    shape.receiver = true;
                }
            }
            let cells = &function.globals;
            let class = |slot| {
                if self.plain.contains(&(id as FnId, slot)) {
                    b't'
                } else if cells.contains_key(&slot) {
                    b'.'
                } else {
                    b'o'
                }
            };
            function.classes = (0..function.slots).map(class).collect();
        }
    }

    /// A variable every body only gives constants holds one too: nothing can be
    /// written below it. Its value is still followed, since a question can ask for it
    /// by the variable's name. One they only give functions of the program holds no
    /// other.
    fn settle_variables(&mut self) {
        let held = std::mem::take(&mut self.held);
        let mut cells: HashMap<String, Option<Held>> = HashMap::new();
        for (id, function) in self.program.functions.iter().enumerate() {
            let mut copies = None;
            for stmt in &function.stmts {
                if let StmtKind::Store {
                    target: Operand::Slot(target),
                    path,
                    value,
                } = &stmt.kind
                    && path.as_slice() == [Step::Deref]
                    && let Some(cell) = function.globals.get(target)
                {
                    let seen = !self.unseen_writers.contains(&function.unit);
                    let slot = value.slot().filter(|_| seen);
                    let copies = copies.get_or_insert_with(|| copies_into(function));
                    let known = |slot| held.get(&(id as FnId, slot)).copied();
                    let now = slot.and_then(|slot| held_by(slot, copies, &known, 0));
                    let before = cells.entry(cell.clone()).or_insert(now);
                    if *before != now {
                        *before = None;
                    }
                }
            }
        }
        let others = std::mem::take(&mut self.others);
        let tags = std::mem::take(&mut self.tags);
        // The functions of hooks and tags that a shared variable holds.
        let mut asked: HashMap<(FnId, Slot), bool> = HashMap::new();
        asked.extend(others.iter().map(|(id, given, _)| ((*id, *given), false)));
        asked.extend(tags.iter().map(|(id, given, _)| ((*id, *given), false)));
        for (id, function) in self.program.functions.iter_mut().enumerate() {
            for stmt in &function.stmts {
                let StmtKind::Load {
                    dst,
                    base: Operand::Slot(base),
                    step: Step::Deref,
                } = stmt.kind
                else {
                    continue;
                };
                let cell = function.globals.get(&base);
                match cell.and_then(|cell| cells.get(cell)).copied().flatten() {
                    Some(Held::Plain) => {
                        function.unsure.text.insert(dst);
                        self.plain.insert((id as FnId, dst));
                    }
                    Some(Held::Function) => {
                        if let Some(known) = asked.get_mut(&(id as FnId, dst)) {
                            *known = true;
                        }
                    }
                    None => {}
                }
            }
        }
        for (id, given, other) in others {
            if asked[&(id, given)] {
                let function = &mut self.program.functions[id as usize];
                function.unsure.outside.remove(&other);
            }
        }
        for (id, component, other) in tags {
            if asked[&(id, component)] {
                let function = &mut self.program.functions[id as usize];
                function.unsure.open.remove(&other);
                let (dst, src) = (component, Operand::Const(0));
                function.stmts[other as usize].kind = StmtKind::Copy { dst, src };
            }
        }
    }

    /// An array pattern reads the elements at its positions. In a program that
    /// has an iterator of its own, any property can be what it yields.
    fn read_positions(&mut self) {
        let positions = std::mem::take(&mut self.positions);
        if !self.iterates {
            return;
        }
        for (function, (base, dst, pos)) in positions {
            let function = &mut self.program.functions[function as usize];
            function.unsure.may.insert(function.stmts.len() as u32);
            let step = Step::Property;
            let kind = StmtKind::Load { dst, base, step };
            function.stmts.push(Stmt { kind, pos });
        }
    }

    /// The first parameter of a handler of a tag is an event, unless its written
    /// type says more.
    fn type_events(&mut self) {
        for name in std::mem::take(&mut self.handled) {
            if let Some(id) = self.program.by_name.get(&name) {
                let types = &mut self.program.functions[*id as usize].param_types;
                if let Some(event) = types.get_mut(1).filter(|written| written.is_empty()) {
                    *event = "react#Event".to_string();
                }
            }
        }
    }

    /// `length` is a number, unless the program gives an object a property of
    /// that name.
    fn read_lengths(&mut self) {
        let Some(length) = self.program.known_symbol("length") else {
            return;
        };
        for (function, (base, object, dst, pos)) in std::mem::take(&mut self.lengths) {
            let function = &mut self.program.functions[function as usize];
            for (dst, base, step) in [
                (object, base, Step::Deref),
                (dst, Operand::Slot(object), Step::Field(length)),
            ] {
                let stmt = function.stmts.len() as u32;
                function.unsure.may.insert(stmt);
                let kind = StmtKind::Load { dst, base, step };
                function.stmts.push(Stmt { kind, pos });
            }
        }
    }

    /// An object's `constructor` is its class. Only a program that reads one by
    /// that name needs it.
    fn name_constructors(&mut self) {
        let Some(constructor) = self.program.known_symbol("constructor") else {
            return;
        };
        for (function, (object, class, pos)) in std::mem::take(&mut self.created) {
            let function = &mut self.program.functions[function as usize];
            function.unsure.may.insert(function.stmts.len() as u32);
            let kind = StmtKind::Store {
                target: Operand::Slot(object),
                path: vec![Step::Deref, Step::Field(constructor)],
                value: class,
            };
            function.stmts.push(Stmt { kind, pos });
        }
    }

    /// A cell no body writes says nothing about what the other file exports.
    fn mark_unwritten(&mut self) {
        let mut written = HashSet::new();
        for function in &self.program.functions {
            for stmt in &function.stmts {
                if let StmtKind::Store {
                    target: Operand::Slot(target),
                    ..
                } = &stmt.kind
                {
                    written.extend(function.globals.get(target).cloned());
                }
            }
        }
        for (function, slot, cell) in std::mem::take(&mut self.loaded) {
            if !written.contains(&cell) {
                let function = &mut self.program.functions[function as usize];
                function.unsure.outside.insert(slot);
            }
        }
    }

    /// Reading a property that a getter of its name defines may run the getter,
    /// and writing it a setter. The accessors of one name share a body that
    /// calls them all, so a read adds one call however many there are.
    fn call_accessors(&mut self) {
        let accessors = std::mem::take(&mut self.accessors);
        for bodies in accessors.getters.values().chain(accessors.setters.values()) {
            self.outside_calls.extend(bodies.iter().cloned());
        }
        let getters = self.share_accessors("get", &accessors.getters, 1);
        let setters = self.share_accessors("set", &accessors.setters, 2);
        let mut calls = Vec::new();
        for read in &self.reads {
            if let Some(getter) = getters.of(read.field) {
                let pos =
                    self.program.functions[read.function as usize].stmts[read.stmt as usize].pos;
                let call = accessor_call(vec![getter], vec![read.base], Some(read.dst));
                calls.push((read.function, call, pos));
            }
        }
        for write in &self.writes {
            if let Some(setter) = setters.of(write.field) {
                let call = accessor_call(vec![setter], vec![write.base, write.value], None);
                calls.push((write.function, call, write.pos));
            }
        }
        for (function, kind, pos) in calls {
            self.program.functions[function as usize]
                .stmts
                .push(Stmt { kind, pos });
        }
    }

    /// Adds a shared body for each accessor name, for the accessors with a
    /// computed name, and for all of them.
    fn share_accessors(&mut self, kind: &str, accessors: &Bodies, params: u32) -> SharedAccessors {
        let mut shared = SharedAccessors::default();
        if accessors.is_empty() {
            return shared;
        }
        let mut all = Vec::new();
        // The computed names come first.
        for (name, bodies) in accessors {
            let own = match name {
                Some(name) => format!("{kind} {}", self.program.symbols[*name as usize]),
                None => format!("{kind} [computed]"),
            };
            let mut callees = bodies.clone();
            if name.is_some() {
                callees.extend(shared.computed.clone());
            }
            self.share_accessor(&own, callees, params);
            all.push(own.clone());
            match name {
                Some(name) => {
                    shared.named.insert(*name, own);
                }
                None => shared.computed = Some(own),
            }
        }
        let any = format!("{kind} [any]");
        self.share_accessor(&any, all, params);
        shared.any = Some(any);
        shared
    }

    /// A body without source text that passes its arguments to every callee and
    /// returns what they give.
    fn share_accessor(&mut self, name: &str, callees: Vec<String>, params: u32) {
        let result = params;
        let args = (0..params).map(Operand::Slot).collect();
        let pos = Pos::default();
        self.program.add(FlowFunction {
            name: name.to_string(),
            unit: name.to_string(),
            results: 1,
            params: (0..params).collect(),
            param_types: vec![String::new(); params as usize],
            slots: params + 1,
            stmts: vec![
                Stmt {
                    kind: accessor_call(callees, args, Some(result)),
                    pos,
                },
                Stmt {
                    kind: StmtKind::Return {
                        values: vec![Operand::Slot(result)],
                    },
                    pos,
                },
            ],
            ..FlowFunction::default()
        });
    }
}

/// The slots each slot is a copy of, and none for one that gets a value another way.
fn copies_into(function: &FlowFunction) -> HashMap<Slot, Option<Vec<Slot>>> {
    let mut copies: HashMap<Slot, Option<Vec<Slot>>> = HashMap::new();
    for stmt in &function.stmts {
        match stmt.kind {
            StmtKind::Copy {
                dst,
                src: Operand::Slot(src),
            } => {
                let sources = copies.entry(dst).or_insert_with(|| Some(Vec::new()));
                if let Some(sources) = sources {
                    sources.push(src);
                }
            }
            StmtKind::Load { dst, .. }
            | StmtKind::Alloc { dst }
            | StmtKind::Alias { dst, .. }
            | StmtKind::Closure { dst, .. }
            | StmtKind::Call { dst: Some(dst), .. } => {
                copies.insert(dst, None);
            }
            _ => {}
        }
    }
    copies
}

/// What a slot holds, through a few copies: one side of `a || b` is a copy.
fn held_by(
    slot: Slot,
    copies: &HashMap<Slot, Option<Vec<Slot>>>,
    known: &impl Fn(Slot) -> Option<Held>,
    depth: usize,
) -> Option<Held> {
    if let Some(held) = known(slot) {
        return Some(held);
    }
    let sources = copies.get(&slot)?.as_ref().filter(|_| depth < 8)?;
    let mut held = sources
        .iter()
        .map(|source| held_by(*source, copies, known, depth + 1));
    let first = held.next()??;
    held.all(|next| next == Some(first)).then_some(first)
}

/// The shared bodies for the accessors of one kind.
#[derive(Default)]
struct SharedAccessors {
    named: BTreeMap<Sym, String>,
    computed: Option<String>,
    any: Option<String>,
}

impl SharedAccessors {
    /// The body to call for a property's name, or for a name that is not known.
    fn of(&self, field: Option<Sym>) -> Option<String> {
        match field {
            Some(name) => self.named.get(&name).or(self.computed.as_ref()).cloned(),
            None => self.any.clone(),
        }
    }
}

fn accessor_call(accessors: Vec<String>, args: Vec<Operand>, dst: Option<Slot>) -> StmtKind {
    StmtKind::Call {
        dst,
        callees: accessors.into_iter().map(Callee::External).collect(),
        algorithm: Algorithm::Cha,
        builtin: None,
        closure: None,
        args,
        mode: CallMode::Call,
        interface: None,
    }
}
