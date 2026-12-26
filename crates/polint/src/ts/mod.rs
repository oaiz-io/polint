//! TypeScript / JavaScript (Oxc) frontend: discover TS/JS files, parse in parallel,
//! merge facts and parser diagnostics into a host [`crate::analysis_api::FactDatabase`],
//! with optional disk cache via [`crate::analysis_api::AnalysisCache`].

#[cfg(feature = "lang-typescript")]
mod adapter;
#[cfg(feature = "lang-typescript")]
pub(crate) use adapter::visit_ts_module_requests;
#[cfg(feature = "lang-typescript")]
mod assignment;
#[cfg(not(feature = "lang-typescript"))]
mod unavailable;
#[cfg(not(feature = "lang-typescript"))]
pub use unavailable::semantic_graph;
pub mod binding;
pub(crate) mod constraints;
pub mod error;
#[cfg(feature = "lang-typescript")]
pub(crate) mod flow;
mod frontend;
mod hash;
pub mod ids;
pub mod inventory;
#[cfg(feature = "lang-typescript")]
mod jsx;
mod local_db;
#[cfg(feature = "lang-typescript")]
mod mir;
pub mod module_graph;
#[cfg(feature = "lang-typescript")]
#[doc(hidden)]
pub use mir::lower_ts_mir;
#[cfg(feature = "lang-typescript")]
mod nesting;
pub mod object_model;
#[cfg(feature = "lang-typescript")]
pub mod parse;
pub mod points_to;
pub mod scope;
#[cfg(feature = "lang-typescript")]
mod sealed_bindings;
#[cfg(feature = "lang-typescript")]
pub mod semantic_graph;
pub(crate) mod semantic_graph_build;
#[cfg(feature = "lang-typescript")]
pub mod spans;
#[cfg(feature = "lang-typescript")]
pub mod symbol_graph;
pub mod syntax_store;
pub(crate) mod tsconfig_chain;
pub(crate) mod types;

use std::cell::RefCell;
use std::sync::Arc;

use crate::frontend_repo_fs as repo_fs;
use crate::internal_core::{StableKeyId, StableKeyInterner};

#[cfg(all(test, feature = "lang-typescript"))]
mod test_cache;
#[cfg(all(test, feature = "lang-typescript"))]
mod tests;
// `direct_call_tests` runs the full test pipeline, which requires both languages.
#[cfg(all(test, feature = "lang-go", feature = "lang-typescript"))]
mod direct_call_tests;
#[cfg(all(test, feature = "lang-typescript"))]
mod exact_claim_soundness_tests;
#[cfg(all(test, feature = "lang-typescript"))]
mod method_call_tests;
#[cfg(all(test, feature = "lang-typescript"))]
mod package_graph_composition_tests;
#[cfg(all(test, feature = "lang-typescript"))]
mod package_graph_corrections_tests;

thread_local! {
    static FRONTEND_STABLE_KEYS: RefCell<Option<StableKeyInterner>> = const { RefCell::new(None) };
}

struct FrontendStableKeysGuard {
    previous: Option<StableKeyInterner>,
}

impl Drop for FrontendStableKeysGuard {
    fn drop(&mut self) {
        FRONTEND_STABLE_KEYS.with(|slot| {
            slot.replace(self.previous.take());
        });
    }
}

pub fn with_frontend_stable_keys<T>(
    interner: &StableKeyInterner,
    operation: impl FnOnce() -> T,
) -> T {
    let previous = FRONTEND_STABLE_KEYS.with(|slot| slot.replace(Some(interner.clone())));
    let _guard = FrontendStableKeysGuard { previous };
    operation()
}

pub fn intern_frontend_stable_key(key: String) -> StableKeyId {
    FRONTEND_STABLE_KEYS.with(|slot| {
        slot.borrow()
            .as_ref()
            .expect("TS frontend extraction requires a stable-key interner")
            .intern(key)
    })
}

pub fn resolve_frontend_stable_key(key: StableKeyId) -> Arc<str> {
    FRONTEND_STABLE_KEYS.with(|slot| {
        slot.borrow()
            .as_ref()
            .expect("TS frontend extraction requires a stable-key interner")
            .resolve(key)
    })
}

#[cfg(feature = "lang-typescript")]
pub use parse::{PARSER_RECOVERY_CONSTRUCT, parse_ts_file};

pub use crate::analysis_api::{anonymous_callable_name, is_anonymous_callable_name};
/// Re-export for `polint::_bench::ts`; production callers use the plan-aware entrypoint.
#[cfg(feature = "lang-typescript")]
#[allow(unreachable_pub, unused_imports)]
pub use adapter::analyze_with_options;
#[cfg(feature = "lang-typescript")]
#[allow(unused_imports)]
pub use adapter::{
    DYNAMIC_IMPORT_SPECIFIER, analyze_files_with_plan_options_and_cache_stats,
    analyze_with_plan_options, analyze_with_plan_options_and_cache_stats, class_callable_name,
};
#[cfg(all(test, feature = "lang-typescript"))]
pub(crate) use adapter::{analyze, analyze_with_cache};
#[cfg(feature = "lang-typescript")]
pub(crate) use adapter::{class_method_function_span, object_method_function_span};

/// Enum member expressions run in declaration order, including in an
/// exported enum. Ambient declarations have no runtime initialization.
#[cfg(feature = "lang-typescript")]
fn runtime_enum_members<'a, 'ast>(
    statement: &'a oxc_ast::ast::Statement<'ast>,
) -> Option<impl Iterator<Item = &'a oxc_ast::ast::TSEnumMember<'ast>>> {
    use oxc_ast::ast::{Declaration, Statement};

    let declaration = match statement {
        Statement::TSEnumDeclaration(declaration) => declaration,
        Statement::ExportNamedDeclaration(export) => match &export.declaration {
            Some(Declaration::TSEnumDeclaration(declaration)) => declaration,
            _ => return None,
        },
        _ => return None,
    };
    Some(
        declaration
            .body
            .members
            .iter()
            .filter(move |_| !declaration.declare),
    )
}

/// Legacy TypeScript evaluates parameter decorators when defining the class,
/// including decorators on rest parameters. Defaults run at invocation.
#[cfg(feature = "lang-typescript")]
fn parameter_decorators<'a, 'ast>(
    params: &'a oxc_ast::ast::FormalParameters<'ast>,
) -> impl Iterator<Item = &'a oxc_ast::ast::Decorator<'ast>> {
    params
        .items
        .iter()
        .flat_map(|param| &param.decorators)
        .chain(params.rest.iter().flat_map(|rest| &rest.decorators))
}

#[cfg(feature = "lang-typescript")]
fn erased_class_member(member: &oxc_ast::ast::ClassElement<'_>) -> bool {
    member.is_abstract()
        || member.is_ts_empty_body_function()
        || matches!(member, oxc_ast::ast::ClassElement::PropertyDefinition(p) if p.declare)
}

/// Keep the frontend and MIR walks aligned for closures evaluated while
/// defining a class. Member bodies and field initializers have their own walk.
#[cfg(feature = "lang-typescript")]
fn visit_class_definition_expressions<'a, 'ast>(
    class: &'a oxc_ast::ast::Class<'ast>,
    mut visit: impl FnMut(&'a oxc_ast::ast::Expression<'ast>),
) {
    for decorator in &class.decorators {
        visit(&decorator.expression);
    }
    if let Some(parent) = &class.super_class {
        visit(parent);
    }
    for member in &class.body.body {
        visit_member_definition_expressions(member, &mut visit);
    }
}

/// Legacy emit can retain decorators and the key used to apply them
/// even if the corresponding member has no runtime definition.
#[cfg(feature = "lang-typescript")]
fn visit_member_definition_expressions<'a, 'ast>(
    member: &'a oxc_ast::ast::ClassElement<'ast>,
    mut visit: impl FnMut(&'a oxc_ast::ast::Expression<'ast>),
) {
    use oxc_ast::ast::ClassElement;
    if erased_class_member(member) && !member.has_decorator() {
        return;
    }
    let (key, computed, decorators) = match member {
        ClassElement::MethodDefinition(m) => (&m.key, m.computed, &m.decorators),
        ClassElement::PropertyDefinition(p) => (&p.key, p.computed, &p.decorators),
        ClassElement::AccessorProperty(p) => (&p.key, p.computed, &p.decorators),
        _ => return,
    };
    for d in decorators {
        visit(&d.expression);
    }
    if computed && let Some(expr) = key.as_expression() {
        visit(expr);
    }
    if let ClassElement::MethodDefinition(method) = member {
        for d in parameter_decorators(&method.value.params) {
            visit(&d.expression);
        }
    }
}

#[cfg(feature = "lang-typescript")]
fn in_parameter_decorator(function: &oxc_ast::ast::Function<'_>, span: oxc_span::Span) -> bool {
    function.params.span.contains_inclusive(span)
        && parameter_decorators(&function.params).any(|d| d.span.contains_inclusive(span))
}

/// Parameter decorators run outside the decorated method. Skip its bindings
/// when the syntax scope resolves a decorator reference to a method local.
#[cfg(feature = "lang-typescript")]
fn reference_symbol(
    scoping: &oxc_semantic::Scoping,
    nodes: &oxc_semantic::AstNodes<'_>,
    id: &oxc_ast::ast::IdentifierReference<'_>,
) -> Option<oxc_semantic::SymbolId> {
    let mut symbol = scoping.get_reference(id.reference_id.get()?).symbol_id()?;
    loop {
        let scope = scoping.symbol_scope_id(symbol);
        if !matches!(nodes.kind(scoping.get_node_id(scope)), oxc_ast::AstKind::Function(f)
            if in_parameter_decorator(f, id.span))
        {
            return Some(symbol);
        }
        symbol = scoping.find_binding(scoping.scope_parent_id(scope)?, id.name)?;
    }
}

pub use frontend::{FAMILY_TYPESCRIPT_JAVASCRIPT, TS_FRONTEND_PROFILE, TsJsFrontend};
pub use syntax_store::{TS_SYNTAX_STORE_FAMILY, TsSyntaxStore};
