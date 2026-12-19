//! Shared JSX traversal for function discovery and call-site selection.
use oxc_ast::ast::{Expression, JSXAttributeItem, JSXAttributeValue, JSXChild, JSXElement};

pub(super) fn is_event(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .and_then(|s| s.as_bytes().first())
        .is_some_and(u8::is_ascii_uppercase)
}

/// A component invocation or an intrinsic element that may schedule an
/// event handler. Plain markup does not need a synthetic call site.
pub(in crate::ts) fn is_callsite(opening: &oxc_ast::ast::JSXOpeningElement<'_>) -> bool {
    use oxc_ast::ast::{JSXAttributeName, JSXElementName};

    let Some(app) =
        super::constraints::platform::embedded().and_then(|platform| platform.app.as_ref())
    else {
        return false;
    };
    matches!(
        opening.name,
        JSXElementName::IdentifierReference(_)
            | JSXElementName::MemberExpression(_)
            | JSXElementName::ThisExpression(_)
    ) || opening.attributes.iter().any(|attr| match attr {
        JSXAttributeItem::SpreadAttribute(_) => true,
        JSXAttributeItem::Attribute(attr) => matches!(&attr.name,
            JSXAttributeName::Identifier(id)
                if is_event(&id.name, &app.jsx_event_prefix)
        ),
    })
}

/// Yield each expression directly embedded in markup. The enclosing
/// collector owns recursion into expression bodies, including further JSX.
pub(super) fn expressions<'a>(jsx: &'a Expression<'a>, mut visit: impl FnMut(&'a Expression<'a>)) {
    match jsx {
        Expression::JSXElement(node) => element(node, &mut visit),
        Expression::JSXFragment(node) => children(&node.children, &mut visit),
        _ => {}
    }
}

fn element<'a>(node: &'a JSXElement<'a>, visit: &mut impl FnMut(&'a Expression<'a>)) {
    for attribute in &node.opening_element.attributes {
        match attribute {
            JSXAttributeItem::SpreadAttribute(spread) => visit(&spread.argument),
            JSXAttributeItem::Attribute(attr) => match &attr.value {
                Some(JSXAttributeValue::ExpressionContainer(container)) => {
                    if let Some(expr) = container.expression.as_expression() {
                        visit(expr);
                    }
                }
                Some(JSXAttributeValue::Element(nested)) => element(nested, visit),
                Some(JSXAttributeValue::Fragment(fragment)) => children(&fragment.children, visit),
                _ => {}
            },
        }
    }
    children(&node.children, visit);
}

fn children<'a>(nodes: &'a [JSXChild<'a>], visit: &mut impl FnMut(&'a Expression<'a>)) {
    for node in nodes {
        match node {
            JSXChild::Element(nested) => element(nested, visit),
            JSXChild::Fragment(fragment) => children(&fragment.children, visit),
            JSXChild::ExpressionContainer(container) => {
                if let Some(expr) = container.expression.as_expression() {
                    visit(expr);
                }
            }
            JSXChild::Spread(spread) => visit(&spread.expression),
            JSXChild::Text(_) => {}
        }
    }
}

/// Classic JSX invokes a lexical factory. Its name is implicit in the
/// syntax, so the parser does not produce an identifier reference for it.
#[derive(Default)]
pub(super) struct Runtime<'a> {
    pub(super) factories: Vec<&'a str>,
    pub(super) fragments: Vec<&'a str>,
}

impl<'a> Runtime<'a> {
    pub(super) fn read(program: &oxc_ast::ast::Program<'_>, source: &'a str) -> Self {
        if !program.source_type.is_jsx() {
            return Self::default();
        }
        // Classic transforms differ on line comments, case and whether
        // the first or last directive wins. Keep the lexical default too.
        let mut runtime = Self {
            factories: vec!["React.createElement"],
            fragments: vec!["React.Fragment"],
        };
        // Babel also considers directives after imports or even after
        // the JSX expression. TypeScript only reads leading comments.
        for comment in &program.comments {
            let text = comment.content_span().source_text(source);
            for directive in text.split('@').skip(1) {
                let mut words = directive.split_whitespace();
                let (Some(name), Some(path)) = (words.next(), words.next()) else {
                    continue;
                };
                let paths = if name.eq_ignore_ascii_case("jsx") {
                    &mut runtime.factories
                } else if name.eq_ignore_ascii_case("jsxFrag") {
                    &mut runtime.fragments
                } else {
                    continue;
                };
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
        runtime
    }
}

pub(super) enum Binding {
    Receiver,
    Local(oxc_semantic::SymbolId),
}

pub(super) fn bindings(
    path: &str,
    scoping: &oxc_semantic::Scoping,
    nodes: &oxc_semantic::AstNodes<'_>,
    node: oxc_semantic::NodeId,
) -> Vec<Binding> {
    use oxc_ast::AstKind;
    use oxc_span::GetSpan;

    let name = path.split_once('.').map_or(path, |(root, _)| root);
    if name == "this" {
        return vec![Binding::Receiver];
    }
    let mut bindings = Vec::new();
    let site = nodes.get_node(node);
    // The transform inserts a value reference. Type declarations have no
    // runtime binding, and parameter defaults run outside the body scope.
    for scope in scoping.scope_ancestors(site.scope_id()) {
        let Some(symbol) = scoping.get_binding(scope, name.into()) else {
            continue;
        };
        let flags = scoping.symbol_flags(symbol);
        if !flags.is_value() || flags.is_ambient() || flags.is_type_import() {
            continue;
        }
        let declaration = scoping.symbol_span(symbol);
        let hidden = match nodes.kind(scoping.get_node_id(scope)) {
            AstKind::Function(f) => {
                super::in_parameter_decorator(f, site.span())
                    || (f.params.span.contains_inclusive(site.span())
                        && f.body
                            .as_ref()
                            .is_some_and(|body| body.span.contains_inclusive(declaration)))
            }
            AstKind::ArrowFunctionExpression(f) => {
                f.params.span.contains_inclusive(site.span())
                    && f.body.span.contains_inclusive(declaration)
            }
            _ => false,
        };
        if hidden {
            continue;
        }
        bindings.push(Binding::Local(symbol));
        // TypeScript can erase const enums and namespaces containing only
        // such enums. Oxc counts both as values even without preservation.
        // Keep the outer candidate too unless a runtime binding stops lookup.
        let may_disappear = flags.is_const_enum()
            || ((flags.is_value_module() || flags.is_function())
                && scoping
                    .symbol_declarations(symbol)
                    .all(|id| match nodes.kind(id) {
                        AstKind::TSModuleDeclaration(_) => true,
                        AstKind::Function(f) => f.body.is_none(),
                        _ => false,
                    }));
        if !may_disappear {
            break;
        }
    }
    bindings
}
