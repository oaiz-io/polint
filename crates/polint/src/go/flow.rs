//! The Go semantic sidecar's flow programs: one `flow_body` row per function
//! body of the program, lowered into the language-neutral flow program the taint
//! solver reads. Rows are lowered as they are decoded, so a large program never
//! holds its rows and its flow program at once.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::analysis_neutral::taint::index::ProgramIndex;
use crate::analysis_neutral::taint::ir::{
    Algorithm, CallMode, CallShape, Callee, ErrorResult, FlowFunction, FlowProgram, GIVEN, Operand,
    Pos, RETURNED, Slot, Step, Stmt, StmtKind, Unsure,
};

/// A program's flow bodies, with the digest of the rows they were lowered from.
pub(crate) struct GoFlowProgram {
    program: FlowProgram,
    digest: String,
    index: OnceLock<ProgramIndex>,
}

impl GoFlowProgram {
    pub(crate) fn program(&self) -> &FlowProgram {
        &self.program
    }

    /// The digest of the `flow_body` rows, in the order the sidecar wrote them.
    pub(crate) fn digest(&self) -> &str {
        &self.digest
    }

    /// The solver's indexes over the program, built on first use and shared by
    /// every query of the run.
    pub(crate) fn index(&self) -> &ProgramIndex {
        self.index.get_or_init(|| ProgramIndex::new(&self.program))
    }
}

impl PartialEq for GoFlowProgram {
    fn eq(&self, other: &Self) -> bool {
        self.digest == other.digest
    }
}

impl Eq for GoFlowProgram {}

impl std::fmt::Debug for GoFlowProgram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GoFlowProgram")
            .field("bodies", &self.program.functions.len())
            .field("digest", &self.digest)
            .finish()
    }
}

/// Lowers `flow_body` rows as the sidecar output is decoded.
#[derive(Default)]
pub(crate) struct GoFlowProgramBuilder {
    program: FlowProgram,
    /// The functions the library can call, because it is given them.
    given: BTreeSet<String>,
    hasher: Option<Sha256>,
}

impl GoFlowProgramBuilder {
    /// Adds one decoded `flow_body` row, whose NDJSON text is `line`. A row
    /// without a body, or one whose statements or slots do not hold together,
    /// adds no body but still counts toward the digest.
    pub(crate) fn add(&mut self, row: &GoFlowRowFrame, line: &str) {
        self.hasher
            .get_or_insert_with(Sha256::new)
            .update(line.as_bytes());
        for stmt in row.flow.iter().flat_map(|flow| &flow.stmts) {
            if matches!(stmt.alg.as_str(), "assumed" | "guess") {
                self.given.extend(stmt.callees.iter().cloned());
            }
        }
        lower_flow_body(&mut self.program, row);
    }

    /// The program, or none when no `flow_body` row was decoded.
    pub(crate) fn finish(self) -> Option<GoFlowProgram> {
        let hasher = self.hasher?;
        let mut program = self.program;
        program.link();
        program.declared = declared_names(&program);
        // A function the library can call returns to the library too, whoever else
        // calls it. A body that stands for the library's calls is in no package.
        for name in &self.given {
            if let Some(id) = program.by_name.get(name) {
                let function = &mut program.functions[*id as usize];
                function.unsure.exposed = !function.unit.is_empty();
            }
        }
        let digest = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Some(GoFlowProgram {
            program,
            digest,
            index: OnceLock::new(),
        })
    }
}

/// The names of the program that have type arguments, each with the name without them,
/// and those of function literals of the library, which are declared with none.
fn declared_names(program: &FlowProgram) -> BTreeMap<String, String> {
    let mut declared = BTreeMap::new();
    let mut add = |name: &str| {
        let numbered = |rest: &str| rest.starts_with(|first: char| first.is_ascii_digit());
        if name
            .rsplit_once('$')
            .is_some_and(|(_, rest)| numbered(rest))
        {
            declared.insert(name.to_string(), String::new());
        } else if name.contains('[') {
            declared.insert(name.to_string(), without_type_args(name));
        }
    };
    for function in &program.functions {
        add(&function.name);
        for stmt in &function.stmts {
            if let StmtKind::Call {
                callees, interface, ..
            } = &stmt.kind
            {
                for callee in callees {
                    if let Callee::External(name) = callee {
                        add(name);
                    }
                }
                interface.iter().for_each(|name| add(name));
            }
        }
    }
    declared
}

/// `(*pkg.T[a.B[int]]).M` → `(*pkg.T).M`.
fn without_type_args(name: &str) -> String {
    let mut depth = 0;
    let outside = |letter: &char| {
        depth += i32::from(*letter == '[');
        let outside = depth == 0;
        depth -= i32::from(*letter == ']');
        outside
    };
    name.chars().filter(outside).collect()
}

fn null_as_empty<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

/// A `flow_body` row.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct GoFlowRowFrame {
    #[serde(default)]
    pub(crate) schema: String,
    #[serde(default)]
    pub(crate) kind: String,
    #[serde(default)]
    function: String,
    #[serde(default)]
    package_path: String,
    #[serde(default)]
    file: String,
    #[serde(default)]
    flow: Option<GoFlowBodyFrame>,
}

/// A function body's flow program, as the sidecar writes it (field names are
/// documented with the sidecar's `flowBody`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
struct GoFlowBodyFrame {
    #[serde(default, deserialize_with = "null_as_empty")]
    params: Vec<u32>,
    #[serde(default, deserialize_with = "null_as_empty")]
    free: Vec<u32>,
    #[serde(default)]
    results: u16,
    #[serde(default)]
    slots: u32,
    #[serde(default, deserialize_with = "null_as_empty")]
    names: Vec<GoFlowNameFrame>,
    #[serde(default, deserialize_with = "null_as_empty")]
    ptypes: Vec<String>,
    #[serde(default, deserialize_with = "null_as_empty")]
    globals: Vec<GoFlowNameFrame>,
    #[serde(default, deserialize_with = "null_as_empty")]
    consts: Vec<String>,
    #[serde(default)]
    classes: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    plain: Vec<u32>,
    #[serde(default, deserialize_with = "null_as_empty")]
    bare: Vec<u32>,
    #[serde(default, deserialize_with = "null_as_empty")]
    made: Vec<String>,
    #[serde(default, deserialize_with = "null_as_empty")]
    has: Vec<GoFlowFieldsFrame>,
    #[serde(default, deserialize_with = "null_as_empty")]
    stmts: Vec<GoFlowStmtFrame>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
struct GoFlowNameFrame {
    #[serde(default)]
    s: u32,
    #[serde(default)]
    n: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
struct GoFlowFieldsFrame {
    #[serde(default)]
    s: u32,
    #[serde(default, deserialize_with = "null_as_empty")]
    n: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
struct GoFlowStmtFrame {
    #[serde(default)]
    o: String,
    #[serde(default)]
    d: u32,
    #[serde(default)]
    a: i64,
    #[serde(default)]
    b: i64,
    #[serde(default)]
    s: String,
    #[serde(default)]
    p: String,
    #[serde(default)]
    f: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    args: Vec<i64>,
    #[serde(default, deserialize_with = "null_as_empty")]
    callees: Vec<String>,
    #[serde(default)]
    iface: String,
    #[serde(default)]
    alg: String,
    #[serde(default)]
    builtin: String,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    fv: u32,
    #[serde(default)]
    l: u32,
    #[serde(default)]
    c: u32,
    #[serde(default)]
    sb: u32,
    #[serde(default)]
    eb: u32,
    #[serde(default)]
    x: bool,
    #[serde(default)]
    u: bool,
    #[serde(default, deserialize_with = "null_as_empty")]
    va: Vec<i64>,
    #[serde(default)]
    sp: u16,
    #[serde(default)]
    er: u16,
    #[serde(default)]
    nm: bool,
    #[serde(default)]
    im: bool,
    #[serde(default, rename = "in")]
    installs: bool,
}

/// Adds one `flow_body` row's body to `program`. A row without a body, or one
/// whose statements do not parse or whose slots fall outside the body, adds
/// nothing.
fn lower_flow_body(program: &mut FlowProgram, row: &GoFlowRowFrame) {
    let Some(body) = row.flow.as_ref() else {
        return;
    };
    if row.function.is_empty() {
        return;
    }
    let Some(stmts) = body
        .stmts
        .iter()
        .map(|stmt| lower_stmt(program, stmt))
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    let packed = body.stmts.iter().enumerate();
    let Some(packed) = packed
        .filter(|(_, row)| !row.va.is_empty())
        .map(|(at, row)| {
            let written = row.va.iter().map(|arg| operand(*arg));
            Some((at as u32, written.collect::<Option<Vec<_>>>()?))
        })
        .collect::<Option<BTreeMap<_, _>>>()
    else {
        return;
    };
    let has = body.has.iter().map(|object| {
        let fields = object.n.iter().map(|name| program.symbol(name));
        (object.s, fields.collect())
    });
    let has = has.collect();
    // Parameters and captured variables are named after the value they hold.
    let addresses = body
        .names
        .iter()
        .map(|name| name.s)
        .filter(|slot| !body.params.contains(slot) && !body.free.contains(slot))
        .collect();
    let function = FlowFunction {
        name: row.function.clone(),
        receiver: has_receiver(&row.function),
        addresses,
        unit: row.package_path.clone(),
        file: row.file.clone(),
        params: body.params.clone(),
        param_types: body.ptypes.clone(),
        free: body.free.clone(),
        results: body.results,
        slots: body.slots,
        names: body
            .names
            .iter()
            .map(|name| (name.s, name.n.clone()))
            .collect(),
        globals: body
            .globals
            .iter()
            .map(|global| (global.s, global.n.clone()))
            .collect(),
        consts: body.consts.clone(),
        classes: body.classes.as_bytes().to_vec(),
        unsure: Unsure {
            may: uncertain_moves(&body.stmts),
            text: plain_values(&body.classes, &body.plain),
            bare: body.bare.iter().copied().collect(),
            calls: call_shapes(&body.stmts, &stmts),
            ..Unsure::default()
        },
        stmts,
        packed,
        has,
        ..FlowFunction::default()
    };
    if valid(&function, body) {
        program.made.extend(body.made.iter().cloned());
        program.add(function);
    }
}

/// The moves that may not have the value they name: the stores and loads of memory
/// that another store can come between, and what the frontend says so of.
fn uncertain_moves(rows: &[GoFlowStmtFrame]) -> BTreeSet<u32> {
    let uncertain = |row: &GoFlowStmtFrame| match row.o.as_str() {
        "store" => !row.x,
        "load" => matches!(row.s.as_str(), "*" | "[]") && !row.x,
        _ => row.u,
    };
    let rows = rows.iter().enumerate();
    rows.filter(|(_, row)| uncertain(row))
        .map(|(at, _)| at as u32)
        .collect()
}

/// The slots of text, number and boolean type, and the others that refer to nothing.
fn plain_values(classes: &str, others: &[u32]) -> BTreeSet<Slot> {
    let classes = classes.bytes().enumerate();
    classes
        .filter(|(_, class)| matches!(class, b's' | b'n' | b'b'))
        .map(|(slot, _)| slot as Slot)
        .chain(others.iter().copied())
        .collect()
}

/// What is particular about a body's calls.
fn call_shapes(rows: &[GoFlowStmtFrame], stmts: &[Stmt]) -> BTreeMap<u32, CallShape> {
    let mut shapes = BTreeMap::new();
    let mut library_call = None;
    for (at, (row, stmt)) in rows.iter().zip(stmts).enumerate() {
        let StmtKind::Call {
            callees, interface, ..
        } = &stmt.kind
        else {
            continue;
        };
        let named = callees.iter().any(|callee| match callee {
            Callee::External(name) => has_receiver(name),
            Callee::Body(_) => false,
        });
        let shape = CallShape {
            receiver: named || interface.as_deref().is_some_and(has_receiver),
            spread: row.sp.checked_sub(1),
            error: match row.er {
                0 => None,
                1 => Some(ErrorResult::Only),
                at => Some(ErrorResult::At(at - 2)),
            },
            translated: row.nm,
            implied: row.im,
            installs: row.installs,
            given_to: library_call.filter(|_| row.builtin == GIVEN || row.builtin == RETURNED),
            ..CallShape::default()
        };
        if shape != CallShape::default() {
            shapes.insert(at as u32, shape);
        }
        // What a library function is given follows its call.
        if row.builtin.is_empty() && row.alg != "assumed" {
            library_call = Some(at as u32);
        }
    }
    shapes
}

/// Whether a function of this name takes its receiver as parameter 0: a method's
/// name is `(T).M` or `(*T).M`. A function literal in a method, and one the
/// compiler makes for a method used as a value, have a `$` in their names, and all
/// their parameters are written ones.
fn has_receiver(name: &str) -> bool {
    let method = name
        .strip_prefix('(')
        .and_then(|name| name.rsplit_once(")."));
    method.is_some_and(|(_, method)| !method.contains('$'))
}

/// Every slot a body names is below its slot count, and its classes, when
/// present, cover every slot.
fn valid(function: &FlowFunction, body: &GoFlowBodyFrame) -> bool {
    let in_range = |slot: Slot| slot < function.slots;
    let operand = |operand: &Operand| match operand {
        Operand::Slot(slot) => in_range(*slot),
        Operand::Const(index) => (*index as usize) < function.consts.len(),
    };
    (function.classes.is_empty() || function.classes.len() == function.slots as usize)
        && function.params.iter().all(|slot| in_range(*slot))
        && function.free.iter().all(|slot| in_range(*slot))
        && function.has.keys().all(|slot| in_range(*slot))
        && body.names.iter().all(|name| in_range(name.s))
        && body.globals.iter().all(|global| in_range(global.s))
        && function.packed.values().flatten().all(operand)
        && function.stmts.iter().all(|stmt| match &stmt.kind {
            StmtKind::Copy { dst, src } => in_range(*dst) && operand(src),
            StmtKind::Load { dst, base, .. } | StmtKind::Alias { dst, base, .. } => {
                in_range(*dst) && operand(base)
            }
            StmtKind::Store { target, value, .. } => operand(target) && operand(value),
            StmtKind::Alloc { dst } => in_range(*dst),
            StmtKind::Closure { dst, bindings, .. } => {
                in_range(*dst) && bindings.iter().all(operand)
            }
            StmtKind::Call {
                dst, closure, args, ..
            } => {
                dst.is_none_or(in_range) && closure.is_none_or(in_range) && args.iter().all(operand)
            }
            StmtKind::Return { values } => values.iter().all(operand),
        })
}

/// An operand: a slot, or `-1 - k` for constant `k`.
fn operand(raw: i64) -> Option<Operand> {
    if raw >= 0 {
        u32::try_from(raw).ok().map(Operand::Slot)
    } else {
        u32::try_from(-1 - raw).ok().map(Operand::Const)
    }
}

/// A destination or closure value, encoded as slot + 1 with 0 for none.
fn slot_ref(raw: u32) -> Option<Slot> {
    raw.checked_sub(1)
}

fn step(program: &mut FlowProgram, text: &str) -> Option<Step> {
    match text {
        "*" => Some(Step::Deref),
        "[]" => Some(Step::Elem),
        _ => {
            if let Some(name) = text.strip_prefix("f:") {
                Some(Step::Field(program.symbol(name)))
            } else if let Some(index) = text.strip_prefix("r:") {
                index.parse().ok().map(Step::Result)
            } else {
                None
            }
        }
    }
}

/// A dotted path (`*.f:Name`, `*.[]`, `[]`).
fn path(program: &mut FlowProgram, text: &str) -> Option<Vec<Step>> {
    text.split('.')
        .filter(|part| !part.is_empty())
        .map(|part| step(program, part))
        .collect()
}

fn lower_stmt(program: &mut FlowProgram, raw: &GoFlowStmtFrame) -> Option<Stmt> {
    let pos = Pos {
        line: raw.l,
        col: raw.c,
        start_byte: raw.sb,
        end_byte: raw.eb,
    };
    let kind = match raw.o.as_str() {
        "copy" => StmtKind::Copy {
            dst: slot_ref(raw.d)?,
            src: operand(raw.a)?,
        },
        "load" => StmtKind::Load {
            dst: slot_ref(raw.d)?,
            base: operand(raw.a)?,
            step: step(program, &raw.s)?,
        },
        "addr" => StmtKind::Alias {
            dst: slot_ref(raw.d)?,
            dst_path: vec![Step::Deref],
            base: operand(raw.a)?,
            path: path(program, &raw.s)?,
        },
        "alias" => StmtKind::Alias {
            dst: slot_ref(raw.d)?,
            dst_path: path(program, &raw.p)?,
            base: operand(raw.a)?,
            path: path(program, &raw.s)?,
        },
        "store" => StmtKind::Store {
            target: operand(raw.a)?,
            path: if raw.s.is_empty() {
                vec![Step::Deref]
            } else {
                path(program, &raw.s)?
            },
            value: operand(raw.b)?,
        },
        "alloc" => StmtKind::Alloc {
            dst: slot_ref(raw.d)?,
        },
        "closure" => StmtKind::Closure {
            dst: slot_ref(raw.d)?,
            function: (!raw.f.is_empty()).then(|| Callee::External(raw.f.clone())),
            bindings: raw
                .args
                .iter()
                .map(|arg| operand(*arg))
                .collect::<Option<_>>()?,
        },
        "call" => StmtKind::Call {
            dst: slot_ref(raw.d),
            callees: raw
                .callees
                .iter()
                .map(|callee| Callee::External(callee.clone()))
                .collect(),
            algorithm: match raw.alg.as_str() {
                "static" => Algorithm::Static,
                "vta" => Algorithm::Vta,
                "cha" => Algorithm::Cha,
                "assumed" => Algorithm::Assumed,
                "guess" | "by_name" => Algorithm::Guess,
                _ => Algorithm::Unknown,
            },
            builtin: (!raw.builtin.is_empty()).then(|| raw.builtin.clone()),
            closure: slot_ref(raw.fv),
            args: raw
                .args
                .iter()
                .map(|arg| operand(*arg))
                .collect::<Option<_>>()?,
            mode: match raw.mode.as_str() {
                "go" => CallMode::Go,
                "defer" => CallMode::Defer,
                _ => CallMode::Call,
            },
            interface: (!raw.iface.is_empty()).then(|| raw.iface.clone()),
        },
        "ret" => StmtKind::Return {
            values: raw
                .args
                .iter()
                .map(|arg| operand(*arg))
                .collect::<Option<_>>()?,
        },
        _ => return None,
    };
    Some(Stmt { kind, pos })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(line: &str) -> GoFlowRowFrame {
        serde_json::from_str(line).expect("flow row parses")
    }

    const SINK_ROW: &str = r#"{"schema":"polint-go-semantic-4","kind":"flow_body","function":"example.test/app.entry","package_path":"example.test/app","file":"app.go","flow":{"params":[0],"slots":3,"names":[{"s":0,"n":"token"}],"ptypes":["string"],"classes":"..b","stmts":[{"o":"call","d":2,"args":[0],"callees":["example.test/app.sink"],"alg":"static","l":4,"c":2},{"o":"ret","l":5,"c":1}]}}"#;

    #[test]
    fn a_flow_row_lowers_into_a_body_with_its_calls() {
        let mut builder = GoFlowProgramBuilder::default();
        builder.add(&row(SINK_ROW), SINK_ROW);
        let program = builder.finish().expect("a program");
        let body = &program.program().functions[0];
        assert_eq!(body.name, "example.test/app.entry");
        assert_eq!(body.unit, "example.test/app");
        assert_eq!(body.params, vec![0]);
        assert_eq!(body.classes, b"..b".to_vec());
        let StmtKind::Call { dst, args, .. } = &body.stmts[0].kind else {
            panic!("the first statement is a call");
        };
        assert_eq!(*dst, Some(1));
        assert_eq!(args, &vec![Operand::Slot(0)]);
        assert_eq!(body.stmts[0].pos.line, 4);
        assert_eq!(program.digest().len(), 64);
    }

    #[test]
    fn a_body_whose_slots_fall_outside_it_is_dropped() {
        let broken = SINK_ROW.replace(r#""slots":3"#, r#""slots":1"#);
        let mut builder = GoFlowProgramBuilder::default();
        builder.add(&row(&broken), &broken);
        let program = builder.finish().expect("the row still counts");
        assert!(program.program().functions.is_empty());
    }

    #[test]
    fn a_name_is_declared_without_its_type_arguments() {
        for (name, declared) in [
            ("app.Identity[string]", "app.Identity"),
            ("(*app.Box[a/b.T[int]]).Get", "(*app.Box).Get"),
            ("app.F[int]$1", "app.F$1"),
        ] {
            assert_eq!(without_type_args(name), declared);
        }
    }

    #[test]
    fn no_flow_rows_is_no_program() {
        assert!(GoFlowProgramBuilder::default().finish().is_none());
    }

    #[test]
    fn the_digest_follows_the_rows() {
        let digest = |line: &str| {
            let mut builder = GoFlowProgramBuilder::default();
            builder.add(&row(line), line);
            builder.finish().expect("a program").digest().to_string()
        };
        let moved = SINK_ROW.replace(r#""l":4"#, r#""l":6"#);
        assert_ne!(digest(SINK_ROW), digest(&moved));
        assert_eq!(digest(SINK_ROW), digest(SINK_ROW));
    }
}
