//! A call whose callee is known only by its property name has no complete
//! answer, and every layer says so: the call layer keeps the site unresolved,
//! the refined layer carries the unresolved row, and nothing names a target
//! because a function somewhere has the same name.

use crate::analysis_kernel::{AnalysisKernel, KernelInput, KernelOutput};
use crate::analysis_neutral::calls::facts::{
    CallCallee, CallSiteFact, CallTargetStatus, ClaimTier,
};
use crate::analysis_plan::AnalysisPlan;
use crate::cache::Cache;
use crate::config::load_config;

/// `Parser.parse` is the property assigned a function expression; the only
/// function declared with that name is the caller itself.
const MEMBER_MATCHED_BY_NAME: &str = "\
var Parser = function Parser() {};
Parser.parse = function parse(input) { return input; };
function parse(input) {
  return Parser.parse(input);
}
export { parse };
";

/// `this.name()` in a method that leaves the package detached from its
/// class: outside code calls it on the exported object, which has no `name`,
/// or on a receiver of its own. Nothing says `this` is a `Command`, so the
/// class's `name` is not a target of the site.
const METHOD_THROUGH_THIS: &str = "\
class Command {
  name() {
    return \"command\";
  }
  describe() {
    return this.name();
  }
}
const command = new Command();
module.exports = { describe: command.describe };
";

/// `this.name()` in a method of a class outside code can construct: `this`
/// may be an instance outside code made, so the class's `name` is a
/// conservative candidate, and the site stays open.
const METHOD_OF_EXPORTED_CLASS: &str = "\
class Command {
  name() {
    return \"command\";
  }
  describe() {
    return this.name();
  }
}
module.exports = { Command };
";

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

fn run(source: &str, capabilities: &[&str]) -> KernelOutput {
    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(temp.path().join("src")).expect("create src");
    std::fs::write(temp.path().join("src/index.js"), source).expect("write source");
    let loaded = load_config(temp.path()).expect("default config loads");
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

fn member_site<'db>(output: &'db KernelOutput, property: &str) -> &'db CallSiteFact {
    output
        .db
        .call_sites()
        .iter()
        .find(|site| {
            matches!(&site.callee, CallCallee::Member { property: name, .. } if name == property)
        })
        .expect("the member call is a call site")
}

fn claims(tier: ClaimTier) -> bool {
    matches!(tier, ClaimTier::Exact | ClaimTier::Conservative)
}

#[test]
fn a_member_call_matched_only_by_property_name_stays_unresolved() {
    for capabilities in [BASE, REFINED] {
        let output = run(MEMBER_MATCHED_BY_NAME, capabilities);
        let site = member_site(&output, "parse");

        for target in output
            .db
            .call_targets()
            .iter()
            .filter(|t| t.site == site.id)
        {
            assert!(
                !claims(target.precision.tier()),
                "{capabilities:?}: a name match claims {:?}",
                target.precision
            );
        }
        assert_ne!(
            site.status,
            CallTargetStatus::Resolved,
            "{capabilities:?}: the site claims a complete answer"
        );
        assert!(
            output
                .db
                .unresolved_calls()
                .iter()
                .any(|row| row.site == site.id),
            "{capabilities:?}: the site has no unresolved row"
        );
    }
}

#[test]
fn the_refined_answer_for_a_stored_property_uses_its_function() {
    let output = run(MEMBER_MATCHED_BY_NAME, REFINED);
    let site = member_site(&output, "parse");
    let refined = output
        .db
        .refined_call_edges()
        .iter()
        .filter(|edge| edge.site == site.id)
        .collect::<Vec<_>>();

    assert!(!refined.is_empty(), "the refined layer answers the site");
    // The base name match remains heuristic, while the row field store
    // supplies the actual function independently of that match.
    let function = output
        .db
        .functions()
        .iter()
        .find(|function| {
            let span = &function.span;
            &MEMBER_MATCHED_BY_NAME[span.start_byte as usize..span.end_byte as usize]
                == "function parse(input) { return input; }"
        })
        .expect("the assigned function");
    assert!(
        refined
            .iter()
            .any(|edge| edge.status == CallTargetStatus::Resolved
                && edge.target_function == Some(function.id)
                && edge.precision.tier() == ClaimTier::Exact)
    );
    assert!(
        refined
            .iter()
            .filter(|edge| claims(edge.precision.tier()))
            .all(|edge| edge.target_function == Some(function.id))
    );
    // A fully described stored property closes the refined answer even
    // though the base layer still has only a property-name match.
    assert!(
        refined
            .iter()
            .all(|edge| edge.status == CallTargetStatus::Resolved)
    );
}

#[test]
fn a_detached_method_names_no_target_by_name_and_keeps_its_unresolved_row() {
    for (plan, capabilities) in [("base", BASE), ("refined", REFINED)] {
        let output = run(METHOD_THROUGH_THIS, capabilities);
        let site = member_site(&output, "name");
        assert!(
            output
                .db
                .unresolved_calls()
                .iter()
                .any(|row| row.site == site.id),
            "{plan}: the base layer marks the site unresolved"
        );
        let refined = output
            .db
            .refined_call_edges()
            .iter()
            .filter(|edge| edge.site == site.id)
            .collect::<Vec<_>>();

        assert!(
            refined.iter().all(|edge| edge.target_function.is_none()),
            "{plan}: a method with the same name is a target of the site"
        );
        assert!(
            refined.iter().all(|edge| !claims(edge.precision.tier())),
            "{plan}: a refined edge claims a tier"
        );
        assert!(
            refined
                .iter()
                .any(|edge| edge.status != CallTargetStatus::Resolved),
            "{plan}: the refined answer has no unresolved row"
        );
    }
}

#[test]
fn a_method_of_an_exported_class_has_its_class_method_as_an_open_candidate() {
    for (plan, capabilities) in [("base", BASE), ("refined", REFINED)] {
        let output = run(METHOD_OF_EXPORTED_CLASS, capabilities);
        let site = member_site(&output, "name");
        let function = output
            .db
            .functions()
            .iter()
            .find(|function| function.name.ends_with("name"))
            .expect("the method");
        let refined = output
            .db
            .refined_call_edges()
            .iter()
            .filter(|edge| edge.site == site.id)
            .collect::<Vec<_>>();
        assert!(
            refined
                .iter()
                .any(|edge| edge.status == CallTargetStatus::Resolved
                    && edge.target_function == Some(function.id)
                    && edge.precision.tier() == ClaimTier::Conservative),
            "{plan}: the class's method is a conservative candidate"
        );
        assert!(
            refined
                .iter()
                .all(|edge| edge.precision.tier() != ClaimTier::Exact),
            "{plan}: a candidate claims an exact edge"
        );
        assert!(
            refined
                .iter()
                .any(|edge| edge.status != CallTargetStatus::Resolved),
            "{plan}: the site is not left open"
        );
    }
}
