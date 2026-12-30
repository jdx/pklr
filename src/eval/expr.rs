//! Evaluating expressions.

use super::*;

/// `error`, raised where `expr` is written unless something inside it was
/// recorded first.
#[cold]
fn located(mut error: Error, expr: &Expr) -> Error {
    error.locate(expr.location());
    error
}

impl Evaluator {
    /// Evaluate `expr`. Literals and plain name lookups, which are most of the
    /// expressions evaluated, are answered here without allocating the boxed
    /// future that a recursive evaluation needs.
    pub(super) fn eval_expr(&mut self, expr: &Expr, scope: &Scope, depth: usize) -> Result<Value> {
        if self.failed_seen
            && depth <= self.max_depth
            && let Some(scope) = self.without_stale_module(scope)?
        {
            return self.eval_expr(expr, &scope, depth);
        }
        // Comparing values that hold a failed member can raise it, which
        // only the evaluator does.
        if depth <= self.max_depth
            && !(self.failed_seen && matches!(expr, Expr::Binop(..)))
            && let Some(result) = eval_simple_expr(expr, scope, depth, self.max_depth)
        {
            return result;
        }
        let result = self
            .eval_expr_boxed(expr, scope, depth)
            .map_err(|error| located(error, expr));
        // A member read that selects one failed member raises its error.
        if self.failed_seen
            && let Ok(Value::Failed(message)) = &result
            && matches!(
                expr,
                Expr::Field(..) | Expr::NullSafeField(..) | Expr::Call(..) | Expr::Index(..)
            )
        {
            return Err(Error::eval(message.clone()));
        }
        result
    }

    pub(super) fn eval_expr_boxed(
        &mut self,
        expr: &Expr,
        scope: &Scope,
        depth: usize,
    ) -> Result<Value> {
        if depth > self.max_depth || crate::stack::exhausted() {
            crate::stack::limit_hit();
            return Err(Error::Eval("maximum recursion depth exceeded".into()));
        }
        self.check_cancelled()?;
        match expr {
            Expr::Null => Ok(Value::Null),
            Expr::Bool(b) => Ok(Value::Bool(*b)),
            Expr::Int(n) => Ok(Value::Int(*n)),
            Expr::Float(f) => Ok(Value::Float(*f)),
            Expr::String(s) => Ok(Value::String(Arc::clone(s))),
            Expr::StringInterpolation(parts) => {
                let mut result = String::new();
                for part in parts {
                    match part {
                        StringInterpPart::Literal(s) => result.push_str(s),
                        StringInterpPart::Expr(e) => {
                            let val = self.eval_expr(e, scope, depth + 1)?;
                            match &val {
                                Value::String(s) => result.push_str(s),
                                _ => result.push_str(&self.value_to_string(&val, depth + 1)?),
                            }
                        }
                    }
                }
                Ok(Value::String(result.into()))
            }
            Expr::Ident(name) => scope
                .get(name)
                .map(|value| {
                    stdlib::builtin_marker_class(name, value)
                        .or_else(|| alias_over_class(name, value, scope))
                        .unwrap_or_else(|| value.clone())
                })
                .or_else(|| {
                    scope
                        .poison_of(name)
                        .is_none()
                        .then(|| stdlib::stdlib_class(name))?
                })
                .or_else(|| type_alias_value(name, scope))
                .or_else(|| unbound_stdlib_type(name, scope))
                .ok_or_else(|| {
                    Error::eval(
                        scope
                            .poison_of(name)
                            .cloned()
                            .unwrap_or_else(|| format!("Cannot find property `{name}`.").into()),
                    )
                }),
            Expr::Lambda(params, body) => {
                // The body is shared with the AST unless one of the rewrites
                // below applies to it.
                let mut body = Arc::clone(body);
                if !self.deferred_const.is_empty()
                    && let Some((_, message)) =
                        self.deferred_const.get(&(Arc::as_ptr(&body) as usize))
                {
                    let raise = Expr::String(Arc::clone(message));
                    body = Arc::new(Expr::Throw(ExprBox::at(raise, body.location().into())));
                }
                if needs_method_result_types(&body) {
                    capture_method_result_types(Arc::make_mut(&mut body), scope);
                }
                let mut names = HashSet::default();
                collect_unshadowed_names(&body, &mut names);
                // A body that names a type captures the whole scope (below),
                // so resolving its aliases leaves `names` as it is.
                if names.contains(NAMES_A_TYPE) && scope.has_type_aliases() {
                    capture_type_aliases(Arc::make_mut(&mut body), scope, &self.deferred_const);
                }
                let mut refs = HashSet::default();
                let shadows = params.iter().map(nm).collect::<HashSet<_>>();
                collect_expr_refs(&body, &mut refs, &shadows);
                // Capture only the bindings the body can reach: every name it
                // mentions, ignoring shadowing, plus the implicit receivers.
                // Flattening the whole scope for every lambda value, and
                // restoring all of it on every call, dominated evaluation. An
                // object built in the body sees its enclosing bindings through
                // `outer`, so a body that mentions `outer` keeps everything, as
                // does a body that names a type (see `NAMES_A_TYPE`).
                let captured_body = throw_failed_reads(body, &refs, scope);
                // `ModuleOutput.text` is the only consumer of this hidden
                // binding, reached through `super.text`. In particular, a
                // renderer converter that merely constructs a typed value
                // must not retain the output's implicit module value through
                // its type-resolution capture.
                let captures_output_text_context = names.contains("super");
                let captured = if names.contains("outer") || names.contains(NAMES_A_TYPE) {
                    let mut captured = scope.flatten();
                    if !captures_output_text_context {
                        captured.shift_remove(MODULE_OUTPUT_TEXT_CONTEXT);
                    }
                    captured
                } else {
                    scope.flatten_names(
                        names
                            .iter()
                            .map(|name| &**name)
                            .chain(["this", "module", "super", SUPER_MODULE_NAME])
                            .chain(
                                captures_output_text_context.then_some(MODULE_OUTPUT_TEXT_CONTEXT),
                            ),
                    )
                };
                let mut captured = captured;
                // A type alias named as a value is a `TypeAlias`, which the
                // lambda needs bound to reach it.
                for name in &refs {
                    // A local that reuses the alias's name stays what it is.
                    if scope.get(name).is_some() && !scope.bound_by_alias(name) {
                        continue;
                    }
                    if let Some(value) = type_alias_value(name, scope) {
                        captured.insert(nm(format!("{TYPE_ALIAS_VALUE_PREFIX}{name}")), value);
                    }
                    if may_be_stdlib_type(name) {
                        let pending = format!("{PENDING_MEMBER_PREFIX}{name}");
                        if scope.get(&pending).is_some() {
                            captured.insert(nm(pending), Value::Null);
                        }
                    }
                }
                if names.contains(NAMES_A_TYPE) || names.contains("module") {
                    scope.capture_identities(&mut captured);
                }
                if names.contains(WRITES_A_BODY) {
                    scope.capture_declared(&mut captured);
                }
                // Only a function of the module being output needs it. A call
                // knows its module only if the function names one or a type.
                if !self.module_copies.is_empty()
                    && (scope.type_namespace.is_none()
                        || scope.type_namespace == self.output_namespace)
                {
                    scope.capture_inner_bindings(&mut captured);
                }
                // The captured `this` lacks its failed members, whose errors
                // the scope holds.
                // A function element reaches the listing again when called,
                // also through a name it captured it under.
                if let Some(positions) = scope.get(LISTING_FUNCTIONS)
                    && (names.contains("this") || captures_this_under_a_name(&captured))
                {
                    captured.insert(nm(LISTING_FUNCTIONS), positions.clone());
                }
                if names.contains("this") {
                    // A `this` that is a value under a constraint stays complete.
                    if let Some(value) = scope.get(CONSTRAINED_VALUE) {
                        captured.insert(nm(CONSTRAINED_VALUE), value.clone());
                    }
                    let failures = scope.this_failures();
                    if !failures.is_empty() {
                        captured.insert(nm(THIS_FAILURES), Value::Object(Arc::new(failures), None));
                    }
                }
                // So does an object captured through a `local` naming `this`.
                let mut by_alias = ObjectMap::default();
                for name in refs.iter().filter(|_| scope.has_this_aliases()) {
                    if shadows.contains(name) {
                        continue;
                    }
                    let (mut failures, captured_before) = match scope.this_alias(name) {
                        Some(ThisAlias::Local(level)) => (level.this_failures(), false),
                        Some(ThisAlias::Captured(failures)) => (failures.clone(), true),
                        None => continue,
                    };
                    if scope.alias_is_this(name) {
                        failures.extend(scope.this_failures());
                    }
                    // An alias of the captured `this` stays one in the
                    // lambda, even with no failed member.
                    if captured_before || !failures.is_empty() || scope.alias_is_this(name) {
                        by_alias.insert(name.clone(), Value::Object(Arc::new(failures), None));
                    }
                }
                if !by_alias.is_empty() {
                    captured.insert(nm(ALIAS_FAILURES), Value::Object(Arc::new(by_alias), None));
                }
                let captured = Arc::new(captured);
                self.register_lambda_guard(&captured);
                Ok(Value::Lambda(Arc::clone(params), captured_body, captured))
            }
            Expr::InferredNew(ty, entries) => {
                let (name, params) = inferred_new_type(ty, scope, 0)?;
                self.eval_expr(
                    &Expr::New(
                        Some(name),
                        infer_listing_elements(ty, entries, scope),
                        params,
                    ),
                    scope,
                    depth + 1,
                )
            }
            Expr::New(type_name, entries, generic_params) => {
                let mut constructor_scope = scope.child();
                constructor_scope.set("super", Value::Object(Arc::default(), None));
                constructor_scope.receiver_entries = Some(entries.clone());
                constructor_scope.receiver_list_base = None;
                let scope = &constructor_scope;
                // A Dynamic holding only elements renders as a JSON array. If
                // a generator may create either elements or members, decide
                // based on the branch actually taken.
                let has_elements = matches!(type_name.as_deref(), None | Some("Dynamic"))
                    && entries_are_listing_amendment(entries);
                let defines_members = has_elements && entries_define_members(entries);
                let element_kind = ListKind::Dynamic;
                let eval_elements = |this: &mut Self| -> Result<Vec<Value>> {
                    let mut listing_scope = scope.child();
                    listing_scope.set(
                        "super",
                        Value::List(ListValue::new(element_kind, Vec::new())),
                    );
                    listing_scope.receiver_list_base = Some(0);
                    let mut items = Vec::new();
                    this.eval_listing_entries(
                        entries,
                        &listing_scope,
                        depth + 1,
                        &mut items,
                        None,
                    )?;
                    Ok(items)
                };
                match type_name.as_deref() {
                    Some("module") => Err(Error::Eval("`new module` is not supported".into())),
                    _ if has_elements && !defines_members => Ok(Value::List(ListValue::new(
                        element_kind,
                        eval_elements(self)?,
                    ))),
                    _ if has_elements => {
                        let object = self.eval_entries(entries, scope, depth + 1)?;
                        if matches!(&object, Value::Object(map, source)
                            if map.is_empty()
                                && source.as_ref().is_none_or(|s| s.poisoned_members.is_none()))
                        {
                            let items = eval_elements(self)?;
                            if !items.is_empty() {
                                return Ok(Value::List(ListValue::new(element_kind, items)));
                            }
                        }
                        // `new Dynamic { 1; x = 2 }` is a Dynamic too.
                        Ok(if type_name.as_deref() == Some("Dynamic") {
                            tag_dynamic(object)
                        } else {
                            object
                        })
                    }
                    Some("Listing") => {
                        if entries.iter().any(|entry| {
                            matches!(entry, Entry::Property(prop)
                                if &*prop.name != "default"
                                    && !has_modifier(&prop.modifiers, Modifier::Local))
                        }) {
                            return Err(Error::Eval(
                                "Object of type `Listing` cannot have a property (other than `default`)."
                                    .into(),
                            ));
                        }
                        let elem_class = listing_elem_class(generic_params, scope);
                        Ok(Value::List(self.eval_listing_body(
                            None, entries, scope, depth, elem_class,
                        )?))
                    }
                    Some("Mapping") => {
                        check_member_kinds("Mapping", "Mapping", entries, false)?;
                        // If the Mapping has a value type param (e.g., Mapping<String, Step>),
                        // resolve it as a default template so entries inherit the class type.
                        let value_type_defaults = generic_params
                            .iter()
                            .skip(1)
                            .filter_map(|name| {
                                let name = mapping_value_type_base(name);
                                resolve_dotted(scope, name).map(|value| (name.to_string(), value))
                            })
                            .collect::<Vec<_>>();
                        let mut map = ObjectMap::default();
                        self.eval_mapping_entries_with_type_default(
                            entries,
                            scope,
                            depth,
                            &mut map,
                            &value_type_defaults,
                            generic_params.get(1..).unwrap_or(&[]),
                            MappingInheritedDefault::default(),
                        )?;
                        // Build ObjectSource with a synthetic `default` entry so that
                        // body amendments (`steps { ["x"] { ... } }`) merge new entries
                        // with the value type class, preserving type_name for converters.
                        let mut src_entries = entries.to_vec();
                        if value_type_defaults.len() == 1
                            && !entries
                                .iter()
                                .any(|e| matches!(e, Entry::Property(p) if &*p.name == "default"))
                        {
                            // Inject a synthetic default property referencing the value type
                            let vt_name = mapping_value_type_base(&generic_params[1]).to_string();
                            src_entries.push(Entry::Property(Arc::new(Property {
                                at: Default::default(),
                                annotations: vec![],
                                doc: None,
                                modifiers: vec![],
                                name: "default".into(),
                                type_ann: None,
                                value: Some(Expr::New(Some(vt_name), vec![].into(), vec![])),
                                body: None,
                                is_method: false,
                            })));
                        }
                        let source_body_members =
                            src_entries.iter().filter_map(entry_member_name).collect();
                        let deprecated = collect_deprecated(&src_entries);
                        // An amendment replays the entry headers where they
                        // were written.
                        let mut body_scope = scope.open_body();
                        body_scope.keeps_header = super::entries::headers_name_a_member(entries);
                        let source = ObjectSource {
                            entries: src_entries.into(),
                            captured: SourceScope::lazy(
                                &body_scope,
                                vec![name_of("outer"), name_of("this")],
                                vec!["outer", "this"],
                            ),
                            body_members: source_body_members,
                            is_open: true,
                            is_abstract: false,
                            type_name: None,
                            type_identity: None,
                            parent_type_names: Vec::new(),
                            parent_type_identities: Vec::new(),
                            entry_scopes: Vec::new(),
                            evaluated_properties: map.keys().cloned().collect(),
                            entry_names: None,
                            elements: Vec::new(),
                            mapping_value_types: generic_params.iter().skip(1).cloned().collect(),
                            deprecated,
                            poisoned_members: None,
                            module_annotations: None,
                            declared_as: None,
                            kind: ObjectKind::Mapping,
                            is_parsed_json: false,
                            is_module: false,
                            hidden_members: None,
                            prototype: None,
                        };
                        Ok(Value::Object(Arc::new(map), Some(Arc::new(source))))
                    }
                    Some("Dynamic") => {
                        let object = self.eval_entries(entries, scope, depth + 1)?;
                        Ok(tag_dynamic(object))
                    }
                    // `new Mixin { body }` is a function that amends its
                    // argument with `body`.
                    Some("Mixin") => {
                        let arg = "\0pklr:arg0";
                        Ok(Value::Lambda(
                            Arc::new([arg.to_string()]),
                            Arc::new(Expr::Binop(
                                BinOp::Add,
                                ExprBox::new(Expr::Ident(arg.into())),
                                ExprBox::new(Expr::ObjectBody(entries.clone())),
                            )),
                            Arc::new(scope.flatten()),
                        ))
                    }
                    _ => {
                        // A class an imported alias names goes by an internal key,
                        // which errors and the object's type leave out.
                        let written;
                        let mut base = None;
                        let type_name = match type_name.as_deref().and_then(alias_class_name) {
                            Some(name) => {
                                base = type_name.as_deref().and_then(|key| scope.get(key).cloned());
                                written = Some(name);
                                &written
                            }
                            None => type_name,
                        };
                        // Check if type name matches a class in scope (supports dotted names)
                        let base = base.or_else(|| resolve_members(scope, type_name.as_deref()?));
                        let base = match base {
                            Some(base) => Some(base),
                            None => match type_name.as_deref() {
                                Some(name) => self.builtin_class(name)?,
                                None => None,
                            },
                        };
                        // A class whose definition failed (for example one
                        // reading a `module` property not evaluated yet) is
                        // poisoned; report why instead of building a bare object.
                        if base.is_none()
                            && let Some(message) = type_name
                                .as_deref()
                                .and_then(|name| poisoned_member(scope, name.trim_end_matches('?')))
                        {
                            return Err(Error::eval(message));
                        }
                        // A name that is no class here, such as a `local`
                        // class of the module this one amends, is no type.
                        if base.is_none()
                            && let Some(name) = type_name.as_deref()
                            && let Some(message) = self.unresolved_type(
                                &crate::parser::TypeExpr::Named(name.to_string()),
                                scope,
                            )
                        {
                            return Err(Error::eval(message));
                        }
                        check_instantiable(scope, type_name.as_deref(), base.as_ref())?;
                        // A module is a class, of which `new` makes an
                        // instance as amending the module does.
                        if let Some(module) = &base
                            && let Some(instance) =
                                self.amend_module_value(module, entries, scope, depth)
                        {
                            return instance;
                        }
                        if let Some(Value::Object(ref base_map, Some(ref base_src))) = base {
                            check_no_elements(base_src, entries)?;
                            // Enforce open modifier: non-open classes reject new properties
                            // A class extending `module` inherits declarations this
                            // scope's `module` snapshot may not carry yet, so its
                            // closed check cannot be made here.
                            if !base_src.is_open
                                && !base_src.parent_type_names.iter().any(|n| n == "module")
                            {
                                // Collect all declared property names from the base class
                                // (includes those with no default value)
                                let base_names: std::collections::HashSet<Name> = base_src
                                    .entries
                                    .iter()
                                    .filter_map(|e| {
                                        if let Entry::Property(p) = e {
                                            Some(p.name.clone())
                                        } else {
                                            None
                                        }
                                    })
                                    .chain(base_map.keys().cloned())
                                    .collect();
                                for entry in entries.iter() {
                                    match entry {
                                        Entry::Property(p)
                                            if !has_modifier(&p.modifiers, Modifier::Local)
                                                && !base_names.contains(&p.name) =>
                                        {
                                            return Err(Error::eval(format!(
                                                "cannot add property '{}' to non-open class",
                                                p.name
                                            )))
                                            .located(entry.location());
                                        }
                                        Entry::DynProperty(Expr::String(key), _)
                                            if !base_names.contains(&**key) =>
                                        {
                                            return Err(Error::eval(format!(
                                                "cannot add property '{key}' to non-open class"
                                            )))
                                            .located(entry.location());
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            let is_open = base_src.is_open;
                            // Late binding: re-evaluate merged base + overlay entries
                            let mut result = self
                                .eval_amended_object(base_map, base_src, entries, scope, depth)?;
                            // Preserve the base class's is_open flag and tag the
                            // type_name so output.renderer.converters can match it.
                            if let Value::Object(_, ref mut src_slot) = result {
                                // Keep the identity resolved from the class value, including
                                // when the constructor expression uses an imported class.
                                let tn = base_src.type_name.clone().or_else(|| type_name.clone());
                                let new_src = if let Some(src) = src_slot.take() {
                                    let mut s = Arc::unwrap_or_clone(src);
                                    if s.is_open != is_open {
                                        s.is_open = is_open;
                                    }
                                    s.type_name = tn;
                                    s.parent_type_names = base_src.parent_type_names.clone();
                                    s
                                } else {
                                    ObjectSource {
                                        entries: Vec::new().into(),
                                        captured: SourceScope::default(),
                                        body_members: HashSet::default(),
                                        is_open,
                                        is_abstract: false,
                                        type_name: tn,
                                        type_identity: base_src.type_identity.clone(),
                                        parent_type_names: base_src.parent_type_names.clone(),
                                        parent_type_identities: base_src
                                            .parent_type_identities
                                            .clone(),
                                        entry_scopes: Vec::new(),
                                        evaluated_properties: Vec::new(),
                                        entry_names: None,
                                        elements: Vec::new(),
                                        mapping_value_types: Vec::new(),
                                        deprecated: merge_deprecated(&base_src.deprecated, entries),
                                        poisoned_members: None,
                                        module_annotations: base_src.module_annotations.clone(),
                                        declared_as: None,
                                        kind: ObjectKind::Object,
                                        is_parsed_json: false,
                                        is_module: false,
                                        hidden_members: None,
                                        prototype: None,
                                    }
                                };
                                *src_slot = Some(Arc::new(new_src));
                            }
                            Ok(result)
                        } else if let Some(Value::Object(base_map, base_src)) = base {
                            // Fallback: eager merge
                            let overlay = self.eval_entries(entries, scope, depth + 1)?;
                            let mut merged: ObjectMap = (*base_map).clone();
                            let mut deprecated = base_src
                                .as_ref()
                                .map(|s| s.deprecated.clone())
                                .unwrap_or_default();
                            if let Value::Object(overlay_map, overlay_src) = &overlay {
                                merged.extend(
                                    overlay_map.iter().map(|(k, v)| (k.clone(), v.clone())),
                                );
                                if let Some(os) = overlay_src.as_ref() {
                                    for (k, v) in &os.deprecated {
                                        deprecated.insert(k.clone(), v.clone());
                                    }
                                }
                            }
                            let mut src = ObjectSource {
                                entries: Vec::new().into(),
                                captured: SourceScope::default(),
                                body_members: HashSet::default(),
                                is_open: true,
                                is_abstract: false,
                                type_name: type_name.clone(),
                                type_identity: None,
                                parent_type_names: Vec::new(),
                                parent_type_identities: Vec::new(),
                                entry_scopes: Vec::new(),
                                evaluated_properties: Vec::new(),
                                entry_names: None,
                                elements: Vec::new(),
                                mapping_value_types: Vec::new(),
                                deprecated,
                                poisoned_members: None,
                                module_annotations: None,
                                declared_as: None,
                                kind: ObjectKind::Object,
                                is_parsed_json: false,
                                is_module: false,
                                hidden_members: None,
                                prototype: None,
                            };
                            if let Value::Object(overlay_map, overlay_src) = &overlay {
                                src.poisoned_members = merge_failed_members(
                                    &mut merged,
                                    base_src.as_deref(),
                                    overlay_map,
                                    overlay_src.as_deref(),
                                );
                            }
                            Ok(Value::Object(Arc::new(merged), Some(Arc::new(src))))
                        } else {
                            self.eval_entries(entries, scope, depth + 1)
                        }
                    }
                }
            }
            Expr::ObjectBody(entries) => {
                let mut body_scope = scope.child();
                body_scope.set("super", Value::Object(Arc::default(), None));
                self.eval_entries(entries, &body_scope, depth + 1)
            }
            Expr::Field(obj_expr, field) | Expr::NullSafeField(obj_expr, field) => {
                if matches!(obj_expr.as_ref(), Expr::Ident(name) if name == "super") {
                    let value = self.eval_super_member(field, scope, depth + 1, true)?;
                    if let Some(Value::Object(_, source)) = scope.get("super") {
                        self.warn_if_deprecated_access(source, field);
                    }
                    return Ok(value);
                }
                let obj = self.eval_field_base(obj_expr, field, scope, depth)?;
                // `?.` differs from `.` only in skipping a null receiver.
                if matches!(expr, Expr::NullSafeField(..)) && is_null_value(&obj) {
                    return Ok(Value::Null);
                }
                self.raise_failed_members(&obj, field)?;
                // Not behind `failed_seen`: a hidden member sets no flag.
                if let Some(message) = failed_this_member(obj_expr, &obj, field, scope) {
                    return Err(Error::eval(message));
                }
                if let Value::Object(_, Some(source)) = &obj
                    && source.kind == ObjectKind::Reference
                {
                    return self.reference_member(&obj, field, scope);
                }
                // Objects resolve their own members below; built-in values
                // answer from the standard library.
                if !matches!(obj, Value::Object(..))
                    && let Some(result) = self.stdlib_property(&obj, field)
                {
                    return result;
                }
                // An element-only `Dynamic` has no members of a collection.
                if let Value::List(items) = &obj
                    && items.kind() == ListKind::Dynamic
                {
                    return Err(Error::eval(format!(
                        "Cannot find property `{field}` in object of type `Dynamic`."
                    )));
                }
                if let Value::List(items) = &obj
                    && let Some(result) = list_property(&obj, items, field)
                {
                    return result;
                }
                // An object that is still being built has no source yet; it is
                // not a `Map`, and its members may still be coming.
                let pending = obj.has_no_source()
                    && matches!(&obj, Value::Object(members, _)
                    if !matches!(scope.get(CONSTRAINED_VALUE),
                        Some(Value::Object(checked, _)) if Arc::ptr_eq(checked, members)))
                    && (is_this_expr(obj_expr, scope)
                        || matches!(obj_expr.as_ref(), Expr::Ident(name)
                            if name == "module" || name == "outer"));
                // The keys of a `Mapping` are not properties.
                if let Value::Object(_, Some(source)) = &obj
                    && source.kind == ObjectKind::Mapping
                    && let Some(message) = mapping_property_error(field)
                {
                    return Err(Error::eval(message));
                }
                // Built-in properties
                match (&obj, field.as_str()) {
                    // Only a `Map` and a `Mapping` are collections. Every other
                    // object, and one still being built, has its own members.
                    (
                        Value::Object(_, source),
                        "length" | "isEmpty" | "isNotEmpty" | "keys" | "values" | "entries",
                    ) if !source
                        .as_deref()
                        .map_or(!pending, |source| source.kind == ObjectKind::Mapping) => {}
                    (Value::Object(..), "simpleName") if class_simple_name(&obj).is_some() => {
                        return Ok(class_simple_name(&obj).unwrap());
                    }
                    (Value::String(s), "length") => {
                        return Ok(Value::Int(s.chars().count() as i64));
                    }
                    (Value::String(s), "isEmpty") => return Ok(Value::Bool(s.is_empty())),
                    // A read `Resource` has `uri`, `text` and `base64`, and derives the rest.
                    (
                        Value::Object(map, Some(source)),
                        "bytes" | "md5" | "sha1" | "sha256" | "sha256Int",
                    ) if source.type_identity.as_deref() == Some("pkl:base#Resource") => {
                        if let Some(result) = stdlib::resource_property(map, field) {
                            return result;
                        }
                    }
                    (Value::Object(map, _), "length") => return Ok(Value::Int(map.len() as i64)),
                    (Value::Object(map, _), "isEmpty") => return Ok(Value::Bool(map.is_empty())),
                    (Value::Object(map, _), "isNotEmpty") => {
                        return Ok(Value::Bool(!map.is_empty()));
                    }
                    (Value::Object(map, _), "keys") => {
                        return Ok(Value::List(ListValue::new(
                            ListKind::Set,
                            map.keys()
                                .map(|key| crate::value::mapping_storage_value(key))
                                .collect::<Vec<_>>(),
                        )));
                    }
                    // The `key` and `value` of a `Pair` are its `first` and `second`.
                    (Value::Object(map, Some(source)), "key" | "value")
                        if source.type_identity.as_deref() == Some("pkl:base#Pair") =>
                    {
                        let member = if field == "key" { "first" } else { "second" };
                        if let Some(value) = map.get(member) {
                            return Ok(value.clone());
                        }
                    }
                    // `Map.entries`: a `Map` has no object source.
                    (Value::Object(map, None), "entries") => {
                        return Ok(Value::List(
                            map.iter()
                                .map(|(key, value)| {
                                    let mut members = ObjectMap::default();
                                    members.insert(
                                        "first".into(),
                                        self.mapping_key_values.get(key).cloned().unwrap_or_else(
                                            || crate::value::mapping_storage_value(key),
                                        ),
                                    );
                                    members.insert("second".into(), value.clone());
                                    stdlib::typed_object("Pair", members)
                                })
                                .collect::<Vec<_>>()
                                .into(),
                        ));
                    }
                    (Value::Object(map, _), "values") => {
                        return Ok(Value::List(
                            map.values().cloned().collect::<Vec<_>>().into(),
                        ));
                    }
                    _ => {}
                }
                match &obj {
                    // A `Class` has the members of `Class`, not those of the
                    // class it stands for.
                    Value::Object(map, source) => {
                        if let Some(ty) = stdlib_member_type(map, source.as_deref(), field) {
                            return Ok(ty);
                        }
                        if let Some(source) = source
                            && let Some(member) =
                                self.module_mirror_member(source, field, scope, depth)
                        {
                            return member;
                        }
                        if let Some(message) = member_read_error(source.as_deref(), field) {
                            return Err(Error::eval(message));
                        }
                        if field == "output"
                            && !map.contains_key("output")
                            && let Some(output) = self.module_value_output(&obj, depth)
                        {
                            return output;
                        }
                        let hidden = || {
                            let source = source.as_ref()?;
                            source
                                .evaluated_properties
                                .iter()
                                .any(|name| name.as_ref() == field.as_str())
                                .then(|| source.scope().get(field.as_str()).cloned())?
                        };
                        let val = map
                            .get(field.as_str())
                            .cloned()
                            .or_else(hidden)
                            .ok_or_else(|| {
                                Error::eval(
                                    missing_member_error(source, obj_expr, field, scope)
                                        .unwrap_or_else(|| {
                                            missing_property_message(
                                                source,
                                                obj_expr,
                                                field,
                                                scope,
                                                &self.module_names,
                                            )
                                            .into()
                                        }),
                                )
                            })?;
                        self.warn_if_deprecated_access(source, field);
                        Ok(val)
                    }
                    _ => Err(Error::eval(format!(
                        "cannot access field '{field}' on {}",
                        value_type_name(&obj)
                    ))),
                }
            }
            Expr::Index(obj_expr, key_expr) => {
                if matches!(obj_expr.as_ref(), Expr::Ident(name) if name == "super") {
                    let key = self.eval_expr(key_expr, scope, depth + 1)?;
                    if let Some(Value::List(items)) = scope.get("super") {
                        return match key {
                            // Past the parent's elements `super[i]` is an
                            // empty Dynamic.
                            Value::Int(index) => Ok(usize::try_from(index)
                                .ok()
                                .and_then(|index| items.get(index))
                                .cloned()
                                .unwrap_or_else(|| {
                                    tag_dynamic(Value::Object(Arc::default(), None))
                                })),
                            _ => Err(Error::Eval("listing index must be an Int".into())),
                        };
                    }
                    return self.eval_super_member(&value_to_key(&key)?, scope, depth + 1, false);
                }
                let obj = self.eval_expr(obj_expr, scope, depth + 1)?;
                let key = self.eval_expr(key_expr, scope, depth + 1)?;
                if self.failed_seen {
                    self.raise_failed_at(&obj, &key)?;
                }
                if let Value::Object(_, Some(source)) = &obj
                    && source.kind == ObjectKind::Reference
                {
                    return self.reference_subscript(&obj, &key);
                }
                if let Some(result) = stdlib::index(&obj, &key) {
                    return result;
                }
                let key_str = value_to_key(&key)?;
                match obj {
                    Value::Object(map, source) => {
                        if let Some(message) = poisoned_member_error(source.as_deref(), &key_str) {
                            return Err(Error::eval(message));
                        }
                        map.get(&key_str)
                            .cloned()
                            .or_else(|| {
                                map.iter()
                                    .find(|(stored, _)| {
                                        crate::value::mapping_storage_keys_equal(stored, &key_str)
                                    })
                                    .map(|(_, value)| value.clone())
                            })
                            // An integer key of a `Dynamic` names an element.
                            .or_else(|| match (&key, &source) {
                                (Value::Int(index), Some(source)) => usize::try_from(*index)
                                    .ok()
                                    .and_then(|index| source.elements.get(index))
                                    .cloned(),
                                _ => None,
                            })
                            .ok_or_else(|| {
                                Error::eval(
                                    missing_member_error(&source, obj_expr, &key_str, scope)
                                        .unwrap_or_else(|| {
                                            format!(
                                                "Cannot find key `{}`.",
                                                stdlib::render_value(&key)
                                            )
                                            .into()
                                        }),
                                )
                            })
                    }
                    Value::List(items) if items.kind() != ListKind::Set => match key {
                        Value::Int(index) => usize::try_from(index)
                            .ok()
                            .and_then(|index| items.get(index))
                            .cloned()
                            .ok_or_else(|| {
                                let message = format!(
                                    "Element index `{}` is out of range `0`..`{}`.",
                                    group_digits(index),
                                    items.len() as i64 - 1
                                );
                                if items.kind() == ListKind::List {
                                    stdlib::error_with_values(
                                        message,
                                        &[("Collection", &Value::List(items.clone()))],
                                    )
                                } else {
                                    Error::eval(message)
                                }
                            }),
                        _ => Err(stdlib::operator_not_defined(
                            "[]",
                            &Value::List(items.clone()),
                            &key,
                        )),
                    },
                    other => Err(stdlib::operator_not_defined("[]", &other, &key)),
                }
            }
            Expr::Call(func_expr, args) => {
                // The members of an argument that are not of the parameter's
                // type are said to be at the call. One that evaluation makes
                // up is part of what is evaluated around it.
                let outer = func_expr
                    .location()
                    .map(|at| std::mem::replace(&mut self.checked_at, Some(at).into()));
                let result = if matches!(&**func_expr, Expr::Field(obj, _) if matches!(&**obj, Expr::Ident(name) if name == "super"))
                {
                    self.eval_super_or_call(func_expr, args, scope, depth)
                } else {
                    self.eval_call(func_expr, args, scope, depth)
                };
                if let Some(outer) = outer {
                    self.checked_at = outer;
                }
                result
            }
            Expr::If(cond, then_expr, else_expr) => {
                let c = self.eval_expr(cond, scope, depth + 1)?;
                let holds = expect_bool(&c)?;
                // A `when` that became this `if` is recorded as itself.
                self.record_condition(cond.location(), holds);
                let result = if holds { then_expr } else { else_expr };
                self.gives_value_of(expr, result);
                self.eval_expr(result, scope, depth + 1)
            }
            Expr::Let(name, val_expr, body_expr) => {
                if let Some(local) = deferred_local(val_expr) {
                    let mut child = scope.child();
                    match self.eval_expr(local, scope, depth + 1) {
                        Ok(val) => {
                            child.declare(name, val);
                            if is_this_expr(local, scope) {
                                child.mark_this_alias(name.as_str());
                            }
                        }
                        // A read of the local raises the error, so a member
                        // reading one that may yet be bound still waits for it.
                        Err(Error::Eval(message))
                            if super::failed::is_member_failure(&Error::Eval(message.clone()))
                                && !super::failed::is_unresolved_name(&message) =>
                        {
                            child.declare_poisoned(name.as_str(), message);
                        }
                        Err(error) => return Err(error),
                    }
                    self.gives_value_of(expr, body_expr);
                    return self.eval_expr(body_expr, &child, depth + 1);
                }
                let val = self.eval_expr(val_expr, scope, depth + 1)?;
                self.gives_value_of(expr, body_expr);
                // `_` binds nothing: the value is only checked.
                if name == "_" {
                    return self.eval_expr(body_expr, scope, depth + 1);
                }
                let mut child = scope.child();
                child.declare(name, val);
                self.eval_expr(body_expr, &child, depth + 1)
            }
            Expr::Binop(op, left, right) => self.eval_binop(*op, left, right, scope, depth),
            Expr::Unop(op, operand) => {
                let v = self.eval_expr(operand, scope, depth + 1)?;
                match op {
                    UnOp::Neg => stdlib::negate(&v).unwrap_or_else(|| {
                        Err(stdlib::error_with_values(
                            format!(
                                "Operator `-` is not defined for operand type `{}`.",
                                v.type_name()
                            ),
                            &[("Operand", &v)],
                        ))
                    }),
                    UnOp::Not => stdlib::logical_not(&v),
                    UnOp::NonNull => {
                        if is_null_value(&v) {
                            Err(Error::Eval(
                                "Expected a non-null value, but got `null`.".into(),
                            ))
                        } else {
                            Ok(v)
                        }
                    }
                }
            }
            Expr::Is(expr, ty) => {
                if let Some(message) = self.unresolved_type(ty, scope) {
                    return Err(Error::eval(message));
                }
                let val = self.eval_expr(expr, scope, depth + 1)?;
                // A member that failed its own type check makes the value
                // not of the type.
                let matches = match self.eval_type_check(&val, ty, scope, depth) {
                    Err(Error::Eval(_)) if self.holds_failed(&val) => false,
                    other => other?,
                };
                Ok(Value::Bool(matches))
            }
            Expr::As(expr, ty) => {
                if let Some(message) = self.unresolved_type(ty, scope) {
                    return Err(Error::eval(message));
                }
                let val = self.eval_expr(expr, scope, depth + 1)?;
                if super::failed::type_holds_lazy(ty) {
                    return self.coerce_lazy_at(val, ty, scope, depth, expr.location());
                }
                let matches = self.eval_type_check(&val, ty, scope, depth)?;
                if matches {
                    Ok(val)
                } else {
                    Err(Error::eval(
                        self.type_mismatch_message(ty, &val, None, scope),
                    ))
                }
            }
            Expr::Checked(expr, ty) => {
                let val = self.eval_expr(expr, scope, depth + 1)?;
                self.type_violation = None;
                if !type_is_runtime_checkable(ty, scope) {
                    return match self.unresolved_type(ty, scope) {
                        Some(message) => Err(Error::eval(message)),
                        None => Ok(val),
                    };
                }
                if self.eager_param_checks == 0 && super::failed::type_holds_lazy(ty) {
                    return self.coerce_lazy_at(val, ty, scope, depth, expr.location());
                }
                if self.eval_argument_check(&val, ty, scope, depth, &mut Vec::new())? {
                    Ok(val)
                } else {
                    Err(Error::eval(
                        self.mismatch_naming_element(ty, &val, scope, depth),
                    ))
                }
            }
            Expr::TemplateLocals(locals, inner) => {
                let mut template_scope = scope.child();
                for (name, value) in locals.0.iter() {
                    match value {
                        // A property the base left undefined, which a `local`
                        // hides: a later module may have given it a value.
                        Value::Failed(message) => match scope.get("module") {
                            Some(Value::Object(members, _)) if members.contains_key(&**name) => {
                                template_scope.set(name, members[&**name].clone());
                            }
                            _ => template_scope.declare_poisoned(name.clone(), message.clone()),
                        },
                        value => template_scope.set(name, value.clone()),
                    }
                    bind_class_alias(&mut template_scope, name);
                }
                self.eval_expr(inner, &template_scope, depth)
            }
            Expr::LateLocals(locals, inner) => {
                let template_scope = self.eval_late_locals(&locals.0, scope, depth)?;
                self.eval_expr(inner, &template_scope, depth)
            }
            Expr::Throw(msg_expr) => {
                let msg = self.eval_expr(msg_expr, scope, depth + 1)?;
                Err(Error::eval(value_to_display(&msg)))
            }
            Expr::Trace(traced, site) => {
                self.gives_value_of(expr, traced);
                let v = self.eval_expr(traced, scope, depth + 1)?;
                self.trace(site, &v);
                Ok(v)
            }
            Expr::Constraint(read, text) if text == super::lexical::BARE_NAME => {
                self.eval_bare_name(read, scope, depth + 1)
            }
            Expr::Constraint(inner, _) => self.eval_expr(inner, scope, depth + 1),
            Expr::Read(uri_expr, module_path) => {
                let uri = self.eval_expr(uri_expr, scope, depth + 1)?;
                self.eval_read(&value_to_display(&uri), Path::new(module_path), false)
            }
            Expr::Import(uri, module_path) => {
                self.eval_import_expr(uri, Path::new(module_path), depth, None)
            }
            Expr::ImportGlob(pattern, module_path) => {
                let module_path = Path::new(module_path);
                let resolved = self.resolve_relative(module_path, pattern);
                let pattern: &str = resolved.as_deref().unwrap_or(pattern);
                self.eval_glob_import(pattern, module_path, depth, None)
            }
            Expr::ReadOrNull(uri_expr, module_path) => {
                let uri = self.eval_expr(uri_expr, scope, depth + 1)?;
                self.eval_read(&value_to_display(&uri), Path::new(module_path), true)
            }
            Expr::ReadGlob(pattern_expr, module_path) => {
                let pattern = self.eval_expr(pattern_expr, scope, depth + 1)?;
                self.eval_read_glob(&value_to_display(&pattern), Path::new(module_path))
            }
        }
    }

    /// Evaluate the `(start, end)` arguments of an `IntSeq(start, end)` call.
    pub(super) fn eval_int_seq_bounds(
        &mut self,
        args: &[Expr],
        scope: &Scope,
        depth: usize,
    ) -> Result<(i64, i64)> {
        let [start_expr, end_expr] = args else {
            return Err(Error::eval(format!(
                "IntSeq() expects 2 arguments (start, end), got {}",
                args.len()
            )));
        };
        let mut bounds = [0i64; 2];
        for (slot, expr) in bounds.iter_mut().zip([start_expr, end_expr]) {
            match self.eval_expr(expr, scope, depth + 1)? {
                Value::Int(n) => *slot = n,
                other => {
                    return Err(Error::eval(format!(
                        "IntSeq() expects Int arguments, got {}",
                        value_type_name(&other)
                    )));
                }
            }
        }
        Ok((bounds[0], bounds[1]))
    }

    /// Whether `message` says that `left`, a read of `super` or of one of
    /// its members, found no inherited value, rather than that an inherited
    /// value failed.
    fn is_missing_super_member(
        &mut self,
        left: &Expr,
        message: &str,
        scope: &Scope,
        depth: usize,
    ) -> bool {
        match left {
            Expr::Field(target, _) if matches!(target.as_ref(), Expr::Ident(name) if name == "super") => {
                message.starts_with("undefined variable: super")
            }
            Expr::Index(target, key) if matches!(target.as_ref(), Expr::Ident(name) if name == "super") => {
                message.starts_with("undefined variable: super")
                    || self
                        .eval_expr(key, scope, depth + 1)
                        .and_then(|key| value_to_key(&key))
                        .is_ok_and(|key| message == format!("field not found: {key}"))
            }
            _ => false,
        }
    }

    pub(super) fn eval_binop(
        &mut self,
        op: BinOp,
        left: &Expr,
        right: &Expr,
        scope: &Scope,
        depth: usize,
    ) -> Result<Value> {
        // Special case: object amendment `base + ObjectBody(entries)`
        if let BinOp::Add = op
            && let Some((overlay_entries, layers)) = peel_overlay_body(right)
        {
            let base = match self.eval_expr(left, scope, depth + 1) {
                // A member amended by several bodies that nothing defines
                // starts from an empty object.
                Err(Error::Eval(message))
                    if self.is_missing_super_member(left, &message, scope, depth) =>
                {
                    self.eval_expr(
                        &Expr::New(None, Vec::new().into(), Vec::new()),
                        scope,
                        depth + 1,
                    )?
                }
                other => other?,
            };
            let overlay_scope = self.eval_local_layers(&layers, scope, depth)?;
            let scope = overlay_scope.as_ref().unwrap_or(scope);
            if let Value::Lambda(params, ..) = &base {
                return Ok(amended_function(params.len(), base, overlay_entries, scope));
            }
            let base = if matches!(left, Expr::Ident(name) if name == "module") {
                self.poison_module_arguments(base, overlay_entries, scope)
            } else {
                base
            };
            return self.eval_value_amendment(base, overlay_entries, scope, depth);
        }

        // Logical `&&` and `||` short-circuit: the right operand must not be
        // evaluated when the left already determines the result (e.g.
        // `x is Foo && x.fooField` must not touch `fooField` when `x` is not a
        // `Foo`).
        if matches!(op, BinOp::And | BinOp::Or) {
            let l = self.eval_expr(left, scope, depth + 1)?;
            let left_value = stdlib::logical_left(op, &l)?;
            let short_circuit = match op {
                BinOp::And => !left_value,
                _ => left_value,
            };
            if short_circuit {
                return Ok(Value::Bool(left_value));
            }
            let r = self.eval_expr(right, scope, depth + 1)?;
            return stdlib::logical_right(op, &l, &r).map(Value::Bool);
        }

        let l = self.eval_expr(left, scope, depth + 1)?;
        // `??` short-circuits too: `x ?? throw("...")` only throws for null.
        if matches!(op, BinOp::NullCoalesce) && !is_null_value(&l) {
            return Ok(l);
        }
        let r = self.eval_expr(right, scope, depth + 1)?;
        // Comparing two objects reads all their members.
        // A value equals itself without reading any.
        if matches!(op, BinOp::Eq | BinOp::Ne) {
            // It also knows values that differ though `values_eq` cannot tell.
            if !self.raise_compared_failures(&l, &r)? {
                return Ok(Value::Bool(matches!(op, BinOp::Ne)));
            }
        }
        match op {
            BinOp::Pipe => {
                // x |> f  is equivalent to  f(x)
                match r {
                    Value::Lambda(ref params, ..) => {
                        if params.len() != 1 {
                            return Err(Error::eval(format!(
                                "pipe operator requires a single-parameter function, got {}",
                                params.len()
                            )));
                        }
                        self.apply_function(&r, &[l], scope, depth)
                    }
                    r => Err(Error::eval(format!(
                        "Operator `|>` is not defined for operand types `{}` and `{}`. \
                         Left operand : {} Right operand: {}",
                        pkl_class_name(&l),
                        pkl_class_name(&r),
                        pkl_value_text(&l),
                        pkl_value_text(&r)
                    ))),
                }
            }
            _ => apply_binop(op, l, r),
        }
    }

    /// Evaluate a sequence of `TemplateLocals` / `LateLocals` layers from
    /// outermost to innermost, returning `None` if `layers` is empty.
    pub(super) fn eval_local_layers(
        &mut self,
        layers: &[LocalLayer<'_>],
        scope: &Scope,
        depth: usize,
    ) -> Result<Option<Scope>> {
        if layers.is_empty() {
            return Ok(None);
        }
        let mut current = scope.clone();
        for layer in layers {
            current = match layer {
                LocalLayer::Static(locals) => {
                    let mut next = current.child();
                    for (name, value) in locals.0.iter() {
                        next.set(name, value.clone());
                        bind_class_alias(&mut next, name);
                    }
                    next
                }
                LocalLayer::Late(late) => self.eval_late_locals(&late.0, &current, depth)?,
            };
        }
        Ok(Some(current))
    }

    /// Evaluate a module's late-bound `local` properties and methods against
    /// `scope` (the amended module's scope), returning a child scope with
    /// those locals bound (and any failed locals poisoned so they only error
    /// if actually read).
    pub(super) fn eval_late_locals(
        &mut self,
        locals: &[Arc<Property>],
        scope: &Scope,
        depth: usize,
    ) -> Result<Scope> {
        let mut local_scope = scope.child();
        // Module-level `local` declarations see the module as `this`, even
        // when evaluated inside a type constraint where `scope`'s `this` is
        // the checked value.
        let receiver_differs = match (scope.get("module"), scope.get("this")) {
            (Some(module_val), Some(this_val)) => match (module_val, this_val) {
                (Value::Object(m, _), Value::Object(t, _)) => !Arc::ptr_eq(m, t),
                _ => true,
            },
            (Some(_), None) => true,
            _ => false,
        };
        if receiver_differs && let Some(module_val) = scope.get("module") {
            local_scope.set("this", module_val.clone());
            // A constraint scope also binds the checked value's `length` and
            // `isEmpty` directly on the same scope level as `this`. Restore
            // those names from the enclosing module scope (unless shadowed by
            // a nearer `TemplateLocals` binding) so module locals see the
            // module's properties instead of the checked value's.
            let mut level = Some(scope);
            let mut shadowed_nearer = [false; 2];
            const CONSTRAINT_KEYS: [&str; 2] = ["length", "isEmpty"];
            while let Some(cur) = level {
                if cur.vars.contains_key("this") {
                    for (idx, key) in CONSTRAINT_KEYS.iter().enumerate() {
                        if !shadowed_nearer[idx] && cur.vars.contains_key(*key) {
                            match cur.parent.as_deref().and_then(|parent| parent.get(key)) {
                                Some(val) => local_scope.set(key, val.clone()),
                                None => local_scope.poison(
                                    Name::from(*key),
                                    format!("Cannot find property `{key}`.").into(),
                                ),
                            }
                        }
                    }
                    break;
                }
                for (idx, key) in CONSTRAINT_KEYS.iter().enumerate() {
                    if cur.vars.contains_key(*key) || cur.poisoned.contains_key(*key) {
                        shadowed_nearer[idx] = true;
                    }
                }
                level = cur.parent.as_deref();
            }
        }
        // Hide any same-named bindings from the amending module while these
        // locals evaluate, so forward references among them never read a
        // child's local by mistake.
        for prop in locals {
            local_scope.poison(
                prop.name.clone(),
                format!("Cannot find property `{}`.", prop.name).into(),
            );
        }
        let mut done = vec![false; locals.len()];
        let mut lambda_indices = Vec::new();
        let mut lambda_holding_locals = Vec::new();
        for (i, prop) in locals.iter().enumerate() {
            if prop.value.as_ref().is_some_and(is_lambda_expr) {
                lambda_indices.push(i);
            }
        }
        // Helper: bind every local function using a scope without temporary
        // pending-lambda poisons so `throw_failed_reads` never bakes a
        // temporary missing-name error into a self- or mutually-recursive
        // function's body. Non-cyclic local functions are bound in topological
        // order; only functions on a call cycle wrap their evaluated lambda
        // body in `LateLocals` with their lexical free variables pinned in
        // `TemplateLocals` so recursion works to arbitrary depth without
        // capturing caller parameters or inheriting unrelated sibling errors.
        let lambda_count = lambda_indices.len();
        let mut adj = vec![Vec::<usize>::new(); lambda_count];
        for (a, &ai) in lambda_indices.iter().enumerate() {
            if let Some(expr) = &locals[ai].value {
                for (b, &bi) in lambda_indices.iter().enumerate() {
                    if expr_mentions(expr, &locals[bi].name) {
                        adj[a].push(b);
                    }
                }
            }
        }
        let mut on_cycle = vec![false; lambda_count];
        for start in 0..lambda_count {
            let mut visited = vec![false; lambda_count];
            let mut stack: Vec<usize> = adj[start].clone();
            while let Some(node) = stack.pop() {
                if node == start {
                    on_cycle[start] = true;
                    break;
                }
                if !visited[node] {
                    visited[node] = true;
                    stack.extend(adj[node].iter().copied());
                }
            }
        }
        // Order lambdas so callees are bound before callers when acyclic.
        let mut bind_order = Vec::with_capacity(lambda_count);
        let mut visited = vec![false; lambda_count];
        fn topo_visit(
            node: usize,
            adj: &[Vec<usize>],
            visited: &mut [bool],
            order: &mut Vec<usize>,
        ) {
            if visited[node] {
                return;
            }
            visited[node] = true;
            for &next in &adj[node] {
                topo_visit(next, adj, visited, order);
            }
            order.push(node);
        }
        for i in 0..lambda_count {
            topo_visit(i, &adj, &mut visited, &mut bind_order);
        }
        let cyclic_names: HashSet<Name> = (0..lambda_count)
            .filter(|&k| on_cycle[k])
            .map(|k| locals[lambda_indices[k]].name.clone())
            .collect();
        let bind_lambdas = |this: &mut Self,
                            local_scope: &mut Scope,
                            lambda_indices: &[usize]|
         -> Result<()> {
            if lambda_indices.is_empty() {
                return Ok(());
            }
            let mut eval_scope = local_scope.clone();
            for &i in lambda_indices {
                let name = &locals[i].name;
                if eval_scope.get(name).is_none() {
                    Arc::make_mut(&mut eval_scope.poisoned).shift_remove(name.as_ref());
                }
            }
            // Pin each cyclic local function's settled lexical free
            // variables so re-evaluating it inside a caller's parameter
            // scope never captures caller parameters.
            let rec_props: Vec<Arc<Property>> = (0..lambda_count)
                .filter(|&k| on_cycle[k])
                .map(|k| {
                    let prop = &locals[lambda_indices[k]];
                    let refs = property_and_type_reference_names(prop);
                    let env: Vec<(Name, Value)> = refs
                        .into_iter()
                        .filter(|name| {
                            !cyclic_names.contains(name)
                                && !matches!(name.as_ref(), "this" | "module" | "outer" | "super")
                        })
                        .filter_map(|name| {
                            let val = local_scope.get(&name)?;
                            Some((name, val.clone()))
                        })
                        .collect();
                    match (&prop.value, env.is_empty()) {
                        (Some(value), false) => Arc::new(Property {
                            value: Some(Expr::TemplateLocals(
                                LocalBindings(Arc::new(env)),
                                ExprBox::new(value.clone()),
                            )),
                            ..(**prop).clone()
                        }),
                        _ => Arc::clone(prop),
                    }
                })
                .collect();
            for &pos in &bind_order {
                let i = lambda_indices[pos];
                let prop = &locals[i];
                if let Some(expr) = &prop.value {
                    let evaluated = this
                        .eval_expr(expr, &eval_scope, depth)
                        .and_then(|val| match &prop.type_ann {
                            Some(ty) => this.check_local_value(
                                val,
                                ty,
                                &eval_scope,
                                depth,
                                prop.at.location(),
                            ),
                            None => Ok(val),
                        })
                        .located(prop.at.location());
                    match evaluated {
                        Ok(mut val) => {
                            if on_cycle[pos]
                                && let Value::Lambda(params, body, captured) = val
                            {
                                let visible: Vec<Arc<Property>> = rec_props
                                    .iter()
                                    .filter(|rp| {
                                        !params.iter().any(|p| p.as_str() == rp.name.as_ref())
                                    })
                                    .cloned()
                                    .collect();
                                let body = if visible.is_empty() {
                                    body
                                } else {
                                    Arc::new(Expr::LateLocals(
                                        crate::parser::LateLocalBindings(Arc::new(visible)),
                                        ExprBox::new((*body).clone()),
                                    ))
                                };
                                val = Value::Lambda(params, body, captured);
                            }
                            eval_scope.set(&prop.name, val.clone());
                            local_scope.set(&prop.name, val);
                        }
                        Err(Error::Eval(msg)) => {
                            eval_scope.poison(prop.name.clone(), msg.clone());
                            local_scope.poison(prop.name.clone(), msg);
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            Ok(())
        };
        let eval_non_lambda =
            |this: &mut Self, prop: &Property, local_scope: &Scope| -> Result<Option<Value>> {
                if let Some(value_expr) = &prop.value {
                    let mixin = prop
                        .type_ann
                        .as_ref()
                        .and_then(|ty| crate::parser::mixin_typed_new(value_expr, ty));
                    this.eval_expr(mixin.as_ref().unwrap_or(value_expr), local_scope, depth)
                        .and_then(|value| match &prop.type_ann {
                            Some(ty) => this.check_local_value(
                                value,
                                ty,
                                local_scope,
                                depth,
                                prop.at.location(),
                            ),
                            None => Ok(value),
                        })
                        .located(prop.at.location())
                        .map(Some)
                } else {
                    this.eval_property_with(prop, local_scope, depth, true)
                }
            };
        // Evaluate non-lambda locals in dependency order before binding
        // lambdas so forward references settle before any caller (such as
        // `test.catchOrNull(() -> b)`) observes a temporary poison. Once
        // non-lambda locals stop making progress, bind lambdas and continue
        // for any non-lambda locals that call or alias a lambda.
        let non_lambda_indices: Vec<usize> = (0..locals.len())
            .filter(|&i| !locals[i].value.as_ref().is_some_and(is_lambda_expr))
            .collect();
        let lambda_names: HashSet<&str> = lambda_indices
            .iter()
            .map(|&i| locals[i].name.as_ref())
            .collect();
        let non_lambda_order: Vec<usize> = if non_lambda_indices.len() > 1 {
            let nl_count = non_lambda_indices.len();
            let mut nl_adj = vec![Vec::<usize>::new(); nl_count];
            for (a, &ai) in non_lambda_indices.iter().enumerate() {
                let refs = property_and_type_reference_names(&locals[ai]);
                for (b, &bi) in non_lambda_indices.iter().enumerate() {
                    if a != b && refs.contains(&locals[bi].name) {
                        nl_adj[a].push(b);
                    }
                }
            }
            let mut nl_order = Vec::with_capacity(nl_count);
            let mut nl_visited = vec![false; nl_count];
            for i in 0..nl_count {
                topo_visit(i, &nl_adj, &mut nl_visited, &mut nl_order);
            }
            nl_order
                .into_iter()
                .map(|pos| non_lambda_indices[pos])
                .collect()
        } else {
            non_lambda_indices
        };
        let mut lambdas_bound = false;
        let max_passes = locals.len() + 2;
        for _ in 0..max_passes {
            let mut progress = false;
            let mut remaining = false;
            for &i in &non_lambda_order {
                if done[i] {
                    continue;
                }
                let prop = &locals[i];
                if !lambdas_bound
                    && !lambda_names.is_empty()
                    && property_and_type_reference_names(prop)
                        .iter()
                        .any(|r| lambda_names.contains(r.as_ref()))
                {
                    remaining = true;
                    continue;
                }
                match eval_non_lambda(self, prop, &local_scope) {
                    Ok(Some(val)) => {
                        if matches!(val, Value::Lambda(..)) && !lambda_holding_locals.contains(&i) {
                            lambda_holding_locals.push(i);
                        }
                        local_scope.set(&prop.name, val);
                        done[i] = true;
                        progress = true;
                    }
                    Ok(None) => {
                        done[i] = true;
                    }
                    Err(Error::Eval(msg)) => {
                        local_scope.poison(prop.name.clone(), msg);
                        remaining = true;
                    }
                    Err(err) => return Err(err),
                }
            }
            if !progress {
                if !lambdas_bound && !lambda_indices.is_empty() {
                    bind_lambdas(self, &mut local_scope, &lambda_indices)?;
                    lambdas_bound = true;
                    if remaining {
                        continue;
                    }
                }
                break;
            }
            if lambdas_bound {
                bind_lambdas(self, &mut local_scope, &lambda_indices)?;
            }
            if !remaining {
                break;
            }
        }
        // Final lambda bind pass so lambdas capture all settled non-lambda
        // locals, then refresh any local that saved a function value.
        if !lambda_indices.is_empty() {
            bind_lambdas(self, &mut local_scope, &lambda_indices)?;
            for &i in &lambda_holding_locals {
                let prop = &locals[i];
                if let Ok(Some(val)) = eval_non_lambda(self, prop, &local_scope) {
                    local_scope.set(&prop.name, val);
                }
            }
        }
        if receiver_differs {
            let mut template_scope = scope.child();
            for prop in locals {
                if let Some(val) = local_scope.get(&prop.name) {
                    template_scope.set(&prop.name, val.clone());
                } else if let Some(msg) = local_scope.poison_of(&prop.name) {
                    template_scope.poison(prop.name.clone(), msg.clone());
                }
            }
            return Ok(template_scope);
        }
        Ok(local_scope)
    }
}

fn is_lambda_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Lambda(..) => true,
        Expr::TemplateLocals(_, inner) | Expr::LateLocals(_, inner) => is_lambda_expr(inner),
        _ => false,
    }
}

/// The value of a literal or a plain name, or `None` for any expression that
/// needs the full evaluator. Must agree with `Evaluator::eval_expr_boxed`.
pub(super) fn eval_simple_expr(
    expr: &Expr,
    scope: &Scope,
    depth: usize,
    max_depth: usize,
) -> Option<Result<Value>> {
    match eval_simple(expr, scope, depth, max_depth) {
        Some(Err(error)) => Some(Err(located(error, expr))),
        result => result,
    }
}

fn eval_simple(
    expr: &Expr,
    scope: &Scope,
    depth: usize,
    max_depth: usize,
) -> Option<Result<Value>> {
    if depth > max_depth {
        return None;
    }
    Some(match expr {
        Expr::Null => Ok(Value::Null),
        Expr::Bool(b) => Ok(Value::Bool(*b)),
        Expr::Int(n) => Ok(Value::Int(*n)),
        Expr::Float(f) => Ok(Value::Float(*f)),
        Expr::String(s) => Ok(Value::String(Arc::clone(s))),
        // The evaluator decides whether an unbound name is a class.
        Expr::Ident(name)
            if name.starts_with(|c: char| c.is_ascii_uppercase())
                && scope.get(name).is_none()
                && stdlib::is_stdlib_type(name) =>
        {
            return None;
        }
        Expr::Ident(name) => scope
            .get(name)
            .map(|value| {
                stdlib::builtin_marker_class(name, value)
                    .or_else(|| alias_over_class(name, value, scope))
                    .unwrap_or_else(|| value.clone())
            })
            .or_else(|| {
                scope
                    .poison_of(name)
                    .is_none()
                    .then(|| stdlib::stdlib_class(name))?
            })
            .or_else(|| type_alias_value(name, scope))
            .ok_or_else(|| {
                Error::eval(
                    scope
                        .poison_of(name)
                        .cloned()
                        .unwrap_or_else(|| format!("Cannot find property `{name}`.").into()),
                )
            }),
        // An operator over simple operands, other than `|>` (a call) and an
        // object-body amendment, which need the evaluator. `&&`, `||` keep
        // short-circuiting; the depth mirrors `eval_binop`'s `depth + 1`.
        Expr::Binop(op, left, right)
            if !(matches!(op, BinOp::Pipe)
                || matches!(op, BinOp::Add) && matches!(right.as_ref(), Expr::ObjectBody(_))) =>
        {
            if !is_simple_expr(left) || !is_simple_expr(right) {
                return None;
            }
            let l = match eval_simple_expr(left, scope, depth + 1, max_depth)? {
                Ok(l) => l,
                Err(error) => return Some(Err(error)),
            };
            if matches!(op, BinOp::And | BinOp::Or) {
                let left = match stdlib::logical_left(*op, &l) {
                    Ok(left) => left,
                    Err(error) => return Some(Err(error)),
                };
                let short_circuit = match op {
                    BinOp::And => !left,
                    _ => left,
                };
                if short_circuit {
                    return Some(Ok(Value::Bool(left)));
                }
                return Some(
                    eval_simple_expr(right, scope, depth + 1, max_depth)?
                        .and_then(|r| stdlib::logical_right(*op, &l, &r).map(Value::Bool)),
                );
            }
            if matches!(op, BinOp::NullCoalesce) && !is_null_value(&l) {
                return Some(Ok(l));
            }
            let r = match eval_simple_expr(right, scope, depth + 1, max_depth)? {
                Ok(r) => r,
                Err(error) => return Some(Err(error)),
            };
            apply_binop(*op, l, r)
        }
        _ => return None,
    })
}

/// Whether `eval_simple_expr` can evaluate `expr` without the evaluator.
pub(super) fn is_simple_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Ident(_) => true,
        Expr::Binop(op, left, right) => {
            !(matches!(op, BinOp::Pipe)
                || matches!(op, BinOp::Add) && matches!(right.as_ref(), Expr::ObjectBody(_)))
                && is_simple_expr(left)
                && is_simple_expr(right)
        }
        _ => false,
    }
}

pub(super) fn member_predicates_unsupported() -> Error {
    Error::Eval("member predicates (`[[...]]`) are not supported".into())
}

/// Apply a binary operator other than `|>` to evaluated operands.
pub(super) fn apply_binop(op: BinOp, l: Value, r: Value) -> Result<Value> {
    if let Some(result) = stdlib::binary_op(op, &l, &r) {
        return result;
    }
    match op {
        BinOp::Add => add_values(l, r),
        BinOp::Sub => arithmetic(l, r, |a, b| Ok(a - b), |a, b| Ok(a - b)),
        BinOp::Mul => arithmetic(l, r, |a, b| Ok(a * b), |a, b| Ok(a * b)),
        BinOp::Div => arithmetic(
            l,
            r,
            |a, b| {
                if b == 0 {
                    Err(Error::Eval("division by zero".into()))
                } else {
                    Ok(a / b)
                }
            },
            |a, b| Ok(a / b),
        ),
        BinOp::Mod => arithmetic(
            l,
            r,
            |a, b| {
                if b == 0 {
                    Err(Error::Eval("modulo by zero".into()))
                } else {
                    Ok(a % b)
                }
            },
            |a, b| Ok(a % b),
        ),
        BinOp::Eq => Ok(Value::Bool(values_eq(&l, &r))),
        BinOp::Ne => Ok(Value::Bool(!values_eq(&l, &r))),
        BinOp::Lt => compare(l, r, std::cmp::Ordering::Less),
        BinOp::Le => compare_or_eq(l, r, std::cmp::Ordering::Less),
        BinOp::Gt => compare(l, r, std::cmp::Ordering::Greater),
        BinOp::Ge => compare_or_eq(l, r, std::cmp::Ordering::Greater),
        BinOp::And | BinOp::Or => {
            let left = stdlib::logical_left(op, &l)?;
            if left == matches!(op, BinOp::Or) {
                return Ok(Value::Bool(left));
            }
            stdlib::logical_right(op, &l, &r).map(Value::Bool)
        }
        BinOp::IntDiv => arithmetic(
            l,
            r,
            |a, b| {
                if b == 0 {
                    Err(Error::Eval("division by zero".into()))
                } else {
                    Ok(a / b)
                }
            },
            |a, b| Ok((a / b).floor()),
        ),
        BinOp::Pow => arithmetic(
            l,
            r,
            |a, b| {
                if b < 0 {
                    Err(Error::Eval(
                        "integer exponentiation with negative exponent is not supported".into(),
                    ))
                } else {
                    Ok(a.pow(b as u32))
                }
            },
            |a, b| Ok(a.powf(b)),
        ),
        BinOp::NullCoalesce => {
            if is_null_value(&l) {
                Ok(r)
            } else {
                Ok(l)
            }
        }
        BinOp::Pipe => unreachable!("`|>` calls a function; see eval_binop"),
    }
}

pub(super) fn regex_value(pattern: Value) -> Result<Value> {
    match pattern {
        Value::String(pattern) => Ok(Value::Regex(Arc::new(stdlib::compile_regex(&pattern)?))),
        other => Err(stdlib::type_mismatch("String", &other)),
    }
}

/// `Class.simpleName`: the name of a `Class` value, which a member of the same
/// name on the class's template does not shadow (pkl: `Bar.simpleName` is
/// `"Bar"` for `class Bar { simpleName = "x" }`).
fn class_simple_name(value: &Value) -> Option<Value> {
    match value {
        Value::Object(_, Some(source)) if source.kind == ObjectKind::Class => {
            Some(Value::String(source.type_name().unwrap_or("Class").into()))
        }
        _ => None,
    }
}

/// Whether `IntSeq` in `scope` is still the built-in, which `seed_builtins`
/// binds to a marker string, rather than a user binding of that name.
pub(super) fn int_seq_is_builtin(scope: &Scope) -> bool {
    matches!(scope.get("IntSeq"), Some(Value::String(name)) if &**name == "IntSeq")
        // A declared method is stored apart from the built-in it replaces.
        && scope.get(&crate::parser::method_key("IntSeq")).is_none()
}

/// Largest number of elements an `IntSeq` may produce. IntSeq is
/// materialized as a list, so an unbounded range would exhaust memory.
pub(super) const MAX_INT_SEQ_LEN: i128 = 1_000_000;

/// Materialize `IntSeq(start, end).step(step)` as a list of ints. The range is
/// inclusive of `end` when a step lands on it, and empty when `step` points
/// away from `end` (e.g. `IntSeq(5, 1)` with the default step of 1).
pub(super) fn int_seq(start: i64, end: i64, step: i64) -> Result<Value> {
    if step == 0 {
        return Err(Error::Eval(
            "Type constraint `isNonZero` violated. Value: 0".into(),
        ));
    }
    let (start_w, end_w, step_w) = (start as i128, end as i128, step as i128);
    let len = if (step > 0 && start <= end) || (step < 0 && start >= end) {
        (end_w - start_w) / step_w + 1
    } else {
        0
    };
    if len > MAX_INT_SEQ_LEN {
        return Err(Error::eval(format!(
            "IntSeq({start}, {end}) with step {step} has {len} elements, more than the supported maximum of {MAX_INT_SEQ_LEN}"
        )));
    }
    Ok(Value::List(
        ListValue::from(
            (0..len)
                .map(|i| Value::Int((start_w + i * step_w) as i64))
                .collect::<Vec<_>>(),
        )
        .into_int_seq(start, end, step),
    ))
}

/// The key/value pairs a for-generator iterates over.
pub(super) fn collection_to_items(v: Value) -> Result<Vec<(Value, Value)>> {
    check_iterable(&v)?;
    // A loop reads every member, so one that failed raises its error.
    let items: Vec<(Value, Value)> = match v {
        Value::List(items) => items
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, v)| (Value::Int(i as i64), v))
            .collect(),
        Value::Object(map, _) => map
            .iter()
            .map(|(k, v)| (Value::String(k.clone()), v.clone()))
            .collect(),
        _ => vec![],
    };
    for (_, member) in &items {
        if let Value::Failed(message) = member {
            return Err(Error::eval(message.clone()));
        }
    }
    Ok(items)
}

/// A value's type as pkl names it in error messages: `module#Class` for a
/// class instance.
pub(super) fn value_type_display(value: &Value) -> String {
    match value {
        Value::Object(_, Some(source)) if source.type_name.is_some() => qualified_class_name(
            source.type_identity.as_deref(),
            source.type_name.as_deref().unwrap_or_default(),
        ),
        Value::Object(..) => "Dynamic".to_string(),
        value => value_type_name(value).to_string(),
    }
}

/// Reject a value a generator or spread can't iterate over: anything but a
/// collection, Listing, Mapping or Dynamic object. Instances of classes are
/// typed objects and can't be iterated either.
pub(super) fn check_iterable(value: &Value) -> Result<()> {
    match value {
        Value::List(_) => Ok(()),
        Value::Object(_, source) if source.as_ref().is_none_or(|s| s.type_name.is_none()) => Ok(()),
        value => Err(Error::eval(format!(
            "Cannot iterate over value of type `{}`.",
            value_type_display(value)
        ))),
    }
}

/// An object `new Dynamic { ... }` built, marked as the `Dynamic` it is.
fn tag_dynamic(object: Value) -> Value {
    match object {
        Value::Object(map, Some(source)) if source.kind == ObjectKind::Object => {
            let mut source = Arc::unwrap_or_clone(source);
            source.kind = ObjectKind::Dynamic;
            Value::Object(map, Some(Arc::new(source)))
        }
        other => other,
    }
}

/// Prefix of the hidden binding that carries a `TypeAlias` value into a lambda.
pub(super) const TYPE_ALIAS_VALUE_PREFIX: &str = "\0alias:";

/// The `TypeAlias` value for `name`, when it names a type alias in scope.
fn type_alias_value(name: &str, scope: &Scope) -> Option<Value> {
    if scope.poison_of(name).is_some() {
        return None;
    }
    if scope.get_type_alias(name).is_none() {
        // A lambda captured the alias under a hidden name, so naming a type in
        // its body does not shadow the alias.
        return scope
            .get(&format!("{TYPE_ALIAS_VALUE_PREFIX}{name}"))
            .cloned();
    }
    Some(stdlib::type_alias_value(
        scope.runtime_type_identity(name),
        name,
    ))
}

/// Prefix of the hidden binding that says the body of an object declares a
/// member named like a class or type alias of `pkl:base`.
const PENDING_MEMBER_PREFIX: &str = "\0pending:";

/// Mark in `scope`, the scope of an object's body, those of the `members` the
/// body declares that are named like a class or type alias of `pkl:base`: a
/// read of one before it is bound is not a read of the class.
pub(super) fn mark_pending_stdlib_names<'a>(
    scope: &mut Scope,
    members: impl Iterator<Item = &'a Name>,
) {
    for name in members.filter(|name| may_be_stdlib_type(name)) {
        scope.set(format!("{PENDING_MEMBER_PREFIX}{name}"), Value::Null);
    }
}

fn may_be_stdlib_type(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase()) && stdlib::is_stdlib_type(name)
}

/// The class or type alias of `pkl:base` that `name` stands for when nothing
/// in scope has that name, unless a body around it declares a member of that
/// name, which may not be bound yet.
#[cold]
#[inline(never)]
fn unbound_stdlib_type(name: &str, scope: &Scope) -> Option<Value> {
    if scope.poison_of(name).is_some() {
        return None;
    }
    let ty = stdlib::stdlib_type(name)?;
    scope
        .get(&format!("{PENDING_MEMBER_PREFIX}{name}"))
        .is_none()
        .then_some(ty)
}

/// The class or type alias `field` of the standard library module `module`,
/// whose object has the source `source` and does not hold it: any of `pkl:base`
/// (`base.Int`), or a type alias of `pkl:reflect`.
#[inline(never)]
fn stdlib_member_type(
    module: &ObjectMap,
    source: Option<&ObjectSource>,
    field: &str,
) -> Option<Value> {
    let identity = source?.type_identity.as_deref()?;
    // The module object marks a class it can construct (`base.Regex("a")`) with
    // the name of the class.
    let is_marker = matches!(module.get(field), Some(Value::String(name)) if **name == *field);
    if !field.starts_with(|c: char| c.is_ascii_uppercase())
        || (module.contains_key(field) && !is_marker)
    {
        return None;
    }
    if identity == reflect::MODULE {
        return reflect::mirror_alias_value(field);
    }
    (stdlib::module_class_namespace(identity) == Some("pkl:base"))
        .then(|| stdlib::stdlib_class(field).or_else(|| stdlib::stdlib_type(field)))?
}

/// Whether `Pair` in `scope` is still the built-in marker rather than a user
/// binding of that name.
pub(super) fn pair_is_builtin(scope: &Scope) -> bool {
    matches!(
        (scope.get("Pair"), stdlib::builtin_marker("Pair")),
        (Some(Value::String(got)), Value::String(marker)) if Arc::ptr_eq(got, &marker)
    )
}

/// The `TypeAlias` for `name` when `value` is the class the alias names, which
/// `eval_type_alias` binds under the alias's name so `new Alias {}` works.
fn alias_over_class(name: &str, value: &Value, scope: &Scope) -> Option<Value> {
    // A class, a built-in's marker or any other value the alias declaration
    // bound under the alias's name.
    let _ = value;
    scope
        .bound_by_alias(name)
        .then(|| type_alias_value(name, scope))
        .flatten()
}

/// The failure of reading `field` as a property of a `Mapping`, unless it is
/// one a `Mapping` has.
fn mapping_property_error(field: &str) -> Option<String> {
    let known = matches!(
        field,
        "length" | "isEmpty" | "isNotEmpty" | "keys" | "default"
    );
    (!known).then(|| format!("Cannot find property `{field}` in object of type `Mapping`."))
}

/// A built-in property of a list, set or listing, or `None` when `name` is not
/// one. Shared by `.` and `?.` access.
#[inline(never)]
pub(super) fn list_property(list: &Value, items: &ListValue, name: &str) -> Option<Result<Value>> {
    Some(match name {
        "length" => Ok(Value::Int(items.len() as i64)),
        "isEmpty" => Ok(Value::Bool(items.is_empty())),
        "default" if items.kind() == ListKind::Listing => Ok(items
            .layers()
            .and_then(|layers| layers.default.clone())
            .unwrap_or_else(|| implicit_listing_default(items.elem_class()))),
        "isDistinct" => Ok(Value::Bool(
            items.kind() == ListKind::Set
                || items
                    .iter()
                    .enumerate()
                    .all(|(i, a)| items[..i].iter().all(|b| !values_eq(a, b))),
        )),
        "first" | "last" | "single" | "rest" | "firstOrNull" | "lastOrNull" | "singleOrNull"
        | "restOrNull" | "lastIndex" => list_element_member(list, items, name),
        "start" | "end" | "step" => {
            let (start, end, step) = items.int_seq_bounds()?;
            Ok(Value::Int(match name {
                "start" => start,
                "end" => end,
                _ => step,
            }))
        }
        _ => return stdlib::collection_property(items, name),
    })
}

/// The member `name` of `list`, a list or set (`items` are its elements).
#[inline(never)]
fn list_element_member(list: &Value, items: &ListValue, name: &str) -> Result<Value> {
    let rest = || Value::List(ListValue::new(items.kind(), items[1..].to_vec()));
    let found = match name {
        "first" => items.first().cloned(),
        "last" => items.last().cloned(),
        "single" => (items.len() == 1).then(|| items[0].clone()),
        "rest" => (!items.is_empty()).then(rest),
        "firstOrNull" => return Ok(items.first().cloned().unwrap_or(Value::Null)),
        "lastOrNull" => return Ok(items.last().cloned().unwrap_or(Value::Null)),
        "singleOrNull" => {
            return Ok(if items.len() == 1 {
                items[0].clone()
            } else {
                Value::Null
            });
        }
        "restOrNull" => {
            return Ok(if items.is_empty() {
                Value::Null
            } else {
                rest()
            });
        }
        _ => return Ok(Value::Int(items.len() as i64 - 1)),
    };
    found.ok_or_else(|| {
        let expected = if name == "single" {
            "a single-element"
        } else {
            "a non-empty"
        };
        if items.kind() == ListKind::Listing {
            return Error::eval(format!("Expected {expected} Listing."));
        }
        Error::eval(format!(
            "Expected {expected} collection.\nCollection: {}",
            crate::eval::render::display_value(list)
        ))
    })
}

/// The error for a property a `Class` does not have.
#[cold]
#[inline(never)]
fn class_property_error(source: Option<&ObjectSource>, field: &str) -> Option<String> {
    // A module value is also of kind `Class`, but has its own members.
    source.filter(|source| source.kind == ObjectKind::Class && !stdlib::is_module_class(source))?;
    Some(format!(
        "Cannot find property `{field}` in object of type `Class`."
    ))
}

/// The branch local a `let` binds, where it was made from one.
fn deferred_local_value(value: Expr) -> Expr {
    Expr::Call(
        ExprBox::new(Expr::Ident(super::amend::DEFERRED_LOCAL.into())),
        vec![value],
    )
}

/// The body of a function that mentions bindings which failed: each read of
/// one raises its error, and a call that skips them all succeeds. A name that
/// does not resolve fails the whole call.
fn throw_failed_reads(body: Arc<Expr>, refs: &HashSet<Name>, scope: &Scope) -> Arc<Expr> {
    let mut failed = refs
        .iter()
        .filter(|name| scope.get(name).is_none())
        .filter_map(|name| Some((name, scope.poison_of(name)?)))
        .collect::<Vec<_>>();
    if failed.is_empty() {
        return body;
    }
    use super::failed::throw_failure;
    if let Some((_, message)) = failed.iter().find(|(_, message)| {
        !super::failed::is_deferrable_member_failure(message)
            || super::failed::is_unresolved_name(message)
    }) {
        return Arc::new(throw_failure(message));
    }
    failed.sort_by(|a, b| a.0.cmp(b.0));
    Arc::new(
        failed
            .into_iter()
            .fold(Arc::unwrap_or_clone(body), |body, (name, message)| {
                Expr::Let(
                    name.to_string(),
                    ExprBox::new(deferred_local_value(throw_failure(message))),
                    ExprBox::new(body),
                )
            }),
    )
}

fn deferred_local(value: &Expr) -> Option<&Expr> {
    match value {
        Expr::Call(callee, args) if matches!(&**callee, Expr::Ident(name) if name == super::amend::DEFERRED_LOCAL) => {
            args.first()
        }
        _ => None,
    }
}

fn is_this_expr(expr: &Expr, scope: &Scope) -> bool {
    matches!(expr, Expr::Ident(name)
        if name == "this"
            || scope.visible_this_aliases().iter().any(|alias| **alias == **name)
            || scope.this_alias(name).is_some())
}

/// The failure of `this.field`, or of `field` read through a local alias of
/// `this`, inside the body that declares `field`: a member that failed is not
/// in the object, but its failure is kept in the scope. A failed `local` of
/// that name is not a member.
#[inline(never)]
fn failed_this_member(
    base: &Expr,
    object: &Value,
    field: &str,
    scope: &Scope,
) -> Option<EvalError> {
    let Expr::Ident(name) = base else {
        return None;
    };
    let Value::Object(members, _) = object else {
        return None;
    };
    if members.contains_key(field) {
        return None;
    }
    let of = |level: &Scope| level.this_failure(field).cloned();
    let message = if &**name == "this" {
        of(scope)
    } else {
        let alias = scope.this_alias(name)?;
        // An alias of the object `this` names here sees what this body knows;
        // one of an enclosing object, only what is known of that object.
        let own = scope.alias_is_this(name)
            || matches!(scope.get("this"), Some(Value::Object(this, _)) if Arc::ptr_eq(this, members));
        own.then(|| of(scope)).flatten().or_else(|| match alias {
            ThisAlias::Local(level) => of(level),
            ThisAlias::Captured(failures) => match failures.get(field) {
                Some(Value::Failed(message)) => Some(message.clone()),
                _ => None,
            },
        })
    };
    message.filter(|message| !message.starts_with("undefined variable"))
}

/// The error a read of `field` on an object with this source raises before the
/// member is looked up, if any.
#[inline(never)]
fn member_read_error(source: Option<&ObjectSource>, field: &str) -> Option<EvalError> {
    poisoned_member_error(source, field)
        .or_else(|| class_property_error(source, field).map(Into::into))
}

/// Whether `captured` binds the listing it holds as `this` under another name.
fn captures_this_under_a_name(captured: &ScopeMap) -> bool {
    let Some(Value::List(this)) = captured.get("this") else {
        return false;
    };
    captured.iter().any(|(name, value)| {
        &**name != "this" && matches!(value, Value::List(list) if list.shares_items(this))
    })
}

/// Let types name the class that a layer binds under `key`, if it is one that
/// an alias hides (see `bind_base_classes`).
fn bind_class_alias(scope: &mut Scope, key: &str) {
    if let Some(name) = crate::parser::alias_class_name(key) {
        let class = crate::parser::TypeExpr::Named(key.to_string());
        scope.set_type_alias(name.as_str(), class);
    }
}
