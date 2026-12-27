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
    use crate::analysis_neutral::taint::models::DeclaredName;
    use crate::analysis_neutral::taint::solver::{Given, Taken};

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
                .any(|model| model.target.function.as_deref() == Some("a.Compare"))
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

    fn moves(root: &std::path::Path, function: &str) -> Vec<(Taken, Given)> {
        let external = load_flow_models(root).models.external();
        let declared = DeclaredName::new(function);
        let named = external.propagators.iter();
        named
            .filter(|propagator| propagator.callee.matches(function, &declared))
            .map(|propagator| (propagator.from, propagator.to))
            .collect()
    }

    #[test]
    fn a_propagator_moves_from_any_argument_into_a_result_a_receiver_or_the_arguments() {
        let root = tempfile::tempdir().unwrap();
        let table = |function: &str, keys: &str| {
            format!("[[go_flow_propagator]]\nfunction = \"app.{function}\"\n{keys}\n")
        };
        write(
            root.path(),
            "moves.toml",
            &[
                table("F", "from = 0\nto = \"result\""),
                table("G", "from = \"any\"\nto = 1"),
                table("H", "from = \"receiver\"\nto = \"arguments\""),
                table("I", "from = \"any\"\nto = \"receiver\"\nfresh = true"),
                table("J", "from = \"any\"\nto = \"result\"\nresult = 1"),
            ]
            .concat(),
        );
        let problems = load_flow_models(root.path()).problems;
        assert!(problems.is_empty(), "{}", problems.join("; "));
        for (function, expected) in [
            ("app.F", (Taken::Argument(0), Given::Result)),
            ("app.G", (Taken::Any, Given::Argument(1))),
            ("app.H", (Taken::Receiver, Given::Arguments)),
            ("app.I", (Taken::Any, Given::Receiver)),
            ("app.J", (Taken::Any, Given::OneResult(1))),
        ] {
            assert_eq!(moves(root.path(), function), [expected], "{function}");
        }
    }

    #[test]
    fn a_table_of_packages_names_each_function_and_method_there() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "packages.toml",
            "[[go_flow_propagator]]\npackages = [\"example.com/v2/text\"]\nfrom = \"any\"\n\
             to = \"result\"\n",
        );
        for name in [
            "example.com/v2/text.F",
            "(*example.com/v2/text.T).M",
            "(example.com/v2/text.Box).M",
        ] {
            assert_eq!(moves(root.path(), name).len(), 1, "{name}");
        }
        for name in ["example.com/v2/text/sub.F", "example.com/v2.F", "text.F"] {
            assert!(moves(root.path(), name).is_empty(), "{name}");
        }
    }

    #[test]
    fn a_place_can_be_a_field_of_an_object() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "fields.toml",
            "[[go_flow_propagator]]\nfunction = \"app.F\"\nfrom = \"receiver.In\"\n\
             to = \"0.Out\"\nonly = true\n\
             [[go_flow_propagator]]\nfunction = \"app.G\"\nfrom = \"nowhere\"\nto = 0\n\
             [[go_flow_opaque]]\nparameter_type = \"app.W\"\nfunction = \"app.H\"\n",
        );
        let loaded = load_flow_models(root.path());
        assert_eq!(
            loaded.problems.len(),
            2,
            "a place and a target that do not fit: {}",
            loaded.problems.join("; ")
        );
        let external = loaded.models.external();
        let declared = DeclaredName::new("app.F");
        let named = external.propagators.iter();
        let own: Vec<_> = named
            .filter(|it| it.callee.matches("app.F", &declared))
            .map(|it| {
                (
                    it.from,
                    it.from_field.as_deref(),
                    it.to,
                    it.to_field.as_deref(),
                )
            })
            .collect();
        let expected = (Taken::Receiver, Some("In"), Given::Argument(0), Some("Out"));
        assert_eq!(own, [expected]);
    }

    #[test]
    fn keys_that_do_not_fit_are_reported() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "bad.toml",
            "[[go_flow_source]]\nkind = \"mark\"\nparameter_type = \"*app.Row\"\n\
             fields = [\"Key\"]\n\
             [[go_flow_opaque]]\npackages = [\"app\"]\nfunction = \"app.F\"\n\
             [[go_flow_propagator]]\nfunction = \"app.G\"\nfrom = 0\nto = 1\nresult = 1\n\
             [[go_flow_propagator]]\nfunction = \"app.H\"\nfrom = 0\nto = \"nowhere\"\n",
        );
        let problems = load_flow_models(root.path()).problems;
        assert_eq!(problems.len(), 4, "{}", problems.join("; "));
        let said = |text: &str| problems.iter().any(|problem| problem.contains(text));
        // What a Go parameter's type has below it is not listed yet.
        assert!(said("unknown field `fields`"));
        assert!(said("`packages` names every function there"));
        assert!(said("`result` needs"));
        assert!(said("go_flow_propagator 1"));
    }

    /// For Go a modelled source or sink gives back what went in, unless its table
    /// says that the result is its own.
    #[test]
    fn a_result_is_the_functions_own_only_when_its_table_says_so() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "own.toml",
            "[[go_flow_sink]]\nkind = \"sql\"\nfunction = \"app.F\"\n\
             [[go_flow_sink]]\nkind = \"sql\"\nfunction = \"app.G\"\nown_result = true\n",
        );
        let external = load_flow_models(root.path()).models.external();
        let own = |name: &str| {
            let declared = DeclaredName::new(name);
            let mut results = external.own_results.iter();
            results.any(|it| it.matches(name, &declared))
        };
        assert_eq!((own("app.F"), own("app.G")), (false, true));
    }
}
