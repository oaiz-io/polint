//! JSX creates a value for an outside runtime. A scheduled component or
//! handler can receive values from that runtime, and its result is not the
//! JSX expression's value.
use super::*;
use oxc_ast::ast::{
    JSXAttributeItem, JSXAttributeName, JSXAttributeValue, JSXChild, JSXElement, JSXElementName,
    JSXMemberExpression, JSXMemberExpressionObject,
};

impl Lowerer<'_> {
    fn jsx_member(&mut self, member: &JSXMemberExpression<'_>) -> FlowVar {
        let base = match &member.object {
            JSXMemberExpressionObject::IdentifierReference(id) => {
                self.reference_local(id).unwrap_or(FlowVar::Open)
            }
            JSXMemberExpressionObject::MemberExpression(member) => self.jsx_member(member),
            JSXMemberExpressionObject::ThisExpression(_) => self.this(),
        };
        self.load(base, format!("exact:{}", member.property.name).into())
    }

    fn schedule(&mut self, site: FlowSpan, callee: FlowVar, args: Vec<FlowVar>, model: &str) {
        self.sink(callee);
        if matches!(callee, FlowVar::Open | FlowVar::Prim) {
            return;
        }
        let result = self.temp();
        self.flows.calls.push(FlowCall {
            site,
            callee,
            arguments: args,
            result,
            model: Some(model.into()),
            receiver: None,
            spread_from: None,
            constructs: None,
            construct: false,
        });
    }

    pub(super) fn jsx_element(&mut self, element: &JSXElement<'_>) -> FlowVar {
        let opening = &element.opening_element;
        let site = flow_span(opening.span);
        let app = crate::ts::constraints::platform::embedded().and_then(|p| p.app.as_ref());
        let component = match &opening.name {
            JSXElementName::IdentifierReference(id) => self.reference_local(id),
            JSXElementName::MemberExpression(member) => Some(self.jsx_member(member)),
            JSXElementName::ThisExpression(_) => Some(self.this()),
            _ => None,
        };
        let modeled = crate::ts::jsx::is_callsite(opening);
        // A local JSX factory receives the tag itself before props and
        // children. It can replace methods on any of those inputs.
        if let Some(component) = component {
            self.consume(component);
        }
        let mut props = None;
        for attr in &opening.attributes {
            let (name, value) = match attr {
                JSXAttributeItem::Attribute(attr) => {
                    let name = match &attr.name {
                        JSXAttributeName::Identifier(id) => id.name.as_str(),
                        _ => "",
                    };
                    let value = match &attr.value {
                        Some(JSXAttributeValue::ExpressionContainer(expr)) => expr
                            .expression
                            .as_expression()
                            .map_or(FlowVar::Prim, |e| self.expression(e)),
                        Some(JSXAttributeValue::Element(child)) => self.jsx_element(child),
                        Some(JSXAttributeValue::Fragment(f)) => self.jsx_children(&f.children),
                        _ => FlowVar::Prim,
                    };
                    (name, value)
                }
                JSXAttributeItem::SpreadAttribute(spread) => {
                    let value = self.expression(&spread.argument);
                    self.consume(value);
                    for (field, values) in self.spread_fields(value) {
                        if let Some(name) = field.strip_prefix("exact:") {
                            for value in values {
                                self.jsx_prop(site, name, value, &mut props);
                            }
                        }
                    }
                    continue;
                }
            };
            self.consume(value);
            if modeled {
                self.jsx_prop(site, name, value, &mut props);
            }
        }
        if let (Some(component), Some(app)) = (component, app) {
            self.schedule(
                site,
                component,
                props.into_iter().collect(),
                &app.jsx_component,
            );
        }
        self.jsx_children(&element.children)
    }

    fn jsx_prop(
        &mut self,
        site: FlowSpan,
        name: &str,
        value: FlowVar,
        props: &mut Option<FlowVar>,
    ) {
        let Some(app) = crate::ts::constraints::platform::embedded().and_then(|p| p.app.as_ref())
        else {
            return;
        };
        if crate::ts::jsx::is_event(name, &app.jsx_event_prefix) {
            self.schedule(site, value, Vec::new(), &app.jsx_event);
        } else if app
            .callbacks
            .iter()
            .flat_map(|c| &c.paths)
            .any(|p| !p.is_empty() && p == name)
        {
            let base = *props.get_or_insert_with(|| {
                let dst = self.temp();
                self.flows.rows.push(FlowRow::Alloc {
                    dst,
                    object: FlowObject::Site(site),
                });
                dst
            });
            self.store(base, format!("exact:{name}").into(), value);
        }
    }

    pub(super) fn jsx_children(&mut self, children: &[JSXChild<'_>]) -> FlowVar {
        for child in children {
            let value = match child {
                JSXChild::Element(child) => self.jsx_element(child),
                JSXChild::Fragment(f) => self.jsx_children(&f.children),
                JSXChild::ExpressionContainer(expr) => expr
                    .expression
                    .as_expression()
                    .map_or(FlowVar::Prim, |e| self.expression(e)),
                JSXChild::Spread(spread) => self.expression(&spread.expression),
                JSXChild::Text(_) => continue,
            };
            self.consume(value);
        }
        FlowVar::Open
    }
}
