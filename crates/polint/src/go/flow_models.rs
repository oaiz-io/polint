//! Go data-flow models: the built-in ones (`flow_models.toml`) and a
//! repository's `[[go_flow_source]]`, `[[go_flow_sink]]`,
//! `[[go_flow_sanitizer]]`, `[[go_flow_opaque]]` and `[[go_flow_propagator]]`
//! tables.

use std::path::Path;

use crate::flow_models::{FlowModels, GO_PREFIX};

/// The built-in Go models and a repository's own.
pub(crate) fn load_flow_models(root: &Path) -> FlowModels {
    crate::flow_models::load(root, include_str!("flow_models.toml"), GO_PREFIX)
}

#[cfg(test)]
mod tests {
    use super::load_flow_models;

    fn write(root: &std::path::Path, name: &str, text: &str) {
        let directory = root.join(".polint/models");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join(name), text).unwrap();
    }

    #[test]
    fn the_built_in_models_load_without_a_repository_model() {
        let root = tempfile::tempdir().unwrap();
        let models = load_flow_models(root.path());
        assert!(models.problems.is_empty(), "{}", models.problems.join("; "));
        assert!(!models.models.sources_of_kind("http_request").is_empty());
        assert!(!models.models.sinks_of_kind("sql").is_empty());
        assert!(!models.models.sanitizers.is_empty());
    }

    #[test]
    fn repository_tables_add_to_the_built_in_ones_and_change_the_digest() {
        let root = tempfile::tempdir().unwrap();
        let before = load_flow_models(root.path());
        write(
            root.path(),
            "flows.toml",
            r#"
[[go_route]]
framework = "local"
role = "passthrough"
function = "example.com/app/decorator.Apply"
argument = 0

[[go_flow_sink]]
kind = "sql"
function = "example.com/app/db.Raw"
arguments = [0]

[[go_flow_source]]
kind = "tenant"
receivers = ["example.com/app/auth.Actor"]
methods = ["SchoolID"]

[[go_flow_sanitizer]]
function = "example.com/app/text.Escape"
"#,
        );
        let after = load_flow_models(root.path());
        assert!(after.problems.is_empty(), "{}", after.problems.join("; "));
        assert_eq!(
            after.models.sinks_of_kind("sql").len(),
            before.models.sinks_of_kind("sql").len() + 1
        );
        assert_eq!(after.models.sources_of_kind("tenant").len(), 1);
        assert_eq!(
            after.models.sanitizers.len(),
            before.models.sanitizers.len() + 1
        );
        assert_ne!(after.digest, before.digest);
    }

    #[test]
    fn invalid_tables_are_reported_and_left_out() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "bad.toml",
            r#"
[[go_flow_sink]]
kind = "sql"
function = "a.Raw"
argument = 0

[[go_flow_source]]
kind = "x"
function = "a.F"
receivers = ["a.T"]
methods = ["M"]

[[go_flow_source]]
kind = "x"
function = "a.G"
output = "argument"

[[go_flow_teleport]]
function = "a.H"

[[go_flow_opaque]]
function = "a.Compare"
"#,
        );
        let models = load_flow_models(root.path());
        assert_eq!(models.problems.len(), 4, "{}", models.problems.join("; "));
        assert!(
            models
                .problems
                .iter()
                .any(|problem| problem.contains("go_flow_sink 0: unknown field `argument`"))
        );
        assert!(
            models
                .problems
                .iter()
                .any(|problem| problem.contains("go_flow_source 0: name either"))
        );
        assert!(
            models
                .problems
                .iter()
                .any(|problem| problem.contains("go_flow_source 1: `output = \"argument\"`"))
        );
        assert!(
            models
                .problems
                .iter()
                .any(|problem| problem.contains("unknown table `go_flow_teleport`"))
        );
        assert!(
            models
                .models
                .opaque
                .iter()
                .any(|target| target.function.as_deref() == Some("a.Compare"))
        );
    }

    #[test]
    fn a_model_file_over_one_mebibyte_is_reported_and_not_read() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "big.toml",
            &format!("# {}\n", "x".repeat(1_048_576)),
        );
        let problems = load_flow_models(root.path()).problems;
        assert_eq!(
            problems,
            vec![
                ".polint/models/big.toml: could not be read: larger than 1048576 bytes".to_string()
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_model_file_that_links_outside_the_repository_is_reported_and_not_read() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(
            outside.path().join("models.toml"),
            "[[go_flow_sink]]\nkind = \"sql\"\nfunction = \"a.Raw\"\n",
        )
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join(".polint/models");
        std::fs::create_dir_all(&directory).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("models.toml"),
            directory.join("linked.toml"),
        )
        .unwrap();
        let models = load_flow_models(root.path());
        assert_eq!(
            models.problems,
            vec![
                ".polint/models/linked.toml: could not be read: path escapes repository root"
                    .to_string()
            ]
        );
        assert!(
            models
                .models
                .sinks
                .iter()
                .all(|sink| sink.target.function.as_deref() != Some("a.Raw"))
        );
    }

    /// What only TypeScript tables can say means nothing in a Go table.
    #[test]
    fn keys_and_values_of_typescript_tables_are_no_part_of_go_ones() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "mark.toml",
            "[[go_flow_source]]\nkind = \"mark\"\nparameter_type = \"*app.Row\"\n\
             fields = [\"Key\"]\n\
             [[go_flow_propagator]]\nfunction = \"app.F\"\nfrom = 0\nto = \"result\"\n\
             [[go_flow_propagator]]\nfunction = \"app.G\"\nfrom = \"any\"\nto = 1\n",
        );
        let loaded = load_flow_models(root.path());
        assert!(loaded.models.sources_of_kind("mark").is_empty());
        assert_eq!(loaded.problems.len(), 2, "{}", loaded.problems.join("; "));
        let said = |text: &str| loaded.problems.iter().any(|problem| problem.contains(text));
        assert!(said("unknown field `fields`"));
        assert!(said("expected u16"));
        let external = loaded.models.external();
        let added: Vec<_> = external
            .propagators
            .iter()
            .filter(|propagator| {
                propagator.callee.matches("app.F", false)
                    || propagator.callee.matches("app.G", false)
            })
            .map(|propagator| propagator.from)
            .collect();
        assert_eq!(
            added,
            [crate::analysis_neutral::taint::solver::Taken::Receiver]
        );
    }
}
