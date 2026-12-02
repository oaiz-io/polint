//! Method calls on instances outside code constructs.
//!
//! A class or constructor function the package lets outside code reach is
//! constructed there too. `this` of its methods and the values outside code
//! passes in may be such an instance, so the methods it has or inherits are
//! the call's candidates: conservative edges at a site that stays open, never
//! an exact claim. Each program runs in Node as its comment says.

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
    let temp = tempfile::tempdir().expect("temp dir");
    std::fs::write(temp.path().join("main.js"), source).expect("write source");
    let start = u32::try_from(source.rfind(site).expect("the site is in the source"))
        .expect("small source");
    let end = start + u32::try_from(site.len()).expect("small site");
    let output = run(temp.path(), capabilities);
    let db = &output.db;
    let file = db
        .files()
        .iter()
        .find(|file| file.relative_path == "main.js")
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
            let text = &source[function.span.start_byte as usize..];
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
            _ => false,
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
    answer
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
