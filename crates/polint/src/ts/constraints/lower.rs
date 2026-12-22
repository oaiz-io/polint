//! The walker that lowers one file's syntax and scopes into flow rows.
//!
//! Every expression is lowered: a construct the rows model gets its rows, and
//! any other operation gives an open value and passes its operands to the
//! sink. The rows are flow-insensitive, so a binding holds every value any
//! assignment gives it. Constructs whose bindings the scopes cannot resolve
//! (`with`, a direct `eval`) and syntax the walker does not know (V8
//! intrinsics, auto-accessors) stop the walk, and the file is not lowered.

mod factories;
mod jsx;
mod platform;
mod required;
mod wrappers;

/// The arguments an implicit derived constructor hands to its parent one to
/// one; any past them reach the parent through its rest array.
const IMPLICIT_FORWARDED: u8 = 8;

use std::collections::{BTreeMap, BTreeSet};

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, ArrayExpression, ArrayExpressionElement, ArrowFunctionExpression,
    AssignmentExpression, AssignmentOperator, AssignmentTarget, AssignmentTargetMaybeDefault,
    AssignmentTargetPattern, AssignmentTargetProperty, BinaryExpression, BinaryOperator,
    BindingPattern, CallExpression, ChainElement, Class, ClassElement, Declaration,
    ExportDefaultDeclarationKind, Expression, ForStatementInit, ForStatementLeft, FormalParameters,
    Function, FunctionType, IdentifierReference, ImportDeclarationSpecifier, LogicalOperator,
    MemberExpression, MethodDefinitionKind, ModuleDeclaration, ModuleExportName, NewExpression,
    ObjectExpression, ObjectProperty, ObjectPropertyKind, Program, PropertyKey, PropertyKind,
    SimpleAssignmentTarget, Statement, TSModuleDeclaration, TSModuleDeclarationBody,
    TSModuleDeclarationName, TSModuleReference, TaggedTemplateExpression, UnaryOperator,
    UpdateExpression, VariableDeclaration, VariableDeclarationKind,
};
use oxc_semantic::{AstNodes, ScopeId, Scoping, SemanticBuilder};
use oxc_span::{GetSpan, Span};

use super::described::SNAPSHOT_SOURCE;
use super::{
    ANY_GETTER, ANY_SETTER, CALLEE_ELEMENTS, DYNAMIC_VALUE, FlowCall, FlowObject, FlowRequest,
    FlowRow, FlowSpan, FlowVar, FunctionExtent, GETTER_PREFIX, Intrinsic, Invocable, KEYED_MEMBER,
    LoweredFunction, Rewrite, SETTER_PREFIX, TsValueFlows,
};
use crate::analysis_api::{ImportSyntax, SourceFile};
use crate::ts::parse::parse_ts_file;
use crate::ts::sealed_bindings::{
    DynamicScope, bindings_written_by_block_functions, dynamic_scope, is_direct_eval,
};
use crate::ts::spans::{
    normalized_call_expression_span, normalized_new_expression_span,
    normalized_tagged_template_span,
};
use crate::ts::{class_method_function_span, object_method_function_span};

/// Parses and lowers one file. A file that does not parse completely is not
/// lowered.
pub(crate) fn lower_ts_source_value_flows(file: &SourceFile) -> TsValueFlows {
    let allocator = Allocator::default();
    let parsed = parse_ts_file(&allocator, file);
    if parsed.is_catastrophic() || !parsed.fully_parsed {
        return TsValueFlows::default();
    }
    let semantic = SemanticBuilder::new().build(parsed.program()).semantic;
    lower_ts_program_value_flows(
        file.source.as_ref(),
        parsed.program(),
        semantic.scoping(),
        semantic.nodes(),
    )
}

/// Lowers a fully parsed program with its scopes.
pub(crate) fn lower_ts_program_value_flows(
    source: &str,
    program: &Program<'_>,
    scoping: &Scoping,
    nodes: &AstNodes<'_>,
) -> TsValueFlows {
    let mut lowerer = Lowerer {
        source,
        scoping,
        nodes,
        jsx: &crate::ts::jsx::Runtime::read(program, source),
        flows: TsValueFlows::default(),
        next_temp: 0,
        frames: Vec::new(),
        aborted: false,
        bodied: BTreeSet::new(),
        bodiless: BTreeSet::new(),
        constants: BTreeMap::new(),
        symbol_keys: BTreeSet::new(),
        copy_sources: BTreeMap::new(),
        mapped_arguments: BTreeMap::new(),
        field_sources: BTreeMap::new(),
        literal_methods: BTreeMap::new(),
        data_literals: BTreeSet::new(),
        spreads: BTreeMap::new(),
        intrinsics: BTreeMap::new(),
        intrinsic_fields: BTreeSet::new(),
        legacy_accessors: false,
        array_unions: BTreeMap::new(),
        classes: Vec::new(),
        private_scopes: Vec::new(),
        root_versions: BTreeMap::new(),
        block_function_written: BTreeSet::new(),
        early_returns: early_returns(nodes),
        dynamic: dynamic_scope(program, scoping, nodes),
        wrappers: BTreeMap::new(),
        extents: Vec::new(),
    };
    // A direct eval may write a wrapper's binding: such a call is answered
    // as any other.
    lowerer.wrappers = wrappers::top_level_wrappers(program, scoping)
        .into_iter()
        .filter(|(symbol, _)| {
            !lowerer
                .dynamic
                .bindings()
                .iter()
                .any(|written| written.index() as u32 == *symbol)
        })
        .collect();
    lowerer.flows.esm = program.body.iter().any(|statement| {
        matches!(
            statement.as_module_declaration(),
            Some(
                ModuleDeclaration::ImportDeclaration(_)
                    | ModuleDeclaration::ExportAllDeclaration(_)
                    | ModuleDeclaration::ExportDefaultDeclaration(_)
                    | ModuleDeclaration::ExportNamedDeclaration(_)
            )
        )
    });
    // A block function also writes the same-named binding of its function
    // scope when its block runs, which no reference shows: the binding may
    // hold a value the rows do not describe.
    let block_written = bindings_written_by_block_functions(scoping, nodes);
    for &symbol in &block_written {
        let local = lowerer.local(symbol);
        if !lowerer.aborted {
            lowerer.copy(local, FlowVar::Open);
        }
    }
    lowerer.block_function_written = block_written;
    // A `with` body may read an object property for any name of the file. A
    // direct eval may write the bindings its code names, and exposes what
    // they hold to its code.
    if lowerer.dynamic.whole_file() {
        lowerer.abort();
    }
    // An eval that may name the module wrapper may rewrite `module` and
    // `exports` and the objects they hold, and what `require` returns.
    if lowerer.dynamic.opens_wrapper() && !lowerer.aborted {
        for wrapper in [FlowVar::Module, FlowVar::Exports] {
            lowerer.copy(wrapper, FlowVar::Open);
            lowerer.rewrite(wrapper);
        }
    }
    let written = lowerer.dynamic.bindings().clone();
    let exposed = lowerer.dynamic.exposed().clone();
    for symbol in written.union(&exposed) {
        let local = lowerer.local(*symbol);
        if !lowerer.aborted {
            if written.contains(symbol) {
                lowerer.copy(local, FlowVar::Open);
            }
            lowerer.rewrite(local);
        }
    }
    lowerer.body_statements(&program.body);
    lowerer.finish()
}

/// A function whose body is being lowered.
struct Frame {
    span: FlowSpan,
    /// Arrow functions inherit `this` and `arguments` from the enclosing function.
    arrow: bool,
    /// Declared formal parameter count (used for mapped `arguments` sync).
    params: u8,
    /// Lowered signature parameter count; expands to include synthetic positional
    /// slots when `arguments` is read without an explicit rest parameter.
    effective_params: u8,
    /// Whether `arguments` was read in this function.
    arguments_opened: bool,
    /// Whether reading `arguments` without an explicit rest parameter registered
    /// a synthetic rest sink for this function.
    arguments_rest: bool,
    /// Repeated reads, including in arrows, expose one object per invocation.
    arguments_object: Option<FlowVar>,
    maps_arguments: bool,
    /// Whether the function has a rest parameter.
    rest: bool,
    returned_field: Option<&'static str>,
    normalized_arrays: BTreeSet<FlowVar>,
    /// Current RHS values of ordered mutable locals in this executing frame.
    versions: BTreeMap<u32, FlowVar>,
}

/// Where an assignment writes.
enum Place {
    Var(FlowVar),
    Field {
        base: FlowVar,
        field: Box<str>,
    },
    /// A field whose key the rows do not know, of `base`. `computed` when
    /// the key is an expression the rows cannot fold (`o[k]`), rather than
    /// `__proto__` or a field written through `super`.
    UnknownField {
        base: FlowVar,
        computed: bool,
    },
    /// A global binding: code the rows do not describe reads it.
    Global,
}

/// The home object of the code being lowered: a class, or an object literal
/// for its methods. `super` reads the current
/// prototype of the constructor or of its prototype object, not the class the
/// `extends` clause named: `Object.setPrototypeOf` and `__proto__` replace it.
struct ClassFrame {
    constructor: FlowVar,
    prototype: FlowVar,
    static_member: bool,
}

struct SpreadSnapshot {
    source: FlowVar,
    stores: std::ops::Range<usize>,
}

struct Lowerer<'s> {
    jsx: &'s crate::ts::jsx::Runtime<'s>,
    source: &'s str,
    scoping: &'s Scoping,
    nodes: &'s AstNodes<'s>,
    flows: TsValueFlows,
    next_temp: u32,
    constants: BTreeMap<u32, String>,
    symbol_keys: BTreeSet<oxc_semantic::SymbolId>,
    copy_sources: BTreeMap<FlowVar, Vec<FlowVar>>,
    /// The simple parameters aliased by a non-strict arguments object.
    mapped_arguments: BTreeMap<FlowVar, (FlowSpan, u8)>,
    field_sources: BTreeMap<FlowVar, BTreeMap<Box<str>, Vec<FlowVar>>>,
    /// Array method names supplied by a literal itself, before possible writes.
    literal_methods: BTreeMap<FlowVar, BTreeSet<Box<str>>>,
    /// Fresh literal temporaries with a complete list of own data keys.
    data_literals: BTreeSet<FlowVar>,
    spreads: BTreeMap<FlowVar, Vec<SpreadSnapshot>>,
    intrinsics: BTreeMap<FlowVar, Intrinsic>,
    intrinsic_fields: BTreeSet<Box<str>>,
    legacy_accessors: bool,
    array_unions: BTreeMap<FlowVar, FlowVar>,
    classes: Vec<ClassFrame>,
    /// Lexical private-name scopes by declaring class span, separate from the
    /// current method's `super` home object.
    private_scopes: Vec<(FlowSpan, BTreeSet<Box<str>>)>,
    /// Current RHS values of ordered mutable locals at program top level.
    root_versions: BTreeMap<u32, FlowVar>,
    /// Bindings implicitly written by hoisted block-scoped functions.
    block_function_written: BTreeSet<oxc_semantic::SymbolId>,
    /// Functions that can return before their last statement.
    early_returns: BTreeSet<oxc_semantic::NodeId>,
    frames: Vec<Frame>,
    /// What the file's `with` statements and direct `eval` calls reach.
    dynamic: DynamicScope,
    aborted: bool,
    /// Function declarations with a body, by symbol.
    bodied: BTreeSet<u32>,
    /// Function declarations without one (`declare`, overload signatures).
    bodiless: BTreeSet<u32>,
    /// The top-level wrapper functions of the file, by symbol; see
    /// [`wrappers`].
    wrappers: BTreeMap<u32, wrappers::Wrapper>,
    /// The extent of every function and arrow lowered, with its scope.
    extents: Vec<(FunctionExtent, ScopeId)>,
}

/// The field that holds the members of a class the rows cannot read by name:
/// accessors, and methods under a computed key that is not a literal.
const UNNAMED_MEMBER: &str = "$member";

/// The field that holds the members of an object under symbol keys. A read
/// by a string key never finds one.
const SYMBOL_KEY: &str = "$symbol";

/// The field that holds the getter (or the setter) of `field`: a read of
/// `field` from an object that has one runs it.
pub(super) fn accessor_field(getter: bool, field: &str) -> Box<str> {
    format!(
        "{}{field}",
        if getter { GETTER_PREFIX } else { SETTER_PREFIX }
    )
    .into()
}

fn flow_span(span: Span) -> FlowSpan {
    (span.start, span.end)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StoreKind {
    Own,
    Possible,
    /// Synthetic slots and snapshot copies bypass the local field index.
    Unindexed,
}

impl Lowerer<'_> {
    fn finish(mut self) -> TsValueFlows {
        let mut preamble = vec![
            FlowRow::Alloc {
                dst: FlowVar::Namespace,
                object: FlowObject::Namespace,
            },
            FlowRow::Alloc {
                dst: FlowVar::Module,
                object: FlowObject::Module,
            },
            FlowRow::Alloc {
                dst: FlowVar::Exports,
                object: FlowObject::Exports,
            },
        ];
        let replaces_exports = self.flows.rows.iter().any(|row| matches!(row, FlowRow::Store {base: FlowVar::Module, field, ..} if field.as_ref() == "exact:exports"));
        if self.flows.esm || !replaces_exports {
            preamble.push(FlowRow::Store {
                possible: false,
                base: FlowVar::Module,
                field: "exact:exports".into(),
                src: if self.flows.esm {
                    FlowVar::Namespace
                } else {
                    FlowVar::Exports
                },
            });
        }
        if !self.flows.esm {
            let exported = self.load(FlowVar::Module, "exact:exports".into());
            self.store(FlowVar::Namespace, "exact:default".into(), exported);
            self.store(FlowVar::Namespace, "$proto".into(), exported);
        }
        // The body's rows move down by the preamble's.
        let shift = preamble.len();
        for (extent, _) in &mut self.extents {
            extent.rows = extent.rows.start + shift..extent.rows.end + shift;
        }
        preamble.append(&mut self.flows.rows);
        self.flows.rows = preamble;
        let bodiless = std::mem::take(&mut self.bodiless);
        let bodied = std::mem::take(&mut self.bodied);
        for &symbol in bodiless.difference(&bodied) {
            self.copy(FlowVar::Local(symbol), FlowVar::Open);
        }
        if self.aborted {
            return TsValueFlows::default();
        }
        self.flows.temps = self.next_temp;
        self.flows.factories = factories::factories(&self.flows, &self.extents, self.scoping);
        self.flows.lowered = true;
        self.flows
    }

    /// Where the lists of the file stand: the start or the end of an extent.
    fn mark(&self) -> FunctionExtent {
        let flows = &self.flows;
        FunctionExtent {
            span: (0, 0),
            rows: flows.rows.len()..flows.rows.len(),
            calls: flows.calls.len()..flows.calls.len(),
            functions: flows.functions.len()..flows.functions.len(),
            rests: flows.rests.len()..flows.rests.len(),
            required: flows.required.len()..flows.required.len(),
            rewritten: flows.rewritten.len()..flows.rewritten.len(),
            intrinsic_roots: flows.intrinsic_roots.len()..flows.intrinsic_roots.len(),
            temps: self.next_temp..self.next_temp,
            locals: Vec::new(),
        }
    }

    /// Records the extent of the function at `span`, lowered since `start`.
    fn close_extent(&mut self, span: FlowSpan, scope: Option<ScopeId>, start: FunctionExtent) {
        let Some(scope) = scope else {
            return;
        };
        let end = self.mark();
        self.extents.push((
            FunctionExtent {
                span,
                rows: start.rows.start..end.rows.end,
                calls: start.calls.start..end.calls.end,
                functions: start.functions.start..end.functions.end,
                rests: start.rests.start..end.rests.end,
                required: start.required.start..end.required.end,
                rewritten: start.rewritten.start..end.rewritten.end,
                intrinsic_roots: start.intrinsic_roots.start..end.intrinsic_roots.end,
                temps: start.temps.start..end.temps.end,
                locals: Vec::new(),
            },
            scope,
        ));
    }

    fn abort(&mut self) -> FlowVar {
        self.aborted = true;
        FlowVar::Open
    }

    fn request(&mut self, specifier: &str, syntax: ImportSyntax, namespace: bool) -> FlowVar {
        let index = self
            .flows
            .requests
            .iter()
            .position(|request| request.specifier.as_ref() == specifier && request.syntax == syntax)
            .unwrap_or_else(|| {
                self.flows.requests.push(FlowRequest {
                    specifier: specifier.into(),
                    syntax,
                });
                self.flows.requests.len() - 1
            }) as u32;
        if namespace {
            FlowVar::RequestNamespace(index)
        } else {
            FlowVar::RequestModule(index)
        }
    }

    fn temp(&mut self) -> FlowVar {
        let temp = FlowVar::Temp(self.next_temp);
        self.next_temp = self.next_temp.saturating_add(1);
        temp
    }

    fn copy(&mut self, dst: FlowVar, src: FlowVar) {
        debug_assert!(!matches!(
            dst,
            FlowVar::Open | FlowVar::Outside | FlowVar::Prim
        ));
        if dst != src {
            self.copy_sources.entry(dst).or_default().push(src);
            self.flows.rows.push(FlowRow::Copy { dst, src });
        }
    }

    fn sink(&mut self, value: FlowVar) {
        if !matches!(
            value,
            FlowVar::Prim | FlowVar::Open | FlowVar::Outside | FlowVar::Sink
        ) {
            self.flows.rows.push(FlowRow::Copy {
                dst: FlowVar::Sink,
                src: value,
            });
        }
    }

    /// Lets `object` escape because the package writes it in a way the rows
    /// cannot name: under a computed key, from a source of unknown shape,
    /// through an accessor or a decorator. The objects it holds are recorded
    /// as rewritten, so that an unknown value in one of their fields is not
    /// taken for something only outside code could have put there.
    fn rewrite(&mut self, object: FlowVar) {
        if !matches!(
            object,
            FlowVar::Prim | FlowVar::Open | FlowVar::Outside | FlowVar::Sink
        ) {
            self.flows.rewritten.push((object, Rewrite::Object));
        }
        self.sink(object);
    }

    /// JSX factories and iterator consumers can run application code
    /// without an explicit call that binds the values they receive.
    fn consume(&mut self, value: FlowVar) {
        if !matches!(
            value,
            FlowVar::Prim | FlowVar::Open | FlowVar::Outside | FlowVar::Sink
        ) {
            self.flows.rewritten.push((value, Rewrite::Consumer));
            self.sink(value);
        }
    }

    /// Keep a write through an unknown key distinct from losing shape
    /// information about an object literal. Its destination can also
    /// be an input returned by an outside call.
    fn computed_write(&mut self, base: FlowVar) {
        self.flows.rewritten.push((base, Rewrite::Computed));
        self.sink(base);
    }

    fn join(&mut self, left: FlowVar, right: FlowVar) -> FlowVar {
        if left == right {
            return left;
        }
        let joined = self.temp();
        self.copy(joined, left);
        self.copy(joined, right);
        joined
    }

    fn load(&mut self, base: FlowVar, field: Box<str>) -> FlowVar {
        let dst = self.temp();
        self.track_intrinsic_read(dst, base, &field);
        // All symbol keys share a slot. Even a single stored function
        // can belong to a different symbol than the one being read.
        if &*field == SYMBOL_KEY {
            self.copy(dst, FlowVar::Open);
        }
        if &*field == "exact:__proto__" {
            // The inherited accessor returns the receiver's prototype.
            // An own data property can shadow it, so keep both paths open.
            let prototype = self.load(base, "$proto".into());
            self.copy(dst, prototype);
            self.copy(dst, FlowVar::Open);
        }
        self.flows.rows.push(FlowRow::Load { dst, base, field });
        dst
    }

    fn open_iteration(&mut self, base: FlowVar) {
        // Keep this out of the literal index. An iterator override
        // does not imply that the receiver is an array.
        self.emit_store(base, "$array".into(), FlowVar::Open, StoreKind::Unindexed);
    }

    /// Arrays can supply indexed writes in addition to the element union.
    /// A property written on a Map or Set does not add a collection entry.
    fn iteration_elements(&mut self, base: FlowVar) -> FlowVar {
        let elements = self.load(base, "$elements".into());
        self.flows
            .intrinsic_roots
            .push((elements, Intrinsic::IterationSource(base)));
        elements
    }

    /// An iterator can yield unknown values without changing the array's
    /// numeric contents. Only iterator consumers need the extra alternative.
    fn iteration_values(&mut self, base: FlowVar) -> FlowVar {
        let elements = self.iteration_elements(base);
        let marker = self.load(base, "$array".into());
        self.join(elements, marker)
    }

    fn store(&mut self, base: FlowVar, field: Box<str>, src: FlowVar) {
        self.store_value(base, field, src, StoreKind::Own);
    }

    fn store_value(&mut self, base: FlowVar, field: Box<str>, src: FlowVar, kind: StoreKind) {
        if !self.intrinsics.is_empty()
            && (field.starts_with("exact:") || &*field == SYMBOL_KEY)
            && !self.intrinsic_fields.contains(&field)
            && (self.intrinsics.contains_key(&src)
                || (self.copy_sources.contains_key(&src)
                    && self
                        .sources(src)
                        .iter()
                        .any(|v| self.intrinsics.contains_key(v))))
        {
            self.intrinsic_fields.insert(field.clone());
        }
        if &*field == SYMBOL_KEY {
            // The runtime reads symbol-keyed members itself (`instanceof`,
            // `for…of`) and calls them with values of its own. A replacement
            // iterator can yield values unrelated to the numeric slots.
            self.open_iteration(base);
            // A symbol method can run with its holder as the receiver,
            // for example when an iterator yields this.items.
            if let FlowVar::Function(span) = src {
                self.copy(FlowVar::This(span), base);
            }
            self.sink(src);
        }
        if field.starts_with(GETTER_PREFIX) {
            self.emit_store(base, ANY_GETTER.into(), src, StoreKind::Unindexed);
        } else if field.starts_with(SETTER_PREFIX) {
            self.emit_store(base, ANY_SETTER.into(), src, StoreKind::Unindexed);
        }
        self.emit_store(base, field, src, kind);
    }

    fn emit_store(&mut self, base: FlowVar, field: Box<str>, src: FlowVar, kind: StoreKind) {
        // A numeric property below contributes to the same union but has
        // its own loadable slot. Only standalone stores need a fallback.
        if matches!(field.as_ref(), "$elements" | super::NUMERIC_ELEMENTS) {
            self.flows.rewritten.push((base, Rewrite::Unpositioned));
        }
        let numeric = field
            .strip_prefix("exact:")
            .is_some_and(|key| key.parse::<usize>().is_ok());
        self.store_slot(base, field, src, kind);
        if numeric {
            self.store_slot(base, super::NUMERIC_ELEMENTS.into(), src, kind);
        }
    }

    fn store_slot(&mut self, base: FlowVar, field: Box<str>, src: FlowVar, kind: StoreKind) {
        if kind != StoreKind::Unindexed {
            let key = if field.as_ref() == super::NUMERIC_ELEMENTS {
                "$elements".into()
            } else {
                field.clone()
            };
            self.field_sources
                .entry(base)
                .or_default()
                .entry(key)
                .or_default()
                .push(src);
        }
        self.flows.rows.push(FlowRow::Store {
            base,
            field,
            src,
            possible: kind == StoreKind::Possible,
        });
    }

    fn current_versions(&self) -> &BTreeMap<u32, FlowVar> {
        self.frames
            .last()
            .map_or(&self.root_versions, |frame| &frame.versions)
    }

    fn current_versions_mut(&mut self) -> &mut BTreeMap<u32, FlowVar> {
        self.frames
            .last_mut()
            .map_or(&mut self.root_versions, |frame| &mut frame.versions)
    }

    fn current_local_version(&self, symbol: u32) -> Option<FlowVar> {
        self.current_versions().get(&symbol).copied()
    }

    /// Returns the enclosing `CallExpression` node id if `fn_node` is a single-run
    /// immediately invoked function or arrow literal (not async, not a generator,
    /// not self-recursive, and not optional-chained).
    fn immediate_iife_call(
        &self,
        fn_node: oxc_semantic::NodeId,
        fn_span: Span,
    ) -> Option<oxc_semantic::NodeId> {
        let mut cur = fn_node;
        loop {
            let parent = self.nodes.parent_id(cur);
            if parent == cur {
                return None;
            }
            match self.nodes.kind(parent) {
                oxc_ast::AstKind::ParenthesizedExpression(_) => cur = parent,
                oxc_ast::AstKind::CallExpression(call) => {
                    if !call.optional && call.callee.get_inner_expression().span() == fn_span {
                        return Some(parent);
                    }
                    return None;
                }
                _ => return None,
            }
        }
    }

    /// Whether an immediately called function runs once, to its end, where it
    /// stands: it is neither async nor a generator and cannot call itself.
    fn runs_in_place(&self, function: &Function<'_>) -> bool {
        !function.r#async
            && !function.generator
            && function
                .id
                .as_ref()
                .and_then(|id| id.symbol_id.get())
                .is_none_or(|id| self.scoping.get_resolved_reference_ids(id).is_empty())
    }

    /// True when every write to `symbol` is a direct `=` assignment in statement
    /// order within the declaring frame (or a single-run IIFE there), with no
    /// loop back-edge, deferred writer, dynamic scope, redeclaration,
    /// block-function write, or jump that can leave before the write.
    fn is_snapshot_eligible(&self, symbol: oxc_semantic::SymbolId, is_var: bool) -> bool {
        if self.dynamic.reaches(symbol)
            || self.block_function_written.contains(&symbol)
            || !self.scoping.symbol_redeclarations(symbol).is_empty()
        {
            return false;
        }
        let decl_id = self.scoping.symbol_declaration(symbol);
        let mut decl_root = None;
        let mut enclosing = BTreeSet::new();
        let mut inner = self.nodes.kind(decl_id).span();
        for ancestor in self.nodes.ancestor_ids(decl_id) {
            let kind = self.nodes.kind(ancestor);
            let inside = std::mem::replace(&mut inner, kind.span());
            match kind {
                oxc_ast::AstKind::Program(_)
                | oxc_ast::AstKind::Function(_)
                | oxc_ast::AstKind::ArrowFunctionExpression(_)
                | oxc_ast::AstKind::StaticBlock(_)
                | oxc_ast::AstKind::PropertyDefinition(_) => {
                    decl_root = Some(ancestor);
                    break;
                }
                // A binding in the head of a `for` keeps its value from one
                // iteration to the next.
                oxc_ast::AstKind::ForStatement(statement) if statement.body.span() != inside => {}
                oxc_ast::AstKind::WhileStatement(_)
                | oxc_ast::AstKind::DoWhileStatement(_)
                | oxc_ast::AstKind::ForStatement(_)
                | oxc_ast::AstKind::ForInStatement(_)
                | oxc_ast::AstKind::ForOfStatement(_)
                | oxc_ast::AstKind::LabeledStatement(_) => {
                    enclosing.insert(ancestor);
                }
                _ => {}
            }
        }
        let Some(decl_root) = decl_root else {
            return false;
        };
        if is_var && !enclosing.is_empty() {
            return false;
        }
        let mut has_write = false;
        for reference in self
            .scoping
            .get_resolved_references(symbol)
            .filter(|reference| reference.is_write())
        {
            has_write = true;
            let ref_node = reference.node_id();
            let assign_node = self.nodes.parent_id(ref_node);
            let oxc_ast::AstKind::AssignmentExpression(assign) = self.nodes.kind(assign_node)
            else {
                return false;
            };
            if !assign.operator.is_assign()
                || !matches!(
                    &assign.left,
                    AssignmentTarget::AssignmentTargetIdentifier(id)
                        if id.span == self.nodes.kind(ref_node).span()
                )
            {
                return false;
            }
            let mut cur = assign_node;
            while cur != decl_root {
                let parent = self.nodes.parent_id(cur);
                if parent == cur {
                    return false;
                }
                if parent == decl_root {
                    if matches!(
                        self.nodes.kind(cur),
                        oxc_ast::AstKind::FunctionBody(_)
                            | oxc_ast::AstKind::ExpressionStatement(_)
                            | oxc_ast::AstKind::BlockStatement(_)
                            | oxc_ast::AstKind::IfStatement(_)
                            | oxc_ast::AstKind::LabeledStatement(_)
                            | oxc_ast::AstKind::WhileStatement(_)
                            | oxc_ast::AstKind::DoWhileStatement(_)
                            | oxc_ast::AstKind::ForStatement(_)
                            | oxc_ast::AstKind::ForInStatement(_)
                            | oxc_ast::AstKind::ForOfStatement(_)
                    ) {
                        break;
                    }
                    return false;
                }
                match self.nodes.kind(parent) {
                    oxc_ast::AstKind::ExpressionStatement(_)
                    | oxc_ast::AstKind::BlockStatement(_)
                    | oxc_ast::AstKind::FunctionBody(_) => {
                        cur = parent;
                    }
                    oxc_ast::AstKind::IfStatement(if_stmt) => {
                        if self.nodes.kind(cur).span() == if_stmt.test.span() {
                            return false;
                        }
                        cur = parent;
                    }
                    kind @ (oxc_ast::AstKind::Function(_)
                    | oxc_ast::AstKind::ArrowFunctionExpression(_)) => {
                        let in_place = match kind {
                            oxc_ast::AstKind::Function(function) => self.runs_in_place(function),
                            oxc_ast::AstKind::ArrowFunctionExpression(arrow) => !arrow.r#async,
                            _ => false,
                        };
                        let Some(call) = self
                            .immediate_iife_call(parent, kind.span())
                            .filter(|_| in_place && !self.early_returns.contains(&parent))
                        else {
                            return false;
                        };
                        cur = call;
                    }
                    oxc_ast::AstKind::UnaryExpression(_)
                        if matches!(self.nodes.kind(cur), oxc_ast::AstKind::CallExpression(_)) =>
                    {
                        cur = parent;
                    }
                    oxc_ast::AstKind::WhileStatement(_)
                    | oxc_ast::AstKind::DoWhileStatement(_)
                    | oxc_ast::AstKind::ForStatement(_)
                    | oxc_ast::AstKind::ForInStatement(_)
                    | oxc_ast::AstKind::ForOfStatement(_)
                    // A `break` can leave a labeled block before the write.
                    | oxc_ast::AstKind::LabeledStatement(_)
                        if !is_var && enclosing.contains(&parent) =>
                    {
                        cur = parent;
                    }
                    _ => return false,
                }
            }
        }
        has_write
    }

    fn local(&mut self, symbol: oxc_semantic::SymbolId) -> FlowVar {
        match u32::try_from(symbol.index()) {
            Ok(index) => FlowVar::Local(index),
            Err(_) => self.abort(),
        }
    }

    fn binding_local(&mut self, symbol: Option<oxc_semantic::SymbolId>) -> Option<FlowVar> {
        let symbol = symbol?;
        Some(self.local(symbol))
    }

    /// The binding a reference resolves to, if the scopes resolve it.
    ///
    /// A global a non-strict eval may declare a `var` over is open.
    fn reference_local(&mut self, reference: &IdentifierReference<'_>) -> Option<FlowVar> {
        let id = reference.reference_id.get()?;
        let symbol = crate::ts::reference_symbol(self.scoping, self.nodes, reference);
        if symbol.is_none() && self.dynamic.shadows(id) {
            return Some(FlowVar::Open);
        }
        self.binding_local(symbol)
    }

    /// `this` of the nearest function that binds one; the top level's is
    /// open.
    fn this(&self) -> FlowVar {
        self.frames
            .iter()
            .rev()
            .find(|frame| !frame.arrow)
            .map_or(FlowVar::Open, |frame| FlowVar::This(frame.span))
    }

    /// Reading `arguments` exposes the parameters of the nearest function
    /// that binds it. Only a simple parameter list in non-strict code
    /// allows indexed writes to change the parameter bindings.
    fn arguments(&mut self, at: Option<FlowSpan>) -> FlowVar {
        let Some(owner) = self.frames.iter().rposition(|frame| !frame.arrow) else {
            return FlowVar::Open;
        };
        let frame = &mut self.frames[owner];
        if let Some(array) = frame.arguments_object {
            return array;
        }
        let (span, params, rest) = (frame.span, frame.params, frame.rest);
        let mapped = frame.maps_arguments;
        if !std::mem::replace(&mut frame.arguments_opened, true) {
            for position in 0..params {
                let param = FlowVar::Param(span, position);
                self.copy(param, FlowVar::Open);
                self.sink(param);
            }
        }
        let Some(at) = at else {
            return FlowVar::Open;
        };
        let array = self.temp();
        self.frames[owner].arguments_object = Some(array);
        if mapped {
            self.mapped_arguments.insert(array, (span, params));
        }
        self.flows.rows.push(FlowRow::Alloc {
            dst: array,
            object: FlowObject::Site(at),
        });
        for position in 0..params {
            let param = FlowVar::Param(span, position);
            let field: Box<str> = format!("exact:{position}").into();
            self.emit_store(array, field.clone(), param, StoreKind::Unindexed);
            if mapped {
                // A helper or a borrowed array method can write through
                // the arguments object after it leaves this function.
                let current = self.load(array, field);
                self.copy(param, current);
            }
        }
        if rest {
            self.store(array, "$elements".into(), FlowVar::Rest(span));
        } else {
            // Preserve fixed positions beyond the declared formals before
            // merging further actuals into the function's rest union.
            let extra_end = params.max(IMPLICIT_FORWARDED);
            self.frames[owner].effective_params = extra_end;
            self.frames[owner].arguments_rest = true;
            for position in params..extra_end {
                let param = FlowVar::Param(span, position);
                let field: Box<str> = format!("exact:{position}").into();
                self.emit_store(array, field, param, StoreKind::Unindexed);
            }
            self.store(array, "$elements".into(), FlowVar::Rest(span));
            self.store(array, "$elements".into(), FlowVar::Outside);
        }
        array
    }

    // Functions.

    fn param_count(&mut self, params: &FormalParameters<'_>) -> Option<u8> {
        match u8::try_from(params.items.len()) {
            Ok(count) => Some(count),
            Err(_) => {
                self.abort();
                None
            }
        }
    }

    /// Binds the formal parameters of the frame on top.
    fn bind_params(&mut self, span: FlowSpan, params: &FormalParameters<'_>) {
        for (position, param) in params.items.iter().enumerate() {
            let Ok(position) = u8::try_from(position) else {
                self.abort();
                return;
            };
            let mut value = FlowVar::Param(span, position);
            if let Some(initializer) = &param.initializer {
                let default = self.expression(initializer);
                value = self.join(value, default);
            }
            self.bind(&param.pattern, value);
            if (param.accessibility.is_some() || param.readonly || param.r#override)
                && let BindingPattern::BindingIdentifier(identifier) = &param.pattern
            {
                let this = FlowVar::This(span);
                self.store(this, format!("exact:{}", identifier.name).into(), value);
            }
        }
        if let Some(rest) = &params.rest {
            // A rest parameter is an array whose elements are the arguments
            // past the positional ones: every call adds them to the
            // function's rest place.
            let array = self.temp();
            self.flows.rows.push(FlowRow::Alloc {
                dst: array,
                object: FlowObject::Site(flow_span(rest.span)),
            });
            // The solver can inherit array methods, but a rest parameter
            // provides no literal snapshot of the supplied arguments.
            self.emit_store(array, "$array".into(), FlowVar::Prim, StoreKind::Unindexed);
            self.store(array, "$elements".into(), FlowVar::Rest(span));
            self.flows.rests.push(span);
            if let Some(frame) = self.frames.last_mut() {
                frame.rest = true;
            }
            self.bind(&rest.rest.argument, array);
        }
    }

    /// Records the methods the function of `params` calls on its
    /// parameters unconditionally, by the parameters' bindings.
    fn require(&mut self, params: &FormalParameters<'_>, statements: &[Statement<'_>]) {
        for (symbol, methods) in required::required_methods(params, statements, self.scoping) {
            let local = self.local(symbol);
            self.flows
                .required
                .push((local, methods.into_iter().collect()));
        }
    }

    /// Lowers a function with a body at `span`, the span the frontend gives
    /// its function, and returns its function object. `invocable` says how
    /// its syntactic position lets it be invoked: an async function or a
    /// generator can never be constructed.
    fn function(&mut self, span: Span, function: &Function<'_>, invocable: Invocable) -> FlowVar {
        self.function_with_versions(span, function, invocable, BTreeMap::new())
            .0
    }

    fn function_with_versions(
        &mut self,
        span: Span,
        function: &Function<'_>,
        invocable: Invocable,
        versions: BTreeMap<u32, FlowVar>,
    ) -> (FlowVar, BTreeMap<u32, FlowVar>) {
        let Some(body) = &function.body else {
            return (FlowVar::Open, versions);
        };
        let Some(params) = self.param_count(&function.params) else {
            return (FlowVar::Open, versions);
        };
        let span = flow_span(span);
        let start = self.mark();
        if function.r#type == FunctionType::FunctionExpression
            && let Some(local) = self.binding_local(
                function
                    .id
                    .as_ref()
                    .and_then(|identifier| identifier.symbol_id.get()),
            )
        {
            self.copy(local, FlowVar::Function(span));
        }
        self.frames.push(Frame {
            span,
            arrow: false,
            params,
            effective_params: params,
            normalized_arrays: BTreeSet::new(),
            versions,
            arguments_opened: false,
            arguments_rest: false,
            arguments_object: None,
            maps_arguments: function.scope_id.get().is_some_and(|scope| {
                !self.scoping.scope_flags(scope).is_strict_mode()
                    && function.params.rest.is_none()
                    && function.params.items.iter().all(|param| {
                        param.pattern.is_binding_identifier() && param.initializer.is_none()
                    })
            }),
            rest: false,
            returned_field: if function.generator {
                Some("$elements")
            } else if function.r#async {
                Some("$fulfilled")
            } else {
                None
            },
        });
        self.suspended_return(span, function.r#async || function.generator);
        self.bind_params(span, &function.params);
        self.require(&function.params, &body.statements);
        self.body_statements(&body.statements);
        if self
            .frames
            .last()
            .is_some_and(|frame| frame.maps_arguments && frame.arguments_opened)
        {
            // Mapped arguments also reflect assignments to the binding.
            for (position, param) in (0..params).zip(&function.params.items) {
                if let BindingPattern::BindingIdentifier(id) = &param.pattern
                    && let Some(local) = self.binding_local(id.symbol_id.get())
                {
                    self.copy(FlowVar::Param(span, position), local);
                }
            }
        }
        let (effective_params, arguments_rest, exit_versions) = self
            .frames
            .pop()
            .map(|frame| (frame.effective_params, frame.arguments_rest, frame.versions))
            .unwrap_or((params, false, BTreeMap::new()));
        if arguments_rest {
            self.flows.rests.push(span);
        }
        let invocable = Invocable {
            construct: invocable.construct && !function.r#async && !function.generator,
            ..invocable
        };
        self.flows.functions.push(LoweredFunction {
            span,
            params: effective_params,
            invocable,
        });
        // A class constructor has the class's span, which its members' code
        // shares: it is no extent of its own.
        if invocable != Invocable::CONSTRUCT {
            self.close_extent(span, function.scope_id.get(), start);
        }
        (FlowVar::Function(span), exit_versions)
    }

    fn arrow(&mut self, arrow: &ArrowFunctionExpression<'_>) -> FlowVar {
        self.arrow_with_versions(arrow, BTreeMap::new()).0
    }

    fn arrow_with_versions(
        &mut self,
        arrow: &ArrowFunctionExpression<'_>,
        versions: BTreeMap<u32, FlowVar>,
    ) -> (FlowVar, BTreeMap<u32, FlowVar>) {
        let Some(params) = self.param_count(&arrow.params) else {
            return (FlowVar::Open, versions);
        };
        let span = flow_span(arrow.span);
        let start = self.mark();
        self.frames.push(Frame {
            span,
            arrow: true,
            params,
            effective_params: params,
            normalized_arrays: BTreeSet::new(),
            versions,
            arguments_opened: false,
            arguments_rest: false,
            arguments_object: None,
            maps_arguments: false,
            rest: false,
            returned_field: arrow.r#async.then_some("$fulfilled"),
        });
        self.suspended_return(span, arrow.r#async);
        self.bind_params(span, &arrow.params);
        self.require(&arrow.params, &arrow.body.statements);
        if arrow.expression {
            if let Some(Statement::ExpressionStatement(statement)) = arrow.body.statements.first() {
                let value = self.expression(&statement.expression);
                self.return_value(value);
            }
        } else {
            self.body_statements(&arrow.body.statements);
        }
        let exit_versions = self
            .frames
            .pop()
            .map(|frame| frame.versions)
            .unwrap_or_default();
        self.flows.functions.push(LoweredFunction {
            span,
            params,
            invocable: Invocable::CALL,
        });
        self.close_extent(span, arrow.scope_id.get(), start);
        (FlowVar::Function(span), exit_versions)
    }

    /// An async function or a generator hands its returned values to a
    /// promise or an iterator, and the caller gets that instead.
    fn suspended_return(&mut self, span: FlowSpan, suspends: bool) {
        if suspends {
            let ret = FlowVar::Return(span);
            self.flows.rows.push(FlowRow::Alloc {
                dst: ret,
                object: FlowObject::Site(span),
            });
        }
    }

    fn return_value(&mut self, value: FlowVar) {
        if let Some(frame) = self.frames.last() {
            let ret = FlowVar::Return(frame.span);
            if let Some(field) = frame.returned_field {
                if field == "$fulfilled" {
                    self.store(ret, field.into(), value);
                    let fulfilled = self.load(value, field.into());
                    self.store(ret, field.into(), fulfilled);
                }
            } else {
                self.copy(ret, value);
            }
        } else {
            self.sink(value);
        }
    }

    /// A function the frontend makes of a class member's code: a static
    /// block, or a field initializer.
    fn member_body(&mut self, span: Span, lower: impl FnOnce(&mut Self)) {
        let span = flow_span(span);
        self.frames.push(Frame {
            span,
            arrow: false,
            params: 0,
            effective_params: 0,
            normalized_arrays: BTreeSet::new(),
            versions: BTreeMap::new(),
            arguments_opened: false,
            arguments_rest: false,
            arguments_object: None,
            maps_arguments: false,
            rest: false,
            returned_field: None,
        });
        lower(self);
        self.frames.pop();
        self.flows.functions.push(LoweredFunction {
            span,
            params: 0,
            invocable: Invocable::NEVER,
        });
    }

    // Classes.

    fn class(&mut self, class: &Class<'_>) -> FlowVar {
        if class.declare {
            return FlowVar::Open;
        }
        let span = flow_span(class.span);
        let value = FlowVar::Function(span);
        // Decorators receive the original constructor but can return a
        // different one. Keep the class body on its own function while
        // making both the binding and the expression result open.
        let result = if class.decorators.is_empty() {
            value
        } else {
            self.join(value, FlowVar::Open)
        };
        if let Some(local) = self.binding_local(class.id.as_ref().and_then(|id| id.symbol_id.get()))
        {
            self.copy(local, result);
        }
        let prototype = self.load(value, "exact:prototype".into());
        let parent = class
            .super_class
            .as_ref()
            .map_or(FlowVar::Prim, |parent| self.expression(parent));
        if class.super_class.is_some() {
            let parent_prototype = self.load(parent, "exact:prototype".into());
            self.store(value, "$proto".into(), parent);
            self.store(prototype, "$proto".into(), parent_prototype);
        }
        for decorator in &class.decorators {
            let decorator = self.expression(&decorator.expression);
            self.sink(decorator);
            self.rewrite(value);
        }
        // A computed name or decorator reads super from the surrounding
        // method. Only the member body has the new class as its home.
        let home = |static_member| ClassFrame {
            constructor: value,
            prototype,
            static_member,
        };
        let mut declared_privates = BTreeSet::new();
        for element in &class.body.body {
            let key = match element {
                ClassElement::MethodDefinition(method) => Some(&method.key),
                ClassElement::PropertyDefinition(property) => Some(&property.key),
                ClassElement::AccessorProperty(property) => Some(&property.key),
                ClassElement::StaticBlock(_) | ClassElement::TSIndexSignature(_) => None,
            };
            if let Some(PropertyKey::PrivateIdentifier(identifier)) = key {
                declared_privates.insert(identifier.name.as_str().into());
            }
        }
        self.private_scopes.push((span, declared_privates));
        let mut explicit = false;
        for element in &class.body.body {
            if crate::ts::erased_class_member(element) {
                crate::ts::visit_member_definition_expressions(element, |expr| {
                    let result = self.expression(expr);
                    self.sink(result);
                    self.rewrite(if element.r#static() { value } else { prototype });
                });
                continue;
            }
            match element {
                ClassElement::MethodDefinition(method) => {
                    let field = self.key_field(&method.key, method.computed);
                    let constructor = method.kind == MethodDefinitionKind::Constructor;
                    explicit |= constructor;
                    self.classes.push(home(method.r#static));
                    let function = self.function(
                        if constructor {
                            class.span
                        } else {
                            class_method_function_span(method, self.source)
                        },
                        &method.value,
                        if constructor {
                            Invocable::CONSTRUCT
                        } else {
                            Invocable::CALL
                        },
                    );
                    self.classes.pop();
                    let base = if method.r#static { value } else { prototype };
                    if !constructor {
                        if method.kind == MethodDefinitionKind::Method
                            && let Some(field) = field
                        {
                            self.store(base, field, function);
                        } else {
                            if matches!(
                                method.kind,
                                MethodDefinitionKind::Get | MethodDefinitionKind::Set
                            ) {
                                let getter = method.kind == MethodDefinitionKind::Get;
                                let key = field.as_deref().unwrap_or(KEYED_MEMBER);
                                self.store(base, accessor_field(getter, key), function);
                            }
                            // An accessor, or a method under a key the rows
                            // cannot name, runs for whoever reads or calls
                            // it: it escapes with the object that holds it.
                            // It is still a member of that object, so it is
                            // kept there under a field no read names, and
                            // `this` in it is an instance like in any method.
                            self.store(base, UNNAMED_MEMBER.into(), function);
                            self.sink(function);
                            self.rewrite(base);
                        }
                    }
                    for decorator in method
                        .decorators
                        .iter()
                        .chain(crate::ts::parameter_decorators(&method.value.params))
                    {
                        let decorator = self.expression(&decorator.expression);
                        self.sink(decorator);
                        self.sink(function);
                        self.rewrite(base);
                    }
                }
                ClassElement::PropertyDefinition(property) => {
                    if property.declare {
                        continue;
                    }
                    let field = self.key_field(&property.key, property.computed);
                    let this = if property.r#static {
                        value
                    } else {
                        FlowVar::This(span)
                    };
                    if let Some(init) = &property.value {
                        let init_span = Span::new(property.key.span().start, property.span.end);
                        self.copy(FlowVar::This(flow_span(init_span)), this);
                        self.classes.push(home(property.r#static));
                        self.member_body(init_span, |lowerer| {
                            let start = lowerer.next_temp;
                            let value = lowerer.expression(init);
                            if let Some(field) = field {
                                lowerer.store(this, field.clone(), value);
                                lowerer.inherited_bind(&field, init, start);
                            } else {
                                lowerer.keyed_member(this, value);
                                lowerer.rewrite(this);
                                lowerer.sink(value);
                            }
                        });
                        self.classes.pop();
                    } else if let Some(field) = field {
                        self.store(this, field, FlowVar::Prim);
                    }
                    for decorator in &property.decorators {
                        let decorator = self.expression(&decorator.expression);
                        self.sink(decorator);
                        self.rewrite(this);
                    }
                }
                ClassElement::StaticBlock(block) => {
                    self.classes.push(home(true));
                    self.copy(FlowVar::This(flow_span(block.span)), value);
                    self.member_body(block.span, |lowerer| lowerer.statements(&block.body));
                    self.classes.pop();
                }
                ClassElement::AccessorProperty(_) => {
                    self.abort();
                }
                ClassElement::TSIndexSignature(_) => {}
            }
        }
        self.private_scopes.pop();
        if !explicit {
            // The frontend emits a class callable even for an implicit constructor.
            let derived = class.super_class.is_some();
            self.flows.functions.push(LoweredFunction {
                span,
                params: if derived { IMPLICIT_FORWARDED } else { 0 },
                invocable: Invocable::CONSTRUCT,
            });
            if derived {
                // The implicit constructor is `constructor(...args) {
                // super(...args) }`. It hands each argument on in its own
                // position, so it is lowered as `constructor(a0, .., aN,
                // ...rest) { super(a0, .., aN, ...rest) }`: the first
                // arguments reach the parent's parameters one to one, and
                // only those past them go through the rest array.
                self.flows.rests.push(span);
                let callee = self.load(value, "$proto".into());
                let result = self.temp();
                let mut arguments: Vec<FlowVar> = (0..IMPLICIT_FORWARDED)
                    .map(|position| FlowVar::Param(span, position))
                    .collect();
                arguments.push(FlowVar::Rest(span));
                self.flows.calls.push(FlowCall {
                    site: span,
                    callee,
                    receiver: Some(FlowVar::This(span)),
                    arguments,
                    spread_from: Some(usize::from(IMPLICIT_FORWARDED)),
                    result,
                    constructs: None,
                    construct: true,
                    model: None,
                });
                self.copy(FlowVar::Return(span), result);
            }
        }
        result
    }

    // Statements.

    // A standalone assignment immediately after a local allocation
    // can initialize an own method. Source order across functions says
    // nothing about whether an assignment preceded a particular read.
    fn body_statements(&mut self, statements: &[Statement<'_>]) {
        let mut fresh = None;
        for statement in statements {
            if self.aborted {
                return;
            }
            let previous = fresh.take();
            if let Some((local, _)) = previous
                && let Statement::ExpressionStatement(expr) = statement
                && let Expression::AssignmentExpression(assignment) =
                    expr.expression.get_inner_expression()
                && assignment.operator.is_assign()
                && matches!(
                    assignment.right.get_inner_expression(),
                    Expression::FunctionExpression(_)
                        | Expression::ArrowFunctionExpression(_)
                        | Expression::Identifier(_)
                )
                && let AssignmentTarget::StaticMemberExpression(member) = &assignment.left
                && member.property.name != "__proto__"
                && let Expression::Identifier(object) = member.object.get_inner_expression()
                && self.reference_local(object) == Some(local)
            {
                let value = self.expression(&assignment.right);
                self.write_field(
                    local,
                    format!("exact:{}", member.property.name).into(),
                    value,
                    StoreKind::Own,
                );
                continue;
            }
            self.statement(statement);
            if let Some(binding) = self.normalized_array(statement) {
                let version = match binding {
                    FlowVar::Local(symbol) => self.current_local_version(symbol),
                    _ => None,
                };
                if let Some(frame) = self.frames.last_mut() {
                    frame.normalized_arrays.insert(binding);
                    if let Some(version) = version {
                        frame.normalized_arrays.insert(version);
                    }
                }
            }
            if let Statement::VariableDeclaration(declaration) = statement
                && declaration.kind == VariableDeclarationKind::Const
                && let Some(last) = declaration.declarations.last()
                && let BindingPattern::BindingIdentifier(id) = &last.id
                && let Some(local) = self.binding_local(id.symbol_id.get())
                && let Some(init) = &last.init
            {
                // Allocation alone does not make an inherited property
                // writable. In non-strict code a failed assignment silently
                // leaves the prototype method in place. Only recognize an
                // immediately preceding literal before it can be frozen.
                if platform::literal_data_object(init) {
                    fresh = Some((local, true));
                } else if let Expression::CallExpression(call) = init.get_inner_expression()
                    && self.global_path(&call.callee).as_deref() == Some("Object.create")
                    && let [arg] = call.arguments.as_slice()
                    && let Some(parent) = arg.as_expression()
                    && (matches!(parent.get_inner_expression(), Expression::NullLiteral(_))
                        || platform::literal_data_object(parent)
                        || matches!((previous, parent.get_inner_expression()),
                            (Some((binding, true)), Expression::Identifier(reference))
                            if declaration.declarations.len() == 1
                            && self.reference_local(reference) == Some(binding)))
                {
                    fresh = Some((local, false));
                }
            }
        }
    }

    /// A function can return early or replace the input when it is
    /// not an array. Keep that refinement only when all assignments to
    /// the binding also produce arrays.
    fn normalized_array(&mut self, statement: &Statement<'_>) -> Option<FlowVar> {
        let Statement::IfStatement(branch) = statement else {
            return None;
        };
        let Expression::UnaryExpression(test) = branch.test.get_inner_expression() else {
            return None;
        };
        let Expression::CallExpression(call) = test.argument.get_inner_expression() else {
            return None;
        };
        if branch.alternate.is_some()
            || test.operator != UnaryOperator::LogicalNot
            || self.global_path(&call.callee).as_deref() != Some("Array.isArray")
        {
            return None;
        }
        let [Argument::Identifier(input)] = call.arguments.as_slice() else {
            return None;
        };
        let body = match &branch.consequent {
            Statement::BlockStatement(block) if block.body.len() == 1 => &block.body[0],
            body => body,
        };
        let symbol = crate::ts::reference_symbol(self.scoping, self.nodes, input)?;
        let rejects = match body {
            Statement::ReturnStatement(_) | Statement::ThrowStatement(_) => true,
            Statement::ExpressionStatement(expr) => {
                matches!(expr.expression.get_inner_expression(), Expression::AssignmentExpression(assign)
                    if matches!(&assign.left, AssignmentTarget::AssignmentTargetIdentifier(output)
                        if crate::ts::reference_symbol(self.scoping, self.nodes, output) == Some(symbol)))
            }
            _ => false,
        };
        // A var redeclaration can initialize the binding again without
        // creating a write reference, including in a for-of loop.
        if !rejects
            || self.dynamic.reaches(symbol)
            || !self.scoping.symbol_redeclarations(symbol).is_empty()
        {
            return None;
        }
        for reference in self
            .scoping
            .get_resolved_references(symbol)
            .filter(|r| r.is_write())
        {
            let oxc_ast::AstKind::AssignmentExpression(assign) =
                self.nodes.parent_kind(reference.node_id())
            else {
                return None;
            };
            if !assign.operator.is_assign()
                || !matches!(
                    assign.right.get_inner_expression(),
                    Expression::ArrayExpression(_)
                )
            {
                return None;
            }
        }
        Some(self.local(symbol))
    }

    fn statements(&mut self, statements: &[Statement<'_>]) {
        for statement in statements {
            if self.aborted {
                return;
            }
            self.statement(statement);
        }
    }

    fn statement(&mut self, statement: &Statement<'_>) {
        match statement {
            Statement::BlockStatement(block) => self.statements(&block.body),
            Statement::BreakStatement(_)
            | Statement::ContinueStatement(_)
            | Statement::DebuggerStatement(_)
            | Statement::EmptyStatement(_) => {}
            Statement::DoWhileStatement(statement) => {
                self.statement(&statement.body);
                self.expression(&statement.test);
            }
            Statement::WhileStatement(statement) => {
                self.expression(&statement.test);
                self.statement(&statement.body);
            }
            Statement::ExpressionStatement(statement) => {
                self.expression(&statement.expression);
            }
            Statement::ForInStatement(statement) => {
                // The loop reads the keys of the object, which are strings.
                self.expression(&statement.right);
                self.for_left(&statement.left, FlowVar::Prim);
                self.statement(&statement.body);
            }
            Statement::ForOfStatement(statement) => {
                let iterated = self.expression(&statement.right);
                let mut elements = self.iteration_values(iterated);
                if !self.known_fields(iterated).contains_key("$array") {
                    elements = self.join(elements, FlowVar::Open);
                }
                self.for_left(&statement.left, elements);
                self.statement(&statement.body);
            }
            Statement::ForStatement(statement) => {
                match &statement.init {
                    Some(ForStatementInit::VariableDeclaration(declaration)) => {
                        self.variable_declaration(declaration);
                    }
                    Some(init) => {
                        if let Some(expression) = init.as_expression() {
                            self.expression(expression);
                        }
                    }
                    None => {}
                }
                if let Some(test) = &statement.test {
                    self.expression(test);
                }
                if let Some(update) = &statement.update {
                    self.expression(update);
                }
                self.statement(&statement.body);
            }
            Statement::IfStatement(statement) => {
                self.expression(&statement.test);
                if self.current_versions().is_empty() {
                    self.statement(&statement.consequent);
                    if let Some(alternate) = &statement.alternate {
                        self.statement(alternate);
                    }
                    return;
                }
                let before = self.current_versions().clone();
                self.statement(&statement.consequent);
                if let Some(alternate) = &statement.alternate {
                    let after_cons = std::mem::replace(self.current_versions_mut(), before.clone());
                    self.statement(alternate);
                    let after_alt = std::mem::take(self.current_versions_mut());
                    let mut merged = BTreeMap::new();
                    for key in before.keys() {
                        if let (Some(&cons_val), Some(&alt_val)) =
                            (after_cons.get(key), after_alt.get(key))
                        {
                            let val = if cons_val == alt_val {
                                cons_val
                            } else {
                                self.join(cons_val, alt_val)
                            };
                            merged.insert(*key, val);
                        }
                    }
                    *self.current_versions_mut() = merged;
                } else {
                    let after_cons = std::mem::take(self.current_versions_mut());
                    let mut merged = BTreeMap::new();
                    for (key, before_val) in before {
                        if let Some(&cons_val) = after_cons.get(&key) {
                            let val = if before_val == cons_val {
                                before_val
                            } else {
                                self.join(before_val, cons_val)
                            };
                            merged.insert(key, val);
                        }
                    }
                    *self.current_versions_mut() = merged;
                }
            }
            Statement::LabeledStatement(statement) => self.statement(&statement.body),
            Statement::ReturnStatement(statement) => {
                let value = statement
                    .argument
                    .as_ref()
                    .map_or(FlowVar::Prim, |argument| self.expression(argument));
                self.return_value(value);
            }
            Statement::SwitchStatement(statement) => {
                self.expression(&statement.discriminant);
                for case in &statement.cases {
                    if let Some(test) = &case.test {
                        self.expression(test);
                    }
                    self.statements(&case.consequent);
                }
            }
            Statement::ThrowStatement(statement) => {
                let value = self.expression(&statement.argument);
                self.sink(value);
            }
            Statement::TryStatement(statement) => {
                self.statements(&statement.block.body);
                if let Some(handler) = &statement.handler {
                    if let Some(param) = &handler.param {
                        self.bind(&param.pattern, FlowVar::Outside);
                    }
                    self.statements(&handler.body.body);
                }
                if let Some(finalizer) = &statement.finalizer {
                    self.statements(&finalizer.body);
                }
            }
            Statement::WithStatement(_) => {
                self.abort();
            }
            _ => {
                if let Some(declaration) = statement.as_declaration() {
                    self.declaration(declaration);
                } else if let Some(declaration) = statement.as_module_declaration() {
                    self.module_declaration(declaration);
                }
            }
        }
    }

    fn for_left(&mut self, left: &ForStatementLeft<'_>, value: FlowVar) {
        match left {
            ForStatementLeft::VariableDeclaration(declaration) => {
                for declarator in &declaration.declarations {
                    let value = match &declarator.init {
                        Some(init) => {
                            let init = self.expression(init);
                            self.join(value, init)
                        }
                        None => value,
                    };
                    self.bind(&declarator.id, value);
                }
            }
            _ => {
                if let Some(target) = left.as_assignment_target() {
                    self.assign(target, value);
                }
            }
        }
    }

    fn variable_declaration(&mut self, declaration: &VariableDeclaration<'_>) {
        if declaration.declare {
            for declarator in &declaration.declarations {
                self.bind(&declarator.id, FlowVar::Open);
            }
            return;
        }
        let disposed = matches!(
            declaration.kind,
            VariableDeclarationKind::Using | VariableDeclarationKind::AwaitUsing
        );
        for declarator in &declaration.declarations {
            if declaration.kind == VariableDeclarationKind::Const
                && let BindingPattern::BindingIdentifier(id) = &declarator.id
                && let Some(symbol) = id.symbol_id.get()
                && !self.dynamic.reaches(symbol)
                && let Some(init) = &declarator.init
            {
                if let Some(value) = self.constant_string(init, 0) {
                    self.constants.insert(symbol.index() as u32, value);
                } else if self.is_symbol_key(init) {
                    self.symbol_keys.insert(symbol);
                }
            }
            let value = declarator
                .init
                .as_ref()
                .map_or(FlowVar::Prim, |init| self.expression(init));
            if disposed {
                self.sink(value);
            }
            self.bind(&declarator.id, value);
            if matches!(
                declaration.kind,
                VariableDeclarationKind::Let | VariableDeclarationKind::Var
            ) && let BindingPattern::BindingIdentifier(id) = &declarator.id
                && let Some(symbol) = id.symbol_id.get()
                && self
                    .is_snapshot_eligible(symbol, declaration.kind == VariableDeclarationKind::Var)
            {
                self.current_versions_mut()
                    .insert(symbol.index() as u32, value);
            }
        }
    }

    fn declaration(&mut self, declaration: &Declaration<'_>) {
        match declaration {
            Declaration::VariableDeclaration(declaration) => {
                self.variable_declaration(declaration);
            }
            Declaration::FunctionDeclaration(function) => {
                self.function_declaration(function);
            }
            Declaration::ClassDeclaration(class) => {
                self.class(class);
            }
            Declaration::TSTypeAliasDeclaration(_)
            | Declaration::TSInterfaceDeclaration(_)
            | Declaration::TSGlobalDeclaration(_) => {}
            Declaration::TSEnumDeclaration(declaration) => {
                if !declaration.declare {
                    for member in &declaration.body.members {
                        if let Some(initializer) = &member.initializer {
                            let value = self.expression(initializer);
                            self.sink(value);
                        }
                    }
                }
                if let Some(local) = self.binding_local(declaration.id.symbol_id.get()) {
                    self.copy(local, FlowVar::Open);
                }
            }
            Declaration::TSModuleDeclaration(declaration) => {
                self.namespace(declaration);
            }
            Declaration::TSImportEqualsDeclaration(declaration) => {
                if let Some(local) = self.binding_local(declaration.id.symbol_id.get()) {
                    let value = match &declaration.module_reference {
                        TSModuleReference::ExternalModuleReference(reference) => {
                            let module = self.request(
                                reference.expression.value.as_str(),
                                ImportSyntax::Require,
                                false,
                            );
                            self.load(module, "exact:exports".into())
                        }
                        _ => FlowVar::Open,
                    };
                    self.copy(local, value);
                }
            }
        }
    }

    fn function_declaration(&mut self, function: &Function<'_>) -> FlowVar {
        let symbol = function
            .id
            .as_ref()
            .and_then(|identifier| identifier.symbol_id.get());
        let local = self.binding_local(symbol);
        if function.declare || function.body.is_none() {
            if let Some(FlowVar::Local(symbol)) = local {
                self.bodiless.insert(symbol);
            }
            return local.unwrap_or(FlowVar::Open);
        }
        let value = self.function(function.span, function, Invocable::PLAIN);
        if let Some(local) = local {
            if let FlowVar::Local(symbol) = local {
                self.bodied.insert(symbol);
            }
            self.copy(local, value);
        }
        value
    }

    /// A namespace is an object the rows do not model; its exported members
    /// escape.
    fn namespace(&mut self, declaration: &TSModuleDeclaration<'_>) {
        if let TSModuleDeclarationName::Identifier(identifier) = &declaration.id
            && let Some(local) = self.binding_local(identifier.symbol_id.get())
        {
            self.copy(local, FlowVar::Open);
        }
        if declaration.declare {
            return;
        }
        match &declaration.body {
            Some(TSModuleDeclarationBody::TSModuleBlock(block)) => self.statements(&block.body),
            Some(TSModuleDeclarationBody::TSModuleDeclaration(inner)) => self.namespace(inner),
            None => {}
        }
    }

    fn module_declaration(&mut self, declaration: &ModuleDeclaration<'_>) {
        match declaration {
            ModuleDeclaration::ImportDeclaration(declaration) => {
                if declaration.import_kind.is_type() {
                    return;
                }
                let request = self.request(
                    declaration.source.value.as_str(),
                    ImportSyntax::Import,
                    true,
                );
                for specifier in declaration.specifiers.iter().flatten() {
                    let (id, value) = match specifier {
                        ImportDeclarationSpecifier::ImportSpecifier(specifier)
                            if specifier.import_kind.is_type() =>
                        {
                            continue;
                        }
                        ImportDeclarationSpecifier::ImportSpecifier(specifier) => (
                            &specifier.local,
                            self.load(
                                request,
                                format!("exact:{}", specifier.imported.name()).into(),
                            ),
                        ),
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(specifier) => {
                            (&specifier.local, self.load(request, "exact:default".into()))
                        }
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(specifier) => {
                            (&specifier.local, request)
                        }
                    };
                    if let Some(local) = self.binding_local(id.symbol_id.get()) {
                        self.copy(local, value);
                    }
                }
            }
            ModuleDeclaration::ExportAllDeclaration(declaration) => {
                if declaration.export_kind.is_type() {
                    return;
                }
                let request = self.request(
                    declaration.source.value.as_str(),
                    ImportSyntax::Import,
                    true,
                );
                let field = declaration.exported.as_ref().map_or_else(
                    || "$proto".into(),
                    |name| format!("exact:{}", name.name()).into(),
                );
                self.store(FlowVar::Namespace, field, request);
            }
            ModuleDeclaration::TSNamespaceExportDeclaration(_) => {}
            ModuleDeclaration::ExportDefaultDeclaration(declaration) => {
                // A named default declaration exports its live binding.
                // Reassigning it can change what an importer calls.
                let value = match &declaration.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(function) => {
                        let value = self.function_declaration(function);
                        self.binding_local(function.id.as_ref().and_then(|id| id.symbol_id.get()))
                            .unwrap_or(value)
                    }
                    ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                        let value = self.class(class);
                        self.binding_local(class.id.as_ref().and_then(|id| id.symbol_id.get()))
                            .unwrap_or(value)
                    }
                    ExportDefaultDeclarationKind::TSInterfaceDeclaration(_) => FlowVar::Prim,
                    kind => kind
                        .as_expression()
                        .map_or(FlowVar::Prim, |expression| self.expression(expression)),
                };
                self.store(FlowVar::Namespace, "exact:default".into(), value);
            }
            ModuleDeclaration::ExportNamedDeclaration(declaration) => {
                if declaration.export_kind.is_type() {
                    return;
                }
                if let Some(inner) = &declaration.declaration {
                    self.declaration(inner);
                    let mut bound = Vec::new();
                    declared_symbols(inner, &mut bound);
                    for symbol in bound {
                        let field = format!("exact:{}", self.scoping.symbol_name(symbol)).into();
                        let local = self.local(symbol);
                        self.store(FlowVar::Namespace, field, local);
                    }
                }
                let request = declaration
                    .source
                    .as_ref()
                    .map(|source| self.request(source.value.as_str(), ImportSyntax::Import, true));
                for specifier in &declaration.specifiers {
                    if specifier.export_kind.is_type() {
                        continue;
                    }
                    let value = match request {
                        Some(request) => {
                            self.load(request, format!("exact:{}", specifier.local.name()).into())
                        }
                        None => match &specifier.local {
                            ModuleExportName::IdentifierReference(reference) => {
                                self.reference_local(reference).unwrap_or(FlowVar::Open)
                            }
                            _ => FlowVar::Open,
                        },
                    };
                    self.store(
                        FlowVar::Namespace,
                        format!("exact:{}", specifier.exported.name()).into(),
                        value,
                    );
                }
            }
            ModuleDeclaration::TSExportAssignment(assignment) => {
                let value = self.expression(&assignment.expression);
                self.store(FlowVar::Module, "exact:exports".into(), value);
            }
        }
    }

    // Bindings and assignments.

    fn bind(&mut self, pattern: &BindingPattern<'_>, value: FlowVar) {
        match pattern {
            BindingPattern::BindingIdentifier(identifier) => {
                match self.binding_local(identifier.symbol_id.get()) {
                    Some(local) => self.copy(local, value),
                    None => self.sink(value),
                }
            }
            BindingPattern::AssignmentPattern(pattern) => {
                let default = self.expression(&pattern.right);
                let value = self.join(value, default);
                self.bind(&pattern.left, value);
            }
            BindingPattern::ObjectPattern(pattern) => {
                for property in &pattern.properties {
                    match self.key_field(&property.key, property.computed) {
                        Some(field) => {
                            let loaded = self.load(value, field);
                            self.bind(&property.value, loaded);
                        }
                        None => {
                            self.sink(value);
                            let loaded = self.dynamic_value(value);
                            self.bind(&property.value, loaded);
                        }
                    }
                }
                if let Some(rest) = &pattern.rest {
                    let copy = self.object_rest(rest.span, value);
                    self.bind(&rest.argument, copy);
                }
            }
            BindingPattern::ArrayPattern(pattern) => {
                if pattern.rest.is_none() && pattern.elements.iter().all(Option::is_none) {
                    // Even an unused pattern acquires the iterator.
                    self.load(value, "$array".into());
                }
                for (index, element) in pattern.elements.iter().enumerate() {
                    if let Some(element) = element {
                        let element_value = self.array_element(value, index);
                        self.bind(element, element_value);
                    }
                }
                if let Some(rest) = &pattern.rest {
                    let copy = self.array_rest(rest.span, value);
                    self.bind(&rest.argument, copy);
                }
            }
        }
    }

    /// Rest allocates a fresh array, but the values yielded by the
    /// iterator can still refer to objects in the original array.
    fn array_rest(&mut self, span: Span, value: FlowVar) -> FlowVar {
        let copy = self.temp();
        self.flows.rows.push(FlowRow::Alloc {
            dst: copy,
            object: FlowObject::Site(flow_span(span)),
        });
        let elements = self.iteration_values(value);
        self.store(copy, "$array".into(), FlowVar::Prim);
        self.store(copy, "$spread".into(), FlowVar::Prim);
        self.store(copy, "$elements".into(), elements);
        self.store(copy, "$elements".into(), FlowVar::Open);
        copy
    }

    fn array_element(&mut self, value: FlowVar, index: usize) -> FlowVar {
        let indexed = self.load(value, format!("exact:{index}").into());
        let fields = self.known_fields(value);
        // Destructuring uses iteration, unlike a direct numeric read.
        // A symbol write can replace the iterator without touching a slot.
        if fields.contains_key("$array")
            && !fields.contains_key("$spread")
            && !fields.contains_key(SYMBOL_KEY)
        {
            // The marker is primitive on an ordinary array. Loading it
            // here also sees iterator replacements made through a helper
            // or after lowering a closure that captures the array.
            let marker = self.load(value, "$array".into());
            return self.join(indexed, marker);
        }
        let elements = self.iteration_values(value);
        let joined = self.join(indexed, elements);
        self.join(joined, FlowVar::Open)
    }

    fn assign(&mut self, target: &AssignmentTarget<'_>, value: FlowVar) {
        if let Some(target) = target.as_simple_assignment_target() {
            let place = self.place(target);
            self.write(&place, value);
        } else if let Some(pattern) = target.as_assignment_target_pattern() {
            self.assign_pattern(pattern, value);
        }
    }

    fn assign_pattern(&mut self, pattern: &AssignmentTargetPattern<'_>, value: FlowVar) {
        match pattern {
            AssignmentTargetPattern::ArrayAssignmentTarget(pattern) => {
                if pattern.rest.is_none() && pattern.elements.iter().all(Option::is_none) {
                    // Even an unused pattern acquires the iterator.
                    self.load(value, "$array".into());
                }
                for (index, element) in pattern.elements.iter().enumerate() {
                    if let Some(element) = element {
                        let element_value = self.array_element(value, index);
                        self.assign_with_default(element, element_value);
                    }
                }
                if let Some(rest) = &pattern.rest {
                    let copy = self.array_rest(rest.span, value);
                    self.assign(&rest.target, copy);
                }
            }
            AssignmentTargetPattern::ObjectAssignmentTarget(pattern) => {
                for property in &pattern.properties {
                    match property {
                        AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(property) => {
                            let mut loaded =
                                self.load(value, format!("exact:{}", property.binding.name).into());
                            if let Some(init) = &property.init {
                                let default = self.expression(init);
                                loaded = self.join(loaded, default);
                            }
                            let place = self.identifier_place(&property.binding);
                            self.write(&place, loaded);
                        }
                        AssignmentTargetProperty::AssignmentTargetPropertyProperty(property) => {
                            match self.key_field(&property.name, property.computed) {
                                Some(field) => {
                                    let loaded = self.load(value, field);
                                    self.assign_with_default(&property.binding, loaded);
                                }
                                None => {
                                    self.sink(value);
                                    let loaded = self.dynamic_value(value);
                                    self.assign_with_default(&property.binding, loaded);
                                }
                            }
                        }
                    }
                }
                if let Some(rest) = &pattern.rest {
                    let copy = self.object_rest(rest.span, value);
                    self.assign(&rest.target, copy);
                }
            }
        }
    }

    fn assign_with_default(&mut self, target: &AssignmentTargetMaybeDefault<'_>, value: FlowVar) {
        match target {
            AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(target) => {
                let default = self.expression(&target.init);
                let value = self.join(value, default);
                self.assign(&target.binding, value);
            }
            _ => {
                if let Some(target) = target.as_assignment_target() {
                    self.assign(target, value);
                }
            }
        }
    }

    fn identifier_place(&mut self, reference: &IdentifierReference<'_>) -> Place {
        match self.reference_local(reference) {
            Some(FlowVar::Open) => Place::Global,
            Some(local) => Place::Var(local),
            None => match reference.name.as_str() {
                "module" => Place::Var(FlowVar::Module),
                "exports" => Place::Var(FlowVar::Exports),
                _ => Place::Global,
            },
        }
    }

    fn place(&mut self, target: &SimpleAssignmentTarget<'_>) -> Place {
        match target {
            SimpleAssignmentTarget::AssignmentTargetIdentifier(reference) => {
                self.identifier_place(reference)
            }
            SimpleAssignmentTarget::TSAsExpression(expression) => {
                self.expression_place(&expression.expression)
            }
            SimpleAssignmentTarget::TSSatisfiesExpression(expression) => {
                self.expression_place(&expression.expression)
            }
            SimpleAssignmentTarget::TSNonNullExpression(expression) => {
                self.expression_place(&expression.expression)
            }
            SimpleAssignmentTarget::TSTypeAssertion(expression) => {
                self.expression_place(&expression.expression)
            }
            SimpleAssignmentTarget::ComputedMemberExpression(member) => {
                self.member_place(&member.object, MemberKey::Computed(&member.expression))
            }
            SimpleAssignmentTarget::StaticMemberExpression(member) => {
                self.member_place(&member.object, MemberKey::Static(&member.property.name))
            }
            SimpleAssignmentTarget::PrivateFieldExpression(member) => {
                self.member_place(&member.object, MemberKey::Private(&member.field.name))
            }
        }
    }

    /// The place of an assignment target written inside a type wrapper.
    fn expression_place(&mut self, expression: &Expression<'_>) -> Place {
        match expression.get_inner_expression() {
            Expression::Identifier(reference) => self.identifier_place(reference),
            Expression::ComputedMemberExpression(member) => {
                self.member_place(&member.object, MemberKey::Computed(&member.expression))
            }
            Expression::StaticMemberExpression(member) => {
                self.member_place(&member.object, MemberKey::Static(&member.property.name))
            }
            Expression::PrivateFieldExpression(member) => {
                self.member_place(&member.object, MemberKey::Private(&member.field.name))
            }
            other => {
                let value = self.expression(other);
                self.sink(value);
                Place::Global
            }
        }
    }

    fn member_place(&mut self, object: &Expression<'_>, key: MemberKey<'_, '_>) -> Place {
        // `super.x = v` writes `this.x`, through setters of the prototype.
        let base = if matches!(object, Expression::Super(_)) {
            self.this()
        } else {
            self.expression(object)
        };
        match self.member_field(key) {
            // Writing `__proto__` replaces the prototype.
            Some(field) if &*field == "exact:__proto__" => Place::UnknownField {
                base,
                computed: false,
            },
            Some(field) if !matches!(object, Expression::Super(_)) => Place::Field { base, field },
            None if !matches!(object, Expression::Super(_)) => Place::UnknownField {
                base,
                computed: true,
            },
            _ => Place::UnknownField {
                base,
                computed: false,
            },
        }
    }

    fn read(&mut self, place: &Place) -> FlowVar {
        match place {
            Place::Var(var) => *var,
            Place::Field { base, field } => self.load(*base, field.clone()),
            Place::UnknownField { base, .. } => {
                self.sink(*base);
                FlowVar::Open
            }
            Place::Global => FlowVar::Open,
        }
    }

    fn write_argument(&mut self, base: FlowVar, index: Option<u8>, value: FlowVar) {
        if self.mapped_arguments.is_empty() {
            return;
        }
        for source in self.sources(base) {
            if let Some(&(span, count)) = self.mapped_arguments.get(&source) {
                for position in 0..count {
                    if index.is_none_or(|i| i == position) {
                        self.copy(FlowVar::Param(span, position), value);
                    }
                }
            }
        }
    }

    fn write_field(&mut self, base: FlowVar, field: Box<str>, value: FlowVar, kind: StoreKind) {
        if !self.mapped_arguments.is_empty()
            && let Some(index) = field.strip_prefix("exact:")
            && let Ok(position) = index.parse::<u8>()
            && index == position.to_string()
        {
            self.write_argument(base, Some(position), value);
        }
        // Reflect.set can invoke the inherited __proto__ setter, just
        // like assignment syntax. The new prototype can supply an iterator.
        if &*field == "exact:__proto__" {
            self.open_iteration(base);
        }
        // Shrinking an array lets a later push replace a known slot.
        // An ordinary append alone leaves existing positions intact.
        if &*field == "exact:length" {
            self.rewrite_array_slots(base, self.known_fields(base), Rewrite::ArrayLength);
        }
        // A spread inspects the binding's sources, not just the binding
        // that received the assignment. Index the write at shared sources
        // without emitting duplicate stores into the solver.
        if self.copy_sources.contains_key(&base)
            && (field.starts_with("exact:") || &*field == SYMBOL_KEY)
        {
            for source in self.sources(base) {
                if source != base && matches!(source, FlowVar::Local(_) | FlowVar::Temp(_)) {
                    self.field_sources
                        .entry(source)
                        .or_default()
                        .entry(field.clone())
                        .or_default()
                        .push(value);
                }
            }
        }
        self.store_value(base, field, value, kind);
    }

    // A later read can select this value and mutate it. Keep the
    // alias out of the named fields and the literal shape index.
    fn keyed_member(&mut self, base: FlowVar, value: FlowVar) {
        if value != FlowVar::Prim {
            self.emit_store(base, KEYED_MEMBER.into(), value, StoreKind::Unindexed);
        }
    }

    fn write(&mut self, place: &Place, value: FlowVar) {
        match place {
            Place::Var(var) => self.copy(*var, value),
            Place::Field { base, field } => {
                self.write_field(*base, field.clone(), value, StoreKind::Possible)
            }
            Place::UnknownField { base, computed } => {
                if *computed {
                    self.write_argument(*base, None, value);
                    self.keyed_member(*base, value);
                }
                self.computed_write(*base);
                self.sink(value);
            }
            Place::Global => self.sink(value),
        }
    }

    // Property keys.

    fn private_field(&self, name: &str) -> Box<str> {
        for (span, names) in self.private_scopes.iter().rev() {
            if names.contains(name) {
                return format!("private:{}:{}:{name}", span.0, span.1).into();
            }
        }
        format!("private:unbound:{name}").into()
    }

    /// The field a property key names, or `None` when the rows cannot know
    /// it; a key expression the rows cannot fold is lowered and escapes.
    fn key_field(&mut self, key: &PropertyKey<'_>, computed: bool) -> Option<Box<str>> {
        match key {
            PropertyKey::StaticIdentifier(identifier) if !computed => {
                Some(format!("exact:{}", identifier.name).into())
            }
            PropertyKey::StaticIdentifier(_) => None,
            PropertyKey::PrivateIdentifier(identifier) => {
                Some(self.private_field(identifier.name.as_str()))
            }
            _ => key
                .as_expression()
                .and_then(|expression| self.expression_field(expression)),
        }
    }

    fn member_field(&mut self, key: MemberKey<'_, '_>) -> Option<Box<str>> {
        match key {
            MemberKey::Static(name) => Some(format!("exact:{name}").into()),
            MemberKey::Private(name) => Some(self.private_field(name)),
            MemberKey::Computed(expression) => self.expression_field(expression),
        }
    }

    /// The field a computed key names when it is a literal.
    fn expression_field(&mut self, expression: &Expression<'_>) -> Option<Box<str>> {
        if self.is_symbol_key(expression) {
            // Creating a symbol still evaluates its arguments.
            if matches!(
                expression.get_inner_expression(),
                Expression::CallExpression(_)
            ) {
                let key = self.expression(expression);
                self.sink(key);
            }
            return Some(SYMBOL_KEY.into());
        }
        let folded = self.constant_string(expression, 0).or_else(|| {
            match expression.get_inner_expression() {
                Expression::StringLiteral(literal) => Some(literal.value.to_string()),
                Expression::BooleanLiteral(literal) => Some(literal.value.to_string()),
                Expression::NullLiteral(_) => Some("null".to_string()),
                Expression::NumericLiteral(literal) => integral_key(literal.value),
                Expression::Identifier(reference) => {
                    let symbol = crate::ts::reference_symbol(self.scoping, self.nodes, reference)?;
                    let declaration = self.scoping.symbol_declaration(symbol);
                    if let oxc_ast::AstKind::VariableDeclarator(decl) = self.nodes.kind(declaration)
                        && decl.kind == VariableDeclarationKind::Const
                        && matches!(decl.id, BindingPattern::BindingIdentifier(_))
                        && !self.dynamic.reaches(symbol)
                        && let Expression::NumericLiteral(literal) =
                            decl.init.as_ref()?.get_inner_expression()
                    {
                        integral_key(literal.value)
                    } else {
                        None
                    }
                }
                Expression::TemplateLiteral(literal) => {
                    literal.single_quasi().map(|quasi| quasi.to_string())
                }
                _ => None,
            }
        });
        if let Some(folded) = folded {
            return Some(format!("exact:{folded}").into());
        }
        let value = self.expression(expression);
        self.sink(value);
        None
    }

    /// Whether `expression` is a symbol: a well-known one (`Symbol.iterator`)
    /// or one `Symbol(...)` or `Symbol.for(...)` makes. A symbol key never
    /// names a field a string key names.
    pub(super) fn is_symbol_key(&mut self, expression: &Expression<'_>) -> bool {
        let symbol = |lowerer: &mut Self, expression: &Expression<'_>| {
            matches!(expression.get_inner_expression(), Expression::Identifier(reference)
                if reference.name == "Symbol" && lowerer.reference_local(reference).is_none())
        };
        match expression.get_inner_expression() {
            Expression::Identifier(reference) => {
                crate::ts::reference_symbol(self.scoping, self.nodes, reference)
                    .is_some_and(|id| self.symbol_keys.contains(&id))
            }
            Expression::StaticMemberExpression(member) => {
                matches!(
                    member.property.name.as_str(),
                    "asyncDispose"
                        | "asyncIterator"
                        | "dispose"
                        | "hasInstance"
                        | "isConcatSpreadable"
                        | "iterator"
                        | "match"
                        | "matchAll"
                        | "replace"
                        | "search"
                        | "species"
                        | "split"
                        | "toPrimitive"
                        | "toStringTag"
                        | "unscopables"
                ) && symbol(self, &member.object)
            }
            Expression::CallExpression(call) => match call.callee.get_inner_expression() {
                Expression::StaticMemberExpression(member) => {
                    member.property.name == "for" && symbol(self, &member.object)
                }
                callee => symbol(self, callee),
            },
            _ => false,
        }
    }

    fn constant_string(&self, expression: &Expression<'_>, depth: u8) -> Option<String> {
        if depth >= 16 {
            return None;
        }
        match expression.get_inner_expression() {
            Expression::StringLiteral(literal) => Some(literal.value.to_string()),
            Expression::TemplateLiteral(literal) => {
                literal.single_quasi().map(|quasi| quasi.to_string())
            }
            Expression::Identifier(reference) => {
                let symbol = crate::ts::reference_symbol(self.scoping, self.nodes, reference)?;
                self.constants.get(&(symbol.index() as u32)).cloned()
            }
            Expression::BinaryExpression(binary) if binary.operator == BinaryOperator::Addition => {
                let left = self.constant_string(&binary.left, depth + 1)?;
                let right = self.constant_string(&binary.right, depth + 1)?;
                Some(left + &right)
            }
            _ => None,
        }
    }

    // Expressions.

    fn expression(&mut self, expression: &Expression<'_>) -> FlowVar {
        if self.aborted {
            return FlowVar::Open;
        }
        match expression {
            Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_)
            | Expression::NumericLiteral(_)
            | Expression::BigIntLiteral(_)
            | Expression::RegExpLiteral(_)
            | Expression::StringLiteral(_) => FlowVar::Prim,
            Expression::TemplateLiteral(literal) => {
                for expression in &literal.expressions {
                    let value = self.expression(expression);
                    self.sink(value);
                }
                FlowVar::Prim
            }
            Expression::Identifier(reference) => match self.reference_local(reference) {
                Some(FlowVar::Local(symbol)) => self
                    .current_local_version(symbol)
                    .unwrap_or(FlowVar::Local(symbol)),
                Some(local) => local,
                None => match reference.name.as_str() {
                    "undefined" => FlowVar::Prim,
                    "Object" => self.intrinsic_value(Intrinsic::Object),
                    "Array" => self.intrinsic_value(Intrinsic::ImplicitConstructor(
                        super::PrototypeFamily::Array,
                    )),
                    "Function" => self.intrinsic_value(Intrinsic::ImplicitConstructor(
                        super::PrototypeFamily::Function,
                    )),
                    "Reflect" => self.intrinsic_value(Intrinsic::Reflect),
                    "globalThis" | "window" | "self" => self.intrinsic_value(Intrinsic::Global),
                    "arguments" => self.arguments(Some(flow_span(reference.span))),
                    "module" => FlowVar::Module,
                    "exports" => FlowVar::Exports,
                    name if super::platform::embedded()
                        .and_then(|p| p.app.as_ref())
                        .is_some_and(|app| app.globals.iter().any(|g| g == name)) =>
                    {
                        let value = self.temp();
                        self.copy(value, FlowVar::Outside);
                        self.flows.globals.push((value, name.into()));
                        value
                    }
                    _ => FlowVar::Outside,
                },
            },
            Expression::MetaProperty(_) | Expression::Super(_) => FlowVar::Open,
            Expression::ArrayExpression(array) => self.array(array),
            Expression::ArrowFunctionExpression(arrow) => self.arrow(arrow),
            Expression::AssignmentExpression(assignment) => self.assignment(assignment),
            Expression::AwaitExpression(expression) => {
                let value = self.expression(&expression.argument);
                let fulfilled = self.load(value, "$fulfilled".into());
                self.join(value, fulfilled)
            }
            Expression::YieldExpression(expression) => {
                if let Some(argument) = &expression.argument {
                    let mut value = self.expression(argument);
                    if expression.delegate {
                        value = self.iteration_values(value);
                    }
                    // An implicit iterator call can hand this value to a
                    // mutating consumer without a visible call to next().
                    self.consume(value);
                    if let Some(frame) = self.frames.last() {
                        let ret = FlowVar::Return(frame.span);
                        self.store(ret, "$elements".into(), value);
                    }
                }
                FlowVar::Outside
            }
            Expression::BinaryExpression(binary) => self.binary(binary),
            Expression::CallExpression(call) => self.call(call),
            Expression::ChainExpression(chain) => match &chain.expression {
                ChainElement::CallExpression(call) => self.call(call),
                ChainElement::TSNonNullExpression(expression) => {
                    self.expression(&expression.expression)
                }
                ChainElement::ComputedMemberExpression(member) => {
                    self.member_read(&member.object, MemberKey::Computed(&member.expression))
                }
                ChainElement::StaticMemberExpression(member) => {
                    self.member_read(&member.object, MemberKey::Static(&member.property.name))
                }
                ChainElement::PrivateFieldExpression(member) => {
                    self.member_read(&member.object, MemberKey::Private(&member.field.name))
                }
            },
            Expression::ClassExpression(class) => self.class(class),
            Expression::ConditionalExpression(conditional) => {
                self.expression(&conditional.test);
                let consequent = self.expression(&conditional.consequent);
                let alternate = self.expression(&conditional.alternate);
                self.join(consequent, alternate)
            }
            Expression::FunctionExpression(function) => {
                self.function(function.span, function, Invocable::PLAIN)
            }
            Expression::ImportExpression(import) => {
                let mut arguments = vec![self.expression(&import.source)];
                if let Some(options) = &import.options {
                    arguments.push(self.expression(options));
                }
                let result = self.temp();
                if let Expression::StringLiteral(path) = &import.source {
                    // A dynamic import yields a promise, not the namespace itself.
                    // Keep the open call result too: a callable export named
                    // `then` can change what awaiting this promise produces.
                    let module =
                        self.request(path.value.as_str(), ImportSyntax::DynamicImport, true);
                    self.flows.rows.push(FlowRow::Alloc {
                        dst: result,
                        object: FlowObject::Site(flow_span(import.span)),
                    });
                    self.store(result, "$fulfilled".into(), module);
                    self.store(result, "$fulfilled".into(), FlowVar::Open);
                }
                self.flows.calls.push(FlowCall {
                    site: flow_span(import.span),
                    callee: FlowVar::Open,
                    receiver: None,
                    arguments,
                    spread_from: None,
                    result,
                    constructs: None,
                    construct: false,
                    model: None,
                });
                result
            }
            Expression::LogicalExpression(logical) => {
                let left = self.expression(&logical.left);
                let right = self.expression(&logical.right);
                // `a && b` is `a` only when `a` is falsy, and no object or
                // function is falsy.
                if logical.operator == LogicalOperator::And {
                    return right;
                }
                self.join(left, right)
            }
            Expression::NewExpression(new) => self.construct(new),
            Expression::ObjectExpression(object) => self.object(object),
            Expression::ParenthesizedExpression(expression) => {
                self.expression(&expression.expression)
            }
            Expression::SequenceExpression(sequence) => {
                let mut value = FlowVar::Prim;
                for expression in &sequence.expressions {
                    value = self.expression(expression);
                }
                value
            }
            Expression::TaggedTemplateExpression(tagged) => self.tagged_template(tagged),
            Expression::ThisExpression(_) => self.this(),
            Expression::UnaryExpression(unary) => match unary.operator {
                // These read the operand's type or truth only.
                UnaryOperator::Typeof | UnaryOperator::LogicalNot | UnaryOperator::Void => {
                    self.expression(&unary.argument);
                    FlowVar::Prim
                }
                UnaryOperator::Delete => {
                    if let Some(member) = unary.argument.get_member_expr() {
                        // Deleting an own field can expose an inherited one.
                        // Evaluate its reference without reading the getter.
                        let base = self.expression(member.object());
                        let field = match member {
                            MemberExpression::ComputedMemberExpression(m) => {
                                self.expression_field(&m.expression)
                            }
                            MemberExpression::StaticMemberExpression(m) => {
                                Some(format!("exact:{}", m.property.name).into())
                            }
                            MemberExpression::PrivateFieldExpression(_) => None,
                        };
                        if let Some(field) = field {
                            self.write_field(base, field, FlowVar::Open, StoreKind::Possible);
                        } else {
                            self.computed_write(base);
                        }
                    } else {
                        self.expression(&unary.argument);
                    }
                    FlowVar::Prim
                }
                UnaryOperator::UnaryPlus
                | UnaryOperator::UnaryNegation
                | UnaryOperator::BitwiseNot => {
                    let value = self.expression(&unary.argument);
                    self.sink(value);
                    FlowVar::Prim
                }
            },
            Expression::UpdateExpression(update) => self.update(update),
            Expression::PrivateInExpression(expression) => {
                self.expression(&expression.right);
                FlowVar::Prim
            }
            Expression::JSXElement(element) => self.jsx_element(element),
            Expression::JSXFragment(fragment) => self.jsx_fragment(fragment),
            Expression::V8IntrinsicExpression(_) => self.abort(),
            Expression::TSAsExpression(expression) => self.expression(&expression.expression),
            Expression::TSSatisfiesExpression(expression) => {
                self.expression(&expression.expression)
            }
            Expression::TSTypeAssertion(expression) => self.expression(&expression.expression),
            Expression::TSNonNullExpression(expression) => self.expression(&expression.expression),
            Expression::TSInstantiationExpression(expression) => {
                self.expression(&expression.expression)
            }
            Expression::ComputedMemberExpression(member) => {
                self.member_read(&member.object, MemberKey::Computed(&member.expression))
            }
            Expression::StaticMemberExpression(member) => {
                self.member_read(&member.object, MemberKey::Static(&member.property.name))
            }
            Expression::PrivateFieldExpression(member) => {
                self.member_read(&member.object, MemberKey::Private(&member.field.name))
            }
        }
    }

    fn member_base(&mut self, object: &Expression<'_>) -> FlowVar {
        if matches!(object, Expression::Super(_)) {
            // A method's home object is the class for a static member, and
            // its prototype object otherwise.
            match self.classes.last() {
                Some(frame) if frame.static_member => {
                    let home = frame.constructor;
                    self.load(home, "$proto".into())
                }
                Some(frame) => {
                    let home = frame.prototype;
                    self.load(home, "$proto".into())
                }
                None => FlowVar::Open,
            }
        } else {
            self.expression(object)
        }
    }

    fn member_read(&mut self, object: &Expression<'_>, key: MemberKey<'_, '_>) -> FlowVar {
        let base = self.member_base(object);
        match self.member_field(key) {
            Some(field) => self.load(base, field),
            None => {
                self.sink(base);
                self.dynamic_value(base)
            }
        }
    }

    fn dynamic_value(&mut self, base: FlowVar) -> FlowVar {
        let value = self.load(base, DYNAMIC_VALUE.into());
        // A computed read of a local array can return a callback or the
        // receiver of a subsequent write. Keep the actual element links
        // alongside the unknown key, without selecting a fixed position.
        let sources = self.sources(base);
        if sources.iter().any(|source| {
            self.field_sources.get(source).is_some_and(|fields| {
                // Wrapping a parameter as `x = [x]` stores the old
                // value. Reading the merged binding back as its own
                // element would make every argument a recursive array.
                fields.contains_key("$array")
                    && !fields
                        .get("$elements")
                        .is_some_and(|elements| elements.iter().all(|&element| element == base))
            })
        }) {
            let elements = self.load(base, super::NUMERIC_ELEMENTS.into());
            self.copy(value, elements);
            let arrays_only = self.frames.last().is_some_and(|frame| {
                frame.normalized_arrays.contains(&base)
                    && !(frame.maps_arguments && frame.arguments_opened)
            });
            if !arrays_only {
                // A local alternative can supply a bound callback even
                // when the read is handed to several different helpers.
                // Keep its data fields before those argument paths join.
                let mut members = BTreeSet::new();
                for source in sources {
                    if let Some(fields) = self.field_sources.get(&source)
                        && !fields.contains_key("$array")
                    {
                        for (key, values) in fields {
                            if key.starts_with("exact:") {
                                members.extend(values.iter().copied());
                            }
                        }
                    }
                }
                for member in members {
                    self.copy(value, member);
                }
            }
            self.flows
                .intrinsic_roots
                .push((value, Intrinsic::ComputedArray { base, arrays_only }));
        }
        self.join(value, FlowVar::Open)
    }

    /// An unknown key can select an array element or a stored writer,
    /// even if the caller extracts the value before calling it. Retain
    /// the unknown alternative for fields the rows cannot name.
    fn unknown_field_read(&mut self, base: FlowVar) -> FlowVar {
        let elements = self.load(base, CALLEE_ELEMENTS.into());
        self.join(elements, FlowVar::Open)
    }

    fn binary(&mut self, binary: &BinaryExpression<'_>) -> FlowVar {
        let left = self.expression(&binary.left);
        let right = self.expression(&binary.right);
        let compares_identity = match binary.operator {
            BinaryOperator::StrictEquality | BinaryOperator::StrictInequality => true,
            BinaryOperator::Equality | BinaryOperator::Inequality => {
                is_nullish(&binary.left) || is_nullish(&binary.right)
            }
            _ => false,
        };
        // Other operators convert their operands, which runs their methods.
        if !compares_identity {
            self.sink(left);
            self.sink(right);
        }
        FlowVar::Prim
    }

    /// In `this.m = this.m.bind(..)` the right side runs before the write, so
    /// it binds the method `this` inherits, and every later read of `m` finds
    /// that bound function. `start` is the first temporary of `value`.
    ///
    /// Only objects the package constructs hold it here. An instance outside
    /// code makes is open at every read already.
    fn inherited_bind(&mut self, field: &str, value: &Expression<'_>, start: u32) {
        let Expression::CallExpression(call) = value.get_inner_expression() else {
            return;
        };
        let Some(bind) = call.callee.get_inner_expression().as_member_expression() else {
            return;
        };
        let Expression::StaticMemberExpression(method) = bind.object().get_inner_expression()
        else {
            return;
        };
        if bind.static_property_name() != Some("bind")
            || field.strip_prefix("exact:") != Some(method.property.name.as_str())
            || !is_this(&method.object)
        {
            return;
        }
        let bound = self.flows.bound_values.range(FlowVar::Temp(start)..);
        let Some(mut bound) = bound.last().map(|(_, bound)| bound.clone()) else {
            return;
        };
        let this = self.this();
        bound.receiver = self.load(this, super::CONSTRUCTED.into());
        let prototype = self.load(bound.receiver, "$proto".into());
        bound.target = self.load(prototype, field.into());
        let result = self.temp();
        self.copy(result, bound.target);
        self.store(bound.receiver, field.into(), result);
        self.flows.bound_values.insert(result, bound);
    }

    fn assignment(&mut self, assignment: &AssignmentExpression<'_>) -> FlowVar {
        if assignment.operator.is_assign() {
            let start = self.next_temp;
            let value = self.expression(&assignment.right);
            self.assign(&assignment.left, value);
            if let AssignmentTarget::StaticMemberExpression(target) = &assignment.left
                && is_this(&target.object)
            {
                let field = format!("exact:{}", target.property.name);
                self.inherited_bind(&field, &assignment.right, start);
            }
            if let AssignmentTarget::AssignmentTargetIdentifier(target) = &assignment.left
                && let Some(symbol) = crate::ts::reference_symbol(self.scoping, self.nodes, target)
            {
                let key = symbol.index() as u32;
                let versions = self.current_versions_mut();
                if versions.contains_key(&key) {
                    versions.insert(key, value);
                }
            }
            return value;
        }
        let Some(target) = assignment.left.as_simple_assignment_target() else {
            let value = self.expression(&assignment.right);
            self.sink(value);
            return FlowVar::Open;
        };
        let place = self.place(target);
        let current = self.read(&place);
        let value = self.expression(&assignment.right);
        if assignment.operator == AssignmentOperator::LogicalAnd {
            // The place keeps its value only when that value is falsy.
            self.write(&place, value);
            return value;
        }
        if assignment.operator.is_logical() {
            let joined = self.join(current, value);
            self.write(&place, joined);
            return joined;
        }
        self.sink(current);
        self.sink(value);
        self.write(&place, FlowVar::Prim);
        debug_assert!(assignment.operator != AssignmentOperator::Assign);
        FlowVar::Prim
    }

    fn update(&mut self, update: &UpdateExpression<'_>) -> FlowVar {
        let place = self.place(&update.argument);
        let current = self.read(&place);
        self.sink(current);
        self.write(&place, FlowVar::Prim);
        FlowVar::Prim
    }

    // Calls.

    /// The callee of a call and the receiver it passes.
    fn callee(&mut self, callee: &Expression<'_>) -> (FlowVar, Option<FlowVar>) {
        let callee = callee.get_inner_expression();
        let member = match callee {
            Expression::Super(_) => {
                let parent = match self.classes.last() {
                    Some(frame) => {
                        let constructor = frame.constructor;
                        self.load(constructor, "$proto".into())
                    }
                    None => FlowVar::Open,
                };
                return (parent, Some(self.this()));
            }
            Expression::ComputedMemberExpression(member) => {
                Some((&member.object, MemberKey::Computed(&member.expression)))
            }
            Expression::StaticMemberExpression(member) => {
                Some((&member.object, MemberKey::Static(&member.property.name)))
            }
            Expression::PrivateFieldExpression(member) => {
                Some((&member.object, MemberKey::Private(&member.field.name)))
            }
            _ => None,
        };
        let Some((object, key)) = member else {
            return (self.expression(callee), None);
        };
        let base = self.member_base(object);
        let receiver = if matches!(object, Expression::Super(_)) {
            self.this()
        } else {
            base
        };
        let function = match self.member_field(key) {
            Some(field) => self.load(base, field),
            None => self.unknown_field_read(base),
        };
        (function, Some(receiver))
    }

    /// Keep a positional alternative only for a dense literal or a
    /// local constant whose sole reference is this spread. An alias could
    /// otherwise have changed the length or replaced an element.
    fn spread_literal(&self, expression: &Expression<'_>, value: FlowVar) -> Option<Vec<FlowVar>> {
        let array = match expression.get_inner_expression() {
            Expression::ArrayExpression(_) => value,
            Expression::Identifier(id) => {
                let symbol = crate::ts::reference_symbol(self.scoping, self.nodes, id)?;
                let declaration = self.scoping.symbol_declaration(symbol);
                let oxc_ast::AstKind::VariableDeclarator(decl) = self.nodes.kind(declaration)
                else {
                    return None;
                };
                if decl.kind != VariableDeclarationKind::Const
                    || !matches!(decl.id, BindingPattern::BindingIdentifier(_))
                    || !matches!(
                        decl.init.as_ref()?.get_inner_expression(),
                        Expression::ArrayExpression(_)
                    )
                    || self.dynamic.reaches(symbol)
                    || self.scoping.get_resolved_reference_ids(symbol).len() != 1
                    // An inline export adds no local reference, but an
                    // importer can still mutate the array before the spread.
                    || matches!(
                        self.nodes.parent_kind(self.nodes.parent_id(declaration)),
                        oxc_ast::AstKind::ExportNamedDeclaration(_)
                    )
                {
                    return None;
                }
                let [source] = self.copy_sources.get(&value)?.as_slice() else {
                    return None;
                };
                *source
            }
            _ => return None,
        };
        self.array_arguments(array)
    }

    fn arguments_of(&mut self, arguments: &[Argument<'_>]) -> (Vec<FlowVar>, Option<usize>) {
        let mut values = Vec::with_capacity(arguments.len());
        let mut spread_from = None;
        let mut positions = Some(Vec::new());
        for argument in arguments {
            let value = match argument {
                Argument::SpreadElement(spread) => {
                    let value = self.expression(&spread.argument);
                    // Even a fresh array uses its inherited iterator. A
                    // replacement can change both the values and the
                    // positions of every argument following the spread.
                    self.sink(value);
                    spread_from.get_or_insert(values.len());
                    if let Some(tail) = positions.as_mut() {
                        if let Some(elements) = self.spread_literal(&spread.argument, value) {
                            tail.extend(elements);
                        } else {
                            positions = None;
                        }
                    }
                    values.push(self.iteration_values(value));
                    continue;
                }
                _ => argument
                    .as_expression()
                    .map_or(FlowVar::Open, |expression| self.expression(expression)),
            };
            if spread_from.is_some()
                && let Some(tail) = positions.as_mut()
            {
                tail.push(value);
            }
            values.push(value);
        }
        if let (Some(start), Some(tail)) = (spread_from, positions) {
            self.flows
                .spread_positions
                .insert(values[start], (values.len() - start, tail));
        }
        (values, spread_from)
    }

    fn call(&mut self, call: &CallExpression<'_>) -> FlowVar {
        if is_direct_eval(call) {
            return self.direct_eval(call);
        }
        if let Some(value) = self.platform_call(call) {
            return value;
        }
        if let Some(value) = self.builtin_call(call) {
            return value;
        }
        let (callee, receiver, arguments, spread_from) = if !call.optional
            && !self.current_versions().is_empty()
            && let Some(iife) = match call.callee.get_inner_expression() {
                Expression::FunctionExpression(function) if self.runs_in_place(function) => {
                    Some(Ok(function))
                }
                Expression::ArrowFunctionExpression(arrow) if !arrow.r#async => Some(Err(arrow)),
                _ => None,
            } {
            let (arguments, spread_from) = self.arguments_of(&call.arguments);
            let inherited = self.current_versions().clone();
            let (callee, exit_versions) = match iife {
                Ok(function) => self.function_with_versions(
                    function.span,
                    function,
                    Invocable::PLAIN,
                    inherited.clone(),
                ),
                Err(arrow) => self.arrow_with_versions(arrow, inherited.clone()),
            };
            let current = self.current_versions_mut();
            for key in inherited.keys() {
                if let Some(&updated) = exit_versions.get(key) {
                    current.insert(*key, updated);
                } else {
                    current.remove(key);
                }
            }
            (callee, None, arguments, spread_from)
        } else {
            let (callee, receiver) = self.callee(&call.callee);
            let (arguments, spread_from) = self.arguments_of(&call.arguments);
            (callee, receiver, arguments, spread_from)
        };
        let site = flow_span(normalized_call_expression_span(self.source, call));
        let result = self.temp();
        if let Some(receiver) = receiver {
            self.install_accessor(callee, receiver, &arguments);
        }
        self.forward_bound_calls(callee, site, &arguments, spread_from, result);
        let wrapped = if spread_from.is_none() {
            self.wrapper_result(&call.callee, &arguments, site)
        } else {
            None
        };
        self.flows.calls.push(FlowCall {
            site,
            callee,
            receiver,
            arguments,
            spread_from,
            result,
            constructs: None,
            construct: matches!(call.callee.get_inner_expression(), Expression::Super(_)),
            model: None,
        });
        // A wrapper's call keeps its edge, and takes its value from its own
        // arguments rather than from the return every call shares.
        wrapped.unwrap_or(result)
    }

    /// A direct eval: the bindings its code can name are open from the start
    /// of the walk, see [`DynamicScope`]. Its arguments and, where its code is
    /// not known, `this` and `arguments` of the function around it escape to
    /// that code, and what it returns is open.
    fn direct_eval(&mut self, call: &CallExpression<'_>) -> FlowVar {
        let (arguments, _) = self.arguments_of(&call.arguments);
        for argument in arguments {
            self.sink(argument);
        }
        if self.dynamic.opens_context(call.span) {
            let this = self.this();
            self.rewrite(this);
            self.arguments(None);
        }
        FlowVar::Open
    }

    fn builtin_call(&mut self, call: &CallExpression<'_>) -> Option<FlowVar> {
        if let Expression::Identifier(reference) = call.callee.get_inner_expression()
            && reference.name == "require"
            && !self.dynamic.opens_wrapper()
            && self.reference_local(reference).is_none()
            && let [argument] = call.arguments.as_slice()
            && let Some(Expression::StringLiteral(specifier)) = argument.as_expression()
        {
            let module = self.request(specifier.value.as_str(), ImportSyntax::Require, false);
            return Some(self.load(module, "exact:exports".into()));
        }
        None
    }

    fn construct(&mut self, new: &NewExpression<'_>) -> FlowVar {
        if let Some(value) = self.platform_construct(new) {
            return value;
        }
        let object = flow_span(new.span);
        let instance = self.temp();
        self.flows.rows.push(FlowRow::Alloc {
            dst: instance,
            object: FlowObject::Site(object),
        });
        let callee = self.expression(&new.callee);
        let prototype = self.load(callee, "exact:prototype".into());
        self.store(instance, "$proto".into(), prototype);
        let (arguments, spread_from) = self.arguments_of(&new.arguments);
        let result = self.temp();
        self.flows.calls.push(FlowCall {
            site: flow_span(normalized_new_expression_span(self.source, new)),
            callee,
            receiver: Some(instance),
            arguments,
            spread_from,
            result,
            constructs: Some(object),
            construct: true,
            model: None,
        });
        self.join(instance, result)
    }

    fn tagged_template(&mut self, tagged: &TaggedTemplateExpression<'_>) -> FlowVar {
        let (callee, receiver) = self.callee(&tagged.tag);
        let mut arguments = vec![FlowVar::Prim];
        for expression in &tagged.quasi.expressions {
            arguments.push(self.expression(expression));
        }
        let result = self.temp();
        self.flows.calls.push(FlowCall {
            site: flow_span(normalized_tagged_template_span(tagged)),
            callee,
            receiver,
            arguments,
            spread_from: None,
            result,
            constructs: None,
            construct: false,
            model: None,
        });
        result
    }

    // Literals.

    fn object_rest(&mut self, span: Span, source: FlowVar) -> FlowVar {
        let copy = self.temp();
        self.flows.rows.push(FlowRow::Alloc {
            dst: copy,
            object: FlowObject::Site(flow_span(span)),
        });
        // The excluded keys need not be statically known. A possible
        // shallow copy preserves nested aliases but never proves a read.
        self.store(copy, SNAPSHOT_SOURCE.into(), source);
        self.sink(source);
        self.rewrite(copy);
        copy
    }

    fn object(&mut self, object: &ObjectExpression<'_>) -> FlowVar {
        let instance = self.temp();
        self.flows.rows.push(FlowRow::Alloc {
            dst: instance,
            object: FlowObject::Site(flow_span(object.span)),
        });
        for property in &object.properties {
            match property {
                ObjectPropertyKind::SpreadProperty(spread) => {
                    let value = self.expression(&spread.argument);
                    // Snapshot known fields. For an opaque source retain a
                    // possible copy so writes through nested aliases reach
                    // their objects. The rewrite keeps those reads open.
                    let start = self.flows.rows.len();
                    if self.copy_known_fields(instance, value, true) {
                        self.spreads
                            .entry(instance)
                            .or_default()
                            .push(SpreadSnapshot {
                                source: value,
                                stores: start..self.flows.rows.len(),
                            });
                    } else if value != FlowVar::Prim {
                        self.store(instance, SNAPSHOT_SOURCE.into(), value);
                    }
                    self.sink(value);
                    self.rewrite(instance);
                }
                ObjectPropertyKind::ObjectProperty(property) => {
                    self.object_property(instance, property);
                }
            }
        }
        instance
    }

    fn object_property(&mut self, instance: FlowVar, property: &ObjectProperty<'_>) {
        let field = self.key_field(&property.key, property.computed);
        if property.kind != PropertyKind::Init {
            // An accessor runs when the field is read or written.
            let value = match &property.value {
                Expression::FunctionExpression(function) => self.with_home(instance, |lowerer| {
                    lowerer.function(function.span, function, Invocable::CALL)
                }),
                value => self.expression(value),
            };
            let getter = property.kind == PropertyKind::Get;
            let key = field.as_deref().unwrap_or(KEYED_MEMBER);
            self.store(instance, accessor_field(getter, key), value);
            self.sink(value);
            self.rewrite(instance);
            return;
        }
        let value = match &property.value {
            Expression::FunctionExpression(function) if property.method => {
                self.with_home(instance, |lowerer| {
                    lowerer.function(
                        object_method_function_span(property),
                        function,
                        Invocable::CALL,
                    )
                })
            }
            value => self.expression(value),
        };
        let sets_prototype = !property.computed
            && !property.shorthand
            && field.as_deref() == Some("exact:__proto__");
        match field {
            Some(field) if !sets_prototype => {
                if let Some(name) = field.strip_prefix("exact:")
                    && super::platform::embedded().is_some_and(|p| p.array_prototype.contains(name))
                {
                    self.literal_methods
                        .entry(instance)
                        .or_default()
                        .insert(name.into());
                }
                self.store(instance, field, value);
            }
            Some(_) => {
                // A literal __proto__ initializer is a prototype link,
                // never an own property that a later spread can copy.
                self.store(instance, "$proto".into(), value);
                self.rewrite(instance);
                self.sink(value);
            }
            None => {
                self.keyed_member(instance, value);
                self.rewrite(instance);
                self.sink(value);
            }
        }
    }

    /// Lowers a method of an object literal, whose `super` reads the current
    /// prototype of the literal: the class around it is not its home object.
    fn with_home(&mut self, home: FlowVar, lower: impl FnOnce(&mut Self) -> FlowVar) -> FlowVar {
        self.classes.push(ClassFrame {
            constructor: home,
            prototype: home,
            static_member: false,
        });
        let value = lower(self);
        self.classes.pop();
        value
    }

    fn array(&mut self, array: &ArrayExpression<'_>) -> FlowVar {
        let instance = self.temp();
        self.flows.rows.push(FlowRow::Alloc {
            dst: instance,
            object: FlowObject::Site(flow_span(array.span)),
        });
        self.store(instance, "$array".into(), FlowVar::Prim);
        let mut spread = false;
        for (index, element) in array.elements.iter().enumerate() {
            match element {
                // A hole contributes an argument even at the end. Avoid
                // positional expansion from the shorter list of stores.
                ArrayExpressionElement::Elision(_) => {
                    self.store(instance, "$spread".into(), FlowVar::Prim)
                }
                ArrayExpressionElement::SpreadElement(element) => {
                    let value = self.expression(&element.argument);
                    let elements = self.iteration_values(value);
                    self.store(instance, "$elements".into(), elements);
                    self.store(instance, "$spread".into(), FlowVar::Prim);
                    spread = true;
                }
                _ => {
                    let Some(expression) = element.as_expression() else {
                        continue;
                    };
                    let value = self.expression(expression);
                    self.store(instance, "$keys".into(), FlowVar::Prim);
                    if spread {
                        self.store(instance, "$elements".into(), value);
                    } else {
                        self.store(instance, format!("exact:{index}").into(), value);
                    }
                }
            }
        }
        instance
    }
}

/// The key of a member expression.
#[derive(Clone, Copy)]
enum MemberKey<'k, 'a> {
    Static(&'k str),
    Private(&'k str),
    Computed(&'k Expression<'a>),
}

/// The functions with a `return` other than as the last statement of the body.
fn early_returns(nodes: &oxc_semantic::AstNodes<'_>) -> BTreeSet<oxc_semantic::NodeId> {
    let mut functions = BTreeSet::new();
    for node in nodes.iter() {
        let oxc_ast::AstKind::ReturnStatement(statement) = node.kind() else {
            continue;
        };
        if let oxc_ast::AstKind::FunctionBody(body) = nodes.parent_kind(node.id())
            && body
                .statements
                .last()
                .is_some_and(|last| last.span() == statement.span)
        {
            continue;
        }
        functions.extend(nodes.ancestor_ids(node.id()).find(|&id| {
            matches!(
                nodes.kind(id),
                oxc_ast::AstKind::Function(_) | oxc_ast::AstKind::ArrowFunctionExpression(_)
            )
        }));
    }
    functions
}

fn is_this(expression: &Expression<'_>) -> bool {
    matches!(
        expression.get_inner_expression(),
        Expression::ThisExpression(_)
    )
}

fn is_nullish(expression: &Expression<'_>) -> bool {
    let expression = expression.get_inner_expression();
    expression.is_null() || expression.is_undefined() || expression.is_void_0()
}

/// The property key an integral number converts to.
fn integral_key(value: f64) -> Option<String> {
    if value == 0.0 {
        return Some("0".to_string());
    }
    (value.fract() == 0.0 && value.abs() < 1e21).then(|| format!("{value}"))
}

/// The bindings a declaration introduces.
fn declared_symbols(declaration: &Declaration<'_>, symbols: &mut Vec<oxc_semantic::SymbolId>) {
    match declaration {
        Declaration::VariableDeclaration(declaration) => {
            for declarator in &declaration.declarations {
                pattern_symbols(&declarator.id, symbols);
            }
        }
        Declaration::FunctionDeclaration(function) => {
            symbols.extend(function.id.as_ref().and_then(|id| id.symbol_id.get()));
        }
        Declaration::ClassDeclaration(class) => {
            symbols.extend(class.id.as_ref().and_then(|id| id.symbol_id.get()));
        }
        Declaration::TSEnumDeclaration(declaration) => {
            symbols.extend(declaration.id.symbol_id.get());
        }
        Declaration::TSModuleDeclaration(declaration) => {
            if let TSModuleDeclarationName::Identifier(identifier) = &declaration.id {
                symbols.extend(identifier.symbol_id.get());
            }
        }
        Declaration::TSImportEqualsDeclaration(declaration) => {
            symbols.extend(declaration.id.symbol_id.get());
        }
        Declaration::TSTypeAliasDeclaration(_)
        | Declaration::TSInterfaceDeclaration(_)
        | Declaration::TSGlobalDeclaration(_) => {}
    }
}

fn pattern_symbols(pattern: &BindingPattern<'_>, symbols: &mut Vec<oxc_semantic::SymbolId>) {
    match pattern {
        BindingPattern::BindingIdentifier(identifier) => {
            symbols.extend(identifier.symbol_id.get());
        }
        BindingPattern::AssignmentPattern(pattern) => pattern_symbols(&pattern.left, symbols),
        BindingPattern::ObjectPattern(pattern) => {
            for property in &pattern.properties {
                pattern_symbols(&property.value, symbols);
            }
            if let Some(rest) = &pattern.rest {
                pattern_symbols(&rest.argument, symbols);
            }
        }
        BindingPattern::ArrayPattern(pattern) => {
            for element in pattern.elements.iter().flatten() {
                pattern_symbols(element, symbols);
            }
            if let Some(rest) = &pattern.rest {
                pattern_symbols(&rest.argument, symbols);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::internal_core::{FileId, Language};
    use crate::ts::constraints::described::{describe, describe_program, find_factory_reaching};

    fn lower(source: &str) -> TsValueFlows {
        let file = SourceFile::new(
            FileId::from_raw(0),
            PathBuf::from("src/x.js"),
            "src/x.js".to_string(),
            Language::TypeScript,
            source.to_string().into(),
            "test-hash".to_string(),
        );
        lower_ts_source_value_flows(&file)
    }

    /// The span of the call whose text starts at the `nth` occurrence of
    /// `needle`.
    fn site_of(flows: &TsValueFlows, source: &str, needle: &str) -> FlowSpan {
        let start = u32::try_from(source.find(needle).expect("needle in source")).expect("offset");
        flows
            .calls
            .iter()
            .map(|call| call.site)
            .find(|site| site.0 == start)
            .expect("a call at the needle")
    }

    #[test]
    fn reflect_apply_reads_only_the_argument_list() {
        let flows = lower("function run(fn, receiver, args) { Reflect.apply(fn,receiver,args); }");
        let lists = flows
            .intrinsic_roots
            .iter()
            .filter(|(_, kind)| matches!(kind, Intrinsic::ApplySource(_)))
            .count();
        assert_eq!(lists, 1);
        assert!(
            flows
                .calls
                .iter()
                .any(|call| call.model.as_deref() == Some("global:Reflect.apply"))
        );
        assert!(
            flows
                .calls
                .iter()
                .all(|call| call.model.as_deref() != Some("member:apply"))
        );
    }

    #[test]
    fn popping_a_rest_argument_reads_elements_without_a_literal_reorder() {
        let flows = lower("function run(...args) { const cb = args.pop(); cb(); }");
        assert!(flows.lowered);
        // Only pop reads the element union. There are no literal positions
        // to update, even though a rest array inherits Array.prototype.
        let loads = flows
            .rows
            .iter()
            .filter(|row| {
                matches!(row,
                    FlowRow::Load {field, ..} if field.as_ref() == "$elements"
                )
            })
            .count();
        assert_eq!(loads, 1);
    }

    #[test]
    fn wrapping_a_parameter_does_not_make_it_its_own_element() {
        for (rhs, expected) in [
            ("[x]", false),
            ("[callback]", true),
            ("[x, callback]", true),
        ] {
            let flows = lower(&format!(
                "function read(x, k, callback) {{ if (!Array.isArray(x)) x = {rhs}; return x[k] }}"
            ));
            assert!(flows.lowered);
            assert_eq!(
                flows
                    .intrinsic_roots
                    .iter()
                    .any(|(_, kind)| matches!(kind, Intrinsic::ComputedArray { .. })),
                expected,
                "{rhs}"
            );
        }
    }

    #[test]
    fn repeated_mutations_share_the_array_element_union() {
        let source = format!(
            "function f() {{}} const a = [{}]; {} a[0]();",
            "f,".repeat(128),
            "a.reverse();".repeat(128)
        );
        let flows = lower(&source);
        assert!(flows.lowered);
        let loads = flows
            .rows
            .iter()
            .filter(|row| {
                matches!(row,
            FlowRow::Load { field, .. } if field.as_ref() == "$elements")
            })
            .count();
        assert_eq!(loads, 1);
        assert!(flows.rows.len() < 2048, "{} rows", flows.rows.len());
    }

    #[test]
    fn repeated_spreads_snapshot_each_distinct_field_source_once() {
        let mut source = String::from("function save() {} let a = {onClick: save};");
        for i in 0..16 {
            source.push_str(&format!("a = {{...a, n: {i}}};"));
        }
        let flows = lower(&source);
        assert!(flows.lowered);
        let handlers = flows
            .rows
            .iter()
            .filter(|row| {
                matches!(row,
                    FlowRow::Store { field, .. } if field.as_ref() == "exact:onClick"
                )
            })
            .count();
        assert_eq!(handlers, 17);
        assert!(flows.rows.len() < 200, "{} rows", flows.rows.len());
    }

    #[test]
    fn growing_spreads_do_not_replay_prior_snapshots_when_collecting_fields() {
        let mut source = String::from("function f() {} let a = {first: f};");
        for i in 0..64 {
            source.push_str(&format!("a = {{...a, k{i}: f}};"));
        }
        // A detached snapshot must retain its copied fields. Count the
        // open element and the enumeration effect separately so neither
        // can mask a missing field or a replayed snapshot.
        source.push_str("const b = {...a}; Object.values(a); Object.values(b);");
        let flows = lower(&source);
        assert!(flows.lowered);
        let mut effects = BTreeSet::new();
        let (mut fields, mut open, mut enumerated) = (0, 0, 0);
        for row in &flows.rows {
            match row {
                FlowRow::Load { field, dst, .. }
                    if field.as_ref() == crate::ts::constraints::ENUMERATED_VALUE =>
                {
                    effects.insert(*dst);
                }
                FlowRow::Store { field, src, .. } if field.as_ref() == "$elements" => {
                    if *src == FlowVar::Open {
                        open += 1;
                    } else if effects.contains(src) {
                        enumerated += 1;
                    } else {
                        fields += 1;
                    }
                }
                _ => {}
            }
        }
        assert_eq!(fields, 2 * 65);
        assert_eq!(open, 2);
        assert_eq!(enumerated, 2);
    }

    #[test]
    fn a_callback_parameter_call_is_named() {
        let source = "function apply(fn) { return fn(); }\nfunction cb() {}\napply(cb);\n";
        let flows = lower(source);
        assert!(flows.lowered);
        let described = describe(&flows, |_| true);
        assert_eq!(
            described.named.get(&site_of(&flows, source, "fn()")),
            Some(&0)
        );
        assert_eq!(
            described.named.get(&site_of(&flows, source, "apply(cb)")),
            Some(&1)
        );
    }

    fn assert_named(source: &str, needles: &[&str]) {
        let flows = lower(source);
        assert!(flows.lowered);
        let described = describe(&flows, |_| true);
        for needle in needles {
            assert!(
                described
                    .named
                    .contains_key(&site_of(&flows, source, needle)),
                "{needle}: {described:?}"
            );
        }
    }

    #[test]
    fn object_fields_flow_through_parameters() {
        assert_named(
            "function f() {} function use(o) { o.run(); } const o = {}; o.run = f; use(o);",
            &["o.run()"],
        );
    }

    #[test]
    fn functions_hold_assigned_and_defined_properties() {
        assert_named(
            "function F() {} function g() {} F.run = g; Object.defineProperty(F, 'init', {value: g}); F.run(); F.init();",
            &["F.run()", "F.init()"],
        );
    }

    #[test]
    fn prototype_chains_and_own_shadowing_are_described() {
        assert_named(
            "function C() {} C.prototype.run = function run() {}; const o = new C(); o.run(); const p = Object.create(o); p.run();",
            &["new C()", "o.run()", "p.run()"],
        );
    }

    #[test]
    fn class_fields_inheritance_and_super_are_described() {
        assert_named(
            "function f() {} class A { constructor() {} run() {} } class B extends A { handler = f; constructor() { super(); } run() { super.run(); this.handler(); } } const b = new B(); b.run();",
            &[
                "super()",
                "super.run()",
                "this.handler()",
                "new B()",
                "b.run()",
            ],
        );
    }

    #[test]
    fn factories_are_found_through_the_receiver_of_a_method() {
        let flows = lower(
            "function keep(fn) { const held = fn; return function () { return held(); }; }\n\
             const kit = { keep, first(a) { return this.keep(a); }, \
             second(b) { return this.keep(b); } };\n\
             kit.first(() => 1); kit.second(() => 2);",
        );
        let reaching = find_factory_reaching(&[&flows], |_, _| true, |_, _| None);
        let sites: BTreeSet<_> = reaching.iter().map(|reach| reach.site).collect();
        assert_eq!(sites.len(), 2);
    }

    #[test]
    fn a_factory_constructor_keeps_its_initializer_and_prototype() {
        assert_named(
            "function make(initializer, proto) { function Made(def) { init(this, def); return this; } function init(inst, def) { initializer(inst, def); } Made.prototype.check = proto.check; Object.defineProperty(Made, 'init', {value: init}); return Made; } function initialize(inst, def) {} const C = make(initialize, {check() {}}); const inst = new C({}); inst.check(); C.init(inst, {});",
            &[
                "initializer(inst, def)",
                "new C({})",
                "inst.check()",
                "C.init(inst, {})",
            ],
        );
    }

    #[test]
    fn implicit_derived_constructors_forward_their_arguments_in_place() {
        let source = "function fallback() {} function supplied() {} class Base { constructor(callback = fallback) { callback(); } } class Derived extends Base {} new Derived(supplied);";
        let flows = lower(source);
        let derived = flows
            .functions
            .iter()
            .find(|function| {
                &source[function.span.0 as usize..function.span.1 as usize]
                    == "class Derived extends Base {}"
            })
            .expect("the implicit constructor")
            .span;
        // `constructor(...args) { super(...args) }`: the first arguments go
        // to the parent one to one, and the rest place is spread after them.
        assert!(flows.rests.contains(&derived));
        let forward = flows
            .calls
            .iter()
            .find(|call| call.site == derived)
            .expect("the parent call");
        let mut expected: Vec<FlowVar> = (0..IMPLICIT_FORWARDED)
            .map(|position| FlowVar::Param(derived, position))
            .collect();
        expected.push(FlowVar::Rest(derived));
        assert_eq!(forward.arguments, expected);
        assert_eq!(forward.spread_from, Some(usize::from(IMPLICIT_FORWARDED)));
    }

    #[test]
    fn constant_string_keys_are_folded() {
        assert_named(
            "function f() {} const PREFIX = 'on'; const o = {}; o[PREFIX + 'Open'] = f; o.onOpen();",
            &["o.onOpen()"],
        );
    }

    #[test]
    fn namespace_reexports_and_commonjs_requests_link_across_files() {
        for (library, barrel, main, needles) in [
            (
                "export function run() {}",
                "export * from './lib';",
                "import * as ns from './barrel'; ns.run();",
                vec!["ns.run()"],
            ),
            (
                "function run() {} module.exports = {run};",
                "module.exports = require('./lib');",
                "const ns = require('./barrel'); ns.run();",
                vec!["ns.run()"],
            ),
            (
                "exports.run = function run() {};",
                "export {run as task} from './lib';",
                "import {task} from './barrel'; task();",
                vec!["task()"],
            ),
        ] {
            let files = [lower(library), lower(barrel), lower(main)];
            assert!(files.iter().all(|flows| flows.lowered));
            let refs = files.iter().collect::<Vec<_>>();
            let described = describe_program(
                &refs,
                &[],
                |_, _| true,
                |file, request| match files[file].requests[request as usize].specifier.as_ref() {
                    "./lib" => Some(0),
                    "./barrel" => Some(1),
                    _ => None,
                },
            );
            for needle in needles {
                assert!(
                    described[2]
                        .named
                        .contains_key(&site_of(&files[2], main, needle)),
                    "{described:?}"
                );
            }
        }
    }

    #[test]
    fn an_exported_object_keeps_its_fields_but_an_escaped_object_opens_them() {
        let source = "export const api = {run() {}}; api.run();";
        let flows = lower(source);
        let described = describe(&flows, |_| true);
        assert!(described.escaped_objects.is_empty());
        assert!(
            described
                .named
                .contains_key(&site_of(&flows, source, "api.run()"))
        );
        // Outside code holds the object and may write the field: the rows
        // still name the one function the package stores there, and the
        // callee is open in that way alone.
        let source = "const api = {run() {}}; unknown(api); api.run();";
        let flows = lower(source);
        let described = describe(&flows, |_| true);
        let call = flows
            .calls
            .iter()
            .position(|call| call.site == site_of(&flows, source, "api.run()"))
            .expect("the call is lowered");
        assert!(described.callee_open_by_field.contains(&call));
        assert!(
            described
                .named
                .contains_key(&site_of(&flows, source, "api.run()"))
        );
        // The package writes the object under a key the rows cannot name:
        // the field may hold what the package put there, so the callee is
        // not described.
        let source = "const api = {run() {}}; api[key] = other; api.run();";
        let flows = lower(source);
        let described = describe(&flows, |_| true);
        assert!(described.callee_open_by_field.is_empty());
        assert!(
            !described
                .named
                .contains_key(&site_of(&flows, source, "api.run()"))
        );
    }

    #[test]
    fn prototype_lookup_respects_shadowing_and_opens_unknown_chains_and_cycles() {
        let source =
            "const p = {run() {}}; const o = Object.create(p); o.run = function own() {}; o.run();";
        let flows = lower(source);
        let described = describe(&flows, |_| true);
        assert!(
            described
                .named
                .contains_key(&site_of(&flows, source, "o.run()"))
        );
        assert!(described.lookups.is_empty());
        for source in [
            "const o = Object.create(unknown); o.run();",
            "const o = {}; Object.setPrototypeOf(o, o); o.run();",
        ] {
            let flows = lower(source);
            let described = describe(&flows, |_| true);
            assert!(
                !described
                    .named
                    .contains_key(&site_of(&flows, source, "o.run()"))
            );
        }
    }

    /// The functions whose objects reach `var` through copies.
    fn functions_reaching(flows: &TsValueFlows, var: FlowVar) -> BTreeSet<FlowSpan> {
        let mut seen = BTreeSet::from([var]);
        let mut work = vec![var];
        let mut functions = BTreeSet::new();
        while let Some(var) = work.pop() {
            if let FlowVar::Function(span) = var {
                functions.insert(span);
            }
            for row in &flows.rows {
                if let FlowRow::Copy { dst, src } = row
                    && *dst == var
                    && seen.insert(*src)
                {
                    work.push(*src);
                }
            }
        }
        functions
    }

    #[test]
    fn the_left_operand_of_and_passes_no_function() {
        let source = "function a() {}\nfunction b() {}\nconst v = a && b;\nv();\n";
        let flows = lower(source);
        let site = site_of(&flows, source, "v()");
        let call = flows
            .calls
            .iter()
            .find(|call| call.site == site)
            .expect("call");
        let reaching = functions_reaching(&flows, call.callee);
        let start =
            |needle: &str| u32::try_from(source.find(needle).expect("needle")).expect("offset");
        assert!(reaching.iter().any(|span| span.0 == start("function b")));
        assert!(!reaching.iter().any(|span| span.0 == start("function a")));
    }

    #[test]
    fn a_local_closure_call_is_named() {
        let source =
            "function outer() {\n  const inner = () => 1;\n  return inner();\n}\nouter();\n";
        let flows = lower(source);
        let described = describe(&flows, |_| true);
        assert!(
            described
                .named
                .contains_key(&site_of(&flows, source, "inner()"))
        );
    }

    #[test]
    fn a_with_stops_the_walk_and_an_eval_that_may_name_the_module_wrapper_opens_it() {
        assert!(!lower("with (o) { f(); }\n").lowered);
        for eval in ["eval('exports.f = 1')", "eval(code)"] {
            let source = format!(
                "function a() {{}}\nexports.f = a;\nfunction g(code) {{ {eval}; }}\nexports.f();\nfunction k() {{\n  function h() {{}}\n  h();\n}}\n"
            );
            let flows = lower(&source);
            assert!(flows.lowered);
            let described = describe(&flows, |_| true);
            assert!(
                !described
                    .named
                    .contains_key(&site_of(&flows, &source, "exports.f()"))
            );
            assert!(
                described
                    .named
                    .contains_key(&site_of(&flows, &source, "h();"))
            );
        }
        assert!(lower("function f() {}\neval('f()');\n").lowered);
        assert!(lower("const e = eval;\ne('1');\n").lowered);
    }

    #[test]
    fn a_direct_eval_opens_only_the_bindings_its_code_names() {
        let source = "function a() {}\nfunction b() {}\nlet f = a;\nlet g = b;\neval('f = 1');\nf();\ng();\n";
        let flows = lower(source);
        assert!(flows.lowered);
        let described = describe(&flows, |_| true);
        assert!(
            !described
                .named
                .contains_key(&site_of(&flows, source, "f()"))
        );
        assert!(
            described
                .named
                .contains_key(&site_of(&flows, source, "g()"))
        );
    }

    #[test]
    fn a_function_iterated_or_formatted_escapes() {
        let source = "function f(a) { a(); }\nfor (const x of [f]) {}\n`${f}`;\n";
        let flows = lower(source);
        let described = describe(&flows, |_| true);
        assert!(described.escaped_functions.contains(&(0, 22)));
        assert!(
            !described
                .named
                .contains_key(&site_of(&flows, source, "a()"))
        );
    }

    #[test]
    fn unknown_computed_reads_open_callbacks_reachable_from_the_base() {
        let source = "function a() {} function invoke(fn) { fn(); } const table = {run: invoke}; const value = table[unknownKey]; invoke(a); value();";
        let flows = lower(source);
        let described = describe(&flows, |_| true);
        let invoke = flows
            .functions
            .iter()
            .find(|function| source[function.span.0 as usize..].starts_with("function invoke"))
            .expect("callback")
            .span;
        assert!(described.open.contains(&FlowVar::Param(invoke, 0)));
        assert!(
            !described
                .named
                .contains_key(&site_of(&flows, source, "value()"))
        );
    }

    #[test]
    fn an_exported_function_has_open_parameters() {
        let source = "export function run(task) { task(); }\n";
        let flows = lower(source);
        let described = describe(&flows, |_| true);
        let run = flows.functions[0].span;
        // Exported functions accept outside arguments without making their
        // own properties writable by unknown code.
        assert!(!described.escaped_functions.contains(&run));
        assert!(described.open.contains(&FlowVar::Param(run, 0)));
        assert!(
            !described
                .named
                .contains_key(&site_of(&flows, source, "task()"))
        );
    }

    #[test]
    fn a_method_called_on_its_literal_reads_this() {
        let source = "const o = {\n  run() { return this.clone(); },\n  clone() { return 1; },\n};\no.run();\n";
        let flows = lower(source);
        let described = describe(&flows, |_| true);
        assert!(
            described
                .named
                .contains_key(&site_of(&flows, source, "this.clone()"))
        );
        assert!(
            described
                .named
                .contains_key(&site_of(&flows, source, "o.run()"))
        );
    }

    #[test]
    fn a_missing_argument_leaves_the_parameter_undefined() {
        let source = "function f(cb) { if (cb) cb(); }\nfunction g() {}\nf();\nf(g);\n";
        let flows = lower(source);
        let described = describe(&flows, |_| true);
        assert!(
            described
                .named
                .contains_key(&site_of(&flows, source, "cb()"))
        );
    }

    #[test]
    fn reading_arguments_opens_the_parameters() {
        let source = "function f(cb) { g(arguments); cb(); }\nfunction h() {}\nf(h);\n";
        let flows = lower(source);
        let described = describe(&flows, |_| true);
        assert!(
            !described
                .named
                .contains_key(&site_of(&flows, source, "cb()"))
        );
    }

    #[test]
    fn a_loop_overwriting_a_parameter_leaves_its_call_open() {
        let source = "function a() {} function apply(fn, fns) { for (var fn of fns) {} return fn(); } apply(a, [lookup()]);";
        let flows = lower(source);
        let described = describe(&flows, |_| true);
        assert!(
            !described
                .named
                .contains_key(&site_of(&flows, source, "fn()")),
            "{flows:?}\n{described:?}"
        );
    }

    #[test]
    fn a_prototype_assigned_through_proto_escapes_its_methods() {
        let source = "function m() {}\nconst p = { m };\nconst o = {};\no.__proto__ = p;\no.m();\n";
        let flows = lower(source);
        let described = describe(&flows, |_| true);
        assert!(
            !described
                .named
                .contains_key(&site_of(&flows, source, "o.m()"))
        );
    }
}
