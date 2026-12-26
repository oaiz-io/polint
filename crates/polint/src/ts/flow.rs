//! TypeScript and JavaScript functions as flow programs: one body at a time,
//! from MIR lowered with its value moves, with callees from the refined call
//! graph.
//!
//! A value the translation cannot follow is never dropped. Where it goes in, it
//! is passed to an open call or a named construct; where it can come out, the
//! slot is marked as coming from outside. The solver reports both.

mod body;
mod definitions;
mod exposure;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rayon::prelude::*;

use crate::analysis_api::{ReferenceKind, SourceFile, is_synthetic_ts_js_module_function};
use crate::analysis_neutral::AnalysisHost;
use crate::analysis_neutral::entrypoints::facts::{EntrypointKind, EntrypointPrecision};
use crate::analysis_neutral::ids::CallSiteId;
use crate::analysis_neutral::lowering_index::LoweringIndex;
use crate::analysis_neutral::refined_calls::facts::RefinedCallEdgeFact;
use crate::analysis_neutral::taint::index::ProgramIndex;
use crate::analysis_neutral::taint::ir::{
    Algorithm, CallMode, Callee, FlowProgram, FnId, Operand, Pos, Slot, Step, Stmt, StmtKind, Sym,
};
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
}

/// What every body's translation reads, and what it leaves for the end.
struct Lowering<'db> {
    program: FlowProgram,
    /// Each function's name in the flow program.
    names: HashMap<FunctionId, String>,
    by_span: HashMap<(FileId, Bytes), FunctionId>,
    /// The call graph's rows for each call, by where the call is written.
    edges: HashMap<(FileId, Bytes, FunctionId), Vec<&'db RefinedCallEdgeFact>>,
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
    accessors: Accessors,
    reads: Vec<PropertyRead>,
    writes: Vec<PropertyWrite>,
    lengths: Vec<(FnId, Length)>,
    /// Properties some statement assigns, so a read may see the new value.
    assigned: BTreeSet<Sym>,
    /// Each class's methods, by the class's name.
    methods: BTreeMap<String, Vec<String>>,
    unread: Vec<Unread>,
}

/// A requested module: its specifier without `node:`, and the scanned file it
/// resolves to.
#[derive(Clone, Copy)]
struct Module<'db> {
    name: &'db str,
    file: Option<&'db str>,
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

/// The bodies that run when a property of a name is read or written.
#[derive(Default)]
struct Accessors {
    getters: BTreeMap<Sym, Vec<String>>,
    setters: BTreeMap<Sym, Vec<String>>,
}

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
            let mut name = format!("{path}#{short}");
            if taken.contains(&name) {
                name = format!("{name}@{}", function.span.start_byte);
            }
            taken.insert(name.clone());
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
        let mut requests = HashMap::new();
        let mut modules = HashMap::new();
        for import in db.imports() {
            let module = Module {
                name: import.path.strip_prefix("node:").unwrap_or(&import.path),
                file: targets.get(&import.id).copied(),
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
        let mut program = FlowProgram::default();
        program.strict = true;
        Lowering {
            program,
            names,
            by_span,
            edges,
            requests,
            imports,
            declared,
            exported,
            loaded: Vec::new(),
            handlers,
            accessors: Accessors::default(),
            reads: Vec::new(),
            writes: Vec::new(),
            lengths: Vec::new(),
            assigned: BTreeSet::new(),
            methods: BTreeMap::new(),
            unread: Vec::new(),
        }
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

    fn finish(mut self) -> TsFlowProgram {
        self.mark_unwritten();
        self.read_lengths();
        self.call_accessors();
        self.program.link();
        let index = ProgramIndex::new(&self.program);
        exposure::settle(&mut self, &index);
        self.unread.sort();
        self.unread.dedup();
        TsFlowProgram {
            program: self.program,
            index,
            unread: self.unread,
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
    /// and writing it a setter.
    fn call_accessors(&mut self) {
        if self.accessors.getters.is_empty() && self.accessors.setters.is_empty() {
            return;
        }
        let mut calls = Vec::new();
        for read in &self.reads {
            for getter in named(&self.accessors.getters, read.field) {
                let pos =
                    self.program.functions[read.function as usize].stmts[read.stmt as usize].pos;
                let call = accessor_call(getter, vec![read.base], Some(read.dst));
                calls.push((read.function, call, pos));
            }
        }
        for write in &self.writes {
            for setter in named(&self.accessors.setters, write.field) {
                let call = accessor_call(setter, vec![write.base, write.value], None);
                calls.push((write.function, call, write.pos));
            }
        }
        for (function, kind, pos) in calls {
            self.program.functions[function as usize]
                .stmts
                .push(Stmt { kind, pos });
        }
    }
}

/// The accessors of a property's name, or of any name for an unknown one.
fn named(
    accessors: &BTreeMap<Sym, Vec<String>>,
    field: Option<Sym>,
) -> impl Iterator<Item = &String> {
    accessors
        .iter()
        .filter(move |(name, _)| field.is_none_or(|field| field == **name))
        .flat_map(|(_, bodies)| bodies)
}

fn accessor_call(accessor: &str, args: Vec<Operand>, dst: Option<Slot>) -> StmtKind {
    StmtKind::Call {
        dst,
        callees: vec![Callee::External(accessor.to_string())],
        algorithm: Algorithm::Cha,
        builtin: None,
        closure: None,
        args,
        mode: CallMode::Call,
        interface: None,
    }
}
