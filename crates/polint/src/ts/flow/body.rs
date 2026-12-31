//! One file's bodies as flow functions.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use super::definitions::{Blocks, Definitions, Reaching, Var};
use super::{Created, Held, Import, Length, Lowering, Module, PropertyRead, PropertyWrite};
use crate::analysis_api::SourceFile;
use crate::analysis_neutral::calls::facts::{CallTargetStatus, ClaimTier};
use crate::analysis_neutral::ids::{CallSiteId, MirOpId, PlaceId};
use crate::analysis_neutral::mir_body::{MirBlock, MirBody, MirTerminatorKind, SuspendKind};
use crate::analysis_neutral::mir_op::{
    AssignMode, MirAggregateKind, MirOperation, MirOperationKind, MirValue,
};
use crate::analysis_neutral::package_graph::install_of;
use crate::analysis_neutral::places::{PlaceFact, PlaceProjection, PlaceRoot};
use crate::analysis_neutral::refined_calls::facts::RefinedCallEdgeFact;
use crate::analysis_neutral::taint::ir::{
    Algorithm, CallMode, CallShape, Callee, FlowFunction, Operand, Pos, Slot, Step, Stmt, StmtKind,
    Sym,
};
use crate::internal_core::{FileId, Span};
use crate::ts::constraints::platform::{self, Invocation, Method, Operation};
use crate::ts::mir::{
    BodyShape, Bytes, ClassShape, EITHER, INHERITED, ITERATED, NAMES, OR, Role, SPREAD,
    SPREAD_ARGUMENT, TAG, ValueMir, YIELDED,
};

/// Written values that carry nothing a source could have put there.
const EMPTY_VALUES: &[&str] = &[
    "empty literal lowering",
    "implicit constructor",
    "implicit property write",
    "property deletion",
];

/// Constructs that can read and write any name of the functions around them.
const OPAQUE_CONSTRUCTS: &[&str] = &[
    "eval",
    "with",
    "v8 intrinsic",
    "unresolved break",
    "unresolved continue",
];

/// The construct that takes a value of the body it is in: the prototype an object
/// reads from.
const PROTOTYPE: &str = "__proto__";

/// The property of a state that holds its value. The function that sets the state
/// stands for the object, so who has the function can write the value.
const STATE: &str = "$state";

/// The globals that are the window, whose members are the page's own.
const WINDOW: &[&str] = &["window", "self", "globalThis", "document"];

/// The parts of a location that hold what whoever makes a link to the page chooses.
const ADDRESS: &[&str] = &["href", "search", "hash", "pathname"];

/// Before the name of such a part: the property the source is in. A program cannot write
/// it, so what it writes to the part itself is seen to be new.
const GIVEN_PART: &str = "$given.";

/// The methods that go to a page, which take nothing of the address the page had.
const GOES: &[&str] = &["assign", "replace", "reload"];

/// Methods that move the elements of the array they are called on.
const MOVES_ELEMENTS: &[&str] = &[
    "sort",
    "reverse",
    "splice",
    "shift",
    "unshift",
    "copyWithin",
];

/// The most elements of an array whose positions are told apart.
const POSITIONS: usize = 16;

/// The most arguments of a platform method, whose model numbers them. A spread
/// argument can be any of them.
const PLATFORM_ARGUMENTS: usize = 8;

/// What a name written in a body means there.
enum Binding<'db> {
    /// A variable of this body or of one around it.
    Declared(usize),
    Import(Import<'db>),
    /// `exports`, or `module` whose `exports` it is.
    Exports,
    /// Nothing in the file declares it.
    Global,
}

/// A callee outside the program, by the name its models use.
struct External {
    name: String,
    /// The name stands for that function and no other.
    certain: bool,
}

/// What one file's bodies share.
struct File<'a, 'db> {
    id: FileId,
    path: &'a str,
    mir: &'a ValueMir,
    places: HashMap<PlaceId, &'a PlaceFact>,
    /// By body, in the order of the lowered bodies.
    shapes: Vec<BodyShape>,
    names: Vec<String>,
    parents: Vec<Option<usize>>,
    /// The module's own body: the one no other surrounds.
    module: Option<usize>,
    declared: Vec<HashSet<&'a str>>,
    /// Variables another body also uses, and those another body writes. They
    /// live in a cell every body shares.
    captured: HashSet<(usize, String)>,
    shared: HashSet<(usize, String)>,
    /// The names the file imports, and the module-level names `require` gives
    /// their only value.
    imports: HashMap<&'a str, Import<'db>>,
    required: HashMap<&'a str, (Module<'db>, &'a str)>,
    /// The variables that hold the function a `useState` gives and nothing else, each
    /// with that call.
    setters: HashMap<(usize, &'a str), CallSiteId>,
    /// The variables that hold the window or its location and nothing else, each with
    /// the global and what is read from it.
    pages: HashMap<(usize, &'a str), (String, Vec<PlaceProjection>)>,
    /// Each call's callee and arguments.
    calls: HashMap<CallSiteId, (&'a MirValue, &'a [PlaceId])>,
    /// Global names the file assigns, which then may not be the platform's.
    replaced: HashSet<&'a str>,
    /// Each body's parameter roots, by position.
    parameters: Vec<BTreeMap<u32, &'a PlaceRoot>>,
    /// The lines and names of the constructs that can use any name of a body.
    opaque: Vec<BTreeSet<(u32, String)>>,
}

pub(super) fn lower_file(lowering: &mut Lowering<'_>, source: &SourceFile, mir: &ValueMir) {
    let file = File::new(lowering, source, mir);
    lowering.iterates |= mir.syntax.iterates;
    for (class, shape) in &mir.syntax.classes {
        file.class(lowering, *class, shape, source);
    }
    for (body, shape) in file.shapes.iter().enumerate() {
        for name in &shape.names {
            let written = format!("{}#{name}", file.path);
            lowering.own_names.push((file.names[body].clone(), written));
        }
        let accessors = match &shape.role {
            Role::Getter(name) => Some((name, true)),
            Role::Setter(name) => Some((name, false)),
            _ => None,
        };
        if let Some((name, getter)) = accessors {
            let symbol = name.as_deref().map(|name| lowering.program.symbol(name));
            let table = if getter {
                &mut lowering.accessors.getters
            } else {
                &mut lowering.accessors.setters
            };
            table
                .entry(symbol)
                .or_default()
                .push(file.names[body].clone());
            if !getter {
                lowering.assigned.extend(symbol);
            }
        }
    }
    let mut operations: Vec<Vec<&MirOperation>> = vec![Vec::new(); mir.output.bodies.len()];
    for operation in &mir.output.operations {
        operations[operation.body.0 as usize].push(operation);
    }
    let mut blocks: Vec<Vec<&MirBlock>> = vec![Vec::new(); mir.output.bodies.len()];
    for block in &mir.output.blocks {
        blocks[block.body.0 as usize].push(block);
    }
    for (at, body) in mir.output.bodies.iter().enumerate() {
        Body::lower(lowering, &file, at, body, &blocks[at], &operations[at]);
    }
}

impl<'a, 'db> File<'a, 'db> {
    fn new(lowering: &Lowering<'db>, source: &'a SourceFile, mir: &'a ValueMir) -> File<'a, 'db> {
        let bodies = &mir.output.bodies;
        let by_id: HashMap<usize, Bytes> = mir
            .bodies
            .iter()
            .map(|(key, id)| (id.0 as usize, *key))
            .collect();
        let mut shapes = Vec::with_capacity(bodies.len());
        let mut names = Vec::with_capacity(bodies.len());
        for (at, body) in bodies.iter().enumerate() {
            let shape = by_id.get(&at).map(|key| {
                mir.syntax
                    .bodies
                    .get(key)
                    .cloned()
                    .unwrap_or_else(|| BodyShape {
                        scope: *key,
                        ..BodyShape::default()
                    })
            });
            // The module's own body has no span of its own in the syntax.
            shapes.push(shape.unwrap_or_else(|| BodyShape {
                scope: (0, u32::MAX),
                ..BodyShape::default()
            }));
            let name = lowering.names.get(&body.function).cloned();
            let name = name.unwrap_or_else(|| source.relative_path.clone());
            names.push(if mir.helpers.contains(&body.id) {
                format!("{name}@{}", body.span.start_byte)
            } else {
                name
            });
        }
        let mut file = File {
            id: source.id,
            path: &source.relative_path,
            mir,
            places: mir
                .output
                .places
                .iter()
                .map(|place| (place.id, place))
                .collect(),
            parents: enclosing(&shapes),
            module: shapes.iter().position(|shape| shape.scope == (0, u32::MAX)),
            declared: vec![HashSet::new(); bodies.len()],
            shapes,
            names,
            captured: HashSet::new(),
            shared: HashSet::new(),
            imports: HashMap::new(),
            required: HashMap::new(),
            setters: HashMap::new(),
            pages: HashMap::new(),
            calls: HashMap::new(),
            replaced: HashSet::new(),
            parameters: vec![BTreeMap::new(); bodies.len()],
            opaque: vec![BTreeSet::new(); bodies.len()],
        };
        for row in &mir.output.unsupported {
            if let (PROTOTYPE, Some(body)) = (row.construct.as_str(), row.body) {
                let construct = (row.span.start_line, row.construct.clone());
                file.opaque[body.0 as usize].insert(construct);
            }
            if OPAQUE_CONSTRUCTS.contains(&row.construct.as_str()) {
                // Code run from text sees the names of every function around it.
                let mut at = row.body.map(|body| body.0 as usize);
                while let Some(body) = at {
                    file.opaque[body].insert((row.span.start_line, row.construct.clone()));
                    at = file.parents[body];
                }
            }
        }
        for place in &mir.output.places {
            if let PlaceRoot::Unknown { evidence: name } = &place.root
                && let Some(import) = lowering.imports.get(&(source.id, name.as_str()))
            {
                file.imports.insert(name, *import);
            }
        }
        for operation in &mir.output.operations {
            if let MirOperationKind::Call {
                site,
                callee,
                arguments,
                ..
            } = &operation.kind
            {
                file.calls.insert(*site, (callee, arguments));
            }
        }
        file.declare(bodies);
        file.capture(lowering);
        let values = file.only_values();
        file.setters = file.state_setters(&values);
        // One of them can get its value from another.
        loop {
            let known = file.pages.len();
            for (variable, value) in &values {
                if let MirValue::Place(value) = value
                    && !file.pages.contains_key(variable)
                    && let Some((global, path)) = file.page_of(variable.0, file.places[value])
                    && path.len() <= usize::from(global != "location")
                    && (path.is_empty() || is_location_path(&path))
                {
                    file.pages.insert(*variable, (global, path));
                }
            }
            if file.pages.len() == known {
                return file;
            }
        }
    }

    fn declare(&mut self, bodies: &[MirBody]) {
        let mut own = HashMap::new();
        for (at, body) in bodies.iter().enumerate() {
            if !self.mir.helpers.contains(&body.id) {
                own.entry(body.function).or_insert(at);
            }
        }
        for place in &self.mir.output.places {
            if let Some((function, name)) = declared_name(&place.root)
                && let Some(body) = own.get(&function)
            {
                self.declared[*body].insert(name);
            }
            if let PlaceRoot::Parameter {
                function, index, ..
            } = &place.root
                && let Some(body) = own.get(function)
            {
                self.parameters[*body].insert(*index, &place.root);
            }
        }
        // A helper body shares its owner's function, so only what its own
        // operations use is its.
        for operation in &self.mir.output.operations {
            if self.mir.helpers.contains(&operation.body) {
                for place in operation_places(&operation.kind) {
                    if let Some((_, name)) = declared_name(&self.places[&place].root) {
                        self.declared[operation.body.0 as usize].insert(name);
                    }
                }
            }
        }
    }

    fn capture(&mut self, lowering: &Lowering<'db>) {
        let mut captured = HashSet::new();
        let mut shared = HashSet::new();
        let output = &self.mir.output;
        let operations = output.operations.iter().map(|operation| {
            let places = operation_places(&operation.kind);
            (operation.body, places, written(&operation.kind))
        });
        let thrown = output.terminators.iter().map(|terminator| {
            let mut places = Vec::new();
            if let MirTerminatorKind::Throw {
                value: Some(value), ..
            }
            | MirTerminatorKind::Suspend {
                value: Some(value), ..
            } = &terminator.kind
            {
                value_places(value, &mut places);
            }
            (terminator.body, places, None)
        });
        for (body, places, written) in operations.chain(thrown) {
            let body = body.0 as usize;
            for id in places {
                let place = self.places[&id];
                let (PlaceRoot::Unknown { evidence: name } | PlaceRoot::Global { name, .. }) =
                    &place.root
                else {
                    continue;
                };
                let writes = written == Some(id) && place.projections.is_empty();
                match self.binding(body, name) {
                    Binding::Declared(owner) if owner != body => {
                        if writes {
                            shared.insert((owner, name.clone()));
                        }
                        captured.insert((owner, name.clone()));
                    }
                    Binding::Global if writes => {
                        self.replaced.insert(name.as_str());
                    }
                    _ => {}
                }
            }
        }
        // Another file reads an export at any time.
        if let Some(module) = self.module {
            for name in &self.declared[module] {
                let exported = lowering.exported.get(self.path);
                if *name == "default" || exported.is_some_and(|names| names.contains(name)) {
                    shared.insert((module, (*name).to_string()));
                }
            }
        }
        // A module-level name with one value, which is what `require` gave.
        let mut required = HashMap::new();
        let mut written_twice = HashSet::new();
        for operation in &self.mir.output.operations {
            if let MirOperationKind::Assign { place, value, .. } = &operation.kind
                && Some(operation.body.0 as usize) == self.module
                && let place = self.places[place]
                && place.projections.is_empty()
                && let Some((_, name)) = declared_name(&place.root)
                && let import = self.required_value(lowering, value)
                && required.insert(name, import).is_some()
            {
                written_twice.insert(name);
            }
        }
        self.required = required
            .into_iter()
            .filter(|(name, _)| {
                let written_elsewhere = self
                    .module
                    .is_some_and(|module| shared.contains(&(module, (*name).to_string())));
                !written_twice.contains(name) && !written_elsewhere
            })
            .filter_map(|(name, import)| Some((name, import?)))
            .collect();
        captured.extend(shared.iter().cloned());
        self.captured = captured;
        self.shared = shared;
    }

    /// The variables of a body that get one value and no other, with that value.
    fn only_values(&self) -> HashMap<(usize, &'a str), &'a MirValue> {
        let mut written: HashMap<(usize, &'a str), Option<&'a MirValue>> = HashMap::new();
        for operation in &self.mir.output.operations {
            let (MirOperationKind::Assign { place, value, .. }
            | MirOperationKind::Bind { place, value }
            | MirOperationKind::Write { place, value }) = &operation.kind
            else {
                continue;
            };
            let place = self.places[place];
            let Some((_, name)) = declared_name(&place.root) else {
                continue;
            };
            if place.projections.is_empty() {
                // A parameter has the value of its call too.
                let given = matches!(place.root, PlaceRoot::Parameter { .. });
                written
                    .entry((operation.body.0 as usize, name))
                    .and_modify(|only| *only = None)
                    .or_insert(Some(value).filter(|_| !given));
            }
        }
        let only = written
            .into_iter()
            .filter_map(|(at, value)| Some((at, value?)));
        only.filter(|((body, name), _)| !self.shared.contains(&(*body, name.to_string())))
            .collect()
    }

    /// The variables of `const [value, set] = useState()` that hold `set`.
    fn state_setters(
        &self,
        values: &HashMap<(usize, &'a str), &'a MirValue>,
    ) -> HashMap<(usize, &'a str), CallSiteId> {
        let second = format!("{YIELDED}1");
        let setter = |(variable, value): (&(usize, &'a str), &&'a MirValue)| {
            let MirValue::Place(value) = value else {
                return None;
            };
            let value = self.places[value];
            let gives = matches!(value.projections.as_slice(),
                [PlaceProjection::IndexUnknown { evidence }] if *evidence == second);
            let state = self.state_call(variable.0, &value.root).filter(|_| gives)?;
            Some((*variable, state))
        };
        values.iter().filter_map(setter).collect()
    }

    /// The variable a root is, by the body that declares it.
    fn variable<'n>(&self, body: usize, root: &'n PlaceRoot) -> Option<(usize, &'n str)> {
        match root {
            PlaceRoot::Unknown { evidence: name } | PlaceRoot::Global { name, .. } => {
                match self.binding(body, name) {
                    Binding::Declared(owner) => Some((owner, name)),
                    _ => None,
                }
            }
            _ => declared_name(root).map(|(_, name)| (body, name)),
        }
    }

    /// The window or a part of it by the names of the global, also behind a variable
    /// that holds nothing else, and with `["location"]` for `.location`.
    fn page_of(&self, body: usize, place: &PlaceFact) -> Option<(String, Vec<PlaceProjection>)> {
        let (global, mut path) = match self.variable(body, &place.root) {
            Some(variable) => self.pages.get(&variable)?.clone(),
            None => match &place.root {
                PlaceRoot::Unknown { evidence: name } | PlaceRoot::Global { name, .. }
                    if name == "location" || WINDOW.contains(&name.as_str()) =>
                {
                    (name.clone(), Vec::new())
                }
                _ => return None,
            },
        };
        if !matches!(self.binding(body, &global), Binding::Global) {
            return None;
        }
        path.extend(place.projections.iter().cloned());
        let parts = 1 + usize::from(global != "location");
        for part in path.iter_mut().take(parts) {
            if let PlaceProjection::IndexKnown(name) = part
                && name.parse::<u32>().is_err()
            {
                *part = PlaceProjection::Property(std::mem::take(name));
            }
        }
        Some((global, path))
    }

    /// A place that is the location of the page or a part of it, by those names. What is
    /// read from a variable that holds the location comes with the variable.
    fn page_place(&self, body: usize, place: &PlaceFact, read: bool) -> Option<PlaceFact> {
        let (global, projections) = self.page_of(body, place)?;
        let held = projections.len() - place.projections.len();
        let location = global == "location" || is_location_path(&projections);
        (location && !(read && (held > 0 || global == "location"))).then(|| PlaceFact {
            root: PlaceRoot::Unknown { evidence: global },
            projections,
            ..place.clone()
        })
    }

    /// The call of `useState` that gives a place.
    fn state_call(&self, body: usize, root: &PlaceRoot) -> Option<CallSiteId> {
        let PlaceRoot::CallReturn { call } = root else {
            return None;
        };
        let (MirValue::Place(callee), _) = self.calls.get(call)? else {
            return None;
        };
        let external = self.external(body, self.places[callee]);
        let model = external
            .filter(|it| it.certain)
            .and_then(|it| app_value(&it.name));
        let state = |model: &Method| matches!(model.operation, Some(Operation::State));
        model.is_some_and(state).then_some(*call)
    }

    /// The module a `require` or `import()` call loads.
    fn requested(
        &self,
        lowering: &Lowering<'db>,
        body: usize,
        callee: &MirValue,
        arguments: &[PlaceId],
    ) -> Option<(Module<'db>, bool)> {
        let dynamic = match callee {
            MirValue::Unknown { evidence } => evidence == "dynamic import",
            MirValue::Place(place) => {
                let place = self.places[place];
                let named = matches!(&place.root, PlaceRoot::Unknown { evidence } if evidence == "require")
                    && matches!(self.binding(body, "require"), Binding::Global);
                if !named || !place.projections.is_empty() {
                    return None;
                }
                false
            }
            _ => return None,
        };
        // A literal's place is numbered by where it is written.
        let PlaceRoot::Temporary { ordinal, .. } = &self.places[arguments.first()?].root else {
            return None;
        };
        let module = lowering.requests.get(&(self.id, *ordinal))?;
        Some((*module, dynamic))
    }

    /// The module and export a value read from `require` is; `*` is the module.
    fn required_value(
        &self,
        lowering: &Lowering<'db>,
        value: &MirValue,
    ) -> Option<(Module<'db>, &'a str)> {
        let MirValue::Place(place) = value else {
            return None;
        };
        let place = self.places[place];
        let PlaceRoot::CallReturn { call } = &place.root else {
            return None;
        };
        let (callee, arguments) = self.calls.get(call)?;
        let module = self.module?;
        let (module, false) = self.requested(lowering, module, callee, arguments)? else {
            return None;
        };
        let name = match place.projections.as_slice() {
            [] => "*",
            [PlaceProjection::Property(name)] => name.as_str(),
            _ => return None,
        };
        Some((module, name))
    }

    fn binding(&self, body: usize, name: &str) -> Binding<'db> {
        if matches!(name, "this" | "super" | "arguments") {
            let mut at = body;
            while self.shapes[at].arrow
                && let Some(parent) = self.parents[at]
            {
                at = parent;
            }
            return Binding::Declared(at);
        }
        let mut at = Some(body);
        while let Some(body) = at {
            if self.declared[body].contains(name) {
                return Binding::Declared(body);
            }
            at = self.parents[body];
        }
        if let Some(import) = self.imports.get(name) {
            return Binding::Import(*import);
        }
        if matches!(name, "module" | "exports") {
            return Binding::Exports;
        }
        Binding::Global
    }

    /// The import behind a name: an import binding, or a module-level name
    /// `require` gave its only value; and whether it is the first.
    fn imported(&self, body: usize, name: &str) -> Option<(Module<'db>, &'a str, bool)>
    where
        'db: 'a,
    {
        match self.binding(body, name) {
            Binding::Import(import) => Some((import.module, import.name, true)),
            Binding::Declared(owner) if Some(owner) == self.module => {
                let (module, name) = self.required.get(name)?;
                Some((*module, name, false))
            }
            _ => None,
        }
    }

    /// The outside function or value a place names: a module's export or a
    /// global, and the members read from it.
    fn external(&self, body: usize, place: &PlaceFact) -> Option<External> {
        let (PlaceRoot::Unknown { evidence: name }
        | PlaceRoot::Global { name, .. }
        | PlaceRoot::Local { name, .. }) = &place.root
        else {
            return None;
        };
        let mut members = Vec::new();
        for projection in &place.projections {
            match projection {
                PlaceProjection::Property(name) | PlaceProjection::IndexKnown(name) => {
                    members.push(name.as_str());
                }
                _ => return None,
            }
        }
        if let Some((module, export, certain)) = self.imported(body, name) {
            if module.file.is_some() && !module.package {
                return None;
            }
            if !matches!(export, "*" | "default") {
                members.insert(0, export);
            } else if members.is_empty() {
                members.push("default");
            }
            return Some(External {
                name: format!("{}#{}", module.name, members.join(".")),
                certain,
            });
        }
        if matches!(name.as_str(), "this" | "super" | "arguments")
            || !matches!(self.binding(body, name), Binding::Global)
        {
            return None;
        }
        members.insert(0, name);
        if members[0] == "globalThis" && members.len() > 1 {
            members.remove(0);
        }
        Some(External {
            name: members.join("."),
            certain: !self.replaced.contains(members[0]),
        })
    }

    /// A written type as `module#Name`, `path#Name` for one the file declares,
    /// or a global's plain name.
    fn type_name(&self, lowering: &Lowering<'db>, written: &str) -> Option<String> {
        let (head, member) = match written.split_once('.') {
            Some((head, member)) => (head, Some(member)),
            None => (written, None),
        };
        match (lowering.imports.get(&(self.id, head)), member) {
            (Some(import), None) => Some(format!("{}#{}", import.module.name, import.name)),
            (Some(import), Some(member)) => Some(format!("{}#{member}", import.module.name)),
            (None, None) if lowering.declared.contains(&(self.id, head)) => {
                Some(format!("{}#{head}", self.path))
            }
            (None, None) => Some(head.to_string()),
            (None, Some(_)) => None,
        }
    }

    /// A class's function runs its field initializers on the new object. One
    /// without a constructor gets a body that does only that.
    fn class(
        &self,
        lowering: &mut Lowering<'_>,
        class: Bytes,
        shape: &ClassShape,
        source: &SourceFile,
    ) {
        let Some(name) = self.class_name(lowering, class) else {
            return;
        };
        let methods = shape
            .methods
            .iter()
            .filter_map(|method| self.body_name(*method))
            .collect();
        lowering.methods.insert(name.clone(), methods);
        for own in &shape.names {
            let written = format!("{}#{own}", self.path);
            lowering.own_names.push((name.clone(), written));
        }
        if shape.constructor {
            return;
        }
        let span = source.span_from_byte_range(class.0 as usize, class.1 as usize);
        let mut function = FlowFunction {
            name,
            unit: self.path.to_string(),
            file: self.path.to_string(),
            results: 1,
            params: vec![0, 1],
            param_types: vec![String::new(); 2],
            slots: 2,
            ..FlowFunction::default()
        };
        function.unsure.rest = Some(1);
        let mut call = |callees: Vec<Callee>, args: Vec<Operand>| {
            if callees.is_empty() {
                function.unsure.open.insert(function.stmts.len() as u32);
            }
            function.stmts.push(Stmt {
                kind: StmtKind::Call {
                    dst: None,
                    algorithm: if callees.is_empty() {
                        Algorithm::Cha
                    } else {
                        Algorithm::Static
                    },
                    interface: callees.is_empty().then(|| "super".to_string()),
                    callees,
                    builtin: None,
                    closure: None,
                    args,
                    mode: CallMode::Call,
                },
                pos: position(&span),
            });
        };
        if shape.derived {
            let parent = self.parent_class(lowering, shape);
            call(
                parent.map(Callee::External).into_iter().collect(),
                vec![Operand::Slot(0), Operand::Slot(1)],
            );
        }
        for field in &shape.fields {
            if let Some(field) = self.body_name(*field) {
                call(vec![Callee::External(field)], vec![Operand::Slot(0)]);
            }
        }
        lowering.program.add(function);
    }

    fn class_name(&self, lowering: &Lowering<'_>, class: Bytes) -> Option<String> {
        let function = lowering.by_span.get(&(self.id, class))?;
        lowering.names.get(function).cloned()
    }

    /// Whether a tag written in a body can call a function of the program to make
    /// its element, and not only the runtime of a package.
    fn has_own_factory(&self, body: usize) -> bool {
        self.mir.syntax.factories.iter().any(|path| {
            let name = path.split('.').next().unwrap_or(path);
            match self.binding(body, name) {
                Binding::Declared(_) => {
                    let imported = self.imported(body, name);
                    imported.is_none_or(|(module, ..)| module.file.is_some() && !module.package)
                }
                Binding::Import(import) => import.module.file.is_some() && !import.module.package,
                Binding::Exports | Binding::Global => false,
            }
        })
    }

    fn parent_class(&self, lowering: &Lowering<'_>, shape: &ClassShape) -> Option<String> {
        // Only a parent the file declares once is known by its name.
        let parent = format!("{}#{}", self.path, shape.parent.as_deref()?);
        let mut found = self
            .mir
            .syntax
            .classes
            .keys()
            .filter_map(|class| self.class_name(lowering, *class))
            .filter(|name| lowering.written_name(name) == parent);
        let name = found.next()?;
        found.next().is_none().then_some(name)
    }

    fn body_name(&self, key: Bytes) -> Option<String> {
        let body = self.mir.bodies.get(&key)?;
        Some(self.names[body.0 as usize].clone())
    }
}

/// The body around each body, by the text their names resolve in.
fn enclosing(shapes: &[BodyShape]) -> Vec<Option<usize>> {
    let mut order: Vec<usize> = (0..shapes.len()).collect();
    order.sort_by_key(|at| (shapes[*at].scope.0, std::cmp::Reverse(shapes[*at].scope.1)));
    let mut parents = vec![None; shapes.len()];
    let mut open: Vec<usize> = Vec::new();
    for at in order {
        while open
            .last()
            .is_some_and(|outer| shapes[*outer].scope.1 < shapes[at].scope.1)
        {
            open.pop();
        }
        parents[at] = open.last().copied();
        open.push(at);
    }
    parents
}

/// Whether a tag is one of the page itself, not a component.
fn is_plain_tag(tag: &PlaceFact) -> bool {
    matches!(&tag.root, PlaceRoot::Unknown { evidence } if evidence.starts_with(TAG))
}

/// Whether a place starts at the window or the document, whose members have
/// members of their own that models name (`window.location.search`).
fn is_window(root: &PlaceRoot) -> bool {
    matches!(root, PlaceRoot::Unknown { evidence: name } | PlaceRoot::Global { name, .. }
        if WINDOW.contains(&name.as_str()))
}

/// Whether an outside callee, by the name its import resolves to, is a method of
/// a value of the process: `process.argv.slice`, whatever the file calls it.
fn is_process_value_method(name: &str) -> bool {
    let member = name
        .strip_prefix("process.")
        .or_else(|| name.strip_prefix("process#"));
    member.is_some_and(|member| member.starts_with("argv.") || member.starts_with("env."))
}

/// Whether what is read from the window is its location or a part of it.
fn is_location_path(path: &[PlaceProjection]) -> bool {
    matches!(path.first(), Some(PlaceProjection::Property(name)) if name == "location")
}

fn declared_name(root: &PlaceRoot) -> Option<(crate::internal_core::FunctionId, &str)> {
    match root {
        PlaceRoot::Local { function, name } | PlaceRoot::ScopedLocal { function, name, .. } => {
            Some((*function, name))
        }
        PlaceRoot::Parameter {
            function,
            name: Some(name),
            ..
        } => Some((*function, name)),
        _ => None,
    }
}

/// The name a call is written with: the last property and what is named before it.
fn called_as(callee: &PlaceFact) -> Option<String> {
    let mut parts = Vec::new();
    for projection in callee.projections.iter().rev() {
        let (PlaceProjection::Property(name) | PlaceProjection::IndexKnown(name)) = projection
        else {
            break;
        };
        parts.push(name.as_str());
        // A path in a name is not read as one of a package.
        if name.contains('/') {
            return Some(name.clone());
        }
    }
    if parts.len() == callee.projections.len() {
        let named = match &callee.root {
            PlaceRoot::Unknown { evidence: name } | PlaceRoot::Global { name, .. } => Some(&**name),
            root => declared_name(root).map(|(_, name)| name),
        };
        parts.extend(named);
    }
    parts.reverse();
    (!parts.is_empty()).then(|| parts.join("."))
}

fn written(kind: &MirOperationKind) -> Option<PlaceId> {
    match kind {
        // An unknown write says only that the property may have changed.
        MirOperationKind::Assign {
            mode: AssignMode::UnknownWrite,
            ..
        } => None,
        MirOperationKind::Bind { place, .. }
        | MirOperationKind::Assign { place, .. }
        | MirOperationKind::Write { place, .. }
        | MirOperationKind::StorageLive { place } => Some(*place),
        MirOperationKind::Call { return_place, .. } => Some(*return_place),
        _ => None,
    }
}

fn value_places(value: &MirValue, out: &mut Vec<PlaceId>) {
    match value {
        MirValue::Place(place) => out.push(*place),
        MirValue::BinOp { lhs, rhs, .. } => {
            value_places(lhs, out);
            value_places(rhs, out);
        }
        MirValue::Aggregate { fields, .. } => {
            fields
                .iter()
                .for_each(|field| value_places(&field.value, out));
        }
        _ => {}
    }
}

fn operation_places(kind: &MirOperationKind) -> Vec<PlaceId> {
    let mut out = Vec::new();
    match kind {
        MirOperationKind::Bind { place, value }
        | MirOperationKind::Assign { place, value, .. }
        | MirOperationKind::Write { place, value } => {
            out.push(*place);
            value_places(value, &mut out);
        }
        MirOperationKind::StorageLive { place } | MirOperationKind::Read { place } => {
            out.push(*place);
        }
        MirOperationKind::Call {
            callee,
            arguments,
            return_place,
            ..
        } => {
            value_places(callee, &mut out);
            out.extend(arguments);
            out.push(*return_place);
        }
        MirOperationKind::Return { value: Some(value) } => value_places(value, &mut out),
        _ => {}
    }
    out
}

fn position(span: &Span) -> Pos {
    Pos {
        line: span.start_line,
        col: span.start_col,
        start_byte: span.start_byte,
        end_byte: span.end_byte,
    }
}

const NOTHING: Operand = Operand::Const(0);

/// The call graph's answer for one call.
#[derive(Default)]
struct Targets {
    callees: Vec<Callee>,
    /// Functions a platform method runs, each with the method.
    callbacks: Vec<(String, String)>,
    exact: bool,
    /// The call graph names a reason the call may reach other functions.
    open: bool,
    /// It only says that it did not resolve every function.
    unresolved: bool,
    /// The callees are methods of an object only a written type says something of.
    typed: bool,
}

/// One body being translated.
struct Body<'l, 'db, 'a> {
    lowering: &'l mut Lowering<'db>,
    file: &'a File<'a, 'db>,
    at: usize,
    out: FlowFunction,
    vars: HashMap<PlaceRoot, Var>,
    blocks: Blocks,
    definitions: Definitions,
    cells: HashMap<String, Slot>,
    /// Slots that hold a function written in the body.
    closures: HashSet<Slot>,
    /// Reads of another file's exports, with their cells.
    loaded: Vec<(Slot, String)>,
    /// Property reads and writes, whose function id is known at the end.
    reads: Vec<PropertyRead>,
    writes: Vec<PropertyWrite>,
    lengths: Vec<Length>,
    positions: Vec<(Operand, Slot, Pos)>,
    /// Constants written out, and reads of the environment.
    plain: Vec<Slot>,
    /// Functions given to hooks, with the slot for what another one gives.
    others: Vec<(Slot, Slot)>,
    /// The components of tags, with the call for what the tag can be beside them.
    tags: Vec<(Slot, u32)>,
    /// Arrays written out where they are used, by their number of elements.
    lists: HashMap<Slot, usize>,
    /// Writes of an element to any position of a list, each with the list.
    anywhere: Vec<(Slot, u32)>,
    /// The call that is translated, and the writes of an unknown value to the states
    /// calls give.
    site: Option<CallSiteId>,
    states: Vec<(CallSiteId, u32)>,
    created: Vec<Created>,
    bindings: Vec<(Slot, Sym)>,
    /// Writes to the prototype every object of a class reads from.
    prototypes: BTreeSet<(u32, String)>,
    this: Slot,
    arguments: Option<Slot>,
    /// The list of what a generator yields, which stands for its iterator.
    yielded: Option<Slot>,
    pos: Pos,
    /// The current operation runs only where another one threw.
    unlikely: bool,
    block: usize,
    operation: usize,
}

impl<'l, 'db, 'a> Body<'l, 'db, 'a> {
    fn lower(
        lowering: &'l mut Lowering<'db>,
        file: &'a File<'a, 'db>,
        at: usize,
        body: &MirBody,
        blocks: &[&MirBlock],
        operations: &[&MirOperation],
    ) {
        let output = &file.mir.output;
        let terminators: Vec<_> = blocks
            .iter()
            .map(|block| {
                let terminator = &output.terminators[block.terminator.0 as usize];
                (*block, &terminator.kind)
            })
            .collect();
        let by_id: HashMap<MirOpId, &MirOperation> = operations
            .iter()
            .map(|operation| (operation.id, *operation))
            .collect();
        let steps: Vec<Vec<&MirOperation>> = terminators
            .iter()
            .map(|(block, _)| {
                block
                    .statements
                    .iter()
                    .filter_map(|id| {
                        by_id
                            .get(&output.statements[id.0 as usize].operation)
                            .copied()
                    })
                    .collect()
            })
            .collect();
        let mut this = Body {
            out: FlowFunction {
                name: file.names[at].clone(),
                unit: file.path.to_string(),
                file: file.path.to_string(),
                results: 1,
                ..FlowFunction::default()
            },
            lowering,
            file,
            at,
            vars: HashMap::new(),
            blocks: Blocks::new(&terminators),
            definitions: Definitions::default(),
            cells: HashMap::new(),
            closures: HashSet::new(),
            loaded: Vec::new(),
            reads: Vec::new(),
            writes: Vec::new(),
            lengths: Vec::new(),
            positions: Vec::new(),
            plain: Vec::new(),
            others: Vec::new(),
            tags: Vec::new(),
            lists: HashMap::new(),
            anywhere: Vec::new(),
            site: None,
            states: Vec::new(),
            created: Vec::new(),
            bindings: Vec::new(),
            prototypes: BTreeSet::new(),
            this: 0,
            arguments: None,
            yielded: None,
            pos: position(&body.span),
            unlikely: false,
            block: 0,
            operation: 0,
        };
        this.enter(body);
        let mut slots = HashMap::new();
        for (block, steps) in steps.iter().enumerate() {
            for (at, operation) in steps.iter().enumerate() {
                if let Some(place) = written(&operation.kind)
                    && this.blocks.reachable[block]
                    && let Some(var) = this.variable(place)
                {
                    let slot = this.slot();
                    this.name(slot, &file.places[&place].root);
                    // Operation 0 of the first block is the body's entry.
                    this.definitions
                        .define(&this.blocks, var, block, at + 1, slot);
                    slots.insert(operation.id, slot);
                }
            }
        }
        for (block, steps) in steps.iter().enumerate() {
            if !this.blocks.reachable[block] {
                continue;
            }
            this.block = block;
            for (at, operation) in steps.iter().enumerate() {
                this.unlikely = !this.blocks.certain[block];
                this.operation = at + 1;
                this.pos = position(&operation.span);
                this.translate(operation, slots.get(&operation.id).copied());
            }
            this.unlikely = !this.blocks.certain[block];
            this.operation = usize::MAX;
            match terminators[block].1 {
                MirTerminatorKind::Throw {
                    value: Some(value), ..
                } => this.lose("throw", value),
                MirTerminatorKind::Suspend {
                    kind: SuspendKind::Yield,
                    value: Some(value),
                    ..
                } => this.give_next(value),
                _ => {}
            }
        }
        this.finish();
    }

    /// The parameters, `this` first, and the variables that start with them.
    fn enter(&mut self, body: &MirBody) {
        let file = self.file;
        let shape = &file.shapes[self.at];
        let count = shape.parameters.len();
        self.this = self.slot();
        self.out.names.insert(self.this, "this".to_string());
        self.out.params.push(self.this);
        let parameters = &file.parameters[self.at];
        for position in 0..count {
            let slot = self.slot();
            self.out.params.push(slot);
            if let Some(root) = parameters.get(&(position as u32)) {
                self.name(slot, root);
                let mut held = slot;
                if shape.uses_arguments {
                    // `arguments` can replace what the parameter holds.
                    held = self.slot();
                    self.copy_maybe(held, slot);
                }
                let var = self.var(root);
                self.definitions.define(&self.blocks, var, 0, 0, held);
            }
        }
        self.out.param_types = vec![String::new()];
        for written in &shape.parameters {
            let ty = written
                .as_deref()
                .and_then(|ty| file.type_name(self.lowering, ty));
            self.out.param_types.push(ty.unwrap_or_default());
        }
        self.recognize_request(body, parameters, count);
        let uses_arguments = shape.uses_arguments && !shape.arrow;
        if shape.rest || uses_arguments {
            // One more parameter stands for every further argument.
            let further = self.slot();
            self.out.params.push(further);
            self.out.param_types.push(String::new());
            self.out.unsure.rest = Some(count as u16 + 1);
            if shape.rest
                && let Some(root) = parameters.get(&(count as u32))
            {
                let array = self.array();
                self.name(array, root);
                self.put_element(array, further);
                let var = self.var(root);
                self.definitions.define(&self.blocks, var, 0, 0, array);
            }
            if uses_arguments {
                let array = self.array();
                for at in 1..self.out.params.len() {
                    self.put_element(array, self.out.params[at]);
                }
                self.arguments = Some(array);
            }
        }
        for root in parameters.values() {
            if let Some((_, name)) = declared_name(root) {
                let var = self.var(root);
                if let Reaching::Slot(slot) = self.reaching(var, 0, 1) {
                    self.share(name, slot);
                }
            }
        }
        self.share("this", self.this);
        if let Some(arguments) = self.arguments {
            self.share("arguments", arguments);
        }
        for field in self.own_fields(body) {
            let this = Operand::Slot(self.this);
            self.call(
                None,
                vec![Callee::External(field)],
                Algorithm::Static,
                vec![this],
            );
        }
        if shape.generator {
            // What the caller gets is an iterator over yielded values.
            let yielded = self.array();
            self.yielded = Some(yielded);
            self.push(StmtKind::Return {
                values: vec![Operand::Slot(yielded)],
            });
        }
    }

    /// The initializers a constructor runs before its own statements.
    fn own_fields(&self, body: &MirBody) -> Vec<String> {
        let key = (body.span.start_byte, body.span.end_byte);
        match self.file.mir.syntax.classes.get(&key) {
            Some(class) if self.file.shapes[self.at].role == Role::Function => class
                .fields
                .iter()
                .filter_map(|field| self.file.body_name(*field))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// A parameter is a web request by its written type, by a route that
    /// registers the function, or by being `req` next to `res`.
    fn recognize_request(
        &mut self,
        body: &MirBody,
        parameters: &BTreeMap<u32, &PlaceRoot>,
        count: usize,
    ) {
        let named = |at: usize, names: &[&str]| {
            parameters.get(&(at as u32)).is_some_and(|root| {
                declared_name(root).is_some_and(|(_, name)| names.contains(&name))
            })
        };
        let pair = (0..count)
            .find(|at| named(*at, &["req", "request"]) && named(at + 1, &["res", "response"]));
        let handler = self
            .lowering
            .handlers
            .get(&body.function)
            .map(|handler| (handler.request.clone(), handler.certain));
        let Some(at) = pair.or(handler.is_some().then_some(0)) else {
            return;
        };
        let (request, certain) = handler.unwrap_or(("express#Request".to_string(), false));
        let response = request.replace("#Request", "#Response");
        for (at, label) in [(at, request), (at + 1, response)] {
            let Some(slot) = self.out.params.get(at + 1).copied() else {
                continue;
            };
            let written = &mut self.out.param_types[at + 1];
            if *written == label {
                continue;
            }
            if certain && written.is_empty() {
                *written = label;
            } else {
                self.out.unsure.guessed.insert(slot, label);
            }
        }
    }

    fn finish(mut self) {
        self.unlikely = false;
        let out = &mut self.out;
        let copies = self.definitions.settle_joins(&self.blocks, &mut || {
            out.slots += 1;
            out.slots - 1
        });
        for (join, slot, certain) in copies {
            if certain {
                self.copy(join, Operand::Slot(slot));
            } else {
                self.copy_maybe(join, slot);
            }
        }
        self.out.unsure.untracked = self.file.opaque[self.at].clone();
        self.out.unsure.untracked.extend(self.prototypes);
        let opaque =
            |(_, construct): &(u32, String)| !matches!(construct.as_str(), PROTOTYPE | "prototype");
        let opaque = self.out.unsure.untracked.iter().any(opaque);
        if opaque {
            let file = self.file.path.to_string();
            self.lowering.unseen_writers.insert(file);
        }
        if opaque || self.file.shapes[self.at].generator {
            self.out.unsure.may = (0..self.out.stmts.len() as u32).collect();
        }
        let id = self.lowering.program.add(self.out);
        self.lowering
            .loaded
            .extend(self.loaded.into_iter().map(|(slot, cell)| (id, slot, cell)));
        self.lowering
            .lengths
            .extend(self.lengths.into_iter().map(|length| (id, length)));
        self.lowering
            .positions
            .extend(self.positions.into_iter().map(|read| (id, read)));
        let plain = self.plain.into_iter();
        let functions = self.closures.into_iter();
        let held = &mut self.lowering.held;
        held.extend(plain.map(|slot| ((id, slot), Held::Plain)));
        held.extend(functions.map(|slot| ((id, slot), Held::Function)));
        let anywhere = self.anywhere.into_iter();
        let anywhere = anywhere.map(|(list, stmt)| (id, list, stmt));
        self.lowering.anywhere.extend(anywhere);
        let states = self.states.into_iter();
        let states = states.map(|(call, stmt)| (id, (self.file.id, call), stmt));
        self.lowering.states.extend(states);
        let others = self.others.into_iter();
        let others = others.map(|(function, other)| (id, function, other));
        self.lowering.others.extend(others);
        let tags = self.tags.into_iter();
        let tags = tags.map(|(component, other)| (id, component, other));
        self.lowering.tags.extend(tags);
        self.lowering.bindings.extend(
            self.bindings
                .into_iter()
                .map(|(slot, name)| (id, slot, name)),
        );
        self.lowering
            .created
            .extend(self.created.into_iter().map(|created| (id, created)));
        self.lowering
            .reads
            .extend(self.reads.into_iter().map(|read| PropertyRead {
                function: id,
                ..read
            }));
        self.lowering
            .writes
            .extend(self.writes.into_iter().map(|write| PropertyWrite {
                function: id,
                ..write
            }));
    }

    // Slots and statements.

    fn slot(&mut self) -> Slot {
        self.out.slots += 1;
        self.out.slots - 1
    }

    fn push(&mut self, kind: StmtKind) -> u32 {
        let stmt = self.out.stmts.len() as u32;
        if self.unlikely {
            self.out.unsure.may.insert(stmt);
        }
        self.out.stmts.push(Stmt {
            kind,
            pos: self.pos,
        });
        stmt
    }

    fn maybe(&mut self, kind: StmtKind) -> u32 {
        let stmt = self.push(kind);
        self.out.unsure.may.insert(stmt);
        stmt
    }

    fn copy(&mut self, dst: Slot, src: Operand) {
        if src != NOTHING {
            self.push(StmtKind::Copy { dst, src });
        }
    }

    fn copy_maybe(&mut self, dst: Slot, src: Slot) {
        self.maybe(StmtKind::Copy {
            dst,
            src: Operand::Slot(src),
        });
    }

    fn load(&mut self, base: Operand, step: Step) -> Operand {
        if base == NOTHING {
            return NOTHING;
        }
        let dst = self.slot();
        self.push(StmtKind::Load { dst, base, step });
        Operand::Slot(dst)
    }

    /// Writes below an object. Another write can replace it, so the value may
    /// not be there when it is read.
    fn put(&mut self, target: Operand, path: Vec<Step>, value: Operand) {
        if target != NOTHING && value != NOTHING {
            self.maybe(StmtKind::Store {
                target,
                path,
                value,
            });
        }
    }

    /// Writes an element of a list at its position, and at any for when code the
    /// program does not show gets the list: that can move it.
    fn put_at(&mut self, list: Operand, path: Vec<Step>, value: Operand) {
        let (Operand::Slot(slot), Operand::Slot(_)) = (list, value) else {
            return;
        };
        self.put(list, path.clone(), value);
        let mut any = path;
        if let Some(last) = any.last_mut() {
            *last = Step::Property;
        }
        self.put(list, any, value);
        let stmt = self.out.stmts.len() as u32 - 1;
        self.anywhere.push((slot, stmt));
    }

    fn put_element(&mut self, array: Slot, value: Slot) {
        self.put(
            Operand::Slot(array),
            vec![Step::Deref, Step::Property],
            Operand::Slot(value),
        );
    }

    fn array(&mut self) -> Slot {
        let array = self.slot();
        self.push(StmtKind::Alloc { dst: array });
        array
    }

    /// A value from code the program does not show.
    fn outside(&mut self) -> Operand {
        let slot = self.slot();
        self.out.unsure.outside.insert(slot);
        Operand::Slot(slot)
    }

    fn call(
        &mut self,
        dst: Option<Slot>,
        callees: Vec<Callee>,
        algorithm: Algorithm,
        args: Vec<Operand>,
    ) -> u32 {
        self.push(StmtKind::Call {
            dst,
            callees,
            algorithm,
            builtin: None,
            closure: None,
            args,
            mode: CallMode::Call,
            interface: None,
        })
    }

    /// A call that may reach any function: `name` says what it is.
    fn open_call(&mut self, dst: Option<Slot>, name: &str, args: Vec<Operand>) -> u32 {
        let stmt = self.push(StmtKind::Call {
            dst,
            callees: Vec::new(),
            algorithm: Algorithm::Cha,
            builtin: None,
            closure: None,
            args,
            mode: CallMode::Call,
            interface: Some(name.to_string()),
        });
        self.out.unsure.open.insert(stmt);
        stmt
    }

    /// A value leaves by a way the translation does not follow.
    fn lose(&mut self, how: &str, value: &MirValue) {
        let slot = self.slot();
        self.value(value, slot);
        self.open_call(None, how, vec![NOTHING, Operand::Slot(slot)]);
    }

    // Variables and names.

    fn var(&mut self, root: &PlaceRoot) -> Var {
        let next = self.vars.len();
        *self.vars.entry(root.clone()).or_insert(next)
    }

    /// The variable a write to a place defines, when the place is one of the
    /// body's own and not a part of its value.
    fn variable(&mut self, place: PlaceId) -> Option<Var> {
        let place = self.file.places[&place];
        let free = matches!(
            place.root,
            PlaceRoot::Unknown { .. } | PlaceRoot::Global { .. }
        );
        (place.projections.is_empty() && !free).then(|| self.var(&place.root))
    }

    fn name(&mut self, slot: Slot, root: &PlaceRoot) {
        if let Some((_, name)) = declared_name(root) {
            self.out.names.insert(slot, name.to_string());
        }
    }

    fn reaching(&mut self, var: Var, block: usize, at: usize) -> Reaching {
        let out = &mut self.out;
        self.definitions
            .reaching(&self.blocks, var, block, at, &mut || {
                out.slots += 1;
                out.slots - 1
            })
    }

    fn cell(&mut self, name: String) -> Slot {
        if let Some(slot) = self.cells.get(&name) {
            return *slot;
        }
        let slot = self.slot();
        self.out.globals.insert(slot, name.clone());
        self.cells.insert(name, slot);
        slot
    }

    fn variable_cell(&mut self, owner: usize, name: &str) -> Slot {
        self.cell(format!("{}.{name}", self.file.names[owner]))
    }

    /// The cell of the file's own CommonJS exports object, which exists from
    /// the start.
    fn own_exports(&mut self) -> Slot {
        let name = format!("{}#*", self.file.path);
        let created = self.cells.contains_key(&name);
        let cell = self.cell(name);
        if !created {
            let object = Operand::Slot(self.array());
            self.put(Operand::Slot(cell), vec![Step::Deref], object);
        }
        cell
    }

    /// The value of a cell another scanned file writes, if it does.
    fn loaded(&mut self, name: String) -> Operand {
        let cell = self.cell(name.clone());
        let value = self.load(Operand::Slot(cell), Step::Deref);
        if let Operand::Slot(slot) = value {
            self.loaded.push((slot, name));
        }
        value
    }

    /// Writes a variable other bodies use to the cell they share.
    fn share(&mut self, name: &str, value: Slot) {
        if self.file.captured.contains(&(self.at, name.to_string())) {
            let cell = self.variable_cell(self.at, name);
            self.push(StmtKind::Store {
                target: Operand::Slot(cell),
                path: vec![Step::Deref],
                value: Operand::Slot(value),
            });
        }
    }

    /// Notes the name of the property or shared variable a value is in.
    fn bind(&mut self, value: Operand, name: &str) {
        if let Operand::Slot(slot) = value {
            let name = self.lowering.program.symbol(name);
            self.bindings.push((slot, name));
        }
    }

    /// What an imported name holds.
    fn import(&mut self, import: Import<'db>) -> Operand {
        let value = self.imported_value(import);
        if import.module.package {
            self.also_from_outside(value);
        }
        value
    }

    /// Code the program does not show can have given the value too.
    fn also_from_outside(&mut self, value: Operand) {
        if let Operand::Slot(value) = value {
            self.out.unsure.outside.insert(value);
        }
    }

    fn imported_value(&mut self, import: Import<'db>) -> Operand {
        if let Some((path, name)) = import.declaration {
            return self.declaration(path, name);
        }
        if let Some(path) = import.module.file
            && let Some(names) = self.lowering.exported.get(path)
            && (import.name == "default" || (import.module.package && names.contains(import.name)))
        {
            return self.declaration(path, import.name);
        }
        let module = self.module(import.module, import.name == "*");
        if matches!(import.name, "*" | "default") {
            return module;
        }
        self.property(module, import.name)
    }

    /// The variable another scanned file declares.
    fn declaration(&mut self, path: &str, name: &str) -> Operand {
        self.loaded(format!("{path}#<module>.{name}"))
    }

    /// What loading a module gives: for a scanned file its CommonJS exports
    /// object, and with `whole` an object of the names it exports.
    fn module(&mut self, module: Module<'db>, whole: bool) -> Operand {
        let Some(path) = module.file else {
            return self.foreign(format!("{}#*", module.name));
        };
        let names = self.lowering.exported.get(path).cloned();
        if whole && let Some(names) = names {
            let object = self.slot();
            self.push(StmtKind::Alloc { dst: object });
            for name in names {
                let value = self.declaration(path, name);
                let field = Step::Field(self.lowering.program.symbol(name));
                self.put(Operand::Slot(object), vec![Step::Deref, field], value);
            }
            return Operand::Slot(object);
        }
        self.loaded(format!("{path}#*"))
    }

    /// The export of a scanned module that a member of its namespace names.
    fn namespace_member(&mut self, place: &PlaceFact) -> Option<Operand> {
        let PlaceRoot::Unknown { evidence: name } = &place.root else {
            return None;
        };
        let Binding::Import(import) = self.file.binding(self.at, name) else {
            return None;
        };
        let (Some(path), "*", Some(PlaceProjection::Property(member))) =
            (import.module.file, import.name, place.projections.first())
        else {
            return None;
        };
        let names = self.lowering.exported.get(path)?;
        names
            .contains(member.as_str())
            .then(|| self.declaration(path, member))
    }

    /// A value the program does not define, by name: a model can call it a
    /// source, and code of the program can have written it.
    fn foreign(&mut self, name: String) -> Operand {
        let cell = self.cell(name);
        let Operand::Slot(value) = self.load(Operand::Slot(cell), Step::Deref) else {
            return NOTHING;
        };
        self.out.unsure.outside.insert(value);
        Operand::Slot(value)
    }

    /// The location of the page. That a model names it as a source says nothing of what
    /// is written to it, by whatever name: that leaves the program.
    fn location(&mut self) -> Operand {
        let location = self.foreign("global#location".to_string());
        let page = Callee::External("window.location[...]=".to_string());
        self.call(location.slot(), vec![page], Algorithm::Static, Vec::new());
        location
    }

    /// What a place's root holds at the current operation.
    fn root(&mut self, root: &PlaceRoot) -> Operand {
        let file = self.file;
        let (PlaceRoot::Unknown { evidence: name } | PlaceRoot::Global { name, .. }) = root else {
            if let Some((_, name)) = declared_name(root)
                && file.shared.contains(&(self.at, name.to_string()))
            {
                // Another body can have replaced what this one wrote.
                let cell = self.variable_cell(self.at, name);
                let dst = self.slot();
                self.maybe(StmtKind::Load {
                    dst,
                    base: Operand::Slot(cell),
                    step: Step::Deref,
                });
                return Operand::Slot(dst);
            }
            let var = self.var(root);
            return match self.reaching(var, self.block, self.operation) {
                Reaching::Slot(slot) => Operand::Slot(slot),
                // Something gave it a value that no operation shows.
                Reaching::Undefined => self.outside(),
            };
        };
        match file.binding(self.at, name) {
            Binding::Declared(owner) if owner == self.at => match (name.as_str(), self.arguments) {
                ("arguments", Some(arguments)) => Operand::Slot(arguments),
                ("this" | "super", _) => Operand::Slot(self.this),
                // Read before the statement that declares it.
                _ => self.outside(),
            },
            Binding::Declared(owner) => {
                let name = if name == "super" { "this" } else { name };
                let cell = self.variable_cell(owner, name);
                self.load(Operand::Slot(cell), Step::Deref)
            }
            Binding::Import(import) => self.import(import),
            Binding::Exports => {
                let cell = self.own_exports();
                self.load(Operand::Slot(cell), Step::Deref)
            }
            Binding::Global if matches!(name.as_str(), "undefined" | "NaN" | "Infinity") => NOTHING,
            Binding::Global if name == "location" => self.location(),
            Binding::Global => self.foreign(format!("global#{name}")),
        }
    }

    fn write_root(&mut self, root: &PlaceRoot, slot: Option<Slot>, value: Operand) {
        if let Some(slot) = slot {
            self.copy(slot, value);
            if let Some((_, name)) = declared_name(root) {
                self.share(name, slot);
            }
            return;
        }
        let (PlaceRoot::Unknown { evidence: name } | PlaceRoot::Global { name, .. }) = root else {
            return;
        };
        self.bind(value, name);
        let cell = match self.file.binding(self.at, name) {
            Binding::Declared(owner) => self.variable_cell(owner, name),
            Binding::Exports => self.own_exports(),
            Binding::Import(_) => self.cell(format!("global#{name}")),
            Binding::Global => {
                self.arrive(Some(format!("{name}=")), true, None, value);
                self.cell(format!("global#{name}"))
            }
        };
        self.push(StmtKind::Store {
            target: Operand::Slot(cell),
            path: vec![Step::Deref],
            value,
        });
    }

    // Places and values.

    /// The step to a property, and whether its name is written out.
    fn step(&mut self, projection: &PlaceProjection) -> (Step, bool) {
        match projection {
            PlaceProjection::Field(name)
            | PlaceProjection::Property(name)
            | PlaceProjection::IndexKnown(name)
            | PlaceProjection::Unknown { evidence: name } => (self.key(name), true),
            PlaceProjection::AwaitResult => (Step::Settled, true),
            PlaceProjection::IndexUnknown { evidence } => match evidence.as_str() {
                NAMES => (Step::Names, true),
                ITERATED | SPREAD | SPREAD_ARGUMENT => (Step::Property, true),
                position => match position.strip_prefix(YIELDED) {
                    Some(position) => (self.key(position), true),
                    None => (Step::Property, false),
                },
            },
            PlaceProjection::Deref | PlaceProjection::CallReturn(_) => (Step::Property, false),
        }
    }

    /// A property by name. A number can be written in several ways, and only the
    /// plain one is a name: `a[1.0]` is `a[1]`.
    fn key(&mut self, name: &str) -> Step {
        let number = name.starts_with(|first: char| first.is_ascii_digit());
        if number && !name.parse().is_ok_and(|at: u32| at.to_string() == name) {
            Step::Property
        } else {
            Step::Field(self.lowering.program.symbol(name))
        }
    }

    fn property(&mut self, base: Operand, name: &str) -> Operand {
        self.part(base, &PlaceProjection::Property(name.to_string()))
    }

    /// What `base.projection` holds. A promise owns its value; every other
    /// object is reached through its reference.
    fn part(&mut self, base: Operand, projection: &PlaceProjection) -> Operand {
        if base == NOTHING {
            return NOTHING;
        }
        if matches!(projection, PlaceProjection::Property(name) if name == "length") {
            let (object, dst) = (self.slot(), self.slot());
            self.lengths.push((base, object, dst, self.pos));
            return Operand::Slot(dst);
        }
        let (step, certain) = self.step(projection);
        if step == Step::Settled {
            let dst = self.slot();
            self.push(StmtKind::Load { dst, base, step });
            // Awaiting anything but a promise gives the thing itself.
            let stmt = self.push(StmtKind::Copy { dst, src: base });
            self.out.unsure.awaited.insert(stmt);
            return Operand::Slot(dst);
        }
        let object = self.load(base, Step::Deref);
        let dst = self.slot();
        let load = StmtKind::Load {
            dst,
            base: object,
            step,
        };
        let stmt = if certain {
            self.push(load)
        } else {
            self.maybe(load)
        };
        if let PlaceProjection::Property(name) | PlaceProjection::IndexKnown(name) = projection
            && ADDRESS.contains(&name.as_str())
        {
            // The program can have written another value to the part.
            let step = self.key(&format!("{GIVEN_PART}{name}"));
            self.maybe(StmtKind::Load {
                dst,
                base: object,
                step,
            });
        }
        if matches!(projection, PlaceProjection::IndexUnknown { evidence } if evidence.starts_with(YIELDED))
        {
            self.positions.push((object, dst, self.pos));
        }
        self.reads.push(PropertyRead {
            function: 0,
            stmt,
            base,
            dst,
            field: match step {
                Step::Field(name) => Some(name),
                _ => None,
            },
        });
        Operand::Slot(dst)
    }

    /// [`File::page_place`]. A variable can have no value yet, so with one the operation
    /// is only possible.
    fn page_place(&mut self, place: &PlaceFact, read: bool) -> Option<PlaceFact> {
        let named = self.file.page_place(self.at, place, read)?;
        self.unlikely |= self.file.variable(self.at, &place.root).is_some();
        Some(named)
    }

    fn read(&mut self, place: PlaceId) -> Operand {
        let place = self.file.places[&place];
        let named = self.page_place(place, true);
        let place = named.as_ref().unwrap_or(place);
        self.read_part(place, place.projections.len())
    }

    /// What a place holds up to its first `count` projections.
    fn read_part(&mut self, place: &PlaceFact, count: usize) -> Operand {
        self.use_setter(place, &place.projections[..count]);
        self.part_of(place, count)
    }

    /// Whoever has the function that sets a state can call it with any value. So a
    /// state is only what the program shows when each read of that function is to call
    /// it, which goes by [`Self::part_of`]. Every other read comes here.
    fn use_setter(&mut self, place: &PlaceFact, projections: &[PlaceProjection]) {
        let setters = &self.file.setters;
        let at = |at: &str| match projections.first() {
            Some(PlaceProjection::IndexUnknown { evidence }) => {
                evidence.strip_prefix(YIELDED) == Some(at)
            }
            Some(PlaceProjection::IndexKnown(known)) => known == at && at == "0",
            _ => false,
        };
        let state = match &place.root {
            PlaceRoot::CallReturn { call } => {
                let kept = at("0") || (at("1") && setters.values().any(|state| state == call));
                (!kept).then_some(*call)
            }
            root => {
                let variable = self.file.variable(self.at, root);
                variable.and_then(|name| setters.get(&name).copied())
            }
        };
        let state = state.map(|call| (self.file.id, call));
        self.lowering.used_states.extend(state);
    }

    fn part_of(&mut self, place: &PlaceFact, count: usize) -> Operand {
        let mut projections = &place.projections[..count];
        if count > 0
            && let Some(member) = self.namespace_member(place)
        {
            return projections[1..]
                .iter()
                .fold(member, |base, projection| self.part(base, projection));
        }
        let mut base = self.root(&place.root);
        if self.is_module_object(&place.root)
            && matches!(projections.first(), Some(PlaceProjection::Property(name)) if name == "exports")
        {
            projections = &projections[1..];
        }
        let named = self.named_projections(place);
        if count >= named && named == 0 {
            self.model_source(place, 0, base);
        }
        let is = |at: usize, name: &str| matches!(projections.get(at), Some(PlaceProjection::Property(found)) if found == name);
        for (at, projection) in projections.iter().enumerate() {
            base = if is(at, "constructor") && at > 0 && is(at - 1, "prototype") {
                // Which class it is is not followed.
                self.outside()
            } else if at == 0 && self.is_location(&place.root, &projections[..1]) {
                // The window holds the same object as the global of that name. Who else
                // has the window does not get the address with it.
                self.location()
            } else {
                self.part(base, projection)
            };
            if at == 0 || (at == 1 && is_window(&place.root)) {
                self.model_source(place, at + 1, base);
            }
        }
        if projections.is_empty() && count == 0 && named > 0 {
            self.model_source(place, 1, base);
        }
        if let Operand::Slot(slot) = base
            && count == place.projections.len()
            && self.is_environment(place)
        {
            self.plain.push(slot);
        }
        base
    }

    /// How many projections of a place still name what a module exports: none
    /// for a name imported by itself, and one for a member of a module or global.
    fn named_projections(&self, place: &PlaceFact) -> usize {
        let imported = match &place.root {
            PlaceRoot::Unknown { evidence: name }
            | PlaceRoot::Global { name, .. }
            | PlaceRoot::Local { name, .. } => self.file.imported(self.at, name),
            _ => None,
        };
        usize::from(!imported.is_some_and(|(module, export, _)| {
            (module.file.is_none() || module.package) && !matches!(export, "*" | "default")
        }))
    }

    /// Whether a place is a variable of the environment, which is text:
    /// `process.env.NAME`, or `import.meta.env.NAME` of a bundler.
    fn is_environment(&self, place: &PlaceFact) -> bool {
        let (PlaceRoot::Unknown { evidence: name } | PlaceRoot::Global { name, .. }) = &place.root
        else {
            return false;
        };
        let own = name == "process" && !matches!(self.file.binding(self.at, name), Binding::Global);
        let named = |projection: &PlaceProjection, name: Option<&str>| match projection {
            PlaceProjection::Property(found) => name.is_none_or(|name| name == found),
            _ => false,
        };
        matches!(name.as_str(), "process" | "import.meta")
            && !own
            && matches!(place.projections.as_slice(),
                [env, key] if named(env, Some("env")) && named(key, None))
    }

    fn is_module_object(&self, root: &PlaceRoot) -> bool {
        matches!(root, PlaceRoot::Unknown { evidence: name } | PlaceRoot::Global { name, .. }
            if name == "module" && matches!(self.file.binding(self.at, name), Binding::Exports))
    }

    /// Reading a member of a global or of another module gives it the name a
    /// source model can use (`process.argv`), as a call without arguments.
    fn model_source(&mut self, place: &PlaceFact, projections: usize, value: Operand) {
        let Operand::Slot(dst) = value else {
            return;
        };
        let mut member = place.clone();
        member.projections.truncate(projections);
        if let Some(external) = self.file.external(self.at, &member) {
            let algorithm = if external.certain {
                Algorithm::Static
            } else {
                Algorithm::Cha
            };
            self.call(
                Some(dst),
                vec![Callee::External(external.name)],
                algorithm,
                Vec::new(),
            );
        }
    }

    fn write(&mut self, place: PlaceId, slot: Option<Slot>, value: Operand) {
        let place = self.file.places[&place];
        let named = match place.projections.is_empty() {
            true => None,
            false => self.page_place(place, false),
        };
        let place = named.as_ref().unwrap_or(place);
        let Some((last, before)) = place.projections.split_last() else {
            self.write_root(&place.root, slot, value);
            return;
        };
        if self.is_module_object(&place.root)
            && before.is_empty()
            && matches!(last, PlaceProjection::Property(name) if name == "exports")
        {
            self.write_root(&place.root, None, value);
            return;
        }
        if matches!(last, PlaceProjection::IndexUnknown { evidence } if evidence == INHERITED) {
            let class = self.read_part(place, before.len());
            let inherited = self.load(value, Step::Deref);
            self.put(class, vec![Step::Deref], inherited);
            return;
        }
        let prototype = |projection: Option<&PlaceProjection>| matches!(projection, Some(PlaceProjection::Property(name)) if name == "prototype");
        if (prototype(before.last()) || prototype(Some(last))) && !self.is_function(value) {
            let construct = (self.pos.line, "prototype".to_string());
            self.prototypes.insert(construct);
        }
        if let PlaceProjection::Property(name) | PlaceProjection::IndexKnown(name) = last {
            self.bind(value, name);
        }
        if self.is_location(&place.root, &place.projections) {
            // It is read from here too.
            let location = self.cell("global#location".to_string());
            self.put(Operand::Slot(location), vec![Step::Deref], value);
        } else {
            self.write_property(place, last, value);
        }
        if let PlaceProjection::Property(name) = last {
            self.name_written(place, before, name, value);
        }
        // Any property can be the one with a name that is not read. A new location is
        // another page.
        if let Some(page) = self.page_object(&place.root, before)
            && (!matches!(last, PlaceProjection::Property(_))
                || self.is_location(&place.root, &place.projections))
        {
            self.open_call(None, &format!("{page}[...]="), vec![NOTHING, value]);
        }
    }

    /// Gives the object before the last projection of a place a property.
    fn write_property(&mut self, place: &PlaceFact, last: &PlaceProjection, value: Operand) {
        let base = self.read_part(place, place.projections.len() - 1);
        let (step, certain) = self.step(last);
        let field = match step {
            Step::Field(name) => Some(name),
            _ => None,
        };
        if let Some(field) = field {
            self.lowering.assigned.insert(field);
        }
        if step != Step::Names {
            self.writes.push(PropertyWrite {
                function: 0,
                base,
                value,
                pos: self.pos,
                field: if certain { field } else { None },
            });
        }
        let path = vec![Step::Deref, step];
        let position = matches!(last, PlaceProjection::IndexKnown(at) if at.parse::<u32>().is_ok());
        if position && step != Step::Property {
            self.put_at(base, path, value);
        } else {
            self.put(base, path, value);
        }
    }

    /// Whether a place is the location of the page, by the name it is written with.
    fn is_location(&self, root: &PlaceRoot, projections: &[PlaceProjection]) -> bool {
        let page = self.page_object(root, projections);
        page.is_some_and(|page| page.ends_with("location"))
    }

    /// The window, the document or the location of the page, by the name it is written with.
    fn page_object(&self, root: &PlaceRoot, before: &[PlaceProjection]) -> Option<String> {
        let (PlaceRoot::Unknown { evidence: name } | PlaceRoot::Global { name, .. }) = root else {
            return None;
        };
        let global = matches!(self.file.binding(self.at, name), Binding::Global);
        let window = WINDOW.contains(&name.as_str());
        match before {
            _ if !global => None,
            [] if window || name == "location" => Some(name.clone()),
            [PlaceProjection::Property(member)] if window && member == "location" => {
                Some(format!("{name}.location"))
            }
            _ => None,
        }
    }

    /// Gives a write to a property a name a model can use: `location.href=` where
    /// the object has a name, and `(?).href=` for one that is not known.
    fn name_written(
        &mut self,
        place: &PlaceFact,
        before: &[PlaceProjection],
        name: &str,
        value: Operand,
    ) {
        let root = match &place.root {
            PlaceRoot::Unknown { evidence: name } | PlaceRoot::Global { name, .. } => name.as_str(),
            _ => "",
        };
        if matches!(root, "this" | "super" | "exports" | "module") {
            return; // What an object of the program is given is followed.
        }
        if let Some(external) = self.file.external(self.at, place) {
            let written = format!("{}=", external.name);
            self.arrive(Some(written), external.certain, None, value);
            let element = root == "document"
                && before.first().is_some_and(
                    |it| !matches!(it, PlaceProjection::Property(name) if name == "location"),
                );
            if (WINDOW.contains(&root) || root == "location") && !element {
                return;
            }
        }
        let owner = match before.last() {
            Some(PlaceProjection::Property(owner)) if owner == "location" => "location.",
            _ => "",
        };
        self.arrive(None, false, Some(format!("(?).{owner}{name}=")), value);
    }

    /// Notes that a value gets to a place a model can name, as if it were a call
    /// with that value as its argument. Other statements move the value.
    fn arrive(
        &mut self,
        name: Option<String>,
        certain: bool,
        method: Option<String>,
        value: Operand,
    ) -> u32 {
        // What is known by the property's name alone is a guess.
        let algorithm = match (&name, certain) {
            (None, _) => Algorithm::Assumed,
            (Some(_), true) => Algorithm::Static,
            (Some(_), false) => Algorithm::Cha,
        };
        let stmt = self.push(StmtKind::Call {
            dst: None,
            callees: name.into_iter().map(Callee::External).collect(),
            algorithm,
            builtin: None,
            closure: None,
            args: vec![NOTHING, value],
            mode: CallMode::Call,
            interface: method,
        });
        let shape = CallShape {
            receiver: true,
            bare: true,
            translated: true,
            ..CallShape::default()
        };
        self.out.unsure.calls.insert(stmt, shape);
        stmt
    }

    /// A tag that runs a component of the program: it gets the object of the
    /// attributes and children. A tag can be another component than those the call
    /// graph names, unless a variable turns out to hold one function only.
    fn run_tag(&mut self, operation: &MirOperation, tag: &PlaceFact, props: Operand) {
        let given = vec![NOTHING, props];
        let plain = is_plain_tag(tag);
        let name = called_as(tag).unwrap_or_default();
        let name = format!("<{}>", name.trim_start_matches(TAG));
        if self.file.has_own_factory(self.at) {
            self.open_call(None, &name, given.clone());
        }
        let app = platform::embedded().and_then(|platform| platform.app.as_ref());
        let targets = self.targets(operation, false);
        if plain {
            // The page runs these with an event.
            let handlers = targets.callbacks.into_iter();
            let handlers = handlers.filter(|(_, by)| app.is_some_and(|app| app.jsx_event == *by));
            self.lowering.handled.extend(handlers.map(|(name, _)| name));
            return;
        }
        let mut found = false;
        for (function, model) in targets.callbacks {
            if app.is_some_and(|app| app.jsx_component == model) {
                let callee = vec![Callee::External(function)];
                self.call(None, callee, Algorithm::Cha, given.clone());
                found = true;
            }
        }
        let component = self.read_part(tag, tag.projections.len());
        if found && self.is_function(component) {
            return;
        }
        let other = self.open_call(None, &name, given);
        if let Some(component) = component.slot().filter(|_| found) {
            self.tags.push((component, other));
        }
    }

    /// An attribute of a tag. A plain tag is named `jsx#a`, and a component of a
    /// package as the package exports it. A component of the program has no name.
    fn attribute(&mut self, tag: &PlaceFact, (name, unchanged): (&str, bool), value: Operand) {
        let plain = is_plain_tag(tag);
        if name == SPREAD {
            // Which attributes these are is not known. A component gets the object.
            if plain && let Some(tag) = called_as(tag) {
                self.open_call(
                    None,
                    &format!("<{} {{...}}>", &tag[TAG.len()..]),
                    vec![NOTHING, value],
                );
            }
            return;
        }
        let mut place = tag.clone();
        let property = PlaceProjection::Property(name.to_string());
        place.projections.push(property);
        let Some(external) = self.file.external(self.at, &place) else {
            return;
        };
        let certain = plain && unchanged && !self.file.has_own_factory(self.at);
        let method = plain.then(|| format!("(jsx).{name}="));
        let written = format!("{}=", external.name);
        let stmt = self.arrive(Some(written), certain, method, value);
        // The page calls a function it gets, and changes an object.
        if let Some(shape) = self.out.unsure.calls.get_mut(&stmt) {
            shape.kept = true;
        }
        if plain && name == "ref" {
            self.open_call(None, &format!("{}=", external.name), vec![NOTHING, value]);
        }
    }

    /// Gives `dst` a value.
    fn value(&mut self, value: &MirValue, dst: Slot) {
        match value {
            MirValue::Place(place) => {
                let src = self.read(*place);
                if self.is_function(src) {
                    self.closures.insert(dst);
                }
                self.copy(dst, src);
            }
            // Text concatenation carries both operands; the other operators
            // give numbers and booleans.
            MirValue::BinOp { op, lhs, rhs } => {
                self.out.unsure.text.insert(dst);
                if op == "+" {
                    for operand in [lhs, rhs] {
                        let part = self.slot();
                        self.value(operand, part);
                        self.copy(dst, Operand::Slot(part));
                    }
                }
            }
            MirValue::Aggregate { kind, fields } => {
                self.push(StmtKind::Alloc { dst });
                let named = fields.iter().all(|field| field.name.is_some());
                if *kind == MirAggregateKind::Array && named && fields.len() <= POSITIONS {
                    self.lists.insert(dst, fields.len());
                }
                for field in fields {
                    self.member(dst, *kind, field.name.as_deref(), &field.value);
                }
            }
            MirValue::Closure { body, .. } => {
                self.closures.insert(dst);
                let function = self.file.names[body.0 as usize].clone();
                self.push(StmtKind::Closure {
                    dst,
                    function: Some(Callee::External(function)),
                    bindings: Vec::new(),
                });
            }
            MirValue::Literal { .. } => {
                self.plain.push(dst);
                self.out.unsure.text.insert(dst);
            }
            MirValue::Unknown { evidence } if EMPTY_VALUES.contains(&evidence.as_str()) => {}
            MirValue::Unknown { .. } | MirValue::Temporary(_) | MirValue::CallReturn(_) => {
                self.out.unsure.outside.insert(dst);
            }
        }
    }

    /// Adds one member of an object or array literal.
    fn member(
        &mut self,
        object: Slot,
        kind: MirAggregateKind,
        name: Option<&str>,
        value: &MirValue,
    ) {
        let step = match (name, kind) {
            (Some(name), MirAggregateKind::Object) => self.key(name),
            // A long table is one place.
            (Some(at), MirAggregateKind::Array) if self.lists.contains_key(&object) => self.key(at),
            _ => Step::Property,
        };
        let object = Operand::Slot(object);
        if let MirValue::Place(id) = value
            && let place = self.file.places[id]
            && let Some(PlaceProjection::IndexUnknown { evidence }) = place.projections.last()
            && matches!(evidence.as_str(), SPREAD | NAMES)
        {
            let whole = self.read_part(place, place.projections.len() - 1);
            if evidence == NAMES {
                self.put(object, vec![Step::Deref, Step::Names], whole);
            } else if kind == MirAggregateKind::Array {
                let element = self.part(
                    whole,
                    &PlaceProjection::IndexUnknown {
                        evidence: ITERATED.to_string(),
                    },
                );
                self.put(object, vec![Step::Deref, Step::Property], element);
            } else {
                let contents = self.load(whole, Step::Deref);
                self.put(object, vec![Step::Deref], contents);
            }
            return;
        }
        let slot = self.slot();
        self.value(value, slot);
        if let (Some(name), MirAggregateKind::Object) = (name, kind) {
            self.bind(Operand::Slot(slot), name);
        }
        let path = vec![Step::Deref, step];
        // A constant is no value to look for at another position.
        let constant = matches!(value, MirValue::Literal { .. });
        if kind == MirAggregateKind::Array && step != Step::Property && !constant {
            self.put_at(object, path, Operand::Slot(slot));
        } else {
            self.put(object, path, Operand::Slot(slot));
        }
    }

    // Operations.

    fn translate(&mut self, operation: &MirOperation, slot: Option<Slot>) {
        match &operation.kind {
            MirOperationKind::Assign {
                mode: AssignMode::UnknownWrite,
                ..
            } => {}
            MirOperationKind::Assign { place, value, .. }
            | MirOperationKind::Bind { place, value }
            | MirOperationKind::Write { place, value } => {
                if let Some(slot) = slot {
                    self.value(value, slot);
                    if let Some((_, name)) = declared_name(&self.file.places[place].root) {
                        self.share(name, slot);
                    }
                    self.define_class(operation, slot);
                } else {
                    let held = self.slot();
                    self.value(value, held);
                    self.write(*place, None, Operand::Slot(held));
                }
            }
            MirOperationKind::Return { value: Some(value) } => self.give_back(value),
            MirOperationKind::Call {
                site,
                callee,
                arguments,
                ..
            } => self.translate_call(operation, *site, callee, arguments, slot),
            _ => {}
        }
    }

    /// A class value: its function, and its static initializers run on it.
    fn define_class(&mut self, operation: &MirOperation, slot: Slot) {
        let key = (operation.span.start_byte, operation.span.end_byte);
        let Some(class) = self.file.mir.syntax.classes.get(&key) else {
            return;
        };
        if !class.constructor
            && let Some(name) = self.file.class_name(self.lowering, key)
        {
            self.push(StmtKind::Closure {
                dst: slot,
                function: Some(Callee::External(name)),
                bindings: Vec::new(),
            });
        }
        for body in &class.statics {
            if let Some(name) = self.file.body_name(*body) {
                self.call(
                    None,
                    vec![Callee::External(name)],
                    Algorithm::Static,
                    vec![Operand::Slot(slot)],
                );
            }
        }
    }

    /// A generator yields a value: an asynchronous one yields what it settles to.
    fn give_next(&mut self, value: &MirValue) {
        let slot = self.slot();
        self.value(value, slot);
        let mut next = Operand::Slot(slot);
        if self.file.shapes[self.at].asynchronous {
            next = self.part(next, &PlaceProjection::AwaitResult);
        }
        if let (Some(yielded), Operand::Slot(next)) = (self.yielded, next) {
            self.put_element(yielded, next);
        }
    }

    fn give_back(&mut self, value: &MirValue) {
        let shape = &self.file.shapes[self.at];
        if shape.generator {
            self.lose("return of a generator", value);
            return;
        }
        let mut result = self.slot();
        self.value(value, result);
        if shape.asynchronous {
            // The caller gets a promise of the value, or of what the value,
            // if it is a promise itself, settles to.
            let settled = self.part(Operand::Slot(result), &PlaceProjection::AwaitResult);
            let promise = self.slot();
            self.push(StmtKind::Store {
                target: Operand::Slot(promise),
                path: vec![Step::Settled],
                value: settled,
            });
            result = promise;
        }
        self.push(StmtKind::Return {
            values: vec![Operand::Slot(result)],
        });
    }

    // Calls.

    fn translate_call(
        &mut self,
        operation: &MirOperation,
        site: CallSiteId,
        callee: &MirValue,
        arguments: &[PlaceId],
        slot: Option<Slot>,
    ) {
        let file = self.file;
        let Some(dst) = slot else {
            return;
        };
        if let (Some(name), MirValue::Place(tag), [value]) =
            (file.mir.syntax.attributes.get(&site), callee, arguments)
        {
            let value = self.read(*value);
            let unchanged = file.mir.syntax.unchanged.contains(&site);
            self.attribute(file.places[tag], (name, unchanged), value);
            return;
        }
        if file.mir.syntax.elements.contains(&site) {
            if let (MirValue::Place(tag), [props]) = (callee, arguments) {
                let props = self.read(*props);
                self.run_tag(operation, file.places[tag], props);
            }
            return;
        }
        if let Some((module, dynamic)) = file.requested(self.lowering, self.at, callee, arguments) {
            let loaded = self.module(module, true);
            if dynamic {
                self.put(Operand::Slot(dst), vec![Step::Settled], loaded);
            } else {
                self.copy(dst, loaded);
            }
            return;
        }
        let place = match callee {
            MirValue::Place(place) => Some(file.places[place]),
            _ => None,
        };
        let named = place.and_then(|place| self.page_place(place, false));
        let place = named.as_ref().or(place);
        let external = place.and_then(|place| file.external(self.at, place));
        let mut args = vec![self.receiver(place, external.is_some())];
        let mut spread = None;
        for argument in arguments {
            let value = self.read(*argument);
            if matches!(file.places[argument].projections.last(),
                Some(PlaceProjection::IndexUnknown { evidence }) if evidence == SPREAD_ARGUMENT)
            {
                spread.get_or_insert(args.len() as u16);
            }
            args.push(value);
        }
        let creates = file.mir.syntax.constructions.contains(&site);
        if creates {
            let object = self.slot();
            self.push(StmtKind::Alloc { dst: object });
            args[0] = Operand::Slot(object);
            if external.is_none()
                && let Some(class) = place
            {
                let class = self.read_part(class, class.projections.len());
                self.created.push((object, class, self.pos));
            }
            self.copy(dst, Operand::Slot(object));
        }
        let mut targets = self.targets(operation, external.is_some());
        // The model of a package's function says more than its code.
        if external
            .as_ref()
            .is_some_and(|it| app_value(&it.name).is_some())
        {
            targets.callees.retain(|callee| match callee {
                Callee::External(name) => install_of(name).0 == ".",
                Callee::Body(_) => true,
            });
        }
        if let Some(either) = place.and_then(|place| self.either_callee(place)) {
            targets.callees.extend(either.map(Callee::External));
            targets.unresolved = false;
            targets.exact = false;
        }
        let method = place.and_then(|place| match place.projections.last() {
            Some(PlaceProjection::Property(name)) => Some(name.as_str()),
            _ => None,
        });
        let model = external
            .as_ref()
            .map(|external| {
                let kind = if creates { "new" } else { "global" };
                format!("{kind}:{}", external.name)
            })
            .or_else(|| method.map(|method| format!("member:{method}")));
        let own = external.is_some() || !targets.callees.is_empty();
        if !own && method.is_some_and(|method| MOVES_ELEMENTS.contains(&method)) {
            // Each element can come to any position.
            let moved = self.element(args[0]);
            self.put(args[0], vec![Step::Deref, Step::Property], moved);
        }
        let numbered = self.platform_arguments(&args, spread);
        self.site = Some(site);
        let sets = place.is_some_and(|place| self.set_state(&mut targets, place, &numbered));
        let (applied, translated) = if sets {
            targets.open |= std::mem::take(&mut targets.unresolved);
            (true, !targets.open)
        } else {
            self.platform_call(
                &mut targets,
                model.as_deref(),
                external.as_ref(),
                &numbered,
                dst,
                method != Some("map"),
            )
        };
        let (receiver, guessed) = self.receiver_type(place);
        let label = |method: &str| format!("({receiver}).{method}");
        let name = match (&external, method, callee) {
            (Some(external), ..) => {
                if targets.callees.is_empty() {
                    targets.exact = external.certain && !targets.open;
                    targets.callees = vec![Callee::External(external.name.clone())];
                } else {
                    targets.exact = false;
                    targets
                        .callees
                        .push(Callee::External(external.name.clone()));
                }
                // A method of a value a module or global holds.
                method.filter(|_| args[0] != NOTHING && !creates).map(label)
            }
            (None, Some(method), _) => Some(label(method)),
            (None, None, MirValue::Unknown { evidence }) => {
                targets.open = true;
                Some(evidence.clone())
            }
            (None, None, _) => None,
        };
        // The model of an array's method is about any array.
        let plain = file.mir.syntax.plain_receivers.contains(&site);
        let settled = applied && plain && !targets.open && targets.callees.is_empty();
        if targets.callees.is_empty() && !settled {
            targets.open = true;
        }
        let called = if targets.open && external.is_none() {
            let count = place.map_or(0, |place| place.projections.len());
            let called = place.map(|place| match sets {
                true => self.part_of(place, count),
                false => self.read_part(place, count),
            });
            called.and_then(|called| called.slot())
        } else {
            None
        };
        let by_name = targets.callees.is_empty();
        let named = by_name || external.is_some();
        let unknown = name.is_some() && named && receiver == "?" && !plain;
        let shape = CallShape {
            receiver: true,
            spread,
            bare: creates
                || method.is_none()
                || external
                    .as_ref()
                    .is_some_and(|external| !is_process_value_method(&external.name)),
            by_name: unknown || targets.typed,
            guessed,
            translated,
            implied: false,
            installs: false,
            settled,
            shares: model.as_deref().is_some_and(shares_arguments),
            by_model: !targets.callees.is_empty() && targets.callees.iter().all(is_client_method),
            kept: false,
            error: None,
            given_to: None,
        };
        let stmt = self.push(StmtKind::Call {
            dst: Some(dst),
            algorithm: if targets.exact && !targets.callees.is_empty() {
                Algorithm::Static
            } else {
                Algorithm::Cha
            },
            interface: name.filter(|_| named),
            callees: targets.callees,
            builtin: None,
            closure: called,
            args,
            mode: CallMode::Call,
        });
        self.out.unsure.calls.insert(stmt, shape);
        if let Some(name) = place.and_then(called_as) {
            self.out.unsure.called_as.insert(stmt, name);
        }
        if targets.open && !translated {
            self.out.unsure.open.insert(stmt);
        }
        if by_name || spread.is_some() {
            self.out.unsure.may.insert(stmt);
        }
    }

    /// The outside functions `history[c ? "a" : "b"]` is one of, when both are known.
    fn either_callee(&self, place: &PlaceFact) -> Option<[String; 2]> {
        let Some((PlaceProjection::IndexUnknown { evidence }, before)) =
            place.projections.split_last()
        else {
            return None;
        };
        let (first, second) = evidence.strip_prefix(EITHER)?.split_once(OR)?;
        let named = |name: &str| {
            let mut member = place.clone();
            member.projections = before.to_vec();
            let property = PlaceProjection::Property(name.to_string());
            member.projections.push(property);
            let external = self.file.external(self.at, &member)?;
            external.certain.then_some(external.name)
        };
        Some([named(first)?, named(second)?])
    }

    /// The arguments by the positions a platform method numbers them with.
    fn platform_arguments(&mut self, args: &[Operand], spread: Option<u16>) -> Vec<Operand> {
        let Some(first) = spread else {
            return args.to_vec();
        };
        let (certain, moved) = args.split_at(first as usize);
        let any = self.slot();
        for slot in moved.iter().filter_map(|arg| arg.slot()) {
            self.copy_maybe(any, slot);
        }
        let mut numbered = certain.to_vec();
        numbered.resize(numbered.len().max(PLATFORM_ARGUMENTS), Operand::Slot(any));
        numbered
    }

    /// The object a call is made on. A module or global that only names the
    /// callee is none.
    fn receiver(&mut self, place: Option<&PlaceFact>, external: bool) -> Operand {
        match place {
            Some(place)
                if let Some((PlaceProjection::Property(name), before)) =
                    place.projections.split_last()
                    && GOES.contains(&name.as_str())
                    && self.is_location(&place.root, before) =>
            {
                NOTHING
            }
            Some(place) if !place.projections.is_empty() && !external => {
                self.read_part(place, place.projections.len() - 1)
            }
            // `process.argv.slice()` is a method of the value `process.argv`.
            Some(place) if place.projections.len() > self.named_projections(place) => {
                self.read_part(place, place.projections.len() - 1)
            }
            // `super(...)` runs the parent's constructor on the same object.
            Some(place) if matches!(&place.root, PlaceRoot::Unknown { evidence } if evidence == "super") => {
                self.root(&place.root)
            }
            _ => NOTHING,
        }
    }

    /// The type of the parameter a method is called on, or `?`, and whether it
    /// is guessed and not written.
    fn receiver_type(&self, place: Option<&PlaceFact>) -> (String, bool) {
        let label = place.and_then(|place| match (&place.root, place.projections.len()) {
            (PlaceRoot::Parameter { index, .. }, 1) => {
                let at = *index as usize + 1;
                let written = self.out.param_types.get(at).filter(|ty| !ty.is_empty());
                if let Some(written) = written {
                    return Some((written.clone(), false));
                }
                let guessed = self.out.unsure.guessed.get(self.out.params.get(at)?)?;
                Some((guessed.clone(), true))
            }
            _ => None,
        });
        label.unwrap_or_else(|| ("?".to_string(), false))
    }

    /// The functions of the program a call reaches. A heuristic edge claims
    /// nothing and is left out.
    fn targets(&self, operation: &MirOperation, external: bool) -> Targets {
        let caller = self.file.mir.output.bodies[operation.body.0 as usize].function;
        let span = (operation.span.start_byte, operation.span.end_byte);
        let rows: &[&RefinedCallEdgeFact] = self
            .lowering
            .edges
            .get(&(self.file.id, span, caller))
            .map_or(&[], Vec::as_slice);
        let mut targets = Targets {
            exact: true,
            ..Targets::default()
        };
        for row in rows {
            let tier = row.precision.tier();
            match row.status {
                CallTargetStatus::Resolved if tier > ClaimTier::Conservative => continue,
                CallTargetStatus::Resolved => {}
                CallTargetStatus::Unreachable => {
                    targets.exact = false;
                    continue;
                }
                // A name that identifies its callee needs no other answer.
                _ if external => continue,
                _ => {
                    let says = |what: &str| row.evidence.iter().any(|evidence| evidence == what);
                    if says("ts_js_points_to_unresolved") {
                        targets.unresolved = true;
                    } else if !says("platform_model_open") {
                        targets.open = true;
                    }
                    continue;
                }
            }
            let function = row
                .target_function
                .and_then(|function| self.lowering.names.get(&function));
            if row.has_remapped_arguments() {
                let method = row.evidence.iter().find_map(|evidence| {
                    evidence
                        .strip_prefix("platform:callback:")
                        .or_else(|| evidence.strip_prefix("platform:invocation:"))
                });
                match (function, method) {
                    (Some(function), Some(method)) => {
                        targets
                            .callbacks
                            .push((function.clone(), method.to_string()));
                    }
                    _ => targets.open = true,
                }
                continue;
            }
            let callee = match (function, &row.synthetic_target) {
                (Some(function), _) => Callee::External(function.clone()),
                (None, Some(label)) if !external => {
                    Callee::External(label.replacen("#default.", "#", 1).replace("platform#", ""))
                }
                _ => continue,
            };
            targets.exact &= tier == ClaimTier::Exact && !row.may_remap_arguments();
            if !targets.callees.contains(&callee) {
                targets.callees.push(callee);
            }
        }
        let mut typed = Vec::new();
        for call in self
            .lowering
            .library
            .get(&(self.file.id, span))
            .into_iter()
            .flatten()
        {
            let name = call.name.replacen("#default.", "#", 1);
            if let Some(function) = call.run {
                let run = self.lowering.names.get(&function);
                targets.callbacks.extend(run.map(|run| (run.clone(), name)));
                continue;
            }
            let callee = Callee::External(name);
            if is_typed_method(&callee) {
                typed.push(callee);
            } else if !targets.callees.contains(&callee) {
                targets.callees.push(callee);
            }
        }
        targets.exact &= targets.callees.len() == 1;
        // A type is what the program claims. It counts where nothing else says what is
        // called, and never for certain.
        if targets.callees.is_empty() && !typed.is_empty() {
            targets.typed = true;
            targets.callees = typed;
            targets.exact = false;
        }
        targets
    }

    /// Translates a method of the language itself from the platform model. Says
    /// whether it did, and whether nothing about the call is left open.
    fn platform_call(
        &mut self,
        targets: &mut Targets,
        name: Option<&str>,
        external: Option<&External>,
        args: &[Operand],
        dst: Slot,
        flat: bool,
    ) -> (bool, bool) {
        let Some(platform) = platform::embedded() else {
            targets.open |= targets.unresolved || !targets.callbacks.is_empty();
            return (false, false);
        };
        let all = |name| is_operation(platform, name, |it| matches!(it, Operation::PromiseAll));
        if name.is_some_and(all) && targets.callees.is_empty() {
            self.settle_all(args.get(1).copied().unwrap_or(NOTHING), dst);
            targets.unresolved = false;
            return (true, !targets.open && external.is_some_and(|it| it.certain));
        }
        let (mut handled, mut hook) = (false, false);
        let callbacks = std::mem::take(&mut targets.callbacks);
        let methods: BTreeSet<&str> = callbacks
            .iter()
            .map(|(_, method)| method.as_str())
            .collect();
        for method in methods {
            let functions: Vec<&str> = callbacks
                .iter()
                .filter(|(_, by)| by == method)
                .map(|(function, _)| function.as_str())
                .collect();
            // A function written at the call is the only one it runs.
            let known = |calls: &[Invocation]| {
                calls.iter().all(|call| match args.get(call.param + 1) {
                    Some(slot @ Operand::Slot(_)) => self.is_function(*slot),
                    _ => true,
                })
            };
            match modelled(platform, method) {
                Some(model) => {
                    if known(&model.calls) {
                        targets.unresolved = false;
                    }
                    self.apply(model, &functions, args, dst, flat);
                    handled = true;
                }
                None => match app_value(method) {
                    // The model says what each function of the options gives.
                    Some(model) => {
                        // The first call gives the result.
                        let known = known(model.calls.get(..1).unwrap_or_default());
                        self.apply(model, &functions, args, dst, flat);
                        if !known {
                            self.or_another(model, args, dst);
                        }
                        hook = true;
                    }
                    None => targets.open = true,
                },
            }
        }
        if hook && !handled && targets.callees.is_empty() {
            return (true, !targets.open);
        }
        let state = external.and_then(|external| app_value(&external.name));
        let state = state.filter(|model| matches!(model.operation, Some(Operation::State)));
        if let Some(model) = state.filter(|_| !hook) {
            self.apply(model, &[], args, dst, flat);
            return (true, !targets.open && targets.callees.is_empty());
        }
        targets.open |= std::mem::take(&mut targets.unresolved);
        if handled {
            return (true, !targets.open && targets.callees.is_empty());
        }
        if !targets.callees.is_empty() {
            return (false, false);
        }
        let Some(model) = name.and_then(|name| modelled(platform, name)) else {
            return (false, false);
        };
        if !model.calls.is_empty() {
            return (false, false);
        }
        // A method found by its name alone is the platform's only on an object
        // the program is seen to create.
        let certain = match external {
            Some(external) => external.certain,
            None => false,
        };
        self.apply(model, &[], args, dst, flat);
        (true, certain && !targets.open)
    }

    /// `Promise.all`: a promise of what each element settles to, at its position.
    fn settle_all(&mut self, elements: Operand, dst: Slot) {
        self.push(StmtKind::Alloc { dst });
        // A variable's list can have got more elements.
        let written = |list: &Slot| !self.out.names.contains_key(list);
        let list = elements.slot().filter(written);
        let list = list.and_then(|list| self.lists.get(&list));
        let steps: Vec<Step> = match list.copied() {
            Some(count) => (0..count).map(|at| self.key(&at.to_string())).collect(),
            None => vec![Step::Property],
        };
        let object = self.load(elements, Step::Deref);
        for step in steps {
            let element = self.load(object, step);
            let settled = self.part(element, &PlaceProjection::AwaitResult);
            let place = vec![Step::Settled, Step::Deref, step];
            if step == Step::Property {
                self.put(Operand::Slot(dst), place, settled);
            } else {
                self.put_at(Operand::Slot(dst), place, settled);
            }
        }
    }

    /// What a hook gives when it runs another function than those that are known. A
    /// shared variable may turn out to hold one function only.
    fn or_another(&mut self, model: &Method, args: &[Operand], dst: Slot) {
        let Operand::Slot(other) = self.outside() else {
            return;
        };
        self.copy_maybe(dst, other);
        if let Some(call) = model.calls.first()
            && let Some(Operand::Slot(function)) = args.get(call.param + 1)
        {
            self.others.push((*function, other));
        }
    }

    /// `useState`: a list of the state's value and the function that sets it. The
    /// value starts as the argument, or as what a function given there returns.
    fn state(&mut self, callbacks: &[&str], args: &[Operand], dst: Slot) {
        let value = Step::Field(self.lowering.program.symbol(STATE));
        let state = Operand::Slot(self.array());
        let given = self.outside();
        self.put(state, vec![Step::Deref, value], given);
        let stmt = self.out.stmts.len() as u32 - 1;
        self.states.extend(self.site.map(|call| (call, stmt)));
        let first = args.get(1).copied().unwrap_or(NOTHING);
        if !self.is_function(first) {
            self.put(state, vec![Step::Deref, value], first);
        } else if callbacks.is_empty() {
            // It is not known what the function gives.
            let given = self.outside();
            self.put(state, vec![Step::Deref, value], given);
        }
        for callback in callbacks {
            let first = self.slot();
            let callee = vec![Callee::External((*callback).to_string())];
            self.call(Some(first), callee, Algorithm::Cha, vec![NOTHING]);
            self.put(state, vec![Step::Deref, value], Operand::Slot(first));
        }
        let held = self.held_state(state);
        self.push(StmtKind::Alloc { dst });
        for (at, part) in ["0", "1"].into_iter().zip([held, state]) {
            let at = self.key(at);
            self.put(Operand::Slot(dst), vec![Step::Deref, at], part);
        }
    }

    /// Whether a value is a function written in the body.
    fn is_function(&self, value: Operand) -> bool {
        value
            .slot()
            .is_some_and(|slot| self.closures.contains(&slot))
    }

    /// The value of a state.
    fn held_state(&mut self, state: Operand) -> Operand {
        let value = Step::Field(self.lowering.program.symbol(STATE));
        let object = self.load(state, Step::Deref);
        self.load(object, value)
    }

    /// Writes a state if the call is one of the function that sets it, and says
    /// whether it is.
    fn set_state(&mut self, targets: &mut Targets, place: &PlaceFact, args: &[Operand]) -> bool {
        let sets = |callee: &Callee| {
            let Callee::External(name) = callee else {
                return false;
            };
            let model = app_value(name).and_then(|model| model.operation.as_ref());
            matches!(model, Some(Operation::SetState))
        };
        if targets.callees.is_empty() || !targets.callees.iter().all(sets) {
            return false;
        }
        // Such a variable holds nothing else, whatever the call graph leaves open.
        if let Some(name) = called_as(place).filter(|_| place.projections.is_empty())
            && let Binding::Declared(owner) = self.file.binding(self.at, &name)
            && self.file.setters.contains_key(&(owner, name.as_str()))
        {
            (targets.open, targets.unresolved) = (false, false);
        }
        let value = Step::Field(self.lowering.program.symbol(STATE));
        let state = self.part_of(place, place.projections.len());
        let given = args.get(1).copied().unwrap_or(NOTHING);
        if !self.is_function(given) {
            self.put(state, vec![Step::Deref, value], given);
        } else if targets.callbacks.is_empty() {
            // It is not known what the function makes.
            targets.open = true;
            let made = self.outside();
            self.put(state, vec![Step::Deref, value], made);
        }
        for (update, _) in std::mem::take(&mut targets.callbacks) {
            let (before, after) = (self.held_state(state), self.slot());
            let callee = vec![Callee::External(update)];
            self.call(Some(after), callee, Algorithm::Cha, vec![NOTHING, before]);
            self.put(state, vec![Step::Deref, value], Operand::Slot(after));
        }
        true
    }

    /// Runs one platform method: its callbacks, stores and result.
    fn apply(
        &mut self,
        model: &Method,
        callbacks: &[&str],
        args: &[Operand],
        dst: Slot,
        flat: bool,
    ) {
        if matches!(model.operation, Some(Operation::State)) {
            self.state(callbacks, args, dst);
            return;
        }
        if model.allocate.is_some() {
            self.push(StmtKind::Alloc { dst });
        }
        let mut results = Vec::new();
        for call in &model.calls {
            let this = call.this.as_deref();
            let this = this.map_or(NOTHING, |this| self.token(this, args, &results, dst));
            let mut given = vec![this];
            for argument in &call.args {
                given.push(self.token(argument, args, &results, dst));
            }
            if let Some(first) = call.args_from {
                given.extend(args.iter().skip(first + 1).copied());
            }
            let result = self.slot();
            if matches!(model.operation, Some(Operation::Reduce)) {
                // The accumulator starts as the seed, or as an element without
                // one, and is then what the callback returned.
                let seed = if args.len() > 2 { given[1] } else { given[2] };
                let accumulator = self.slot();
                self.copy(accumulator, seed);
                self.copy(accumulator, Operand::Slot(result));
                given[1] = Operand::Slot(accumulator);
            }
            // Only the callback in this position runs with these arguments, but
            // the call graph does not say which one it is.
            for callback in callbacks {
                self.call(
                    Some(result),
                    vec![Callee::External((*callback).to_string())],
                    Algorithm::Cha,
                    given.clone(),
                );
            }
            results.push(Operand::Slot(result));
        }
        let element = vec![Step::Deref, Step::Property];
        if let Some(from) = model.elements_from {
            for value in args.iter().skip(from + 1) {
                self.put(args[0], element.clone(), *value);
            }
        }
        // Every value is read before one is stored: a list and its elements can go to
        // one place, and what is found below it there is not written by that.
        let mut stores = Vec::new();
        for store in &model.stores {
            let has = |value: &str| {
                let mut stores = model.stores.iter();
                stores.any(|other| {
                    other.base == store.base && other.field == store.field && other.value == value
                })
            };
            // A value, and what it settles to: together the value as it is awaited.
            if has(&format!("{}.$fulfilled", store.value)) {
                continue;
            }
            // `map` and `flatMap` share a model. Only the second gives the
            // elements of what its callback returned.
            if store.value.starts_with("$call") && store.value.ends_with(".$elements") && !flat {
                continue;
            }
            let plain = store.value.strip_suffix(".$fulfilled");
            let value = match plain.filter(|plain| has(plain)) {
                Some(plain) => {
                    let value = self.token(plain, args, &results, dst);
                    self.part(value, &PlaceProjection::AwaitResult)
                }
                None => self.token(&store.value, args, &results, dst),
            };
            let base = self.token(&store.base, args, &results, dst);
            stores.push((store, base, value));
        }
        for (store, base, value) in stores {
            match store.field.as_str() {
                "$elements" => self.put(base, element.clone(), value),
                "$keys" => self.put(base, vec![Step::Deref, Step::Names], value),
                "$fulfilled" => self.put(base, vec![Step::Settled], value),
                "$rejected" if store.value.starts_with("$param") => {
                    self.open_call(None, "a rejected promise", vec![NOTHING, value]);
                }
                "$rejected" => {}
                name => {
                    let field = self.key(name);
                    self.put(base, vec![Step::Deref, field], value);
                }
            }
        }
        for value in &model.returns {
            if value != "$result"
                && let Operand::Slot(value) = self.token(value, args, &results, dst)
            {
                self.copy_maybe(dst, value);
            }
        }
    }

    fn element(&mut self, base: Operand) -> Operand {
        self.part(
            base,
            &PlaceProjection::IndexUnknown {
                evidence: ITERATED.to_string(),
            },
        )
    }

    /// A value of the platform model: `$this`, `$param0`, `$call0`, `$result`,
    /// and what they hold.
    fn token(&mut self, token: &str, args: &[Operand], calls: &[Operand], dst: Slot) -> Operand {
        let mut parts = token.split('.');
        let numbered =
            |name: &str, prefix: &str| -> Option<usize> { name.strip_prefix(prefix)?.parse().ok() };
        let mut value = match parts.next().unwrap_or_default() {
            "$this" => args[0],
            "$result" => Operand::Slot(dst),
            "$open" => return self.outside(),
            name => {
                if let Some(at) = numbered(name, "$param") {
                    args.get(at + 1).copied().unwrap_or(NOTHING)
                } else if let Some(at) = numbered(name, "$call") {
                    calls.get(at).copied().unwrap_or(NOTHING)
                } else {
                    NOTHING
                }
            }
        };
        for part in parts {
            value = match part {
                "$elements" => self.element(value),
                "$fulfilled" => self.load(value, Step::Settled),
                "$keys" => {
                    let object = self.load(value, Step::Deref);
                    self.load(object, Step::Names)
                }
                "$rejected" => return self.outside(),
                name => self.property(value, name),
            };
        }
        value
    }
}

/// Whether the platform's method of a name does an operation.
fn is_operation(
    platform: &platform::Platform,
    name: &str,
    does: impl Fn(&Operation) -> bool,
) -> bool {
    let mut methods = platform.methods.iter();
    let method = methods.find(|method| method.names.iter().any(|known| known == name));
    method.is_some_and(|method| method.operation.as_ref().is_some_and(does))
}

/// Whether a callee is a method of an object a library gives, whose name was found by
/// following that object.
fn is_client_method(callee: &Callee) -> bool {
    matches!(callee, Callee::External(name) if platform::object_of_method(name).is_some())
}

/// Whether only the type written for an object says that the callee is its method.
fn is_typed_method(callee: &Callee) -> bool {
    let Callee::External(name) = callee else {
        return false;
    };
    platform::object_of_method(name).is_some_and(|row| !row.types.is_empty())
}

/// Whether a platform method's result can be, or hold, a part of an argument.
fn shares_arguments(name: &str) -> bool {
    platform::embedded().is_some_and(|platform| {
        let mut methods = platform.methods.iter();
        methods.any(|method| method.names.iter().any(|known| known == name))
    })
}

/// What a library's function that runs a callback gives back, by its name.
fn app_value(name: &str) -> Option<&'static Method> {
    static VALUES: OnceLock<HashMap<String, &'static Method>> = OnceLock::new();
    let values = VALUES.get_or_init(|| {
        let app = platform::embedded().and_then(|platform| platform.app.as_ref());
        let callbacks = app.into_iter().flat_map(|app| &app.callbacks);
        let named = |callback: &'static platform::Callback| {
            let value = callback.value.as_ref()?;
            let names = callback.names.iter();
            Some(names.map(move |name| (name.replacen("#default.", "#", 1), value)))
        };
        callbacks.filter_map(named).flatten().collect()
    });
    values.get(name).copied()
}

/// The platform model's method when its whole effect is translated.
fn modelled<'p>(platform: &'p platform::Platform, name: &str) -> Option<&'p Method> {
    let model = platform
        .methods
        .iter()
        .find(|method| method.names.iter().any(|known| known == name))?;
    let operation = matches!(
        model.operation,
        None | Some(Operation::Reduce | Operation::ArrayMutation)
    );
    // The model leaves out what a callback gets or an object holds as text.
    let calls = model.calls.iter().all(|call| {
        call.args
            .first()
            .is_none_or(|first| first != "$prim" && first != "$open")
    });
    let stores = model.stores.iter().all(|store| store.value != "$prim");
    (operation && calls && stores).then_some(model)
}
