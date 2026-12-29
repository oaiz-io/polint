//! Instantiates validated platform operations as value-flow rows.

use super::arguments::ArgumentsUse;
use super::*;
use crate::ts::constraints::BoundValue;
use crate::ts::constraints::described::{COPIED_FROM, SNAPSHOT_SOURCE};
use crate::ts::constraints::platform::{Invocation, Method, Operation, embedded};

/// Keep the same receiver and element effects when a method is invoked
/// indirectly. A plain append contributes elements without moving old slots.
fn array_effects(field: &str) -> Option<(bool, Option<usize>)> {
    static FIELDS: std::sync::OnceLock<BTreeMap<String, (bool, Option<usize>)>> =
        std::sync::OnceLock::new();
    FIELDS
        .get_or_init(|| {
            let mut fields = BTreeMap::new();
            for method in embedded()
                .into_iter()
                .flat_map(|platform| &platform.methods)
            {
                let moves = matches!(method.operation, Some(Operation::ArrayMutation));
                let inserts = method.elements_from.or_else(|| {
                    (moves
                        && method.stores.iter().any(|store| {
                            store.base == "$this"
                                && store.field == "$elements"
                                && store.value == "$param0"
                        }))
                    .then_some(0)
                });
                if moves || inserts.is_some() {
                    for name in &method.names {
                        if let Some(name) = name.strip_prefix("member:") {
                            fields.insert(format!("exact:{name}"), (moves, inserts));
                        }
                    }
                }
            }
            fields
        })
        .get(field)
        .copied()
}

impl Intrinsic {
    fn is_property_writer(self) -> bool {
        matches!(
            self,
            Self::PropertyWrite | Self::Assign | Self::DefineProperty | Self::DefineProperties
        )
    }
}

impl Lowerer<'_> {
    pub(super) fn intrinsic_value(&mut self, kind: Intrinsic) -> FlowVar {
        let value = self.temp();
        self.copy(value, FlowVar::Outside);
        self.flows.intrinsic_roots.push((value, kind));
        self.intrinsics.insert(value, kind);
        value
    }

    fn has_intrinsic(&self, value: FlowVar, kind: Intrinsic) -> bool {
        !self.intrinsics.is_empty()
            && self
                .sources(value)
                .iter()
                .any(|v| self.intrinsics.get(v) == Some(&kind))
    }

    pub(super) fn track_intrinsic_read(&mut self, dst: FlowVar, base: FlowVar, field: &str) {
        // Keep possible effects of methods stored in a local object. The
        // actual callee still comes from the solver's heap load.
        if self.intrinsic_fields.contains(field) {
            for source in self.sources(base) {
                if let Some(values) = self.field_sources.get(&source).and_then(|f| f.get(field)) {
                    self.copy_sources.entry(dst).or_default().extend(values);
                }
            }
        }
        let kind = match Intrinsic::member(field, |kind| self.has_intrinsic(base, kind)) {
            Some(kind) => kind,
            None if field == "exact:__proto__" => Intrinsic::InstancePrototype,
            None if field == "exact:constructor" => {
                Intrinsic::ImplicitConstructor(super::super::PrototypeFamily::Any)
            }
            None if field == "exact:apply" => Intrinsic::Apply,
            None if field == "exact:call" => Intrinsic::Call,
            None if field == "exact:bind" => Intrinsic::Bind,
            None if matches!(field, "exact:__defineGetter__" | "exact:__defineSetter__") => {
                self.legacy_accessors = true;
                // Both legacy installers replace a property on this, even
                // when called through an alias with an explicit receiver.
                self.flows
                    .intrinsic_roots
                    .push((dst, Intrinsic::ArrayMutation));
                if field == "exact:__defineGetter__" {
                    Intrinsic::DefineGetter
                } else {
                    Intrinsic::DefineSetter
                }
            }
            None if field == "exact:__lookupGetter__" => Intrinsic::LookupGetter,
            None if field == "exact:__lookupSetter__" => Intrinsic::LookupSetter,
            None => {
                // A computed method can select a mutator even when it
                // is extracted and invoked later with a different this.
                let effects = match field {
                    DYNAMIC_VALUE => Some((true, None)),
                    _ => array_effects(field),
                };
                let Some((moves, inserts)) = effects else {
                    return;
                };
                if let Some(first) = inserts {
                    self.flows
                        .intrinsic_roots
                        .push((dst, Intrinsic::ArrayInsert(first)));
                }
                if !moves {
                    return;
                }
                self.flows
                    .intrinsic_roots
                    .push((dst, Intrinsic::ArrayMutation));
                Intrinsic::ArrayMutation
            }
        };
        if matches!(
            kind,
            Intrinsic::ImplicitPrototype(_)
                | Intrinsic::InstancePrototype
                | Intrinsic::ImplicitConstructor(_)
                | Intrinsic::Call
                | Intrinsic::Apply
                | Intrinsic::Bind
                | Intrinsic::LookupGetter
                | Intrinsic::LookupSetter
                | Intrinsic::DefineGetter
                | Intrinsic::DefineSetter
        ) {
            self.flows.intrinsic_roots.push((dst, kind));
        }
        // Preserve the argument layout of an extracted writer. The
        // solver still tracks the common property invalidation effect.
        let kind = match (kind, field) {
            (Intrinsic::PropertyWrite, "exact:assign") => Intrinsic::Assign,
            (Intrinsic::PropertyWrite, "exact:defineProperty") => Intrinsic::DefineProperty,
            (Intrinsic::PropertyWrite, "exact:defineProperties") => Intrinsic::DefineProperties,
            _ => kind,
        };
        self.intrinsics.insert(dst, kind);
    }

    pub(super) fn global_path(&mut self, expression: &Expression<'_>) -> Option<String> {
        match expression.get_inner_expression() {
            Expression::Identifier(reference) if self.reference_local(reference).is_none() => {
                Some(reference.name.to_string())
            }
            Expression::StaticMemberExpression(member) => Some(format!(
                "{}.{}",
                self.global_path(&member.object)?,
                member.property.name
            )),
            _ => None,
        }
    }

    // A constant alias of a descriptor installer has the same argument
    // positions as a direct call. Treating it as an outside call would
    // also activate getters on the target without a property read.
    fn descriptor_installer(&mut self, callee: &Expression<'_>) -> Option<String> {
        let Expression::Identifier(id) = callee.get_inner_expression() else {
            return None;
        };
        let symbol = crate::ts::reference_symbol(self.scoping, self.nodes, id)?;
        let declaration = self.scoping.symbol_declaration(symbol);
        let oxc_ast::AstKind::VariableDeclarator(decl) = self.nodes.kind(declaration) else {
            return None;
        };
        if !decl.kind.is_const()
            || !matches!(decl.id, BindingPattern::BindingIdentifier(_))
            || self.dynamic.reaches(symbol)
        {
            return None;
        }
        let init = decl.init.as_ref()?.get_inner_expression();
        let Expression::StaticMemberExpression(member) = init else {
            return None;
        };
        if !matches!(
            member.property.name.as_str(),
            "defineProperties" | "defineProperty"
        ) {
            return None;
        }
        self.global_path(init).filter(|path| {
            matches!(
                path.as_str(),
                "Object.defineProperty" | "Object.defineProperties"
            )
        })
    }

    pub(super) fn platform_call(&mut self, call: &CallExpression<'_>) -> Option<FlowVar> {
        let global = self
            .global_path(&call.callee)
            .or_else(|| self.descriptor_installer(&call.callee))
            .map(|path| {
                let mut name = path.as_str();
                while let Some(("globalThis" | "window" | "self", rest)) = name.split_once('.') {
                    name = rest;
                }
                format!("global:{name}")
            });
        let (member, symbol) = match call.callee.get_inner_expression() {
            Expression::StaticMemberExpression(member) => (
                Some((&member.object, member.property.name.to_string())),
                false,
            ),
            Expression::ComputedMemberExpression(member)
                if matches!(member.expression.get_inner_expression(),
                    Expression::StaticMemberExpression(key) if key.property.name == "iterator")
                    && self.is_symbol_key(&member.expression) =>
            {
                (Some((&member.object, "iterator".to_owned())), true)
            }
            Expression::ComputedMemberExpression(member) => (
                Some((&member.object, self.constant_string(&member.expression, 0)?)),
                false,
            ),
            _ => (None, false),
        };
        let selector = global
            .as_deref()
            .and_then(|name| {
                embedded()?
                    .methods
                    .iter()
                    .find(|method| method.names.iter().any(|n| n == name))
            })
            .or_else(|| {
                let (_, name) = member.as_ref()?;
                let selector = if symbol {
                    format!("symbol:{name}")
                } else {
                    format!("member:{name}")
                };
                embedded()?
                    .methods
                    .iter()
                    .find(|method| method.names.contains(&selector))
            })?;
        let entry_keys = if matches!(selector.operation, Some(Operation::FromEntries)) {
            Some(self.literal_entry_keys(call)?)
        } else {
            None
        };
        let member_name = member.as_ref().map(|(_, name)| name.clone());
        let (receiver, length) = if let Some((object, name)) = member {
            let receiver = self.expression(object);
            let fields = self.known_fields(receiver);
            let mutates = matches!(selector.operation, Some(Operation::ArrayMutation));
            // A write indexed at a binding can be conditional or happen later.
            // Only a method supplied by every literal source rules out the
            // inherited array behavior, including callbacks on heap loads.
            if !symbol
                && !mutates
                && fields.contains_key(format!("exact:{name}").as_str())
                && (!embedded()?.array_prototype.contains(&name)
                    || self.literal_method(receiver, &name))
            {
                let (arguments, spread) = self.arguments_of(&call.arguments);
                let site = flow_span(normalized_call_expression_span(self.source, call));
                return Some(self.ordinary_member_call(
                    site,
                    receiver,
                    format!("exact:{name}").into(),
                    arguments,
                    spread,
                ));
            }
            if mutates {
                self.rewrite_array_slots(receiver, fields, Rewrite::ArraySlots);
            }
            (receiver, static_length(object))
        } else {
            (FlowVar::Prim, None)
        };
        let start = self.flows.rows.len();
        let (mut arguments, spread) = self.arguments_of(&call.arguments);
        // Set once the arguments are lowered: a callback can hold a reduction.
        self.reducer_copies = !matches!(selector.operation, Some(Operation::Reduce))
            || !call.arguments.first().is_some_and(is_function)
            || self.copies_fields_since(start);
        self.join_spread_positions(&mut arguments, spread);
        let site = flow_span(normalized_call_expression_span(self.source, call));
        let mut applied_result = None;
        // A Reflect alias can match the collection or function method
        // selector. Retain the possible write to the explicit target.
        if matches!(member_name.as_deref(), Some("set" | "apply"))
            && self.has_intrinsic(receiver, Intrinsic::Reflect)
        {
            match member_name.as_deref() {
                Some("set") if !matches!(selector.operation, Some(Operation::SetProperty)) => {
                    self.reflect_write(&arguments);
                }
                Some("apply") => {
                    applied_result = self.reflect_apply(site, &arguments);
                    // Reflect.apply(fn, receiver, args) reads only args as a
                    // list. The member model for fn.apply(receiver, args)
                    // would also read the receiver's indexed getters.
                    if global.as_deref() == Some("global:Reflect.apply") {
                        let value = applied_result
                            .map_or(FlowVar::Open, |result| self.join(result, FlowVar::Open));
                        if spread.is_some() {
                            self.rewrite(value);
                        }
                        return Some(value);
                    }
                }
                _ => {}
            }
        }
        if let Some(first) = selector.elements_from {
            // A spread may contain both fixed parameters and inserted values.
            let start = spread.map_or(first, |index| first.min(index));
            for &value in arguments.iter().skip(start) {
                self.store(
                    receiver,
                    crate::ts::constraints::NUMERIC_ELEMENTS.into(),
                    value,
                );
            }
        }
        let key = call
            .arguments
            .first()
            .and_then(Argument::as_expression)
            .and_then(|expression| self.constant_string(expression, 0));
        // A spread can shift the property key. Keep the same disjoint
        // field names as ordinary loads, including for strings with NUL.
        let property = call
            .arguments
            .get(1)
            .filter(|_| !matches!(call.arguments.first(), Some(Argument::SpreadElement(_))))
            .and_then(Argument::as_expression)
            .and_then(|expression| {
                if self.is_symbol_key(expression) {
                    return Some(SYMBOL_KEY.to_owned());
                }
                let key = match expression.get_inner_expression() {
                    Expression::NumericLiteral(literal) => integral_key(literal.value),
                    _ => self.constant_string(expression, 0),
                }?;
                Some(format!("exact:{key}"))
            });
        if matches!(selector.operation, Some(Operation::Assign)) && spread.is_none() {
            for (syntax, &source) in call.arguments.iter().zip(&arguments).skip(1) {
                if syntax.as_expression().is_some_and(literal_data_object) {
                    self.data_literals.insert(source);
                }
            }
        }
        let value = self.instantiate(
            selector,
            site,
            receiver,
            &arguments,
            spread,
            length,
            key.as_deref(),
            property.as_deref(),
        );
        // Use the positional snapshot of each fresh pair. Re-evaluating
        // its value expression could allocate a different receiver.
        if let Some(keys) = entry_keys
            && let Some(entries) = self.array_arguments(arguments[0])
        {
            for (key, entry) in keys.into_iter().zip(entries) {
                if let Some(pair) = self.array_arguments(entry)
                    && let Some(&member) = pair.get(1)
                {
                    self.store(value, format!("exact:{key}").into(), member);
                }
            }
        }
        self.data_literals.clear();
        self.reducer_copies = true;
        if let Some(returned) = applied_result {
            self.copy(value, returned);
        }
        // A Reflect alias can match the collection get selector. Keep
        // the possible property value beside that open collection result.
        if member_name.as_deref() == Some("get")
            && !matches!(selector.operation, Some(Operation::GetProperty))
            && self.has_intrinsic(receiver, Intrinsic::Reflect)
        {
            let read = self.property_read(site, &arguments, property.as_deref());
            self.copy(value, read);
        }
        if spread.is_some() {
            self.rewrite(value);
        }
        let expression_at =
            |index: usize| call.arguments.get(index).and_then(Argument::as_expression);
        let complete_shape = match selector.operation {
            Some(Operation::Assign) => call
                .arguments
                .iter()
                .skip(1)
                .all(|arg| arg.as_expression().is_some_and(literal_data_object)),
            Some(Operation::DefineProperty) => expression_at(2).is_some_and(literal_data_object),
            Some(Operation::DefineProperties) => {
                expression_at(1).is_some_and(literal_descriptor_map)
            }
            Some(Operation::Create) => expression_at(1).is_none_or(literal_descriptor_map),
            _ => true,
        };
        if !complete_shape {
            self.rewrite(value);
        }
        // The ordinary bind call records the bound prefix for the heap
        // solver even when the method is a global such as Reflect.set.
        if (global.is_none()
            || matches!(
                selector.operation,
                Some(Operation::Bind | Operation::FromEntries)
            ))
            && let Some(name) = member_name
        {
            // A custom iterator can coexist with the built-in candidate.
            // Its property is disjoint from a method named "iterator".
            let field = if symbol {
                SYMBOL_KEY.into()
            } else {
                format!("exact:{name}").into()
            };
            let ordinary = self.ordinary_member_call(site, receiver, field, arguments, spread);
            return Some(self.join(value, ordinary));
        }
        Some(value)
    }

    // Dynamic lists retain ordinary call behavior. Even for a literal,
    // keep the ordinary result open because iteration can be overridden.
    fn literal_entry_keys(&self, call: &CallExpression<'_>) -> Option<Vec<String>> {
        let Expression::ArrayExpression(entries) = call
            .arguments
            .first()?
            .as_expression()?
            .get_inner_expression()
        else {
            return None;
        };
        entries
            .elements
            .iter()
            .map(|entry| {
                let Expression::ArrayExpression(pair) =
                    entry.as_expression()?.get_inner_expression()
                else {
                    return None;
                };
                let [key, value] = pair.elements.as_slice() else {
                    return None;
                };
                value.as_expression()?;
                self.constant_string(key.as_expression()?, 0)
            })
            .collect()
    }

    fn literal_method(&self, receiver: FlowVar, name: &str) -> bool {
        let mut found = false;
        for value in self.sources(receiver) {
            if self.copy_sources.contains_key(&value) {
                continue;
            }
            if !self
                .literal_methods
                .get(&value)
                .is_some_and(|methods| methods.contains(name))
            {
                return false;
            }
            found = true;
        }
        found
    }

    // Even when a platform selector matches, the actual member can be a
    // stored intrinsic or a bound function with its own receiver and prefix.
    fn ordinary_member_call(
        &mut self,
        site: FlowSpan,
        receiver: FlowVar,
        field: Box<str>,
        arguments: Vec<FlowVar>,
        spread_from: Option<usize>,
    ) -> FlowVar {
        let forwards =
            self.intrinsic_fields.contains(&field) || !self.flows.bound_values.is_empty();
        let callee = self.load(receiver, field);
        let result = self.temp();
        if forwards {
            self.invalidate_receiver(site, callee, receiver, &arguments);
            self.forward_bound_calls(callee, site, &arguments, spread_from, result);
        }
        self.flows.calls.push(FlowCall {
            site,
            callee,
            receiver: Some(receiver),
            arguments,
            spread_from,
            result,
            constructs: None,
            construct: false,
            model: None,
        });
        result
    }

    pub(super) fn platform_construct(&mut self, new: &NewExpression<'_>) -> Option<FlowVar> {
        let name = format!("new:{}", self.global_path(&new.callee)?);
        let method = embedded()?
            .methods
            .iter()
            .find(|method| method.names.contains(&name))?;
        let (mut arguments, spread) = self.arguments_of(&new.arguments);
        self.join_spread_positions(&mut arguments, spread);
        Some(self.instantiate(
            method,
            flow_span(normalized_new_expression_span(self.source, new)),
            FlowVar::Prim,
            &arguments,
            spread,
            None,
            None,
            None,
        ))
    }

    /// Platform operations read fixed slots, including the callback's
    /// receiver and the argument array of Reflect.apply. A stored spread
    /// can be empty or fill every remaining slot. Share a single union
    /// across all uncertain positions, keeping the prefix positional.
    fn join_spread_positions(&mut self, arguments: &mut Vec<FlowVar>, spread: Option<usize>) {
        if let Some(start) = spread {
            let tail = arguments[start..]
                .iter()
                .copied()
                .fold(FlowVar::Open, |a, b| self.join(a, b));
            // The first three slots can be read independently by the
            // model even if all three are supplied by one iterable.
            // After a fixed receiver, call and bind can retain the
            // positional arguments even though effects use the union.
            if start > 0
                && let Some((_, values)) = self.flows.spread_positions.remove(&arguments[start])
            {
                self.flows
                    .spread_positions
                    .insert(tail, ((start + 1).max(3) - start, values));
            }
            arguments.truncate(start);
            arguments.resize((start + 1).max(3), tail);
        }
    }

    fn model_value(
        &mut self,
        path: &str,
        receiver: FlowVar,
        arguments: &[FlowVar],
        result: FlowVar,
        called: &[FlowVar],
    ) -> FlowVar {
        let mut parts = path.split('.');
        let root = parts.next().unwrap_or_default();
        let mut value = match root {
            "$this" => receiver,
            "$result" => result,
            "$prim" => FlowVar::Prim,
            "$open" => FlowVar::Open,
            _ => root
                .strip_prefix("$param")
                .and_then(|p| p.parse::<usize>().ok())
                .map(|p| arguments.get(p).copied().unwrap_or(FlowVar::Prim))
                .or_else(|| {
                    root.strip_prefix("$call")
                        .and_then(|p| p.parse::<usize>().ok())
                        .and_then(|p| called.get(p).copied())
                })
                .unwrap_or(FlowVar::Open),
        };
        for field in parts {
            value = self.load(
                value,
                if field.starts_with('$') {
                    field.into()
                } else {
                    format!("exact:{field}").into()
                },
            );
        }
        value
    }

    fn model_invoke(
        &mut self,
        site: FlowSpan,
        model: &str,
        callee: FlowVar,
        receiver: FlowVar,
        arguments: Vec<FlowVar>,
        spread_from: Option<usize>,
    ) -> FlowVar {
        let result = self.temp();
        // A possible platform call does not close a callback's signature:
        // outside code or an override can pass further values at this boundary.
        let receiver = self.join(receiver, FlowVar::Open);
        let positions = spread_from
            .filter(|_| matches!(model, "member:call" | "member:bind"))
            .and_then(|start| arguments.get(start))
            .and_then(|arg| self.flows.spread_positions.get(arg))
            .cloned();
        let arguments: Vec<_> = arguments
            .into_iter()
            .map(|value| self.join(value, FlowVar::Open))
            .collect();
        if let (Some(start), Some(positions)) = (spread_from, positions) {
            self.flows
                .spread_positions
                .insert(arguments[start], positions);
        }
        self.flows.calls.push(FlowCall {
            site,
            callee,
            receiver: Some(receiver),
            arguments,
            spread_from,
            result,
            constructs: None,
            construct: false,
            model: Some(model.into()),
        });
        result
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the invocation reads the enclosing model bindings"
    )]
    fn callback(
        &mut self,
        call: &Invocation,
        site: FlowSpan,
        model: &str,
        receiver: FlowVar,
        arguments: &[FlowVar],
        spread: Option<usize>,
        result: FlowVar,
        called: &[FlowVar],
    ) -> FlowVar {
        let callee = arguments.get(call.param).copied().unwrap_or(FlowVar::Prim);
        let mut args: Vec<_> = call
            .args
            .iter()
            .map(|path| self.model_value(path, receiver, arguments, result, called))
            .collect();
        let mut forwarded_spread = None;
        if let Some(position) = call.args_from {
            let start = spread.map_or(position, |at| at.min(position));
            forwarded_spread = spread.map(|at| args.len() + at.saturating_sub(position));
            args.extend_from_slice(arguments.get(start..).unwrap_or_default());
        }
        let this = call.this.as_ref().map_or(FlowVar::Prim, |path| {
            self.model_value(path, receiver, arguments, result, called)
        });
        let scheduled;
        let model = if call.scheduled {
            scheduled = format!("callback:{model}");
            &scheduled
        } else {
            model
        };
        self.model_invoke(site, model, callee, this, args, forwarded_spread)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "a model instance carries its syntax and value bindings"
    )]
    fn instantiate(
        &mut self,
        method: &Method,
        site: FlowSpan,
        receiver: FlowVar,
        arguments: &[FlowVar],
        spread: Option<usize>,
        length: Option<usize>,
        event: Option<&str>,
        property: Option<&str>,
    ) -> FlowVar {
        let result = self.temp();
        let model = method.names[0].as_str();
        if method.allocate.is_some() {
            self.flows.rows.push(FlowRow::Alloc {
                dst: result,
                object: FlowObject::Site(site),
            });
            match method.allocate.as_deref() {
                Some("array") => {
                    // This is an array, but its positions need not be known.
                    self.store(result, "$array".into(), FlowVar::Prim);
                    self.store(result, "$spread".into(), FlowVar::Prim);
                }
                Some("collection") => self
                    .flows
                    .intrinsic_roots
                    .push((result, Intrinsic::Collection)),
                _ => {}
            }
        }
        let arg = |position: usize| arguments.get(position).copied().unwrap_or(FlowVar::Prim);
        // A stored spread can be empty, so its element union and any
        // following argument can supply the destination. Reflect.set
        // can also write through its optional fourth argument.
        if let Some(start) = spread {
            match method.operation {
                Some(Operation::SetProperty) if start <= 3 => {
                    self.computed_write(arg(0));
                    for &target in &arguments[start..] {
                        self.computed_write(target);
                    }
                }
                Some(
                    Operation::Assign
                    | Operation::DefineProperty
                    | Operation::DefineProperties
                    | Operation::SetPrototype,
                ) if start == 0 => {
                    for &target in arguments {
                        self.computed_write(target);
                    }
                }
                _ => {}
            }
        }
        let mut called = Vec::new();
        let mut merged = None;
        if matches!(method.operation, Some(Operation::Reduce)) {
            match (length, arguments.len() >= 2) {
                (Some(0), false) => return FlowVar::Prim,
                (Some(0), true) => return arg(1),
                (Some(1), false) => return self.load(receiver, "$elements".into()),
                _ => {}
            }
        }
        for call in &method.calls {
            let value = self.callback(
                call, site, model, receiver, arguments, spread, result, &called,
            );
            called.push(value);
        }
        match method.operation {
            // Only a function of a library does these.
            Some(Operation::State | Operation::SetState) => {}
            Some(Operation::Bind | Operation::ForwardCall | Operation::ForwardApply) => {
                // A leading spread can supply both the receiver and later
                // arguments, or neither. Preserve the uncertainty after
                // removing the explicit receiver from the argument list.
                let this = arg(0);
                let mut values = arguments.iter().skip(1).copied().collect::<Vec<_>>();
                let mut forwarded = spread.map(|start| start.saturating_sub(1));
                if matches!(method.operation, Some(Operation::Bind)) {
                    self.copy(result, receiver);
                    self.invalidate_receiver(site, receiver, this, &values);
                    self.flows.bound_values.insert(
                        result,
                        BoundValue {
                            target: receiver,
                            receiver: this,
                            prefix: values,
                            spread_from: forwarded,
                        },
                    );
                } else {
                    if matches!(method.operation, Some(Operation::ForwardApply)) {
                        if forwarded == Some(0) {
                            for value in &mut values {
                                *value = self.apply_elements(*value);
                            }
                        } else {
                            forwarded = None;
                            values = if let Some(positions) = self.forwarded_positions(arg(1)) {
                                forwarded = Some(positions.len());
                                let mut values = positions;
                                values.push(self.apply_elements(arg(1)));
                                values
                            } else {
                                self.array_arguments(arg(1)).unwrap_or_else(|| {
                                    forwarded = Some(0);
                                    vec![self.apply_elements(arg(1))]
                                })
                            };
                        }
                    }
                    self.indirect_write(site, receiver, this, &values, result);
                    let returned =
                        self.model_invoke(site, model, receiver, this, values, forwarded);
                    self.copy(result, returned);
                }
            }
            Some(Operation::Reduce) => {
                let accumulator = called.first().copied().unwrap_or(FlowVar::Open);
                // An unknown cardinality can bypass the callback entirely.
                if length.is_none() {
                    self.copy(accumulator, arg(1));
                    let elements = self.load(receiver, "$elements".into());
                    // Without a seed the first element is the accumulator.
                    // Any second argument is a seed, `undefined` too, unless
                    // a spread before it can be empty.
                    if arguments.len() < 2 || spread.is_some_and(|at| at < 2) {
                        self.copy(accumulator, elements);
                    } else {
                        // The seed, or what the callback returned, can still
                        // be an element the rows lost track of. The callback
                        // may then write that element.
                        self.flows.rewritten.push((elements, Rewrite::LostAlias));
                        if self.reducer_copies {
                            merged = Some(elements);
                        }
                    }
                }
                if let Some(call) = self.flows.calls.last_mut()
                    && let Some(first) = call.arguments.first_mut()
                {
                    *first = accumulator;
                }
            }
            // A leading spread merged the source and destination into
            // one open value. They are already marked rewritten above.
            // Applying a concrete field store to that union would also
            // open unrelated objects with the same field.
            Some(
                Operation::Assign
                | Operation::DefineProperty
                | Operation::DefineProperties
                | Operation::SetProperty
                | Operation::SetPrototype,
            ) if spread == Some(0) => {}
            Some(Operation::Assign) => {
                for source in arguments.iter().skip(1) {
                    self.copy_fields(arg(0), *source);
                }
            }
            Some(Operation::SetPrototype) => {
                // A new prototype may supply a different Symbol.iterator.
                // Own numeric slots still answer direct indexed reads.
                self.open_iteration(arg(0));
                // The change can occur after a read. The original built-in
                // prototype has no allocation for lookup to visit.
                self.store(arg(0), "$proto".into(), FlowVar::Open);
            }
            Some(Operation::OwnDescriptor | Operation::OwnDescriptors) => {
                // Reading a descriptor can extract a built-in method
                // without invoking an accessor. Preserve its effects when
                // the caller later supplies a receiver via call or apply.
                let target = arg(0);
                let plural = matches!(method.operation, Some(Operation::OwnDescriptors));
                self.flows
                    .intrinsic_roots
                    .push((result, Intrinsic::DescriptorSource { target, plural }));
                let (descriptor, property) = if plural {
                    // The map includes non-enumerable properties such as
                    // built-in methods. Any key can select a descriptor.
                    // Keep the map and its contents as distinct objects.
                    let entry = self.temp();
                    self.flows.rows.push(FlowRow::Alloc {
                        dst: entry,
                        object: FlowObject::Site((site.0, site.0)),
                    });
                    self.keyed_member(result, entry);
                    (entry, None)
                } else {
                    (result, property)
                };
                let data = match property {
                    Some(field) => {
                        for (getter, key) in [(true, "exact:get"), (false, "exact:set")] {
                            let accessor = self.load(target, accessor_field(getter, field));
                            self.store(descriptor, key.into(), accessor);
                        }
                        self.load(target, field.into())
                    }
                    None => self.dynamic_value(target),
                };
                self.store(descriptor, "exact:value".into(), data);
                // A proxy can supply a descriptor of its own.
                self.sink(target);
                self.copy(result, FlowVar::Outside);
            }
            Some(Operation::GetProperty) => {
                let read = self.property_read(site, arguments, property);
                self.copy(result, read);
            }
            Some(Operation::SetProperty) => {
                let target = arguments.get(3).copied().unwrap_or(arg(0));
                if let Some(field) = property {
                    // A Reflect.set may run after a read, invoke a setter,
                    // or fail. Its candidate is not a definite own field.
                    self.rewrite(target);
                    self.write_field(target, field.into(), arg(2), StoreKind::Possible);
                } else {
                    self.computed_write(target);
                    self.keyed_member(target, arg(2));
                    self.sink(arg(2));
                }
            }
            Some(Operation::DefineProperty) => {
                if let Some(field) = property {
                    self.define_descriptor(site, model, arg(0), field, arg(2), StoreKind::Possible);
                } else {
                    self.computed_write(arg(0));
                    self.keyed_descriptor(site, model, arg(0), arg(2));
                }
            }
            Some(Operation::DefineProperties | Operation::Create) => {
                let (target, kind) = if matches!(method.operation, Some(Operation::Create)) {
                    (result, StoreKind::Own)
                } else {
                    (arg(0), StoreKind::Possible)
                };
                self.define_descriptors(site, model, target, arg(1), kind);
            }
            Some(
                Operation::IteratorValues
                | Operation::IteratorValuesOrEntries
                | Operation::IteratorEntries,
            ) => {
                self.store(result, "$iterator".into(), FlowVar::Prim);
                let values = self.iteration_elements(receiver);
                if !matches!(method.operation, Some(Operation::IteratorEntries)) {
                    self.store(result, "$elements".into(), values);
                }
                if !matches!(method.operation, Some(Operation::IteratorValues)) {
                    // Map iterators and explicit entries yield pairs.
                    let keys = self.load(receiver, "$keys".into());
                    let keys = self.join(keys, FlowVar::Prim);
                    self.entry_pair(site, result, keys, values);
                }
            }
            Some(Operation::Stringify) => {
                // Get can invoke an inherited accessor. If its result
                // is callable, JSON uses the original holder as this.
                let method = self.temp();
                self.copy(method, FlowVar::Prim);
                self.model_invoke(site, model, method, arg(0), vec![FlowVar::Prim], None);
                self.flows
                    .intrinsic_roots
                    .push((arg(0), Intrinsic::ReadProperties { method }));
            }
            Some(Operation::Values | Operation::Entries) => {
                for (field, values) in self.known_fields(arg(0)) {
                    if !field.starts_with("exact:") {
                        continue;
                    }
                    for value in values {
                        if matches!(method.operation, Some(Operation::Entries)) {
                            self.entry_pair(site, result, FlowVar::Prim, value);
                        } else {
                            self.store(result, "$elements".into(), value);
                        }
                    }
                }
                // A heap load, a shallow copy or an own getter can
                // supply values absent from the literal field list.
                let value = self.load(arg(0), crate::ts::constraints::ENUMERATED_VALUE.into());
                if matches!(method.operation, Some(Operation::Entries)) {
                    self.entry_pair(site, result, FlowVar::Prim, value);
                } else {
                    self.store(result, "$elements".into(), value);
                }
                self.store(result, "$elements".into(), FlowVar::Open);
            }
            Some(Operation::ArrayCopy | Operation::ArrayFrom) => {
                // Copies can read computed stores or invoke indexed getters.
                // Only Array.from also consumes the iterator and a mapper.
                let from = matches!(method.operation, Some(Operation::ArrayFrom));
                let source = if from { arg(0) } else { receiver };
                let mut elements = self.load(source, "$elements".into());
                self.flows
                    .intrinsic_roots
                    .push((elements, Intrinsic::IndexedSource(source)));
                if from {
                    let marker = self.load(source, "$array".into());
                    elements = self.join(elements, marker);
                }
                let elements = if from && arguments.len() > 1 {
                    self.model_invoke(
                        site,
                        model,
                        arg(1),
                        arg(2),
                        vec![elements, FlowVar::Prim],
                        None,
                    )
                } else {
                    elements
                };
                self.store(result, "$elements".into(), elements);
            }
            Some(Operation::Concat | Operation::Collection) => {
                for &value in arguments {
                    self.store(result, "$elements".into(), value);
                    let elements = if matches!(method.operation, Some(Operation::Collection)) {
                        self.iteration_values(value)
                    } else {
                        self.load(value, "$elements".into())
                    };
                    self.store(result, "$elements".into(), elements);
                    if matches!(method.operation, Some(Operation::Collection)) {
                        let key = self.load(elements, "exact:0".into());
                        let value = self.load(elements, "exact:1".into());
                        self.store(result, "$keys".into(), key);
                        self.store(result, "$elements".into(), value);
                    }
                }
            }
            Some(Operation::PromiseRace) => {
                let elements = self.iteration_values(arg(0));
                let fulfilled = self.load(elements, "$fulfilled".into());
                let value = self.join(elements, fulfilled);
                self.store(result, "$fulfilled".into(), value);
            }
            Some(Operation::PromiseAll | Operation::PromiseAllSettled) => {
                let array = self.temp();
                self.flows.rows.push(FlowRow::Alloc {
                    dst: array,
                    object: FlowObject::Site((site.0, site.0)),
                });
                self.store(array, "$array".into(), FlowVar::Prim);
                self.store(array, "$spread".into(), FlowVar::Prim);
                let elements = self.iteration_values(arg(0));
                let fulfilled = self.load(elements, "$fulfilled".into());
                let value = self.join(elements, fulfilled);
                if matches!(method.operation, Some(Operation::PromiseAllSettled)) {
                    let record = self.temp();
                    self.flows.rows.push(FlowRow::Alloc {
                        dst: record,
                        object: FlowObject::Site((site.1, site.1)),
                    });
                    self.store(record, "exact:value".into(), value);
                    let rejected = self.load(elements, "$rejected".into());
                    self.store(record, "exact:reason".into(), rejected);
                    self.store(record, "exact:status".into(), FlowVar::Prim);
                    self.store(array, "$elements".into(), record);
                } else {
                    self.store(array, "$elements".into(), value);
                }
                self.store(result, "$fulfilled".into(), array);
            }
            Some(Operation::Flatten) => {
                let elements = self.load(receiver, "$elements".into());
                let closure = self.temp();
                self.copy(closure, elements);
                let nested = self.load(closure, "$elements".into());
                self.copy(closure, nested);
                self.store(result, "$elements".into(), closure);
            }
            Some(Operation::EventRegister) => {
                // An emitter emits `newListener` with the event name and the
                // listener before it adds any listener other than one for
                // `newListener` itself.
                if event != Some("newListener") {
                    let callee = self.load(receiver, "$event:newListener".into());
                    self.model_invoke(site, model, callee, receiver, vec![arg(0), arg(1)], None);
                }
                if let Some(event) = event {
                    self.store(receiver, format!("$event:{event}").into(), arg(1));
                } else {
                    self.sink(arg(1));
                }
            }
            Some(Operation::EventEmit) => {
                if let Some(event) = event {
                    let callee = self.load(receiver, format!("$event:{event}").into());
                    self.model_invoke(
                        site,
                        model,
                        callee,
                        receiver,
                        arguments.iter().skip(1).copied().collect(),
                        None,
                    );
                }
            }
            Some(Operation::Executor) => {
                self.executor_values(result, arg(0));
            }
            Some(Operation::ArrayMutation | Operation::FromEntries) | None => {}
        }
        for store in &method.stores {
            let base = self.model_value(&store.base, receiver, arguments, result, &called);
            let value = self.model_value(&store.value, receiver, arguments, result, &called);
            self.store(
                base,
                if store.field.starts_with('$') {
                    store.field.as_str().into()
                } else {
                    format!("exact:{}", store.field).into()
                },
                value,
            );
        }
        let value = self.temp();
        for path in &method.returns {
            let returned = self.model_value(path, receiver, arguments, result, &called);
            self.copy(value, returned);
        }
        if let Some(merged) = merged {
            // The result holds what the callback copied out of the elements.
            // The rows do not follow every copy, so the elements themselves
            // stand in for it: a read of the result finds their fields.
            self.copy(value, merged);
        }
        // Platform results remain open: name-based matching cannot prove that
        // the receiver has no user override, or that a callback is total.
        if !matches!(
            method.operation,
            Some(
                Operation::Create
                    | Operation::DefineProperty
                    | Operation::DefineProperties
                    | Operation::Assign
            )
        ) {
            self.copy(value, FlowVar::Open);
        }
        value
    }

    fn property_read(
        &mut self,
        site: FlowSpan,
        arguments: &[FlowVar],
        property: Option<&str>,
    ) -> FlowVar {
        let Some(&target) = arguments.first() else {
            return FlowVar::Open;
        };
        let field: Box<str> = match property {
            Some(field) => field.into(),
            None => {
                let read = self.dynamic_value(target);
                let receiver = arguments.get(2).copied().unwrap_or(target);
                if receiver != target {
                    let through_this = self.dynamic_value(receiver);
                    self.copy(read, through_this);
                }
                // A getter can follow several properties of its actual
                // receiver before returning a mutable object.
                let getter = self.load(target, ANY_GETTER.into());
                let returned = self.model_invoke(
                    site,
                    "global:Reflect.get",
                    getter,
                    receiver,
                    Vec::new(),
                    None,
                );
                self.copy(read, returned);
                // An unknown accessor can return this itself.
                return self.join(read, receiver);
            }
        };
        let read = self.load(target, field.clone());
        // Reflect.get searches the target, but runs an accessor with
        // the supplied receiver as this, even for an inherited getter.
        let getter = self.load(target, accessor_field(true, &field));
        let receiver = arguments.get(2).copied().unwrap_or(target);
        if &*field == "exact:__proto__" && receiver != target {
            let prototype = self.load(receiver, "$proto".into());
            self.copy(read, prototype);
        }
        let returned = self.model_invoke(
            site,
            "global:Reflect.get",
            getter,
            receiver,
            Vec::new(),
            None,
        );
        self.copy(read, returned);
        read
    }

    fn entry_pair(&mut self, site: FlowSpan, result: FlowVar, key: FlowVar, value: FlowVar) {
        let pair = self.temp();
        self.flows.rows.push(FlowRow::Alloc {
            dst: pair,
            object: FlowObject::Site((site.0, site.0)),
        });
        self.store(pair, "$array".into(), FlowVar::Prim);
        self.store(pair, "exact:0".into(), key);
        self.store(pair, "exact:1".into(), value);
        self.store(pair, "$elements".into(), value);
        self.store(result, "$elements".into(), pair);
    }

    /// Whether a row since `start` copies fields between objects: a spread,
    /// an `Object.assign` or a store under an unknown key.
    fn copies_fields_since(&self, start: usize) -> bool {
        self.flows.rows[start..].iter().any(|row| {
            matches!(row, FlowRow::Store { field, .. }
                if [COPIED_FROM, SNAPSHOT_SOURCE, KEYED_MEMBER].contains(&field.as_ref()))
        })
    }

    /// Follows only binding copies, not properties or calls, to inspect a
    /// syntactically available shape. Unknown shapes keep their escape guard.
    /// The kept value of a local leads to all that was written to the local.
    pub(super) fn sources(&self, value: FlowVar) -> BTreeSet<FlowVar> {
        let mut seen = BTreeSet::from([value]);
        let mut queue = vec![value];
        while let Some(value) = queue.pop() {
            let copied = self.copy_sources.get(&value).into_iter().flatten();
            for &src in copied.chain(self.kept.get(&value)) {
                if seen.insert(src) {
                    queue.push(src);
                }
            }
        }
        seen
    }

    pub(super) fn known_fields(&self, value: FlowVar) -> BTreeMap<Box<str>, Vec<FlowVar>> {
        let bases = self.sources(value);
        let mut fields = BTreeMap::<Box<str>, Vec<FlowVar>>::new();
        for base in &bases {
            if let Some(stores) = self.field_sources.get(base) {
                for (field, values) in stores {
                    fields.entry(field.clone()).or_default().extend(values);
                }
            }
            // In a = {...a, k: v}, the binding already supplies all
            // sources copied by prior snapshots. Replaying all of them
            // at every assignment would cost cubic work for growing keys.
            for spread in self.spreads.get(base).into_iter().flatten() {
                if bases.contains(&spread.source) {
                    continue;
                }
                for row in &self.flows.rows[spread.stores.clone()] {
                    if let FlowRow::Store { field, src, .. } = row {
                        fields.entry(field.clone()).or_default().push(*src);
                    }
                }
            }
        }
        fields
    }

    pub(super) fn rewrite_array_slots(
        &mut self,
        receiver: FlowVar,
        fields: BTreeMap<Box<str>, Vec<FlowVar>>,
        kind: Rewrite,
    ) {
        // A stored alias can change any numeric slot. Feed the
        // element union into known positions and leave reads open
        // even when we cannot see the array literal here.
        self.flows.rewritten.push((receiver, kind));
        self.sink(receiver);
        // An unknown receiver could refer to unrelated arrays. Avoid
        // synthesizing a numeric store through it. The solver links
        // indexed reads on the concrete rewritten tokens to their elements.
        if fields.contains_key("$array")
            && !self
                .sources(receiver)
                .iter()
                .any(|source| matches!(source, FlowVar::Open | FlowVar::Outside))
        {
            // The solver propagates future inserts through the same load.
            // Link each newly discovered slot once, even across many writes.
            let elements = if let Some(&elements) = self.array_unions.get(&receiver) {
                elements
            } else {
                let elements = self.load(receiver, "$elements".into());
                self.array_unions.insert(receiver, elements);
                elements
            };
            for (key, values) in fields {
                if !values.contains(&elements)
                    && key
                        .strip_prefix("exact:")
                        .is_some_and(|k| k.parse::<usize>().is_ok())
                {
                    // This moves existing elements. Feeding the open
                    // position back into the union would make a reorder
                    // indistinguishable from inserting an unknown value.
                    self.store_slot(receiver, key, elements, StoreKind::Own);
                }
            }
        }
    }

    pub(super) fn array_arguments(&self, value: FlowVar) -> Option<Vec<FlowVar>> {
        // Only a fresh literal has a positional snapshot. A binding can
        // point at an array whose slots another alias has since mutated.
        // Leave those arguments to the heap's $elements relation.
        let fields = self.field_sources.get(&value)?;
        if !fields.contains_key("$array") || fields.contains_key("$spread") {
            return None;
        }
        let mut indexed = BTreeMap::new();
        for (field, values) in fields {
            if let Some(index) = field
                .strip_prefix("exact:")
                .and_then(|key| key.parse::<usize>().ok())
            {
                if values.len() != 1 {
                    return None;
                }
                indexed.insert(index, values[0]);
            }
        }
        if indexed.keys().copied().ne(0..indexed.len()) {
            return None;
        }
        Some(indexed.into_values().collect())
    }

    /// Whether a value read from a reassigned local may be one the rows cannot
    /// see into. The fields known of the local by name are then not all it has.
    pub(super) fn keeps_unseen_value(&self, value: FlowVar) -> bool {
        let mut seen = BTreeSet::from([value]);
        let mut queue = vec![value];
        let (mut kept, mut unseen) = (false, false);
        while let Some(value) = queue.pop() {
            kept |= self.kept.contains_key(&value);
            match self.copy_sources.get(&value) {
                Some(copied) => queue.extend(copied.iter().filter(|&&src| seen.insert(src))),
                None => {
                    unseen |= value != FlowVar::Prim && !self.field_sources.contains_key(&value);
                }
            }
        }
        kept && unseen
    }

    fn copy_fields(&mut self, target: FlowVar, source: FlowVar) {
        if self.copy_known_fields(target, source, false) {
            if self.keeps_unseen_value(source) {
                self.store(target, COPIED_FROM.into(), source);
            }
        } else if source != FlowVar::Prim && !self.data_literals.contains(&source) {
            // The rows do not know which fields the source has, so both
            // objects escape. Every field of the source may be one of the
            // target from here on: a read of a field of the target is also
            // answered from the source, beside the unknown value an escaped
            // object holds.
            self.store(target, COPIED_FROM.into(), source);
            self.rewrite(target);
            self.sink(source);
        }
    }

    /// A function can spread a module constant before the walk reaches
    /// its initializer. Read the literal's named fields from the heap so
    /// their values arrive when the binding and its stores are lowered.
    /// The spread value can also be a join of such constants.
    pub(super) fn spread_fields(&mut self, source: FlowVar) -> BTreeMap<Box<str>, Vec<FlowVar>> {
        let mut fields = self.known_fields(source);
        if self.frames.is_empty() || !matches!(source, FlowVar::Local(_) | FlowVar::Temp(_)) {
            return fields;
        }
        for binding in self.sources(source) {
            let FlowVar::Local(id) = binding else {
                continue;
            };
            if self.copy_sources.contains_key(&binding) {
                continue;
            }
            let symbol = oxc_semantic::SymbolId::from_usize(id as usize);
            let declaration = self.scoping.symbol_declaration(symbol);
            if let oxc_ast::AstKind::VariableDeclarator(decl) = self.nodes.kind(declaration)
                && decl.kind.is_const()
                && matches!(decl.id, BindingPattern::BindingIdentifier(_))
                && let Some(Expression::ObjectExpression(object)) =
                    decl.init.as_ref().map(Expression::get_inner_expression)
            {
                for property in &object.properties {
                    if let ObjectPropertyKind::ObjectProperty(prop) = property
                        && prop.kind == PropertyKind::Init
                        && !prop.computed
                        && let Some(name) = prop.key.static_name()
                        && name != "__proto__"
                    {
                        let key: Box<str> = format!("exact:{name}").into();
                        let value = self.load(binding, key.clone());
                        fields.entry(key).or_default().push(value);
                    }
                }
            }
        }
        fields
    }

    pub(super) fn copy_known_fields(
        &mut self,
        target: FlowVar,
        source: FlowVar,
        snapshot: bool,
    ) -> bool {
        let fields = self.spread_fields(source);
        if fields.is_empty() {
            return false;
        }
        // A write through an alias can add a field even to a literal.
        // Keep the source link so a later mutation of a copied value can
        // reach that field after the solver has resolved the alias.
        self.store(target, SNAPSHOT_SOURCE.into(), source);
        if !snapshot && !self.data_literals.contains(&source) {
            // An aliased source can have more properties than lowering
            // sees. For a fresh data literal the writes below cover them all.
            self.rewrite(target);
        }
        if fields.contains_key("$elements") {
            // Array insertion can create enumerable numeric keys with
            // unknown positions. A spread can copy those values too.
            let numeric = crate::ts::constraints::NUMERIC_ELEMENTS;
            let elements = self.load(source, numeric.into());
            self.emit_store(target, numeric.into(), elements, StoreKind::Unindexed);
        }
        for (field, values) in fields {
            if field.starts_with("exact:") {
                // Each spread can feed its own source binding through an
                // assignment. Copy each distinct source once per field so
                // later snapshots do not double the previous stores.
                let mut seen = BTreeSet::new();
                for value in values {
                    if seen.insert(value) {
                        if snapshot {
                            self.emit_store(target, field.clone(), value, StoreKind::Unindexed);
                        } else {
                            self.write_field(target, field.clone(), value, StoreKind::Possible);
                        }
                    }
                }
            }
        }
        true
    }

    fn keyed_descriptor(
        &mut self,
        site: FlowSpan,
        model: &str,
        target: FlowVar,
        descriptor: FlowVar,
    ) {
        let (value, getter) =
            self.descriptor_fields(target, descriptor, KEYED_MEMBER, KEYED_MEMBER);
        let returned = self.installed_getter(site, model, target, getter);
        // An unknown key can also replace a known named property.
        let fields = self.known_fields(target);
        let indexed = fields.contains_key("$array")
            || fields.contains_key("$elements")
            || fields.contains_key("exact:length");
        for key in fields.into_keys().filter(|k| k.starts_with("exact:")) {
            for source in [value, returned] {
                self.emit_store(target, key.clone(), source, StoreKind::Possible);
            }
        }
        if !indexed {
            return;
        }
        // An unknown key can replace an index on a copied array. Keep
        // both possible values without assigning either a position.
        for source in [value, returned] {
            self.emit_store(
                target,
                crate::ts::constraints::NUMERIC_ELEMENTS.into(),
                source,
                StoreKind::Unindexed,
            );
        }
    }

    fn descriptor_fields(
        &mut self,
        target: FlowVar,
        descriptor: FlowVar,
        slot: &str,
        getter_key: &str,
    ) -> (FlowVar, FlowVar) {
        let value = self.load(descriptor, "exact:value".into());
        if getter_key != crate::ts::constraints::DESCRIPTOR_ENTRIES {
            self.flows
                .intrinsic_roots
                .push((value, Intrinsic::DescriptorValue(descriptor)));
        }
        // The extra link for a descriptor map carries mutation aliases.
        // It does not mean a computed store has replaced an array element.
        self.emit_store(target, slot.into(), value, StoreKind::Unindexed);
        let getter = self.load(descriptor, "exact:get".into());
        self.store(target, accessor_field(true, getter_key), getter);
        let setter = self.load(descriptor, "exact:set".into());
        self.store(target, accessor_field(false, KEYED_MEMBER), setter);
        (value, getter)
    }

    /// Only a possible read activates the getter. A bare member read
    /// has no call site, so retain the installer as its registration
    /// without claiming the getter ran synchronously at installation.
    fn installed_getter(
        &mut self,
        site: FlowSpan,
        model: &str,
        target: FlowVar,
        getter: FlowVar,
    ) -> FlowVar {
        let invoked = self.temp();
        self.copy(invoked, FlowVar::Prim);
        self.flows
            .intrinsic_roots
            .push((invoked, Intrinsic::DescriptorGetter { target, getter }));
        self.model_invoke(
            site,
            &format!("callback:{model}"),
            invoked,
            target,
            Vec::new(),
            None,
        )
    }

    fn define_descriptors(
        &mut self,
        site: FlowSpan,
        model: &str,
        target: FlowVar,
        map: FlowVar,
        kind: StoreKind,
    ) {
        let descriptors = self.known_fields(map);
        if map != FlowVar::Prim {
            self.flows
                .intrinsic_roots
                .push((target, Intrinsic::DescriptorMap(map)));
            if descriptors.is_empty() {
                self.computed_write(target);
            }
            // A helper, copy or earlier store can supply additional
            // entries beyond the literal shape available here.
            let descriptor = self.load(map, crate::ts::constraints::DESCRIPTOR_ENTRIES.into());
            // This union includes named getters. Keep it for
            // mutation effects, separate from indexed reads.
            let entries = crate::ts::constraints::DESCRIPTOR_ENTRIES;
            let (_, getter) = self.descriptor_fields(target, descriptor, entries, entries);
            self.installed_getter(site, model, target, getter);
            // The map can reach the installer through a parameter.
            // Retain a possible serialization getter separately from
            // the union of all getter registrations.
            if !descriptors.contains_key("exact:toJSON") {
                let entry = self.load(map, "exact:toJSON".into());
                let getter = self.load(entry, "exact:get".into());
                self.store(target, accessor_field(true, "exact:toJSON"), getter);
            }
            // Only computed entries can also define an arbitrary
            // inherited property such as toJSON. Keep unrelated
            // named getters out of that lookup.
            let keyed = self.load(map, KEYED_MEMBER.into());
            let getter = self.load(keyed, "exact:get".into());
            self.store(target, accessor_field(true, KEYED_MEMBER), getter);
        }
        for (field, values) in descriptors {
            for value in values {
                self.define_descriptor(site, model, target, &field, value, kind);
            }
        }
    }

    fn define_descriptor(
        &mut self,
        site: FlowSpan,
        model: &str,
        target: FlowVar,
        field: &str,
        descriptor: FlowVar,
        kind: StoreKind,
    ) {
        let fields = self.known_fields(descriptor);
        if let Some(values) = fields.get("exact:value") {
            for value in values {
                self.write_field(target, field.into(), *value, kind);
            }
        }
        if let Some(getters) = fields.get("exact:get") {
            for &getter in getters {
                self.store(target, super::accessor_field(true, field), getter);
                let returned = self.installed_getter(site, model, target, getter);
                self.store(target, field.into(), returned);
            }
            self.rewrite(target);
        }
        if let Some(setters) = fields.get("exact:set") {
            for &setter in setters {
                self.store(target, super::accessor_field(false, field), setter);
                self.sink(setter);
            }
            self.rewrite(target);
        }
        if !fields.contains_key("exact:value") && !fields.contains_key("exact:get") {
            // The descriptor itself can come from a parameter or a rest
            // binding. Keep its effects even without a literal data field.
            // The getter may come from an accessor on the descriptor.
            // Retain the known property name when installing it.
            let (value, getter) = self.descriptor_fields(
                target,
                descriptor,
                crate::ts::constraints::DESCRIPTOR_ENTRIES,
                field,
            );
            let returned = self.installed_getter(site, model, target, getter);
            // A helper or prototype may supply a descriptor whose shape
            // was unavailable above. The destination key is still known.
            for source in [value, returned] {
                self.write_field(target, field.into(), source, StoreKind::Possible);
            }
        }
        if fields.is_empty() {
            self.rewrite(target);
            self.sink(descriptor);
        }
    }

    fn indirect_property_write(
        &mut self,
        site: FlowSpan,
        writer: Intrinsic,
        arguments: &[FlowVar],
    ) {
        // The property name or descriptor may no longer be available.
        // Leave reads through any alias open, including iterator reads.
        if let Some((&target, values)) = arguments.split_first() {
            self.computed_write(target);
            // The installed value can itself be mutated through a
            // subsequent read, including iteration over a copied index.
            match (writer, values) {
                (Intrinsic::Assign, _) => {
                    for &source in values {
                        self.copy_fields(target, source);
                    }
                }
                (Intrinsic::DefineProperty, [_, descriptor, ..]) => {
                    self.keyed_descriptor(
                        site,
                        "global:Object.defineProperty",
                        target,
                        *descriptor,
                    );
                }
                (Intrinsic::DefineProperties, [map, ..]) => {
                    self.define_descriptors(
                        site,
                        "global:Object.defineProperties",
                        target,
                        *map,
                        StoreKind::Possible,
                    );
                }
                _ => {}
            }
            for &value in values {
                self.sink(value);
            }
        }
    }

    fn reflect_write(&mut self, arguments: &[FlowVar]) {
        // An indirect call has lost its literal property name.
        if let Some(&target) = arguments.get(3).or_else(|| arguments.first()) {
            self.computed_write(target);
            if let Some(&value) = arguments.get(2) {
                self.keyed_member(target, value);
            }
        }
        if let Some(&value) = arguments.get(2) {
            self.sink(value);
        }
    }

    // The invoked method may only become known through a heap read.
    // Keep the receiver, arguments and return flow for aliases as well
    // as calls spelled Reflect.apply.
    fn reflect_apply(&mut self, site: FlowSpan, arguments: &[FlowVar]) -> Option<FlowVar> {
        let [callee, receiver, args, ..] = arguments else {
            return None;
        };
        let positional = self.array_arguments(*args);
        let spread = positional.is_none().then_some(0);
        let values = positional.unwrap_or_else(|| vec![self.apply_elements(*args)]);
        self.forward_write(site, *callee, *receiver, &values);
        Some(self.model_invoke(
            site,
            "global:Reflect.apply",
            *callee,
            *receiver,
            values,
            spread,
        ))
    }

    fn apply_elements(&mut self, list: FlowVar) -> FlowVar {
        let values = self.load(list, crate::ts::constraints::NUMERIC_ELEMENTS.into());
        // The element union lacks indexed getter results. Resolve them
        // together with the possible effects of computed properties.
        self.flows
            .intrinsic_roots
            .push((values, Intrinsic::ApplySource(list)));
        values
    }

    /// The leading values of `list` if it is the `arguments` of the function
    /// around it and that function leaves them in place.
    fn forwarded_positions(&mut self, list: FlowVar) -> Option<Vec<FlowVar>> {
        let owner = self.frames.iter().rev().find(|frame| !frame.arrow)?;
        if owner.arguments_object != Some(list) {
            return None;
        }
        let positions = 0..owner.effective_params;
        match owner.arguments_use {
            // No other code has seen the object yet, so the parameters are
            // its values. The heap would also give what other code adds to
            // any array it cannot tell apart from this one.
            ArgumentsUse::ForwardedOnce => {
                let span = owner.span;
                Some(positions.map(|at| FlowVar::Param(span, at)).collect())
            }
            ArgumentsUse::Forwarded => Some(
                positions
                    .map(|at| self.load(list, format!("exact:{at}").into()))
                    .collect(),
            ),
            ArgumentsUse::Shared | ArgumentsUse::Replaced => None,
        }
    }

    fn applied_arguments(&mut self, array: FlowVar) -> Vec<FlowVar> {
        self.array_arguments(array)
            .unwrap_or_else(|| vec![self.apply_elements(array)])
    }

    pub(super) fn install_accessor(
        &mut self,
        callee: FlowVar,
        receiver: FlowVar,
        arguments: &[FlowVar],
    ) {
        if self.legacy_accessors
            && let Some(&accessor) = arguments.get(1)
        {
            for (method, getter) in [
                (Intrinsic::DefineGetter, true),
                (Intrinsic::DefineSetter, false),
            ] {
                if self.has_intrinsic(callee, method) {
                    self.store(receiver, accessor_field(getter, KEYED_MEMBER), accessor);
                    self.rewrite(receiver);
                    self.sink(accessor);
                }
            }
        }
    }

    fn invalidate_receiver(
        &mut self,
        site: FlowSpan,
        callee: FlowVar,
        receiver: FlowVar,
        arguments: &[FlowVar],
    ) {
        self.install_accessor(callee, receiver, arguments);
        if self.has_intrinsic(callee, Intrinsic::ArrayMutation) {
            self.rewrite_array_slots(receiver, self.known_fields(receiver), Rewrite::ArraySlots);
            // An outer call/apply cannot replace the receiver of a
            // bound method. The copy relation includes nested binds.
            for source in self.sources(callee) {
                if let Some(binding) = self.flows.bound_values.get(&source) {
                    let bound = binding.receiver;
                    self.rewrite_array_slots(bound, self.known_fields(bound), Rewrite::ArraySlots);
                }
            }
        }
        let set = self.has_intrinsic(callee, Intrinsic::Set);
        let writers = self
            .sources(callee)
            .into_iter()
            .filter_map(|src| self.intrinsics.get(&src).copied())
            .filter(|kind| kind.is_property_writer())
            .collect::<Vec<_>>();
        if set || !writers.is_empty() {
            // Explicit invocation replaces neither the bound receiver nor
            // the arguments already supplied by bind.
            for source in self.sources(callee) {
                if let Some(binding) = self.flows.bound_values.get(&source) {
                    let mut args = binding.prefix.clone();
                    args.extend_from_slice(arguments);
                    if set {
                        self.reflect_write(&args);
                    }
                    for &writer in &writers {
                        self.indirect_property_write(site, writer, &args);
                    }
                }
            }
            if set {
                self.reflect_write(arguments);
            }
            for writer in writers {
                self.indirect_property_write(site, writer, arguments);
            }
        }
    }

    fn indirect_write(
        &mut self,
        site: FlowSpan,
        callee: FlowVar,
        receiver: FlowVar,
        arguments: &[FlowVar],
        result: FlowVar,
    ) {
        self.forward_write(site, callee, receiver, arguments);
        if self.has_intrinsic(callee, Intrinsic::ReflectApply)
            && let Some(returned) = self.reflect_apply(site, arguments)
        {
            self.copy(result, returned);
        }
    }

    fn forward_write(
        &mut self,
        site: FlowSpan,
        callee: FlowVar,
        receiver: FlowVar,
        arguments: &[FlowVar],
    ) {
        self.invalidate_receiver(site, callee, receiver, arguments);
        // A forwarded call or apply passes the actual method as its
        // receiver and the object to mutate as the first argument.
        if let Some((&target, rest)) = arguments.split_first() {
            if self.has_intrinsic(callee, Intrinsic::Call) {
                self.invalidate_receiver(site, receiver, target, rest);
            }
            if self.has_intrinsic(callee, Intrinsic::Apply) {
                // apply accepts an omitted argument list. For a stored
                // array the element union can also be the only value here.
                let values = rest
                    .first()
                    .map_or_else(Vec::new, |&args| self.applied_arguments(args));
                self.invalidate_receiver(site, receiver, target, &values);
            }
        }
    }

    pub(super) fn forward_bound_calls(
        &mut self,
        callee: FlowVar,
        site: FlowSpan,
        arguments: &[FlowVar],
        spread: Option<usize>,
        result: FlowVar,
    ) {
        let sources = self.sources(callee);
        let mut applies = false;
        for source in &sources {
            match self.intrinsics.get(source) {
                Some(&writer) if writer.is_property_writer() => {
                    self.indirect_property_write(site, writer, arguments)
                }
                Some(Intrinsic::Set) => self.reflect_write(arguments),
                Some(Intrinsic::ReflectApply) => applies = true,
                _ => {}
            }
        }
        if applies && let Some(returned) = self.reflect_apply(site, arguments) {
            self.copy(result, returned);
        }
        if !sources
            .iter()
            .any(|var| self.flows.bound_values.contains_key(var))
        {
            return;
        }
        // Each path invokes only its outermost wrapper. Invoking an inner
        // bind separately would drop later captures and shift the arguments.
        let mut bound = Vec::new();
        let mut pending = vec![callee];
        let mut seen = BTreeSet::new();
        while let Some(var) = pending.pop() {
            if !seen.insert(var) {
                continue;
            }
            if let Some(binding) = self.flows.bound_values.get(&var) {
                bound.push(binding.clone());
            } else if let Some(inputs) = self.copy_sources.get(&var) {
                pending.extend(inputs);
            }
        }
        for binding in bound {
            let count = binding.prefix.len();
            let mut args = binding.prefix;
            args.extend_from_slice(arguments);
            self.indirect_write(site, binding.target, binding.receiver, &args, result);
            // The bound prefix and the later invocation can each
            // contain a spread. Compose only two known tails.
            if let (Some(first), Some(next)) = (binding.spread_from, spread)
                && let Some(&key) = args.get(first)
                && let Some((_, mut positions)) = self.flows.spread_positions.get(&key).cloned()
            {
                let combined = self.temp();
                self.copy(combined, key);
                args[first] = combined;
                if let Some((_, tail)) = arguments
                    .get(next)
                    .and_then(|v| self.flows.spread_positions.get(v))
                {
                    positions.extend_from_slice(&arguments[..next]);
                    positions.extend_from_slice(tail);
                    self.flows
                        .spread_positions
                        .insert(combined, (args.len() - first, positions));
                }
            }
            let returned = self.model_invoke(
                site,
                "member:bind",
                binding.target,
                binding.receiver,
                args,
                binding
                    .spread_from
                    .or_else(|| spread.map(|position| position + count)),
            );
            self.copy(result, returned);
        }
    }

    fn executor_values(&mut self, promise: FlowVar, executor: FlowVar) {
        let functions = self
            .sources(executor)
            .into_iter()
            .filter_map(|value| match value {
                FlowVar::Function(span) => Some(span),
                _ => None,
            })
            .collect::<Vec<_>>();
        for span in functions {
            for (index, field) in [(0, "$fulfilled"), (1, "$rejected")] {
                let parameter = FlowVar::Param(span, index);
                let calls = self
                    .flows
                    .calls
                    .iter()
                    .filter(|call| self.sources(call.callee).contains(&parameter))
                    .cloned()
                    .collect::<Vec<_>>();
                for call in calls {
                    if let Some(&value) = call.arguments.first() {
                        self.store(promise, field.into(), value);
                    }
                }
            }
        }
        self.store(promise, "$fulfilled".into(), FlowVar::Open);
        self.store(promise, "$rejected".into(), FlowVar::Open);
    }
}

fn static_length(expression: &Expression<'_>) -> Option<usize> {
    let Expression::ArrayExpression(array) = expression.get_inner_expression() else {
        return None;
    };
    array
        .elements
        .iter()
        .all(|element| {
            !matches!(
                element,
                ArrayExpressionElement::SpreadElement(_) | ArrayExpressionElement::Elision(_)
            )
        })
        .then_some(array.elements.len())
}

fn is_function(argument: &Argument<'_>) -> bool {
    argument.as_expression().is_some_and(|expression| {
        matches!(
            expression.get_inner_expression(),
            Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_)
        )
    })
}

/// A direct literal cannot receive additional properties before the builtin
/// consumes it. Aliases and partial shapes must retain an escape guard.
pub(super) fn literal_data_object(expression: &Expression<'_>) -> bool {
    let Expression::ObjectExpression(object) = expression.get_inner_expression() else {
        return false;
    };
    // Descriptor lookup includes inherited fields. An object literal
    // with an explicit prototype need not name its own value or getter.
    object.properties.iter().all(|property| {
        matches!(property, ObjectPropertyKind::ObjectProperty(property)
        if property.kind == PropertyKind::Init && !property.computed
            && property.key.static_name().as_deref() != Some("__proto__"))
    })
}

fn literal_descriptor_map(expression: &Expression<'_>) -> bool {
    let Expression::ObjectExpression(object) = expression.get_inner_expression() else {
        return false;
    };
    literal_data_object(expression) && object.properties.iter().all(|property| matches!(property, ObjectPropertyKind::ObjectProperty(property) if literal_data_object(&property.value)))
}
