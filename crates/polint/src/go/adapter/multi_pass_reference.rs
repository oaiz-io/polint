//! Multi-pass Go syntax fact extractor kept as a test oracle.
//!
//! The production extractor walks the tree once with a `TreeCursor` and a frame
//! stack. This module keeps the straightforward extractor it replaced: one
//! recursive walk per fact family, with parent context read back through
//! `Node::parent`. It is slow on large files but easy to read, so the oracle
//! tests run both on the same parse tree and require identical facts.
//!
//! The logic below must stay as it is; only the entry point and visibility
//! differ from the extractor it preserves.

use crate::analysis_api::{
    BranchObligation, FactDatabase, FunctionFact, GoTypeDeclFact, GoTypeDeclKind, ImportFact,
    PackageFact, StringLiteralFact, TestFact,
};
use crate::internal_core::{BranchId, FileId, FunctionId, Language, Span, fingerprint};
use tree_sitter::Node;

/// Pushes every syntax fact for one parsed Go file, one family at a time.
pub(super) fn extract_go_file_facts_multi_pass(
    db: &mut dyn FactDatabase,
    file: FileId,
    source: &str,
    root: Node<'_>,
) {
    extract_package(db, file, source, root);
    extract_imports(db, file, source, root);
    extract_string_literals(db, file, source, root);
    extract_functions(db, file, source, root);
    extract_go_types(db, file, source, root);
}

fn extract_package(db: &mut dyn FactDatabase, file: FileId, source: &str, root: Node<'_>) {
    let Some(package_clause) =
        first_named_descendant(root, &|node| node.kind() == "package_clause")
    else {
        return;
    };

    let Some(identifier) =
        first_named_descendant(package_clause, &|node| node.kind() == "package_identifier")
    else {
        return;
    };

    let Some(name) = node_text(source, identifier) else {
        return;
    };

    db.push_package(PackageFact::new(
        crate::internal_core::PackageId::from_raw(0),
        file,
        name.to_string(),
        node_span(db, file, identifier),
        Language::Go,
    ));
}

fn indexed_span(db: &dyn FactDatabase, file: FileId, start_byte: usize, end_byte: usize) -> Span {
    db.file(file)
        .map(|source_file| source_file.span_from_byte_range(start_byte, end_byte))
        .unwrap_or_else(|| Span::point(file, 1, 1))
}

fn node_span(db: &dyn FactDatabase, file: FileId, node: Node<'_>) -> Span {
    indexed_span(db, file, node.start_byte(), node.end_byte())
}

fn node_text<'source>(source: &'source str, node: Node<'_>) -> Option<&'source str> {
    source.get(node.start_byte()..node.end_byte())
}

pub(super) fn first_error_node(node: Node<'_>) -> Option<Node<'_>> {
    if node.is_error() || node.is_missing() {
        return Some(node);
    }

    for index in 0..node.named_child_count() as u32 {
        let Some(child) = node.named_child(index) else {
            continue;
        };
        if let Some(error) = first_error_node(child) {
            return Some(error);
        }
    }
    None
}

fn first_named_descendant<'tree, F>(node: Node<'tree>, predicate: &F) -> Option<Node<'tree>>
where
    F: Fn(Node<'tree>) -> bool,
{
    if predicate(node) {
        return Some(node);
    }

    walk_named_children(node, |child| {
        if let Some(descendant) = first_named_descendant(child, predicate) {
            return Some(descendant);
        }
        None
    })
}

fn walk_named_children<'tree, F>(node: Node<'tree>, mut visit: F) -> Option<Node<'tree>>
where
    F: FnMut(Node<'tree>) -> Option<Node<'tree>>,
{
    for index in 0..node.named_child_count() as u32 {
        let Some(child) = node.named_child(index) else {
            continue;
        };
        if let Some(found) = visit(child) {
            return Some(found);
        }
    }
    None
}

fn extract_imports(db: &mut dyn FactDatabase, file: FileId, source: &str, root: Node<'_>) {
    visit_named_descendants(root, &mut |node| {
        if node.kind() != "import_declaration" {
            return;
        }

        let mut specs = Vec::new();
        visit_named_descendants(node, &mut |descendant| {
            if descendant.kind() == "import_spec" {
                specs.push(descendant);
            }
        });

        if specs.is_empty() {
            push_import_from_node(db, file, source, node);
            return;
        }

        for spec in specs {
            push_import_from_node(db, file, source, spec);
        }
    });
}

fn push_import_from_node(db: &mut dyn FactDatabase, file: FileId, source: &str, node: Node<'_>) {
    let Some(path_node) = first_named_descendant(node, &is_go_string_literal) else {
        return;
    };
    let Some(path) = unquote_go_string_literal(source, path_node) else {
        return;
    };
    let package = import_alias(source, node, path_node);

    db.push_import(ImportFact::new(
        crate::internal_core::ImportId::from_raw(0),
        file,
        package,
        path,
        node_span(db, file, node),
        Language::Go,
    ));
}

fn import_alias(source: &str, spec: Node<'_>, path: Node<'_>) -> Option<String> {
    let raw = source.get(spec.start_byte()..path.start_byte())?.trim();
    let alias = raw
        .strip_prefix("import")
        .unwrap_or(raw)
        .trim()
        .trim_matches('(')
        .trim();
    if alias.is_empty() {
        None
    } else {
        Some(alias.to_string())
    }
}

fn unquote_go_string_literal(source: &str, node: Node<'_>) -> Option<String> {
    let text = node_text(source, node)?.trim();
    if text.len() < 2 {
        return None;
    }

    let first = text.as_bytes()[0] as char;
    let last = text.as_bytes()[text.len() - 1] as char;
    if matches!((first, last), ('"', '"') | ('`', '`')) {
        Some(text[1..text.len() - 1].to_string())
    } else {
        None
    }
}

fn is_go_string_literal(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "interpreted_string_literal" | "raw_string_literal"
    )
}

fn extract_string_literals(db: &mut dyn FactDatabase, file: FileId, source: &str, root: Node<'_>) {
    visit_named_descendants_pruned(root, &mut |node| {
        // Import paths are imports, not string literals: nothing inside an
        // import declaration is reported. Pruning the walk there answers the
        // question for every literal at once; asking `Node::parent` per
        // literal re-descends from the root of the tree for every ancestor.
        if matches!(node.kind(), "import_spec" | "import_declaration") {
            return false;
        }
        if is_go_string_literal(node)
            && let Some(value) = unquote_go_string_literal(source, node)
        {
            db.push_string_literal(StringLiteralFact::new(
                file,
                value,
                node_span(db, file, node),
                Language::Go,
            ));
        }
        true
    });
}

fn extract_functions(db: &mut dyn FactDatabase, file: FileId, source: &str, root: Node<'_>) {
    let file_path = db.path_for(file);
    visit_named_descendants(root, &mut |node| {
        if !matches!(node.kind(), "function_declaration" | "method_declaration") {
            return;
        }

        let Some(simple_name) = declaration_name(source, node) else {
            return;
        };
        let body_node = node.child_by_field_name("body");
        let name = if node.kind() == "method_declaration" {
            receiver_type_name(source, node)
                .map(|receiver| format!("{receiver}.{simple_name}"))
                .unwrap_or_else(|| simple_name.clone())
        } else {
            simple_name.clone()
        };
        let span = node_span(db, file, node);
        let is_test = is_go_test_entry(&file_path, &simple_name, node, source);
        let fact = FunctionFact::new(
            FunctionId::from_raw(0),
            file,
            name.clone(),
            span.clone(),
            Language::Go,
            is_test,
            simple_name.chars().next().is_some_and(char::is_uppercase),
            body_node
                .map(|body| go_cyclomatic_complexity(source, body))
                .unwrap_or(1),
            body_node
                .map(|body| extract_calls(source, body))
                .unwrap_or_default(),
        );
        let function_id = db.push_function(fact);

        if let Some(body) = body_node {
            extract_branches(
                db,
                file,
                function_id,
                &name,
                function_result_contains_error(source, node),
                source,
                body,
            );
        }
        if is_test && let Some(body) = body_node {
            db.push_test(go_test_fact(file, function_id, name, span, source, body));
        }
    });
}

/// Extracts typed Go structural facts: one row per named `type_spec`/`type_alias`
/// plus one row per anonymous `struct_type` occurrence that is not the body of a
/// top-level, non-grouped, non-alias declaration (those are fully described by their
/// named row, mirroring the line-anchored `^type NAME struct {` shape consumers
/// historically matched).
fn extract_go_types(db: &mut dyn FactDatabase, file: FileId, source: &str, root: Node<'_>) {
    visit_named_descendants(root, &mut |node| match node.kind() {
        "type_spec" | "type_alias" => push_named_go_type(db, file, source, node),
        "struct_type" if !is_suppressed_named_struct(node) => {
            push_anonymous_go_struct(db, file, node);
        }
        _ => {}
    });
}

fn push_named_go_type(db: &mut dyn FactDatabase, file: FileId, source: &str, spec: Node<'_>) {
    let Some(name_node) = spec.child_by_field_name("name") else {
        return;
    };
    let Some(type_node) = spec.child_by_field_name("type") else {
        return;
    };
    let Some(declaration) = spec.parent() else {
        return;
    };
    let Some(name) = node_text(source, name_node).map(str::to_string) else {
        return;
    };

    let (kind, direct_name, body_range) = go_type_shape(source, type_node);
    let fact = GoTypeDeclFact::new(
        file,
        node_span(db, file, name_node),
        Some(name),
        kind,
        spec.kind() == "type_alias",
        is_grouped_go_declaration(declaration),
        declaration
            .parent()
            .is_some_and(|grand| grand.kind() == "source_file"),
        spec.child_by_field_name("type_parameters").is_some(),
        direct_name,
        body_range,
        declaration.start_byte() as u32,
    );
    db.push_go_type(fact);
}

fn push_anonymous_go_struct(db: &mut dyn FactDatabase, file: FileId, node: Node<'_>) {
    let Some(open) = go_body_open_byte(node) else {
        return;
    };
    let end = node.end_byte() as u32;
    let fact = GoTypeDeclFact::new(
        file,
        node_span(db, file, node),
        None,
        GoTypeDeclKind::Struct,
        false,
        false,
        false,
        false,
        None,
        Some((open + 1, end.saturating_sub(1))),
        node.start_byte() as u32,
    );
    db.push_go_type(fact);
}

/// A `struct_type` directly under a top-level, non-grouped, non-alias declaration is
/// already represented by that declaration's named row, so it gets no anonymous row.
fn is_suppressed_named_struct(node: Node<'_>) -> bool {
    let Some(spec) = node.parent() else {
        return false;
    };
    if !matches!(spec.kind(), "type_spec" | "type_alias") || spec.kind() == "type_alias" {
        return false;
    }
    let Some(declaration) = spec.parent() else {
        return false;
    };
    declaration
        .parent()
        .is_some_and(|grand| grand.kind() == "source_file")
        && !is_grouped_go_declaration(declaration)
}

fn go_type_shape(
    source: &str,
    type_node: Node<'_>,
) -> (GoTypeDeclKind, Option<String>, Option<(u32, u32)>) {
    match type_node.kind() {
        "struct_type" => (GoTypeDeclKind::Struct, None, go_body_range(type_node)),
        "interface_type" => (GoTypeDeclKind::Interface, None, go_body_range(type_node)),
        _ => (
            GoTypeDeclKind::Named,
            go_direct_type_name(source, type_node),
            None,
        ),
    }
}

/// Final identifier of a named underlying type expression: `Y`, `Y.Z` -> `Z`,
/// `Y[T]` -> `Y`. Pointer, map, slice, function, and channel heads yield `None`.
fn go_direct_type_name(source: &str, type_node: Node<'_>) -> Option<String> {
    match type_node.kind() {
        "type_identifier" => node_text(source, type_node).map(str::to_string),
        "qualified_type" => type_node
            .child_by_field_name("name")
            .and_then(|name| node_text(source, name))
            .map(str::to_string),
        "parameterized_type" | "generic_type" => type_node
            .child_by_field_name("type")
            .and_then(|inner| go_direct_type_name(source, inner)),
        _ => None,
    }
}

/// Byte position of the `{` that opens a struct or interface body.
fn go_body_open_byte(node: Node<'_>) -> Option<u32> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "{" || child.kind() == "field_declaration_list" {
            return Some(child.start_byte() as u32);
        }
    }
    None
}

fn go_body_range(node: Node<'_>) -> Option<(u32, u32)> {
    let open = go_body_open_byte(node)?;
    let end = node.end_byte() as u32;
    Some((open + 1, end.saturating_sub(1)))
}

/// True when the `type_declaration` groups its specs: the first meaningful child
/// after the `type` keyword is an opening parenthesis.
fn is_grouped_go_declaration(declaration: Node<'_>) -> bool {
    let mut cursor = declaration.walk();
    let mut seen_type_keyword = false;
    for child in declaration.children(&mut cursor) {
        match child.kind() {
            "type" if !seen_type_keyword => seen_type_keyword = true,
            "comment" => {}
            "(" => return true,
            _ => return false,
        }
    }
    false
}

fn declaration_name(source: &str, node: Node<'_>) -> Option<String> {
    node.child_by_field_name("name")
        .and_then(|name| node_text(source, name))
        .map(str::to_string)
        .or_else(|| {
            first_named_descendant(node, &|child| {
                matches!(child.kind(), "identifier" | "field_identifier")
            })
            .and_then(|name| node_text(source, name))
            .map(str::to_string)
        })
}

fn receiver_type_name(source: &str, node: Node<'_>) -> Option<String> {
    let receiver = node.child_by_field_name("receiver")?;
    let receiver_text = node_text(source, receiver)?;
    let inner = receiver_text
        .trim()
        .trim_start_matches('(')
        .trim_end_matches(')')
        .trim();
    let raw_type = inner
        .split_whitespace()
        .last()
        .unwrap_or(inner)
        .trim_start_matches('*')
        .trim_start_matches('&');
    let without_package = raw_type.rsplit('.').next().unwrap_or(raw_type);
    let without_generics = without_package
        .split_once('[')
        .map(|(name, _)| name)
        .unwrap_or(without_package);

    (!without_generics.is_empty()).then(|| without_generics.to_string())
}

fn is_go_test_entry(path: &str, name: &str, node: Node<'_>, source: &str) -> bool {
    if !path.ends_with("_test.go") || node.kind() != "function_declaration" {
        return false;
    }

    let expected_parameter = if name.starts_with("Test") {
        "*testing.T"
    } else if name.starts_with("Benchmark") {
        "*testing.B"
    } else if name.starts_with("Fuzz") {
        "*testing.F"
    } else {
        return false;
    };

    let Some(parameters) = node
        .child_by_field_name("parameters")
        .or_else(|| first_named_child(node, "parameter_list"))
    else {
        return false;
    };
    let normalized = node_text(source, parameters)
        .unwrap_or_default()
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<String>();
    let Some(parameters) = normalized
        .strip_prefix('(')
        .and_then(|parameters| parameters.strip_suffix(')'))
    else {
        return false;
    };

    if parameters.contains(',') {
        return false;
    }

    parameters == expected_parameter
        || parameters
            .strip_suffix(expected_parameter)
            .is_some_and(|name| {
                !name.is_empty()
                    && name
                        .chars()
                        .all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
            })
}

fn extract_calls(source: &str, body: Node<'_>) -> Vec<String> {
    let mut calls = Vec::new();
    visit_named_descendants(body, &mut |node| {
        if node.kind() != "call_expression" {
            return;
        }
        let Some(call) = call_callee(source, node) else {
            return;
        };
        calls.push(call);
    });
    calls.sort();
    calls.dedup();
    calls
}

fn call_callee(source: &str, node: Node<'_>) -> Option<String> {
    let function_node = node
        .child_by_field_name("function")
        .or_else(|| node.named_child(0))?;
    stable_call_name(source, function_node)
}

fn stable_call_name(source: &str, node: Node<'_>) -> Option<String> {
    let text = node_text(source, node)?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("");
    if text.is_empty() || text.starts_with("func") {
        None
    } else {
        Some(text)
    }
}

fn go_test_fact(
    file: FileId,
    function: FunctionId,
    name: String,
    span: Span,
    source: &str,
    body: Node<'_>,
) -> TestFact {
    TestFact::new(
        file,
        Some(function),
        name,
        span,
        go_test_evidence_terms(source, body),
        go_assertion_count(source, body),
        go_subtest_count(source, body),
        go_subtest_literal_names(source, body),
        go_table_rows(source, body),
    )
}

fn go_subtest_count(source: &str, body: Node<'_>) -> u32 {
    let mut count = 0;
    visit_named_descendants(body, &mut |node| {
        if node.kind() == "call_expression" && call_callee(source, node).as_deref() == Some("t.Run")
        {
            count += 1;
        }
    });
    count
}

fn go_subtest_literal_names(source: &str, body: Node<'_>) -> Vec<String> {
    let mut names = Vec::new();
    visit_named_descendants(body, &mut |node| {
        if node.kind() != "call_expression" {
            return;
        }
        if call_callee(source, node).as_deref() != Some("t.Run") {
            return;
        }
        let Some(args) = node.child_by_field_name("arguments") else {
            return;
        };
        let Some(first) = args.named_child(0) else {
            return;
        };
        if let Some(name) = unquote_go_string_literal(source, first) {
            names.push(name);
        }
    });
    names
}

fn go_assertion_count(source: &str, body: Node<'_>) -> u32 {
    let mut count = 0;
    visit_named_descendants(body, &mut |node| match node.kind() {
        "call_expression"
            if call_callee(source, node).is_some_and(|callee| is_go_assertion_callee(&callee)) =>
        {
            count += 1;
        }
        "if_statement" if is_simple_assertion_condition(source, node) => {
            count += 1;
        }
        _ => {}
    });
    count
}

fn is_go_assertion_callee(callee: &str) -> bool {
    matches!(callee, "t.Fatal" | "t.Fatalf" | "t.Error" | "t.Errorf")
        || callee.starts_with("require.")
        || callee.starts_with("assert.")
}

fn is_simple_assertion_condition(source: &str, node: Node<'_>) -> bool {
    let Some(condition) = if_condition_text(source, node) else {
        return false;
    };
    let normalized = condition
        .trim()
        .trim_matches('(')
        .trim_matches(')')
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<String>();

    matches!(normalized.as_str(), "err==nil" | "err!=nil" | "got!=want")
}

fn if_condition_text<'source>(source: &'source str, node: Node<'_>) -> Option<&'source str> {
    if let Some(condition) = node.child_by_field_name("condition") {
        return node_text(source, condition);
    }

    let text = node_text(source, node)?.trim();
    let condition = text.strip_prefix("if")?.split('{').next()?.trim();
    condition.rsplit(';').next().map(str::trim)
}

fn go_table_rows(source: &str, body: Node<'_>) -> u32 {
    let mut rows = std::collections::BTreeSet::new();
    visit_named_descendants(body, &mut |node| {
        if node.kind() != "literal_value" || !is_anonymous_struct_table(source, node) {
            return;
        }

        for index in 0..node.named_child_count() as u32 {
            let Some(row) = node.named_child(index) else {
                continue;
            };
            let Some(text) = node_text(source, row).map(str::trim) else {
                continue;
            };
            if matches!(
                row.kind(),
                "literal_element" | "keyed_element" | "literal_value"
            ) && text.starts_with('{')
                && text.ends_with('}')
                && text.contains(':')
            {
                rows.insert((row.start_byte(), row.end_byte()));
            }
        }
    });
    rows.len() as u32
}

fn is_anonymous_struct_table(source: &str, literal_value: Node<'_>) -> bool {
    let Some(parent) = literal_value
        .parent()
        .filter(|parent| parent.kind() == "composite_literal")
    else {
        return false;
    };
    let Some(type_text) = source.get(parent.start_byte()..literal_value.start_byte()) else {
        return false;
    };
    let compact = type_text
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect::<String>();
    compact.contains("[]struct") || compact.contains("[...]struct")
}

fn go_test_evidence_terms(source: &str, body: Node<'_>) -> Vec<String> {
    let mut terms = std::collections::BTreeSet::new();
    visit_named_descendants(body, &mut |node| match node.kind() {
        "identifier" | "field_identifier" | "package_identifier" => {
            if let Some(text) = node_text(source, node) {
                add_identifier_evidence(&mut terms, text);
            }
        }
        "interpreted_string_literal" | "raw_string_literal" => {
            if let Some(text) = unquote_go_string_literal(source, node) {
                add_string_evidence(&mut terms, source, node, &text);
            }
        }
        "nil" => {
            terms.insert("nil".to_string());
        }
        _ => {}
    });

    visit_named_descendants(body, &mut |node| {
        if node.kind() == "if_statement"
            && if_condition_text(source, node).is_some_and(|condition| condition.contains("nil"))
        {
            terms.insert("nil".to_string());
        }
    });

    terms.into_iter().collect()
}

fn add_identifier_evidence(terms: &mut std::collections::BTreeSet<String>, text: &str) {
    let lower = text.to_ascii_lowercase();
    if is_go_evidence_word(&lower) {
        terms.insert(lower);
    }
}

fn add_string_evidence(
    terms: &mut std::collections::BTreeSet<String>,
    source: &str,
    node: Node<'_>,
    text: &str,
) {
    let words = evidence_words(text);
    let is_case_or_subtest_name = string_literal_looks_like_test_case_name(source, node);
    let has_marker = words.iter().any(|word| is_go_evidence_word(word));
    for word in words {
        if is_go_evidence_word(&word)
            || (is_case_or_subtest_name && !has_marker && !word.contains('_'))
        {
            terms.insert(word);
        }
    }
}

fn evidence_words(text: &str) -> Vec<String> {
    text.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
        .map(str::trim)
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn is_go_evidence_word(word: &str) -> bool {
    matches!(
        word,
        "allowed" | "denied" | "err" | "error" | "fail" | "invalid" | "nil"
    )
}

fn string_literal_looks_like_test_case_name(source: &str, node: Node<'_>) -> bool {
    let line_start = source[..node.start_byte()]
        .rfind('\n')
        .map(|index| index + 1)
        .unwrap_or(0);
    let prefix = &source[line_start..node.start_byte()];
    prefix.contains("name:") || prefix.contains("t.Run(")
}

fn go_cyclomatic_complexity(_source: &str, body: Node<'_>) -> u32 {
    let mut complexity = 1;
    visit_named_descendants(body, &mut |node| match node.kind() {
        "if_statement" | "for_statement" => complexity += 1,
        "expression_case" | "type_case" | "communication_case" | "default_case" => {
            complexity += 1;
        }
        "binary_expression" => complexity += boolean_operator_count(node),
        _ => {}
    });
    complexity
}

fn boolean_operator_count(node: Node<'_>) -> u32 {
    let mut count = 0;
    for index in 0..node.child_count() as u32 {
        let Some(child) = node.child(index) else {
            continue;
        };
        if matches!(child.kind(), "&&" | "||") {
            count += 1;
        }
    }
    count
}

fn visit_named_descendants<'tree, F>(node: Node<'tree>, visit: &mut F)
where
    F: FnMut(Node<'tree>),
{
    visit(node);
    for index in 0..node.named_child_count() as u32 {
        let Some(child) = node.named_child(index) else {
            continue;
        };
        visit_named_descendants(child, visit);
    }
}

/// [`visit_named_descendants`], descending below a node only when `visit`
/// returns `true` for it.
fn visit_named_descendants_pruned<'tree, F>(node: Node<'tree>, visit: &mut F)
where
    F: FnMut(Node<'tree>) -> bool,
{
    if !visit(node) {
        return;
    }
    for index in 0..node.named_child_count() as u32 {
        let Some(child) = node.named_child(index) else {
            continue;
        };
        visit_named_descendants_pruned(child, visit);
    }
}

fn first_named_child<'tree>(node: Node<'tree>, kind: &str) -> Option<Node<'tree>> {
    for index in 0..node.named_child_count() as u32 {
        let Some(child) = node.named_child(index) else {
            continue;
        };
        if child.kind() == kind {
            return Some(child);
        }
    }
    None
}

fn extract_branches(
    db: &mut dyn FactDatabase,
    file: FileId,
    function: FunctionId,
    function_name: &str,
    function_returns_error: bool,
    source: &str,
    body: Node<'_>,
) {
    visit_named_descendants(body, &mut |node| match node.kind() {
        "if_statement" => push_if_branches(
            db,
            file,
            function,
            function_name,
            function_returns_error,
            source,
            node,
        ),
        "expression_switch_statement" | "type_switch_statement" => {
            push_switch_branch(db, file, function, function_name, source, node);
        }
        "expression_case" | "type_case" | "communication_case" => push_case_branch(
            db,
            BranchTarget {
                file,
                function,
                function_name,
            },
            function_returns_error,
            source,
            node,
            "case",
        ),
        "default_case" => push_case_branch(
            db,
            BranchTarget {
                file,
                function,
                function_name,
            },
            function_returns_error,
            source,
            node,
            "default",
        ),
        "for_statement" => push_for_branch(
            db,
            file,
            function,
            function_name,
            function_returns_error,
            source,
            node,
        ),
        "select_statement" => push_select_branch(db, file, function, function_name, node),
        _ => {}
    });
}

fn push_if_branches(
    db: &mut dyn FactDatabase,
    file: FileId,
    function: FunctionId,
    function_name: &str,
    function_returns_error: bool,
    source: &str,
    node: Node<'_>,
) {
    let decision = node.child_by_field_name("condition").unwrap_or(node);
    let condition = if_condition_text(source, node)
        .or_else(|| node_text(source, decision))
        .unwrap_or("if")
        .trim()
        .to_string();
    let span = node_span(db, file, decision);
    let true_body = node
        .child_by_field_name("consequence")
        .or_else(|| node.child_by_field_name("body"));
    let false_body = node.child_by_field_name("alternative");
    let true_is_error_path = branch_body_returns_error(source, true_body, function_returns_error)
        || condition_implies_error_edge(&condition, "true");
    let false_is_error_path = branch_body_returns_error(source, false_body, function_returns_error)
        || condition_implies_error_edge(&condition, "false");
    push_branch(
        db,
        BranchTarget {
            file,
            function,
            function_name,
        },
        span.clone(),
        condition.clone(),
        "true",
        true_is_error_path,
    );
    push_branch(
        db,
        BranchTarget {
            file,
            function,
            function_name,
        },
        span,
        condition,
        "false",
        false_is_error_path,
    );
}

fn push_switch_branch(
    db: &mut dyn FactDatabase,
    file: FileId,
    function: FunctionId,
    function_name: &str,
    source: &str,
    node: Node<'_>,
) {
    let Some((start, end)) = switch_decision_range(source, node) else {
        return;
    };
    let condition = trimmed_text(source, start, end)
        .unwrap_or("switch")
        .to_string();
    let decision_span = trimmed_span(db, file, source, start, end);
    push_branch(
        db,
        BranchTarget {
            file,
            function,
            function_name,
        },
        decision_span,
        condition.clone(),
        "switch",
        is_go_error_path_heuristic(source, &condition, Some(node), false),
    );
}

fn push_case_branch(
    db: &mut dyn FactDatabase,
    target: BranchTarget<'_>,
    function_returns_error: bool,
    source: &str,
    node: Node<'_>,
    edge_label: &str,
) {
    let (start, end) = if edge_label == "default" {
        (node.start_byte(), node.end_byte())
    } else {
        case_header_range(source, node)
    };
    let condition = if edge_label == "default" {
        "default".to_string()
    } else {
        trimmed_text(source, start, end)
            .unwrap_or("case")
            .to_string()
    };
    let decision_span = trimmed_span(db, target.file, source, start, end);
    push_branch(
        db,
        target,
        decision_span,
        condition.clone(),
        edge_label,
        is_go_error_path_heuristic(source, &condition, Some(node), function_returns_error),
    );
}

fn push_for_branch(
    db: &mut dyn FactDatabase,
    file: FileId,
    function: FunctionId,
    function_name: &str,
    function_returns_error: bool,
    source: &str,
    node: Node<'_>,
) {
    if let Some(range) = direct_range_clause(node) {
        let condition = node_text(source, range)
            .unwrap_or("range")
            .trim()
            .to_string();
        let decision_span = node_span(db, file, range);
        push_branch(
            db,
            BranchTarget {
                file,
                function,
                function_name,
            },
            decision_span,
            condition.clone(),
            "range",
            is_go_error_path_heuristic(source, &condition, Some(node), function_returns_error),
        );
        return;
    }

    let (start, end) = statement_header_range(source, node);
    let condition = trimmed_text(source, start, end)
        .unwrap_or("for")
        .to_string();
    let decision_span = trimmed_span(db, file, source, start, end);
    push_branch(
        db,
        BranchTarget {
            file,
            function,
            function_name,
        },
        decision_span,
        condition.clone(),
        "loop",
        is_go_error_path_heuristic(source, &condition, Some(node), function_returns_error),
    );
}

fn direct_range_clause(node: Node<'_>) -> Option<Node<'_>> {
    node.child_by_field_name("clause")
        .filter(|child| child.kind() == "range_clause")
        .or_else(|| first_named_child(node, "range_clause"))
}

fn push_select_branch(
    db: &mut dyn FactDatabase,
    file: FileId,
    function: FunctionId,
    function_name: &str,
    node: Node<'_>,
) {
    let end = node.start_byte().saturating_add("select".len());
    let decision_span = indexed_span(db, file, node.start_byte(), end);
    push_branch(
        db,
        BranchTarget {
            file,
            function,
            function_name,
        },
        decision_span,
        "select".to_string(),
        "select",
        false,
    );
}

fn switch_decision_range(source: &str, node: Node<'_>) -> Option<(usize, usize)> {
    if node.kind() == "expression_switch_statement"
        && let Some(value) = node.child_by_field_name("value")
    {
        return Some((value.start_byte(), value.end_byte()));
    }

    let (start, end) = statement_header_range(source, node);
    let header = source.get(start..end)?;
    let switch_offset = header.find("switch")? + "switch".len();
    let after_switch = start + switch_offset;
    let rest = source.get(after_switch..end)?;
    let leading = rest.len() - rest.trim_start().len();
    let decision_start = after_switch + leading;
    let trimmed_rest = source.get(decision_start..end)?.trim_end();
    if trimmed_rest.is_empty() {
        return Some((start, end));
    }
    Some((decision_start, decision_start + trimmed_rest.len()))
}

fn case_header_range(source: &str, node: Node<'_>) -> (usize, usize) {
    if let Some(case_text) = source.get(node.start_byte()..node.end_byte())
        && let Some(colon_offset) = case_delimiter_colon(case_text)
    {
        return (node.start_byte(), node.start_byte() + colon_offset + 1);
    }

    let Some(after_node) = source.get(node.end_byte()..node.end_byte().saturating_add(16)) else {
        return (node.start_byte(), node.end_byte());
    };
    let colon_offset = after_node.find(':').filter(|offset| {
        after_node[..*offset]
            .chars()
            .all(|character| character.is_whitespace())
    });

    let end = colon_offset
        .map(|offset| node.end_byte() + offset + 1)
        .unwrap_or_else(|| node.end_byte());
    (node.start_byte(), end)
}

fn case_delimiter_colon(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut paren_depth = 0_u32;
    let mut bracket_depth = 0_u32;
    let mut brace_depth = 0_u32;

    while index < bytes.len() {
        match bytes[index] {
            b'"' | b'\'' => index = skip_quoted_literal(bytes, index)?,
            b'`' => index = skip_raw_string_literal(bytes, index)?,
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b':' if paren_depth == 0
                && bracket_depth == 0
                && brace_depth == 0
                && bytes.get(index + 1) != Some(&b'=') =>
            {
                return Some(index);
            }
            _ => {}
        }
        index += 1;
    }
    None
}

fn skip_quoted_literal(bytes: &[u8], start: usize) -> Option<usize> {
    let quote = *bytes.get(start)?;
    let mut index = start + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            byte if byte == quote => return Some(index),
            _ => index += 1,
        }
    }
    None
}

fn skip_raw_string_literal(bytes: &[u8], start: usize) -> Option<usize> {
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == b'`' {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn statement_header_range(source: &str, node: Node<'_>) -> (usize, usize) {
    let body_start = node
        .child_by_field_name("body")
        .map(|body| body.start_byte())
        .or_else(|| {
            source
                .get(node.start_byte()..node.end_byte())
                .and_then(|text| text.find('{'))
                .map(|offset| node.start_byte() + offset)
        })
        .unwrap_or_else(|| node.end_byte());

    (node.start_byte(), body_start)
}

fn trimmed_text(source: &str, start: usize, end: usize) -> Option<&str> {
    source.get(start..end).map(str::trim)
}

fn trimmed_span(
    db: &dyn FactDatabase,
    file: FileId,
    source: &str,
    start: usize,
    end: usize,
) -> Span {
    let Some(text) = source.get(start..end) else {
        return indexed_span(db, file, start, end);
    };
    let leading = text.len() - text.trim_start().len();
    let trailing = text.len() - text.trim_end().len();
    indexed_span(db, file, start + leading, end - trailing)
}

#[derive(Clone, Copy)]
struct BranchTarget<'name> {
    file: FileId,
    function: FunctionId,
    function_name: &'name str,
}

fn push_branch(
    db: &mut dyn FactDatabase,
    target: BranchTarget<'_>,
    decision_span: Span,
    condition_text: String,
    edge_label: &str,
    is_error_path: bool,
) -> BranchId {
    let start_line = decision_span.start_line.to_string();
    let start_col = decision_span.start_col.to_string();
    let normalized_condition = normalize_branch_condition(&condition_text);
    let stable_fingerprint = fingerprint(&[
        &db.path_for(target.file),
        target.function_name,
        &start_line,
        &start_col,
        &normalized_condition,
        edge_label,
    ]);
    db.push_branch(BranchObligation::new(
        BranchId::from_raw(0),
        Some(target.function),
        target.file,
        decision_span,
        condition_text,
        edge_label.to_string(),
        is_error_path,
        stable_fingerprint,
    ))
}

fn normalize_branch_condition(condition_text: &str) -> String {
    condition_text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn function_result_contains_error(source: &str, node: Node<'_>) -> bool {
    if node
        .child_by_field_name("result")
        .and_then(|result| node_text(source, result))
        .is_some_and(contains_error_word)
    {
        return true;
    }

    let (start, end) = statement_header_range(source, node);
    let Some(header) = trimmed_text(source, start, end) else {
        return false;
    };
    header
        .rsplit_once(')')
        .is_some_and(|(_, result)| contains_error_word(result))
}

// Syntax-only heuristic: this flags obvious Go error branches, not exact path coverage.
fn is_go_error_path_heuristic(
    source: &str,
    condition_text: &str,
    branch_node: Option<Node<'_>>,
    function_returns_error: bool,
) -> bool {
    condition_implies_error_edge(condition_text, "true")
        || branch_body_returns_error(source, branch_node, function_returns_error)
}

fn condition_implies_error_edge(condition_text: &str, edge_label: &str) -> bool {
    let compact = condition_text
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    match edge_label {
        "true" => {
            compact.contains("err!=nil")
                || compact.contains("errors.is(")
                || compact.contains("errors.as(")
                || condition_text.to_ascii_lowercase().contains("error")
        }
        "false" => compact.contains("err==nil"),
        _ => false,
    }
}

fn branch_body_returns_error(
    source: &str,
    branch_node: Option<Node<'_>>,
    function_returns_error: bool,
) -> bool {
    function_returns_error
        && branch_node.is_some_and(|node| subtree_returns_error_looking_value(source, node))
}

fn subtree_returns_error_looking_value(source: &str, node: Node<'_>) -> bool {
    let mut returns_error = false;
    visit_named_descendants(node, &mut |descendant| {
        if returns_error || descendant.kind() != "return_statement" {
            return;
        }
        returns_error = return_statement_looks_error(source, descendant);
    });
    returns_error
}

fn return_statement_looks_error(source: &str, node: Node<'_>) -> bool {
    let Some(returned) = node_text(source, node)
        .map(str::trim)
        .and_then(|text| text.strip_prefix("return"))
        .map(str::trim)
    else {
        return false;
    };

    returned
        .split(',')
        .map(str::trim)
        .any(error_value_looks_error)
}

fn error_value_looks_error(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    let trimmed = lower.trim_matches(|character: char| !character.is_ascii_alphanumeric());
    !matches!(trimmed, "" | "nil" | "true" | "false")
        && (trimmed == "err"
            || trimmed.starts_with("err")
            || trimmed.contains("error")
            || trimmed.contains("errors.")
            || trimmed.contains("fmt.errorf"))
}

fn contains_error_word(text: &str) -> bool {
    text.split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
        .any(|word| word == "error")
}
