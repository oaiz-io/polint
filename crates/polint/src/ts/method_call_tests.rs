//! Method calls on receivers outside code holds.
//!
//! A class or constructor function the package lets outside code reach is
//! constructed there too. `this` of its methods and the values outside code
//! passes in may be such an instance, so the methods it has or inherits are
//! the call's candidates: conservative edges at a site that stays open, never
//! an exact claim. The same holds for an object the package exports: outside
//! code calls its methods on it, so `this` in them reads the object's
//! fields. Each program runs in Node as its comment says.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::analysis_kernel::{AnalysisKernel, KernelInput, KernelOutput};
use crate::analysis_neutral::calls::facts::{CallTargetStatus, ClaimTier};
use crate::analysis_plan::AnalysisPlan;
use crate::cache::Cache;
use crate::config::load_config;

const BASE: &[&str] = &["syntax", "call_graph", "symbols", "references"];
const REFINED: &[&str] = &[
    "syntax",
    "calls",
    "control_flow",
    "dataflow",
    "call_graph",
    "symbols",
    "references",
];

fn run(root: &Path, capabilities: &[&str]) -> KernelOutput {
    let mut loaded = load_config(root).expect("default config loads");
    loaded.respect_gitignore = false;
    let plan = AnalysisPlan::from_capability_names_for_test(capabilities);
    AnalysisKernel::run(KernelInput {
        loaded: &loaded,
        cache: &Cache::new("", false),
        config_digest: "config",
        rule_digest: "rules",
        plan: &plan,
        parallel: false,
    })
    .expect("kernel should run")
}

/// What the call graph serves at one call site: the functions it claims in
/// each tier, by name, and whether the site is open.
#[derive(Debug, Default, PartialEq, Eq)]
struct Served {
    exact: BTreeSet<String>,
    conservative: BTreeSet<String>,
    open: bool,
}

fn served(source: &str, site: &str) -> Served {
    let base = served_with(source, site, BASE);
    let refined = served_with(source, site, REFINED);
    assert_eq!(base, refined, "both plans serve one answer at `{site}`");
    refined
}

/// [`Served`] at the last call site whose text is `site` in `main.js`.
fn served_with(source: &str, site: &str, capabilities: &[&str]) -> Served {
    served_in(&[("main.js", source)], site, capabilities)
}

/// [`Served`] at the last call site whose text is `site` in the first of
/// `files`, analysed with the others beside it.
fn served_in(files: &[(&str, &str)], site: &str, capabilities: &[&str]) -> Served {
    served_with_apart(files, site, capabilities).0
}

/// [`Served`] at the site as [`served_in`] finds it, with the functions its
/// heuristic edges name, apart from the claimed tiers.
fn served_with_apart(
    files: &[(&str, &str)],
    site: &str,
    capabilities: &[&str],
) -> (Served, BTreeSet<String>) {
    let temp = tempfile::tempdir().expect("temp dir");
    for (path, text) in files {
        std::fs::write(temp.path().join(path), text).expect("write source");
    }
    let (main, source) = files[0];
    let start = u32::try_from(source.rfind(site).expect("the site is in the source"))
        .expect("small source");
    let end = start + u32::try_from(site.len()).expect("small site");
    let output = run(temp.path(), capabilities);
    let db = &output.db;
    let file = db
        .files()
        .iter()
        .find(|file| file.relative_path == main)
        .expect("the file is analysed")
        .id;
    let sites = db
        .call_sites()
        .iter()
        .filter(|call| {
            call.span.file == file && call.span.start_byte == start && call.span.end_byte == end
        })
        .map(|call| call.id)
        .collect::<BTreeSet<_>>();
    assert!(!sites.is_empty(), "no call site spans `{site}`");
    // A named function expression is read by the name it declares.
    let names = db
        .functions()
        .iter()
        .map(|function| {
            let text = files
                .iter()
                .find(|(path, _)| {
                    db.files()
                        .iter()
                        .any(|file| file.id == function.file && file.relative_path == *path)
                })
                .map_or("", |(_, text)| *text);
            let text = &text[function.span.start_byte as usize..];
            let declared = text
                .strip_prefix("function ")
                .map(|rest| rest.split(['(', ' ']).next().unwrap_or_default())
                .filter(|name| !name.is_empty());
            let name = match declared {
                Some(name) if function.name.starts_with("<polint:anonymous") => name.to_string(),
                _ => function.name.to_string(),
            };
            (function.id, name)
        })
        .collect::<BTreeMap<_, _>>();
    let mut answer = Served::default();
    let mut apart = BTreeSet::new();
    let index = db.call_graph_index();
    for id in 0..u32::try_from(index.edges.len()).expect("few edges") {
        let edge = index.edge(db, id);
        if edge.span.file != file || edge.span.start_byte != start || edge.span.end_byte != end {
            continue;
        }
        let Some(function) = edge.function else {
            continue;
        };
        let name = names[&function].clone();
        match edge.precision.tier() {
            ClaimTier::Exact => answer.exact.insert(name),
            ClaimTier::Conservative => answer.conservative.insert(name),
            ClaimTier::Apart => apart.insert(name),
            ClaimTier::NoClaim => false,
        };
    }
    answer.open = db
        .refined_call_edges()
        .iter()
        .any(|edge| sites.contains(&edge.site) && edge.status != CallTargetStatus::Resolved)
        || db
            .unresolved_calls()
            .iter()
            .any(|row| sites.contains(&row.site));
    (answer, apart)
}

fn candidates(names: &[&str]) -> Served {
    Served {
        exact: BTreeSet::new(),
        conservative: names.iter().map(|name| name.to_string()).collect(),
        open: true,
    }
}

const EXPORTED_CLASS: &str = r#"
class Parser {
  constructor(text) {
    this.text = text;
    this.format = function format(token) { return token.trim(); };
  }
  parse() {
    const first = this.peek();
    return this.format(first);
  }
  peek() {
    return this.text.split(",")[0];
  }
}
class Lexer {
  peek() {
    return "";
  }
}
function describe(parser) {
  return parser.parse();
}
module.exports = { Parser, Lexer, describe };
"#;

// Node: `describe(Reflect.construct(Parser, [" a ,b"]))` returns "a".
#[test]
fn this_in_a_method_of_an_exported_class_is_an_instance_of_it() {
    assert_eq!(
        served(EXPORTED_CLASS, "this.peek()"),
        candidates(&["Parser.peek"])
    );
}

#[test]
fn a_function_the_constructor_stores_on_this_is_a_candidate_of_its_methods() {
    assert_eq!(
        served(EXPORTED_CLASS, "this.format(first)"),
        candidates(&["format"])
    );
}

#[test]
fn a_parameter_may_be_an_instance_of_an_exported_class() {
    assert_eq!(
        served(EXPORTED_CLASS, "parser.parse()"),
        candidates(&["Parser.parse"])
    );
}

// Node: `run(Reflect.construct(Derived, ["b"]))` returns "hi <b>", and
// `run(Reflect.construct(Base, ["a"]))` returns "hi a".
const INHERITED: &str = r#"
function Base(name) {
  this.name = name;
}
Base.prototype.greet = function greet() {
  return "hi " + this.label();
};
Base.prototype.label = function label() {
  return this.name;
};
class Derived extends Base {
  constructor(name) {
    super(name);
  }
  label() {
    return "<" + super.label() + ">";
  }
}
function run(item) {
  return item.greet();
}
module.exports = { Base, Derived, run };
"#;

#[test]
fn this_in_a_prototype_method_is_an_instance_of_every_class_that_inherits_it() {
    assert_eq!(
        served(INHERITED, "this.label()"),
        candidates(&["Derived.label", "label"])
    );
}

// `super.label()` reads the parent's prototype, not an outside receiver: it
// is not answered with the methods of every outside instance.
#[test]
fn super_reads_the_parent_prototype_and_not_every_instance() {
    let answer = served(INHERITED, "super.label()");
    assert!(answer.exact.is_empty());
    assert!(!answer.conservative.contains("Derived.label"));
}

#[test]
fn an_inherited_prototype_method_is_a_candidate_on_a_parameter() {
    assert_eq!(served(INHERITED, "item.greet()"), candidates(&["greet"]));
}

// Node: prints 2. Nothing outside the file reaches `Counter`, so its
// instances are the ones the file makes.
const CLOSED: &str = r#"
class Counter {
  constructor() {
    this.count = 0;
  }
  bump() {
    this.count += 1;
    return this.step();
  }
  step() {
    return this.count;
  }
}
const counter = new Counter();
counter.bump();
console.log(counter.bump());
"#;

#[test]
fn a_class_outside_code_cannot_reach_keeps_its_exact_answers() {
    let answer = served(CLOSED, "counter.bump()");
    assert_eq!(answer.exact, BTreeSet::from(["Counter.bump".to_string()]));
    assert!(answer.conservative.is_empty());
    let answer = served(CLOSED, "this.step()");
    assert_eq!(answer.exact, BTreeSet::from(["Counter.step".to_string()]));
    assert!(answer.conservative.is_empty());
}

const ALIASED_THIS_AND_CHAIN: &str = r#"
class Builder {
  constructor() {
    this.value = "";
  }
  setValue(v) {
    this.value = v;
    return this;
  }
  build() {
    const self = this;
    return self.format();
  }
  format() {
    return this.value;
  }
  run() {
    return this.setValue("ok").build();
  }
}
module.exports = { Builder };
"#;

#[test]
fn aliased_this_and_method_chaining_keep_conservative_open_candidates() {
    assert_eq!(
        served(ALIASED_THIS_AND_CHAIN, "self.format()"),
        candidates(&["Builder.format"])
    );
    assert_eq!(
        served(ALIASED_THIS_AND_CHAIN, r#"this.setValue("ok").build()"#),
        candidates(&["Builder.build"])
    );
}

const PRIVATE_BASE_EXPORTED_SUBCLASS: &str = r#"
class Base {
  greet() {
    return this.label();
  }
  label() {
    return "base";
  }
}
class Derived extends Base {
  label() {
    return "derived";
  }
}
module.exports = { Derived };
"#;

#[test]
fn exported_subclass_of_private_base_feeds_this_in_inherited_method() {
    // Outside code can reach `Base` through `Object.getPrototypeOf(Derived)`
    // and construct either class, so both `Base.label` and `Derived.label`
    // are conservative candidates.
    assert_eq!(
        served(PRIVATE_BASE_EXPORTED_SUBCLASS, "this.label()"),
        candidates(&["Base.label", "Derived.label"])
    );
}

const STATIC_AND_CLOSED_HELPER: &str = r#"
class Exported {
  static create() {
    return new Exported();
  }
  peek() {
    return "exported";
  }
  run(other) {
    this.create();
    return other.create();
  }
}
class Internal {
  peek() {
    return "internal";
  }
}
function closedHelper(item) {
  return item.peek();
}
closedHelper(new Internal());
module.exports = { Exported };
"#;

#[test]
fn static_methods_are_not_instance_candidates_and_closed_helpers_stay_exact() {
    let on_this = served(STATIC_AND_CLOSED_HELPER, "this.create()");
    assert!(on_this.exact.is_empty());
    assert!(!on_this.conservative.contains("Exported.create"));
    assert!(on_this.open);

    let on_param = served(STATIC_AND_CLOSED_HELPER, "other.create()");
    assert!(on_param.exact.is_empty());
    assert!(!on_param.conservative.contains("Exported.create"));
    assert!(on_param.open);

    let closed = served(STATIC_AND_CLOSED_HELPER, "item.peek()");
    assert_eq!(closed.exact, BTreeSet::from(["Internal.peek".to_string()]));
    assert!(closed.conservative.is_empty());
}

const PROTOTYPE_CYCLE: &str = r#"
function A() {}
function B() {}
A.prototype.ping = function ping() {
  return this.pong();
};
B.prototype.pong = function pong() {
  return this.ping();
};
A.prototype.__proto__ = B.prototype;
B.prototype.__proto__ = A.prototype;
module.exports = { A, B };
"#;

#[test]
fn cyclic_prototypes_on_exported_constructors_terminate_and_stay_open() {
    let ping = served(PROTOTYPE_CYCLE, "this.pong()");
    assert!(ping.exact.is_empty());
    assert!(ping.open);

    let pong = served(PROTOTYPE_CYCLE, "this.ping()");
    assert!(pong.exact.is_empty());
    assert!(pong.open);
}

const EXPORTS_OBJECT: &str = r#"
exports.set = function set(key, value) {
  return [key, value];
};
exports.enable = function enable(key) {
  return this.set(key, true);
};
exports.set("ready", false);
"#;

// Node: `Reflect.apply(require("./main").enable, require("./main"), ["k"])`
// returns ["k", true].
#[test]
fn this_in_a_function_on_the_exports_object_reads_the_objects_fields() {
    assert_eq!(
        served(EXPORTS_OBJECT, "this.set(key, true)"),
        candidates(&["set"])
    );
}

/// Outside code holds the exports object to call its methods on it. That
/// does not make the object one outside code writes: a call the package
/// makes through it keeps its exact answer.
#[test]
fn an_exported_object_used_as_a_receiver_keeps_its_exact_answers() {
    let answer = served(EXPORTS_OBJECT, r#"exports.set("ready", false)"#);
    assert_eq!(answer.exact, BTreeSet::from(["set".to_string()]));
    assert!(answer.conservative.is_empty());
}

const EXPORTED_LITERAL: &str = r#"
const values = new Map();
module.exports = {
  read: function read(key) {
    return values.get(key);
  },
  has: function has(key) {
    return this.read(key) !== undefined;
  },
};
"#;

// Node: `Reflect.apply(require("./main").has, require("./main"), ["k"])`
// returns false.
#[test]
fn this_in_a_method_of_an_exported_object_literal_reads_its_siblings() {
    assert_eq!(
        served(EXPORTED_LITERAL, "this.read(key)"),
        candidates(&["read"])
    );
}

const UNNAMED_MEMBERS: &str = r#"
class Bag {
  constructor(items) {
    this.items = items;
  }
  list() {
    return this.items.slice();
  }
  count() {
    return this.items.length;
  }
  [Symbol.iterator]() {
    return this.list()[Symbol.iterator]();
  }
  get empty() {
    return this.count() === 0;
  }
}
module.exports = { Bag };
"#;

// Node: `[...Reflect.construct(Bag, [[1, 2]])]` is [1, 2], and
// `Reflect.construct(Bag, [[]]).empty` is true.
#[test]
fn this_in_an_accessor_or_a_computed_method_is_an_instance_of_the_class() {
    assert_eq!(
        served(UNNAMED_MEMBERS, "this.list()"),
        candidates(&["Bag.list"])
    );
    assert_eq!(
        served(UNNAMED_MEMBERS, "this.count()"),
        candidates(&["Bag.count"])
    );
}

const ASSIGNED_FROM_UNKNOWN_SHAPE: &str = r#"
const proto = require("./proto");
function make() {
  const app = {};
  Object.assign(app, proto);
  return app;
}
make().handle();
module.exports = make;
"#;

// Node: `require("./main")().handle()` returns 1.
#[test]
fn a_field_object_assign_copies_from_another_module_is_a_candidate() {
    let files = [
        ("main.js", ASSIGNED_FROM_UNKNOWN_SHAPE),
        (
            "proto.js",
            "exports.handle = function handle() { return 1; };\n",
        ),
    ];
    for capabilities in [BASE, REFINED] {
        assert_eq!(
            served_in(&files, "make().handle()", capabilities),
            candidates(&["handle"])
        );
    }
}

const NAMESPACE_HELD_OUTSIDE: &str = r#"
import * as core from "./core.mjs";
export * as core from "./core.mjs";
export const registry = { core };
export function build(name) {
  return core.make(name);
}
Reflect.ownKeys(core);
"#;

/// Outside code holds a namespace object it cannot write: a member call
/// through it reaches the one exported function, and the site is complete.
#[test]
fn a_member_call_through_a_namespace_object_outside_code_holds_is_exact_and_complete() {
    let files = [
        ("main.mjs", NAMESPACE_HELD_OUTSIDE),
        (
            "core.mjs",
            "export function make(name) { return { name }; }\nexport function other() {}\n",
        ),
    ];
    for capabilities in [BASE, REFINED] {
        let answer = served_in(&files, "core.make(name)", capabilities);
        assert_eq!(answer.exact, BTreeSet::from(["make".to_string()]));
        assert!(answer.conservative.is_empty());
        assert!(!answer.open, "the site is left open");
    }
}

/// A CommonJS exports object is one outside code can write, so a member
/// call through it stays open once outside code holds the object.
#[test]
fn a_member_call_through_an_exports_object_outside_code_holds_stays_open() {
    let files = [
        (
            "main.js",
            "const core = require(\"./core\");\nmodule.exports = function build(name) {\n  return core.make(name);\n};\nReflect.ownKeys(core);\n",
        ),
        (
            "core.js",
            "exports.make = function make(name) { return { name }; };\n",
        ),
    ];
    for capabilities in [BASE, REFINED] {
        let answer = served_in(&files, "core.make(name)", capabilities);
        assert!(answer.open, "the site is complete");
    }
}

const HELD_OBJECT: &str = r#"
const api = {
  step: function step() { return 1; },
  skip: function skip() { return 0; },
};
function run() {
  return api.step();
}
module.exports = { api, run };
Reflect.ownKeys(api);
"#;

/// The package stores one function in a field of an object outside code
/// holds. The call reaches it unless outside code writes the field: the edge
/// is exact, and the site stays open to say so.
// Node: `require("./main").run()` returns 1.
#[test]
fn a_call_through_a_field_only_outside_code_could_rewrite_is_exact_and_open() {
    let answer = served(HELD_OBJECT, "api.step()");
    assert_eq!(answer.exact, BTreeSet::from(["step".to_string()]));
    assert!(answer.conservative.is_empty());
    assert!(answer.open, "the site claims a complete answer");
}

const HELD_OBJECT_REWRITTEN: &str = r#"
const hooks = {
  done: function first() { return 1; },
};
function replace() {
  hooks.done = function second() { return 2; };
}
function finish() {
  return hooks.done();
}
module.exports = { hooks, finish, replace };
Reflect.ownKeys(hooks);
"#;

/// A field the package itself writes twice holds two functions: both are
/// candidates and neither is exact.
// Node: `finish()` returns 1, and 2 after `replace()`.
#[test]
fn a_field_the_package_writes_twice_is_never_exact() {
    assert_eq!(
        served(HELD_OBJECT_REWRITTEN, "hooks.done()"),
        candidates(&["first", "second"])
    );
}

const HELD_OBJECT_WRITTEN_THROUGH_AN_ALIAS: &str = r#"
const api = {
  step: function step() { return 1; },
};
function patch(target) {
  target.step = function patched() { return 2; };
}
function run() {
  return api.step();
}
module.exports = { api, run, patch };
Reflect.ownKeys(api);
"#;

/// A function of the package writes the same field through a parameter,
/// which outside code may fill with the held object. The package may have
/// written the field itself, so the call claims no exact target.
// Node: `patch(require("./main").api)` makes `run()` return 2.
#[test]
fn a_field_the_package_may_write_through_an_alias_is_not_exact() {
    let answer = served(HELD_OBJECT_WRITTEN_THROUGH_AN_ALIAS, "api.step()");
    assert!(
        answer.exact.is_empty(),
        "the call claims {:?}",
        answer.exact
    );
    assert!(answer.conservative.contains("step"));
    assert!(answer.open);
}

const CALLEE_FROM_A_PARAMETER_OR_A_FIELD: &str = r#"
const api = {
  step: function step() { return 1; },
};
function run(override) {
  const step = override || api.step;
  return step();
}
module.exports = { api, run };
Reflect.ownKeys(api);
"#;

/// A value outside code passes in reaches the callee beside the field: the
/// assumption about the field does not cover it, so nothing is exact.
// Node: `run(() => 2)` returns 2.
#[test]
fn a_callee_a_parameter_may_also_fill_is_not_exact() {
    let answer = served(CALLEE_FROM_A_PARAMETER_OR_A_FIELD, "step()");
    assert!(
        answer.exact.is_empty(),
        "the call claims {:?}",
        answer.exact
    );
    assert!(answer.open);
}

const HELD_OBJECT_WRITTEN_UNDER_A_COMPUTED_KEY: &str = r#"
const api = {
  step: function step() { return 1; },
};
function install(name) {
  api[name] = function installed() { return 2; };
}
function run() {
  return api.step();
}
module.exports = { api, run, install };
Reflect.ownKeys(api);
"#;

/// The package writes the object under a key the analysis cannot name. The
/// field the call reads may hold what the package put there, which the
/// assumption about outside code does not cover: nothing is exact.
// Node: `install("step")` makes `run()` return 2.
#[test]
fn a_field_the_package_may_write_under_a_computed_key_is_not_exact() {
    let answer = served(HELD_OBJECT_WRITTEN_UNDER_A_COMPUTED_KEY, "api.step()");
    assert!(
        answer.exact.is_empty(),
        "the call claims {:?}",
        answer.exact
    );
    assert!(answer.conservative.contains("step"));
    assert!(answer.open);
}

const ARRAY_OF_FUNCTIONS: &str = r#"
function low(value) { return value - 1; }
function high(value) { return value + 1; }
const handlers = [low, high];
function pick(level, value) {
  return handlers[level](value);
}
module.exports = { pick };
"#;

/// A callee selected from an array of known functions by an index the
/// analysis cannot fold is one of the elements: each is a candidate, and the
/// site stays open.
// Node: `pick(0, 5)` returns 4 and `pick(1, 5)` returns 6.
#[test]
fn a_callee_read_from_an_array_of_known_functions_has_its_elements_as_candidates() {
    assert_eq!(
        served(ARRAY_OF_FUNCTIONS, "handlers[level](value)"),
        candidates(&["low", "high"])
    );
}

#[test]
fn computed_calls_keep_known_handlers_after_reordering_or_a_join() {
    let joined = r#"
const source = { group: {} };
for (const [, group] of Object.entries(source)) {
  for (const [key] of Object.entries(group)) group[key] = source[key];
}
function low() {} function high() {}
function choose(custom, name) {
  const group = source[name];
  if (custom) return [group.handler];
  return [low, high];
}
const handlers = choose(Math.random() > 0.5, 'group');
export function pick(key) { return handlers[key](); }
"#;
    let reordered = r#"
function low() {} function high() {}
const handlers = [low, high];
const key = { toString() { handlers.reverse(); return "0"; } };
handlers[key]();
"#;
    for source in [joined, reordered] {
        assert_eq!(
            served(source, "handlers[key]()"),
            candidates(&["low", "high"])
        );
    }
}

#[test]
fn unrelated_properties_and_iterator_overrides_keep_computed_index_candidates() {
    for update in [
        "Object.defineProperties(handlers,{tag:{value:true}})",
        "const d={tag:{value:true}};Object.defineProperties(handlers,d)",
        "const d=()=>({tag:{value:true}});Object.defineProperties(handlers,d())",
        "handlers[Symbol.toStringTag]='handlers'",
        "handlers[Symbol('tag')]=true",
        "Object.defineProperty(handlers,Symbol(),{value:1})",
        "Object.setPrototypeOf(handlers,Array.prototype)",
        "handlers[Symbol.iterator]=function*(){yield high}",
    ] {
        let source = format!(
            "function low(){{}} function high(){{}}
             const handlers=[low,high]; {update};
             export function pick(key){{return handlers[key]()}}"
        );
        assert_eq!(
            served(&source, "handlers[key]()"),
            candidates(&["low", "high"]),
            "{update}"
        );
    }
}

const ARRAY_WITH_AN_UNKNOWN_ELEMENT: &str = r#"
function low(value) { return value - 1; }
function register(extra) {
  const handlers = [low, extra];
  return (level, value) => handlers[level](value);
}
module.exports = { register };
"#;

/// An array that also holds a value from outside may hold anything: the read
/// names no candidate, and the site stays open.
// Node: `register((v) => v * 2)(1, 5)` returns 10.
#[test]
fn an_array_holding_an_unknown_element_names_no_candidate() {
    let answer = served(ARRAY_WITH_AN_UNKNOWN_ELEMENT, "handlers[level](value)");
    assert!(
        answer.exact.is_empty() && answer.conservative.is_empty(),
        "{answer:?}"
    );
    assert!(answer.open);
}

const ARRAY_WRITTEN_UNDER_A_COMPUTED_KEY: &str = r#"
function low(value) { return value - 1; }
function high(value) { return value + 1; }
const handlers = [low];
function install(at, handler) {
  handlers[at] = handler;
}
function pick(level, value) {
  return handlers[level](value);
}
install(1, high);
module.exports = { pick, install };
"#;

/// An array the package writes under an index the analysis cannot fold may
/// hold anything: the read names no candidate.
// Node: `install(2, (v) => 0)` makes `pick(2, 5)` return 0.
#[test]
fn an_array_written_under_an_unfolded_index_names_no_candidate() {
    let answer = served(ARRAY_WRITTEN_UNDER_A_COMPUTED_KEY, "handlers[level](value)");
    assert!(
        answer.exact.is_empty() && answer.conservative.is_empty(),
        "{answer:?}"
    );
    assert!(answer.open);
}

const INTEROP_DEFAULTS: &str = r#"
"use strict";
function _interopRequireDefault(obj) {
  return obj && obj.__esModule ? obj : { default: obj };
}
var _first = _interopRequireDefault(require("./first"));
var _second = _interopRequireDefault(require("./second"));
function run() {
  (0, _first.default)();
  return (0, _second.default)();
}
module.exports = { run };
"#;

/// Babel's interop helper returns an object of its own for each import. Each
/// call of it is answered with its own argument, so `first.default` is not
/// `second.default`: each call reaches its own module's export only.
// Node: `run()` returns 2.
#[test]
fn each_call_of_a_small_wrapper_returns_its_own_argument() {
    let files = [
        ("main.js", INTEROP_DEFAULTS),
        (
            "first.js",
            "function first() { return 1; }\nexports.default = first;\n",
        ),
        (
            "second.js",
            "function second() { return 2; }\nexports.default = second;\n",
        ),
    ];
    for capabilities in [BASE, REFINED] {
        for (site, expected) in [
            ("(0, _first.default)()", "first"),
            ("(0, _second.default)()", "second"),
        ] {
            let (answer, apart) = served_with_apart(&files, site, capabilities);
            let claimed = answer
                .exact
                .iter()
                .chain(&answer.conservative)
                .chain(&apart)
                .cloned()
                .collect::<BTreeSet<_>>();
            assert_eq!(claimed, BTreeSet::from([expected.to_string()]), "{site}");
        }
    }
}

const REST_AND_APPLY: &str = r#"
function initialParams(fn) {
  return function (...args) {
    var callback = args.pop();
    return fn.call(this, args, callback);
  };
}
function bind(fn, thisArg) {
  return function wrap() {
    return fn.apply(thisArg, arguments);
  };
}
function done(err) { return err; }
function work(args, callback) { return callback(null); }
function add(a, b) { return a + b; }
const run = initialParams(work);
run(1, 2, done);
const bound = bind(add, null);
bound(1, 2);
module.exports = { run, bound };
"#;

/// A value passed in a rest parameter or through `apply` reaches the call
/// that uses it, in the heuristic tier: a rest array merges the trailing
/// arguments of every caller. The site stays open and claims nothing.
// Node: `run(1, 2, done)` returns null; `bound(1, 2)` returns 3.
#[test]
fn values_through_a_rest_parameter_and_apply_reach_their_calls_apart() {
    for capabilities in [BASE, REFINED] {
        let (answer, apart) = served_with_apart(
            &[("main.js", REST_AND_APPLY)],
            "callback(null)",
            capabilities,
        );
        assert!(answer.exact.is_empty(), "{answer:?}");
        assert!(
            apart.contains("done") || answer.conservative.contains("done"),
            "{answer:?} {apart:?}"
        );
        assert!(answer.open);
        let (answer, apart) = served_with_apart(
            &[("main.js", REST_AND_APPLY)],
            "fn.apply(thisArg, arguments)",
            capabilities,
        );
        assert!(answer.exact.is_empty(), "{answer:?}");
        assert!(
            apart.contains("add") || answer.conservative.contains("add"),
            "{answer:?} {apart:?}"
        );
    }
}

// Node: `addOption(new Option("o"))` returns "o:o", and `describe(cmd)` returns
// "c" for a `Command` and "o" for an `Option` (or "o?" beside a flag check);
// `report` works with an object of the caller's own that has `flush`.
const REQUIRED_METHODS: &str = r#"
class Option {
  constructor(name) { this.value = name; }
  name() { return this.value; }
  attributeName() { return this.value; }
}
class Command {
  constructor(name) { this.value = name; }
  name() { return this.value; }
}
function addOption(option) {
  const oname = option.name();
  const attribute = option.attributeName();
  return oname + ":" + attribute;
}
function describe(entry) {
  if (entry.attributeName) {
    return entry.name() + "?";
  }
  return entry.name();
}
function guarded(item, flag) {
  const name = item.name();
  return flag && item.attributeName();
}
function report(target) {
  target.flush();
  return target.name();
}
module.exports = { Option, Command, addOption, describe, guarded, report };
"#;

/// A value outside code passes in that lacks a method the function calls on
/// the parameter unconditionally would make that call throw: `option.name()`
/// is answered from the classes that also have `attributeName`. The site
/// stays open for any other value.
#[test]
fn a_parameter_is_read_from_the_classes_with_every_method_called_on_it() {
    assert_eq!(
        served(REQUIRED_METHODS, "option.name()"),
        candidates(&["Option.name"])
    );
    assert_eq!(
        served(REQUIRED_METHODS, "option.attributeName()"),
        candidates(&["Option.attributeName"])
    );
}

/// A method called under a condition, or after a branch, is no requirement.
#[test]
fn a_method_called_conditionally_does_not_narrow_a_parameter() {
    assert_eq!(
        served(REQUIRED_METHODS, "entry.name()"),
        candidates(&["Command.name", "Option.name"])
    );
    assert_eq!(
        served(REQUIRED_METHODS, "item.name()"),
        candidates(&["Command.name", "Option.name"])
    );
}

/// A requirement no class of the package meets does not explain the value:
/// the read keeps every class that has the method.
#[test]
fn a_requirement_no_class_meets_keeps_every_candidate() {
    assert_eq!(
        served(REQUIRED_METHODS, "target.name()"),
        candidates(&["Command.name", "Option.name"])
    );
}

// Node: `run(target)` and `forward(target)` both return 1.
const SPREAD_OF_THE_SAME_FUNCTION: &str = r#"
function target() { return 1; }
function run(fn) { return fn(); }
function forward(...args) { return run(...args); }
run(target);
forward(target);
module.exports = { run, forward };
"#;

/// A value a spread hands on is a heuristic input of the solve. When it
/// brings a callee set only the function a stronger input already gave it,
/// the set keeps the precision it has without it.
#[test]
fn a_spread_that_brings_no_new_function_does_not_weaken_the_call() {
    for capabilities in [BASE, REFINED] {
        let (answer, apart) = served_with_apart(
            &[("main.js", SPREAD_OF_THE_SAME_FUNCTION)],
            "fn()",
            capabilities,
        );
        let claimed = answer
            .exact
            .iter()
            .chain(&answer.conservative)
            .cloned()
            .collect::<BTreeSet<_>>();
        assert_eq!(
            claimed,
            BTreeSet::from(["target".to_string()]),
            "{answer:?}"
        );
        assert!(apart.is_empty(), "{apart:?}");
    }
}

// Node: `app.get("x")` returns "x:set".
const KEYED_METHODS: &str = r#"
var app = {};
app.set = function set(setting) { return setting + ":set"; };
["get", "post"].forEach(function (method) {
  app[method] = function (path) {
    return this.set(path);
  };
});
module.exports = app;
"#;

/// A function installed under a key the rows cannot fold is a method of the
/// object: `this` in it holds the object's receivers, so `this.set` is read
/// from the object.
#[test]
fn a_method_installed_under_a_computed_key_receives_its_objects_receivers() {
    let answer = served(KEYED_METHODS, "this.set(path)");
    assert!(
        answer.exact.contains("set") || answer.conservative.contains("set"),
        "{answer:?}"
    );
}

// Node: `useBox(new Box())` and `useDefined()` both return 1.
const GETTER_CALLEES: &str = r#"
function impl() { return 1; }
class Box {
  get run() { return impl; }
}
function useBox(box) { return box.run(); }
const defined = {};
Object.defineProperty(defined, "go", { get: function go() { return impl; } });
function useDefined() { return defined.go(); }
useBox(new Box());
module.exports = { Box, useBox, useDefined };
"#;

/// A read that runs a getter calls it: the call whose callee is read from an
/// object with a getter for the key reaches the getter, beside what the
/// getter returns.
#[test]
fn a_callee_read_through_a_getter_calls_the_getter() {
    let answer = served(GETTER_CALLEES, "box.run()");
    let reached = answer
        .exact
        .iter()
        .chain(&answer.conservative)
        .cloned()
        .collect::<BTreeSet<_>>();
    assert!(reached.contains("impl"), "{answer:?}");
    assert!(
        reached.iter().any(|name| name.contains("run")),
        "{answer:?}"
    );
    let answer = served(GETTER_CALLEES, "defined.go()");
    let reached = answer
        .exact
        .iter()
        .chain(&answer.conservative)
        .cloned()
        .collect::<BTreeSet<_>>();
    assert!(reached.contains("go"), "{answer:?}");
}

/// Calling an object that is no function throws, so the module object the
/// interop helper's other branch (`{ default: obj }.default`) puts beside the
/// export gives the call no callee: the export is the one function it
/// reaches, and the claim is exact.
#[test]
fn a_module_object_beside_a_function_does_not_keep_the_call_from_being_exact() {
    let files = [
        ("main.js", INTEROP_DEFAULTS),
        (
            "first.js",
            "function first() { return 1; }\nexports.default = first;\n",
        ),
        (
            "second.js",
            "function second() { return 2; }\nexports.default = second;\n",
        ),
    ];
    for capabilities in [BASE, REFINED] {
        let (answer, _) = served_with_apart(&files, "(0, _first.default)()", capabilities);
        assert_eq!(
            answer.exact,
            BTreeSet::from(["first".to_string()]),
            "{answer:?}"
        );
    }
}

// Node: `new B({})` runs both initialisers; `{} instanceof A` is false.
const SYMBOL_KEYED: &str = r#"
export function make(name, initializer) {
  function init(inst, def) { initializer(inst, def); }
  function _(def) { init(this, def); return this; }
  Object.defineProperty(_, "init", { value: init });
  Object.defineProperty(_, Symbol.hasInstance, { value: (inst) => inst && inst.name === name });
  return _;
}
export const A = make("A", (inst, def) => {});
export const B = make("B", (inst, def) => { A.init(inst, def); });
"#;

/// A member under a symbol key is no field a string names: installing one
/// leaves the object's named fields as they were, and `A.init` keeps its one
/// function.
#[test]
fn a_symbol_keyed_member_leaves_named_fields_closed() {
    let answer = served(SYMBOL_KEYED, "A.init(inst, def)");
    assert_eq!(
        answer.exact,
        BTreeSet::from(["init".to_string()]),
        "{answer:?}"
    );
}

/// A field nothing stores on a function, and that no built-in prototype
/// gives it, is absent: `idle.default` reads undefined. Through the interop
/// helper, a module whose `module.exports` is the function itself is called
/// through `{ default: obj }.default` alone, and the call is exact.
#[test]
fn a_field_a_function_does_not_have_reads_undefined() {
    let main = "'use strict';\nvar _idle = _interopRequireDefault(require('./idle.js'));\nfunction _interopRequireDefault(obj) { return obj && obj.__esModule ? obj : { default: obj }; }\nfunction run() { return (0, _idle.default)(); }\nmodule.exports = run;\n";
    let idle = "'use strict';\nfunction idle() { return 1; }\nmodule.exports = idle;\n";
    for capabilities in [BASE, REFINED] {
        let (answer, _) = served_with_apart(
            &[("main.js", main), ("idle.js", idle)],
            "(0, _idle.default)()",
            capabilities,
        );
        assert_eq!(
            answer.exact,
            BTreeSet::from(["idle".to_string()]),
            "{answer:?}"
        );
    }
}

const CLOSURE_PER_CALL: &str = r#"
function wrap(fn) { return function (value) { return fn(value); }; }
function a() { return 1; }
function b() { return 2; }
const useA = wrap(function useFirst(first) { return first(); });
const useB = wrap(function useSecond(second) { return second(); });
useA(a); useB(b);
"#;

/// A closure keeps what the call that made it passed: each call of `wrap`
/// makes a function of its own, which calls its own `fn`, so the value
/// `useA` is called with reaches `useFirst` alone.
// Node: `useA(a)` calls `useFirst` and `a`, `useB(b)` calls `useSecond` and `b`.
#[test]
fn a_closure_answers_with_the_values_of_the_call_that_made_it() {
    let answer = served(CLOSURE_PER_CALL, "first()");
    assert_eq!(
        answer.exact,
        BTreeSet::from(["a".to_string()]),
        "{answer:?}"
    );
    let answer = served(CLOSURE_PER_CALL, "second()");
    assert_eq!(
        answer.exact,
        BTreeSet::from(["b".to_string()]),
        "{answer:?}"
    );
}

const CLASS_FACTORY: &str = r#"
function make(name, initializer) {
  function init(inst, def) { initializer(inst, def); }
  function _(def) { init(this, def); }
  _.init = init;
  return _;
}
const A = make("A", (inst, def) => { inst.run = function runA() { return 1; }; });
const B = make("B", (inst, def) => { A.init(inst, def); inst.check = function checkB() { return 2; }; });
function useA(def) { const a = new A(def); return a.run(); }
function useB(def) { const b = new B(def); return b.check(); }
useA({}); useB({});
"#;

/// Each class a factory makes has its own initializer and constructor: an
/// instance of `A` holds what `A`'s initializer stores alone. `B` runs
/// `A.init` on its instances too, so they also hold `runA`.
// Node: `useA({})` calls `runA`, `useB({})` calls `checkB`.
#[test]
fn each_class_a_factory_makes_keeps_its_own_initializer() {
    let answer = served(CLASS_FACTORY, "a.run()");
    assert_eq!(
        answer.exact,
        BTreeSet::from(["runA".to_string()]),
        "{answer:?}"
    );
    let answer = served(CLASS_FACTORY, "b.check()");
    assert_eq!(
        answer.exact,
        BTreeSet::from(["checkB".to_string()]),
        "{answer:?}"
    );
    // The initializer site still reaches every initializer some class runs.
    let answer = served(CLASS_FACTORY, "initializer(inst, def)");
    assert_eq!(
        answer.exact.len() + answer.conservative.len(),
        2,
        "{answer:?}"
    );
}

const EXPORTED_FACTORY: &str = r#"
export function invoke(fn) { return function () { return fn(); }; }
function a() { return 1; }
const callA = invoke(a);
export function run() { return callA(); }
"#;

/// A factory outside code can call keeps its own body for those calls: a
/// call in a closure it makes stays open, beside what the package's own
/// calls pass.
// Node: `run()` calls `a`; `invoke(() => 3)()` calls the arrow.
#[test]
fn a_factory_outside_code_calls_keeps_its_calls_open() {
    let answer = served(EXPORTED_FACTORY, "fn()");
    assert!(answer.open, "{answer:?}");
    assert!(answer.exact.is_empty(), "{answer:?}");
    assert!(answer.conservative.contains("a"), "{answer:?}");
}

/// Every exact target is a runtime target, and a complete site names every
/// runtime target as exact or conservative.
fn assert_sound(answer: &Served, runtime: &[&str], label: &str) {
    let runtime: BTreeSet<String> = runtime.iter().map(|name| (*name).to_string()).collect();
    for name in &answer.exact {
        assert!(
            runtime.contains(name),
            "{label}: wrong exact target {name}: {answer:?}"
        );
    }
    if !answer.open {
        for name in &runtime {
            assert!(
                answer.exact.contains(name) || answer.conservative.contains(name),
                "{label}: complete site misses runtime target {name}: {answer:?}"
            );
        }
    }
}

/// A factory also reached from an exported function whose callers are outside
/// the package keeps the call inside its closures open.
#[test]
fn a_copied_factory_with_an_open_argument_keeps_its_call_open() {
    let source = r#"
function wrap(fn) { return function wrapped(value) { return fn(value); }; }
function a() { return 1; }
function b() { return 2; }
const useA = wrap(a);
const useB = wrap(b);
export function api(cb) { const w = wrap(cb); return w(1); }
useA(1); useB(1);
"#;
    let answer = served(source, "fn(value)");
    assert!(
        answer.open,
        "an open argument keeps the site open: {answer:?}"
    );
    assert_sound(&answer, &["a", "b"], "open argument");
}

/// A factory that calls itself with a new closure is copied a bounded number
/// of times and answers soundly.
#[test]
fn a_recursive_factory_terminates_and_stays_sound() {
    let source = r#"
function make(g, n) {
  const h = g;
  if (n > 0) { return make(function inner() { return g(); }, n - 1); }
  return function leaf() { return h(); };
}
function a() { return 1; }
function b() { return 2; }
const x = make(a, 2);
const y = make(b, 2);
x(); y();
"#;
    assert_sound(
        &served(source, "g()"),
        &["inner", "a", "b"],
        "recursive g()",
    );
    assert_sound(&served(source, "h()"), &["inner"], "recursive h()");
}

/// Closures from different copies merged through one container answer with
/// every target the container holds.
#[test]
fn closures_merged_through_a_container_stay_sound() {
    let source = r#"
function wrap(fn) { return function wrapped() { return fn(); }; }
function a() { return 1; }
function b() { return 2; }
const handlers = [];
handlers.push(wrap(a));
handlers.push(wrap(b));
handlers[0](); handlers[1]();
"#;
    assert_sound(&served(source, "fn()"), &["a", "b"], "container");
}

/// A captured binding reassigned after the closure was made reaches the new
/// value as well as the one the copy was made with.
#[test]
fn closure_state_mutated_after_creation_stays_sound() {
    let source = r#"
function wrap(fn) { let cur = fn; return { call() { return cur(); }, set(next) { cur = next; } }; }
function a() { return 1; }
function b() { return 2; }
function c() { return 3; }
const one = wrap(a);
const two = wrap(b);
one.set(c);
one.call(); two.call();
"#;
    assert_sound(
        &served(source, "cur()"),
        &["a", "b", "c"],
        "reassigned capture",
    );
}

/// A factory copied for each call that makes a grouping function, as
/// underscore's `group` is: the callback each copy passes to `each` is a copy
/// of `visit`, and `func.call` in `optimize` reaches every copy.
const GROUPING_FACTORY: &str = r#"
function optimize(func, context) {
  return function optimized(value, index) { return func.call(context, value, index); };
}
function each(obj, f, context) {
  const g = optimize(f, context);
  for (let i = 0; i < obj.length; i++) { g(obj[i], i); }
}
function group(behavior, partition) {
  return function grouped(obj, iteratee) {
    const result = partition ? [[], []] : {};
    each(obj, function visit(value, index) {
      behavior(result, value, iteratee(value, index));
    });
    return result;
  };
}
const groupBy = group(function byGroup(r, v, k) { (r[k] || (r[k] = [])).push(v); });
const indexBy = group(function byIndex(r, v, k) { r[k] = v; });
const countBy = group(function byCount(r, v, k) { r[k] = (r[k] || 0) + 1; });
const partition = group(function byPass(r, v, pass) { r[pass ? 0 : 1].push(v); }, true);
groupBy([1, 2], function first(x) { return x % 2; });
indexBy([1, 2], function second(x) { return x; });
countBy([1, 2], function third(x) { return x > 1; });
partition([1, 2], function fourth(x) { return x > 1; });
"#;

/// The grouping factory with the rest of a package beside it, which leaves
/// copying the factory for its four calls within the package's budget.
fn grouping_package() -> String {
    let rest = (0..200)
        .map(|n| format!("const z{n} = {{ a: {n} }}; z{n}.b = z{n}.a;\n"))
        .collect::<String>();
    format!("{GROUPING_FACTORY}{rest}")
}

/// A call that reaches a copied function reaches the function itself, once:
/// the copies of `visit` that `func.call` reaches give one edge, as every
/// other edge is one fact.
// Node: `groupBy([1, 2], first)` calls `visit` through `func.call` twice.
#[test]
fn a_call_reaching_copies_of_a_function_gives_one_edge() {
    let source = grouping_package();
    let temp = tempfile::tempdir().expect("temp dir");
    std::fs::write(temp.path().join("main.js"), &source).expect("write source");
    let output = run(temp.path(), REFINED);
    let db = &output.db;
    let mut seen = BTreeMap::new();
    for edge in db.refined_call_edges() {
        let identity = (
            edge.site,
            edge.caller,
            edge.target_function,
            edge.target_symbol,
            edge.synthetic_target.clone(),
            edge.status,
            edge.reason,
            edge.precision,
        );
        *seen.entry(identity).or_insert(0_usize) += 1;
    }
    let repeated = seen.values().filter(|count| **count > 1).count();
    assert_eq!(repeated, 0, "edges given more than once");

    // The `CallGraph` view serves the edge once as well.
    let start = u32::try_from(source.rfind("func.call(").expect("the site")).expect("small");
    let index = db.call_graph_index();
    let served = (0..u32::try_from(index.edges.len()).expect("few edges"))
        .map(|id| index.edge(db, id))
        .filter(|edge| edge.span.start_byte == start)
        .filter_map(|edge| edge.function)
        .collect::<Vec<_>>();
    let distinct = served.iter().collect::<BTreeSet<_>>();
    assert!(!served.is_empty(), "the site has edges");
    assert_eq!(served.len(), distinct.len(), "the view repeats an edge");

    let answer = served_with(&source, "func.call(context, value, index)", REFINED);
    let named = |names: &BTreeSet<String>| names.iter().cloned().collect::<Vec<_>>().join(", ");
    assert!(
        answer.conservative.contains("visit") && answer.exact.is_empty(),
        "exact [{}], conservative [{}]",
        named(&answer.exact),
        named(&answer.conservative)
    );
}

#[test]
fn awaited_literal_import_exposes_the_namespace_as_a_candidate() {
    let files = [
        (
            "main.mjs",
            "const plugin = await import('./plugin.mjs'); plugin.activate();",
        ),
        ("plugin.mjs", "export function activate() {}"),
    ];
    for capabilities in [BASE, REFINED] {
        assert_eq!(
            served_in(&files, "plugin.activate()", capabilities),
            candidates(&["activate"])
        );
    }
    let unknown = served_in(
        &[(
            "main.mjs",
            "const plugin = await import(path); plugin.activate();",
        )],
        "plugin.activate()",
        REFINED,
    );
    assert!(unknown.exact.is_empty() && unknown.open);
}

#[test]
fn object_spread_forwards_fields_without_promoting_overridden_values() {
    let source = "
        function before() {}
        function after() {}
        const original = { run: before };
        const clone = { ...original };
        const updated = { ...original, run: after };
        clone.run();
        updated.run();
    ";
    let clone = served(source, "clone.run()");
    assert!(
        clone.conservative.contains("before") && clone.open,
        "{clone:?}"
    );
    let updated = served(source, "updated.run()");
    assert!(updated.exact.is_empty(), "{updated:?}");
    assert!(updated.conservative.contains("after"), "{updated:?}");
}

#[test]
fn a_function_spanning_the_whole_file_keeps_its_calls() {
    let result = served(
        "function walk(list) { if (list) walk(list.next); }",
        "walk(list.next)",
    );
    assert_eq!(result.exact, BTreeSet::from(["walk".to_owned()]));
}

#[test]
fn class_expression_evaluates_heritage_and_computed_keys_once() {
    let source = "
        class Parent {}
        function base() { return Parent; }
        function key() { return 'run'; }
        const Child = class extends base() { [key()]() {} };
        new Child();
    ";
    for (site, name) in [("base()", "base"), ("key()", "key")] {
        assert_eq!(
            served(source, site).exact,
            BTreeSet::from([name.to_owned()])
        );
    }
}

#[test]
fn control_transfers_preserve_targets_in_both_call_graph_plans() {
    let source = "
        function red() {}
        function blue() {}
        function first() {}
        function next() {}
        function report(error) {}
        function close() {}
        function value() { return 1; }
        function receive(x) {}
        function run(obj, flag) {
            for (const invoke of [red, blue]) { invoke(); }
            switch (flag) { case 1: first(); case 2: next(); break; }
            try { throw 3; } catch (error) { report(error); } finally { close(); }
            obj?.receive?.(value());
        }
        run({ receive }, 1);
    ";
    for (site, names) in [
        ("invoke()", &["red", "blue"][..]),
        ("first()", &["first"]),
        ("next()", &["next"]),
        ("report(error)", &["report"]),
        ("close()", &["close"]),
        ("value()", &["value"]),
        ("obj?.receive?.(value())", &["receive"]),
    ] {
        let answer = served(source, site);
        assert_sound(&answer, names, site);
        for name in names {
            assert!(
                answer.exact.contains(*name) || answer.conservative.contains(*name),
                "missing {name} at {site}"
            );
        }
    }
}

#[test]
fn jsx_spread_and_inline_handlers_are_conservative_at_the_opening_tag() {
    let source = "
        function save() {}
        function App() {
            const props = { onClick: save };
            return <><button {...props} /><button onClick={() => save()} /></>;
        }
    ";
    for plan in [BASE, REFINED] {
        let files = [("main.tsx", source)];
        let spread = served_in(&files, "<button {...props} />", plan);
        assert!(spread.exact.is_empty());
        assert_eq!(spread.conservative, BTreeSet::from(["save".to_owned()]));
        let inline = served_in(&files, "<button onClick={() => save()} />", plan);
        assert!(inline.exact.is_empty());
        assert_eq!(inline.conservative.len(), 1);
        assert!(
            inline
                .conservative
                .first()
                .unwrap()
                .starts_with("<polint:anonymous:")
        );
        assert!(served_in(&files, "save()", plan).exact.contains("save"));
    }
}
