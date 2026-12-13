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
