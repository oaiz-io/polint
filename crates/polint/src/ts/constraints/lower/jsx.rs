//! JSX creates a value for an outside runtime. A scheduled component or
//! handler can receive values from that runtime, and its result is not the
//! JSX expression's value.
use super::*;
use oxc_ast::ast::{
    JSXAttributeItem, JSXAttributeName, JSXAttributeValue, JSXChild, JSXElement, JSXElementName,
    JSXFragment, JSXMemberExpression, JSXMemberExpressionObject,
};

/// JSX text is raw in Oxc. TypeScript trims before decoding references,
/// whereas Babel can turn a numeric reference into indentation first.
/// Only whitespace containing a line break can disappear entirely.
fn optional_indentation(mut raw: &str) -> bool {
    let mut multiline = false;
    while let Some(c) = raw.chars().next() {
        raw = &raw[c.len_utf8()..];
        let c = if c == '&' {
            let Some((entity, rest)) = raw.split_once(';') else {
                return false;
            };
            raw = rest;
            match entity {
                "nbsp" => '\u{a0}',
                "Tab" => '\t',
                "NewLine" => '\n',
                _ => {
                    let Some(number) = entity.strip_prefix('#') else {
                        return false;
                    };
                    let code = match number.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16),
                        None => number.parse(),
                    };
                    let Some(decoded) = code.ok().and_then(char::from_u32) else {
                        return false;
                    };
                    decoded
                }
            }
        } else {
            c
        };
        if !c.is_whitespace() && !matches!(c, '\u{200b}' | '\u{feff}') {
            return false;
        }
        multiline |= matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}');
    }
    multiline
}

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

    fn jsx_path(
        &mut self,
        node: oxc_semantic::NodeId,
        path: &str,
    ) -> Option<(FlowVar, Option<FlowVar>)> {
        use crate::ts::jsx::Binding;
        let mut root = None;
        for binding in crate::ts::jsx::bindings(path, self.scoping, self.nodes, node) {
            let candidate = match binding {
                Binding::Receiver => self.this(),
                Binding::Local(symbol) => self.local(symbol),
            };
            root = Some(match root {
                Some(other) => self.join(other, candidate),
                None => candidate,
            });
        }
        let mut value = root?;
        let mut receiver = None;
        for name in path.split('.').skip(1) {
            receiver = Some(value);
            value = self.load(value, format!("exact:{name}").into());
        }
        Some((value, receiver))
    }

    fn jsx_alternatives(
        &mut self,
        node: oxc_semantic::NodeId,
        paths: &[&str],
    ) -> Option<(FlowVar, Option<FlowVar>)> {
        let mut result = None;
        for path in paths {
            let Some((value, receiver)) = self.jsx_path(node, path) else {
                continue;
            };
            result = Some(match result {
                None => (value, receiver),
                Some((other, base)) => {
                    let this = match (receiver, base) {
                        (None, None) => None,
                        (a, b) => {
                            Some(self.join(a.unwrap_or(FlowVar::Open), b.unwrap_or(FlowVar::Open)))
                        }
                    };
                    (self.join(value, other), this)
                }
            });
        }
        result
    }

    /// The classic transform passes (tag, props, ...children). Keep the
    /// factory separate from the renderer's possible later callbacks.
    fn jsx_factory(&mut self, node: oxc_semantic::NodeId, site: FlowSpan) -> Option<FlowCall> {
        let app = crate::ts::constraints::platform::embedded()?.app.as_ref()?;
        let (callee, receiver) = self.jsx_alternatives(node, &self.jsx.factories)?;
        Some(FlowCall {
            site,
            callee,
            receiver,
            arguments: Vec::new(),
            result: self.temp(),
            model: Some(app.jsx_factory.as_str().into()),
            spread_from: None,
            constructs: None,
            construct: false,
        })
    }

    pub(super) fn jsx_fragment(&mut self, fragment: &JSXFragment<'_>) -> FlowVar {
        let node = fragment.node_id.get();
        let mut factory = self.jsx_factory(node, flow_span(fragment.opening_fragment.span));
        if let Some(call) = &mut factory {
            let tag = self
                .jsx_alternatives(node, &self.jsx.fragments)
                .map_or(FlowVar::Open, |(tag, _)| tag);
            self.consume(tag);
            call.arguments.extend([tag, FlowVar::Prim]);
        }
        self.jsx_children(&fragment.children, factory)
    }

    fn jsx_props(&mut self, site: FlowSpan) -> FlowVar {
        let dst = self.temp();
        self.flows.rows.push(FlowRow::Alloc {
            dst,
            object: FlowObject::Site(site),
        });
        dst
    }

    pub(super) fn jsx_element(&mut self, element: &JSXElement<'_>) -> FlowVar {
        let opening = &element.opening_element;
        let site = flow_span(opening.span);
        let app = crate::ts::constraints::platform::embedded().and_then(|p| p.app.as_ref());
        let mut factory = self.jsx_factory(element.node_id.get(), site);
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
        let mut props =
            (factory.is_some() && !opening.attributes.is_empty()).then(|| self.jsx_props(site));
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
                        Some(JSXAttributeValue::Fragment(f)) => self.jsx_fragment(f),
                        _ => FlowVar::Prim,
                    };
                    (name, value)
                }
                JSXAttributeItem::SpreadAttribute(spread) => {
                    let value = self.expression(&spread.argument);
                    self.consume(value);
                    if factory.is_some()
                        && let Some(base) = props
                    {
                        self.store(base, SNAPSHOT_SOURCE.into(), value);
                        self.rewrite(base);
                    }
                    for (field, values) in self.spread_fields(value) {
                        if let Some(name) = field.strip_prefix("exact:") {
                            for value in values {
                                self.jsx_prop(site, name, value, &mut props, factory.is_some());
                            }
                        }
                    }
                    continue;
                }
            };
            self.consume(value);
            if modeled || factory.is_some() {
                self.jsx_prop(site, name, value, &mut props, factory.is_some());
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
        if let Some(call) = &mut factory {
            call.arguments.extend([
                component.unwrap_or(FlowVar::Prim),
                props.unwrap_or(FlowVar::Prim),
            ]);
        }
        self.jsx_children(&element.children, factory)
    }

    fn jsx_prop(
        &mut self,
        site: FlowSpan,
        name: &str,
        value: FlowVar,
        props: &mut Option<FlowVar>,
        factory: bool,
    ) {
        let Some(app) = crate::ts::constraints::platform::embedded().and_then(|p| p.app.as_ref())
        else {
            return;
        };
        if crate::ts::jsx::is_event(name, &app.jsx_event_prefix) {
            self.schedule(site, value, Vec::new(), &app.jsx_event);
        }
        if factory
            || app
                .callbacks
                .iter()
                .flat_map(|c| &c.paths)
                .any(|p| !p.is_empty() && p == name)
        {
            let base = *props.get_or_insert_with(|| self.jsx_props(site));
            self.store(base, format!("exact:{name}").into(), value);
        }
    }

    fn jsx_children(
        &mut self,
        children: &[JSXChild<'_>],
        mut factory: Option<FlowCall>,
    ) -> FlowVar {
        // Evaluate each child once, keeping the earliest possible position
        // as well as its position when all optional text is retained.
        let mut trimmed = 0;
        let mut shared_tail = None;
        for child in children {
            let value = match child {
                JSXChild::Element(child) => self.jsx_element(child),
                JSXChild::Fragment(f) => self.jsx_fragment(f),
                JSXChild::ExpressionContainer(expr) => {
                    let Some(expr) = expr.expression.as_expression() else {
                        continue;
                    };
                    self.expression(expr)
                }
                JSXChild::Spread(spread) => {
                    let source = self.expression(&spread.expression);
                    self.consume(source);
                    let Some(call) = &mut factory else { continue };
                    call.spread_from
                        .get_or_insert(call.arguments.len() - trimmed);
                    self.iteration_values(source)
                }
                JSXChild::Text(text) => {
                    // Classic transforms drop ordinary indentation, but
                    // disagree about Unicode spaces and when to decode
                    // entities. A possibly omitted child shifts later args.
                    let raw = text.span.source_text(self.source);
                    if raw.contains(['\n', '\r'])
                        && raw.trim_matches([' ', '\t', '\r', '\n']).is_empty()
                    {
                        continue;
                    }
                    if let Some(call) = &mut factory
                        && optional_indentation(raw)
                    {
                        if trimmed == 1 {
                            // Different transforms may drop different subsets.
                            // Share the remaining positions to avoid quadratic
                            // copy edges for long runs of ambiguous children.
                            shared_tail = Some(call.arguments.len() - trimmed);
                        }
                        call.arguments.push(FlowVar::Prim);
                        trimmed += 1;
                        continue;
                    }
                    FlowVar::Prim
                }
            };
            self.consume(value);
            if let Some(call) = &mut factory {
                if trimmed == 1 {
                    let index = call.arguments.len() - trimmed;
                    call.arguments[index] = self.join(call.arguments[index], value);
                }
                call.arguments.push(value);
            }
        }
        let Some(mut call) = factory else {
            return FlowVar::Open;
        };
        if let Some(start) = shared_tail {
            let tail = self.temp();
            self.copy(tail, FlowVar::Open);
            for arg in &mut call.arguments[start..] {
                self.copy(tail, *arg);
                *arg = tail;
            }
        } else if trimmed == 1
            && let Some(last) = call.arguments.last_mut()
        {
            *last = self.join(*last, FlowVar::Open);
        }
        let result = call.result;
        self.flows.calls.push(call);
        // An automatic runtime can produce a different value.
        self.join(result, FlowVar::Open)
    }
}
