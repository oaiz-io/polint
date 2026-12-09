//! Small wrapper functions answered at each call site.
//!
//! A function of the file whose body is one `return` of an expression built
//! only from its parameters, their fields, literals, `&&`, `||`, `??`, `?:`
//! and at most one object literal returns a value fixed by its arguments.
//! Babel's `_interopRequireDefault(obj)` is one:
//! `return obj && obj.__esModule ? obj : { default: obj }`. Answered through
//! the function's one return place, every call of it shares one result: every
//! import's `default` ends up in one object, and each `(0, x.default)()`
//! reaches every module's export. Each call is instead given the value the
//! expression has for its own arguments, with its own object. The call is
//! still lowered as a call, so its edge and its arguments' flow into the
//! function stay.

use oxc_semantic::SymbolId;

use super::*;

/// What a wrapper returns, in terms of its parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Returned {
    Param(usize),
    /// A primitive, or a value the call cannot hand on (`!x`, `typeof x`).
    Prim,
    Field(Box<Returned>, Box<str>),
    /// Any of the alternatives.
    Join(Vec<Returned>),
    /// A fresh object with these fields.
    Object(Vec<(Box<str>, Returned)>),
}

impl Returned {
    fn objects(&self) -> usize {
        match self {
            Self::Param(_) | Self::Prim => 0,
            Self::Field(base, _) => base.objects(),
            Self::Join(values) => values.iter().map(Self::objects).sum(),
            Self::Object(fields) => {
                1 + fields
                    .iter()
                    .map(|(_, value)| value.objects())
                    .sum::<usize>()
            }
        }
    }
}

/// A wrapper function: how many parameters it has and what it returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Wrapper {
    returned: Returned,
}

/// The wrapper functions declared at the top level of `program`, by symbol.
/// A function whose binding is written anywhere is not one: a call through
/// it may reach another function.
pub(super) fn top_level_wrappers(
    program: &Program<'_>,
    scoping: &Scoping,
) -> BTreeMap<u32, Wrapper> {
    let mut wrappers = BTreeMap::new();
    for statement in &program.body {
        let Statement::FunctionDeclaration(function) = statement else {
            continue;
        };
        let Some(symbol) = function.id.as_ref().and_then(|id| id.symbol_id.get()) else {
            continue;
        };
        if scoping
            .get_resolved_references(symbol)
            .any(|reference| reference.is_write())
        {
            continue;
        }
        if let Some(wrapper) = wrapper(function, scoping) {
            wrappers.insert(symbol.index() as u32, wrapper);
        }
    }
    wrappers
}

fn wrapper(function: &Function<'_>, scoping: &Scoping) -> Option<Wrapper> {
    if function.r#async || function.generator || function.declare {
        return None;
    }
    let body = function.body.as_ref()?;
    if function.params.rest.is_some() {
        return None;
    }
    let mut params = Vec::with_capacity(function.params.items.len());
    for param in &function.params.items {
        let BindingPattern::BindingIdentifier(identifier) = &param.pattern else {
            return None;
        };
        if param.initializer.is_some() {
            return None;
        }
        params.push(identifier.symbol_id.get()?);
    }
    let [Statement::ReturnStatement(statement)] = body.statements.as_slice() else {
        return None;
    };
    let returned = returned(statement.argument.as_ref()?, &params, scoping)?;
    (returned.objects() <= 1).then_some(Wrapper { returned })
}

/// What `expression` returns in terms of `params`, when it reads nothing but
/// them, their fields and literals, and calls nothing.
fn returned(
    expression: &Expression<'_>,
    params: &[SymbolId],
    scoping: &Scoping,
) -> Option<Returned> {
    let pure = |expression: &Expression<'_>| returned(expression, params, scoping).is_some();
    Some(match expression.get_inner_expression() {
        Expression::Identifier(reference) => {
            let symbol = scoping
                .get_reference(reference.reference_id.get()?)
                .symbol_id();
            match symbol {
                Some(symbol) => Returned::Param(params.iter().position(|param| *param == symbol)?),
                None if reference.name == "undefined" => Returned::Prim,
                None => return None,
            }
        }
        Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_) => Returned::Prim,
        Expression::TemplateLiteral(literal) if literal.expressions.is_empty() => Returned::Prim,
        Expression::LogicalExpression(logical) => Returned::Join(vec![
            returned(&logical.left, params, scoping)?,
            returned(&logical.right, params, scoping)?,
        ]),
        Expression::ConditionalExpression(conditional) if pure(&conditional.test) => {
            Returned::Join(vec![
                returned(&conditional.consequent, params, scoping)?,
                returned(&conditional.alternate, params, scoping)?,
            ])
        }
        Expression::StaticMemberExpression(member) => Returned::Field(
            Box::new(returned(&member.object, params, scoping)?),
            format!("exact:{}", member.property.name).into(),
        ),
        Expression::UnaryExpression(unary)
            if matches!(
                unary.operator,
                UnaryOperator::LogicalNot | UnaryOperator::Typeof | UnaryOperator::Void
            ) && pure(&unary.argument) =>
        {
            Returned::Prim
        }
        Expression::BinaryExpression(binary)
            if binary.operator.is_equality() && pure(&binary.left) && pure(&binary.right) =>
        {
            Returned::Prim
        }
        Expression::ObjectExpression(object) => {
            let mut fields = Vec::with_capacity(object.properties.len());
            for property in &object.properties {
                let ObjectPropertyKind::ObjectProperty(property) = property else {
                    return None;
                };
                if property.kind != PropertyKind::Init || property.method || property.computed {
                    return None;
                }
                let key = match &property.key {
                    PropertyKey::StaticIdentifier(identifier) => identifier.name.as_str(),
                    PropertyKey::StringLiteral(literal) => literal.value.as_str(),
                    _ => return None,
                };
                fields.push((
                    format!("exact:{key}").into(),
                    returned(&property.value, params, scoping)?,
                ));
            }
            Returned::Object(fields)
        }
        _ => return None,
    })
}

impl Lowerer<'_> {
    /// The value a call of a wrapper returns for `arguments`, with the
    /// object it makes allocated at the call `site`; `None` when `callee`
    /// is no wrapper of the file.
    pub(super) fn wrapper_result(
        &mut self,
        callee: &Expression<'_>,
        arguments: &[FlowVar],
        site: FlowSpan,
    ) -> Option<FlowVar> {
        let Expression::Identifier(reference) = callee.get_inner_expression() else {
            return None;
        };
        let symbol = self
            .scoping
            .get_reference(reference.reference_id.get()?)
            .symbol_id()?;
        let returned = self
            .wrappers
            .get(&(symbol.index() as u32))?
            .returned
            .clone();
        Some(self.returned_value(&returned, arguments, site))
    }

    fn returned_value(
        &mut self,
        returned: &Returned,
        arguments: &[FlowVar],
        site: FlowSpan,
    ) -> FlowVar {
        match returned {
            Returned::Param(position) => arguments.get(*position).copied().unwrap_or(FlowVar::Prim),
            Returned::Prim => FlowVar::Prim,
            Returned::Field(base, field) => {
                let base = self.returned_value(base, arguments, site);
                self.load(base, field.clone())
            }
            Returned::Join(values) => {
                let mut joined = None;
                for value in values {
                    let value = self.returned_value(value, arguments, site);
                    joined = Some(match joined {
                        None => value,
                        Some(held) => self.join(held, value),
                    });
                }
                joined.unwrap_or(FlowVar::Prim)
            }
            Returned::Object(fields) => {
                let object = self.temp();
                self.flows.rows.push(FlowRow::Alloc {
                    dst: object,
                    object: FlowObject::Site(site),
                });
                for (field, value) in fields {
                    let value = self.returned_value(value, arguments, site);
                    self.store(object, field.clone(), value);
                }
                object
            }
        }
    }
}
