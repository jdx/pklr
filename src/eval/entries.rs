//! Evaluating properties and the entries of an object body.

use super::*;

impl Evaluator {
    /// Evaluate a property declared inside a class or object body. A union
    /// without a selected default stays undefined here, so an instance can
    /// assign it; only a module property must have a value to render.
    pub(super) fn eval_property(
        &mut self,
        prop: &Property,
        scope: &Scope,
        depth: usize,
    ) -> Result<Option<Value>> {
        self.eval_property_with(prop, scope, depth, false)
    }

    /// The error for a value of type `module` that names an imported module,
    /// which is another module than the one declaring the property.
    fn other_module_error(&self, import: &str, scope: &Scope) -> Option<String> {
        let identity = scope.module_identity(import)?;
        let namespace = scope.type_namespace.as_deref()?;
        if identity == namespace {
            return None;
        }
        let name_of = |namespace: &str| {
            self.module_names
                .get(namespace)
                .cloned()
                .unwrap_or_else(|| {
                    let file = namespace.rsplit(['/', '\\']).next().unwrap_or(namespace);
                    file.strip_suffix(".pkl").unwrap_or(file).to_string()
                })
        };
        // A local path becomes a `file:` URI; a namespace with a scheme is one.
        let as_uri = |namespace: &str| {
            if let Some(uri) = self.reader_module_uri(std::path::Path::new(namespace)) {
                uri
            } else if namespace.contains("://")
                || namespace.starts_with("modulepath:")
                || namespace.starts_with("pkl:")
            {
                namespace.to_string()
            } else {
                match namespace.strip_prefix(r"\\?\UNC\") {
                    // A verbatim UNC path names `file://server/share/...`.
                    Some(unc) => format!(
                        "file://{}",
                        super::resource::percent_encode(&unc.replace('\\', "/"))
                    ),
                    None => super::resource::file_uri(std::path::Path::new(
                        namespace.strip_prefix(r"\\?\").unwrap_or(namespace),
                    )),
                }
            }
        };
        let (expected, actual) = (name_of(namespace), name_of(identity));
        Some(if expected == actual {
            format!(
                "Module version conflict: Expected value of type `{expected}` defined by module `{}`, but got type `{actual}` defined by module `{}`.",
                as_uri(namespace),
                as_uri(identity)
            )
        } else {
            format!("Expected value of type `module`, but got a value of type `{actual}`.")
        })
    }

    pub(super) fn eval_property_with(
        &mut self,
        prop: &Property,
        scope: &Scope,
        depth: usize,
        require_union_default: bool,
    ) -> Result<Option<Value>> {
        let outer = std::mem::replace(&mut self.checked_at, prop.at.clone());
        let result = self
            .eval_property_checked(prop, scope, depth, require_union_default)
            .located(prop.at.location());
        self.checked_at = outer;
        result
    }

    fn eval_property_checked(
        &mut self,
        prop: &Property,
        scope: &Scope,
        depth: usize,
        require_union_default: bool,
    ) -> Result<Option<Value>> {
        let result = self.eval_property_unchecked(prop, scope, depth, require_union_default)?;
        // What a body builds from the `null` a parent set must still be of the
        // declared type.
        if prop.value.is_none()
            && let (Some(ty), Some(body), Some(value)) = (&prop.type_ann, &prop.body, &result)
            && let Some((_, declaring)) = self.parent_null_scopes.get(&union_body_identity(body))
        {
            let declaring = declaring.clone();
            self.check_declared_value(value, ty, &declaring, depth)?;
        }
        // The members of a declared `Listing` or `Mapping` that an amendment
        // body makes are checked as they are read too. Only a type of built-in
        // names is read here: the amending module may not see the others as
        // the declaring one does, which checks them.
        if prop.value.is_none()
            && let Some(ty) = &prop.type_ann
            && let Some(value) = &result
            && !super::failed::is_empty_collection(value)
            && super::failed::type_holds_lazy(ty)
            && super::failed::names_only_builtins(ty)
            && type_is_runtime_checkable(ty, scope)
            && let Ok(coerced) =
                self.coerce_lazy_at(value.clone(), ty, scope, depth, prop.at.location())
        {
            self.last_coerced = Some((coerced.clone(), ty as *const _ as usize));
            return Ok(Some(coerced));
        }
        Ok(result)
    }

    fn eval_property_unchecked(
        &mut self,
        prop: &Property,
        scope: &Scope,
        depth: usize,
        require_union_default: bool,
    ) -> Result<Option<Value>> {
        if let Some(expr) = &prop.value {
            // A body-amendment property wrapped with module locals (e.g. a
            // union-typed body amendment from an amended module) evaluates its
            // module locals in the outer module scope, then runs the normal
            // `prop.body` path unchanged.
            if let Some((body, layers)) = peel_overlay_body(expr) {
                let mut overlay_scope = self.eval_local_layers(&layers, scope, depth)?;
                // The body amends what `scope` itself holds under its name,
                // which the scope of the `local`s only encloses.
                if let Some(overlay) = &mut overlay_scope
                    && !overlay.vars.contains_key(prop.name.as_ref())
                    && let Some(base) = scope.vars.get(prop.name.as_ref())
                {
                    overlay.set(&prop.name, base.clone());
                }
                let body_scope = overlay_scope.as_ref().unwrap_or(scope);
                let unwrapped = Property {
                    value: None,
                    body: Some(body.clone()),
                    ..prop.clone()
                };
                return self.eval_property_unchecked(
                    &unwrapped,
                    body_scope,
                    depth,
                    require_union_default,
                );
            }
            if let Expr::Binop(BinOp::Add, left, right) = expr
                && let Some((overlay_entries, layers)) = peel_overlay_body(right)
                && starts_with_overlay_body(left)
            {
                let base_prop = Property {
                    value: Some((**left).clone()),
                    ..prop.clone()
                };
                if let Some(base) =
                    self.eval_property_unchecked(&base_prop, scope, depth, require_union_default)?
                {
                    let overlay_scope = self.eval_local_layers(&layers, scope, depth)?;
                    let overlay_scope = overlay_scope.as_ref().unwrap_or(scope);
                    return self
                        .eval_value_amendment(base, overlay_entries, overlay_scope, depth)
                        .map(Some);
                }
            }
            // `x: T = new { ... }` amends T's default, so an untyped `new`
            // takes its parent from the declared type.
            let mut value = match &prop.type_ann {
                Some(ty) if parser::has_untyped_result_new(expr) && !type_is_any(ty) => {
                    let mut inferred = expr.clone();
                    if let Some(mixin) = parser::mixin_typed_new(expr, ty) {
                        inferred = mixin;
                    } else {
                        parser::infer_method_return_new(&mut inferred, ty);
                    }
                    self.eval_expr(&inferred, scope, depth)?
                }
                // `x: Mapping<K, A | B> = new Mapping<K, A> {} + { ... }`: the
                // declared type, not the default's own type arguments, decides
                // what the amended entries may be.
                Some(ty) if builds_mapping(expr) && matches!(expr, Expr::Binop(BinOp::Add, ..)) => {
                    self.eval_declared_mapping_amendment(expr, ty, scope, depth)?
                }
                _ => self.eval_expr(expr, scope, depth)?,
            };
            if let Some(crate::parser::TypeExpr::Named(ty)) = &prop.type_ann
                && ty == "module"
                && let Expr::Ident(name) = expr
                && let Some(message) = self.other_module_error(name, scope)
            {
                return Err(Error::eval(message));
            }
            apply_mapping_type_annotation(&mut value, prop.type_ann.as_ref(), scope);
            // The members of a declared `Listing` or `Mapping` are checked as
            // they are read. A value of the wrong kind is left for the
            // declaration's own check to report.
            if let Some(ty) = &prop.type_ann
                && !super::failed::is_empty_collection(&value)
                && super::failed::type_holds_lazy(ty)
                && type_is_runtime_checkable(ty, scope)
                && let Ok(coerced) =
                    self.coerce_lazy_at(value.clone(), ty, scope, depth, prop.at.location())
            {
                self.last_coerced = Some((coerced.clone(), ty as *const _ as usize));
                value = coerced;
            }
            return Ok(Some(value));
        }
        if let Some(body) = &prop.body {
            // An untyped `new` member of a declared `Listing` or `Mapping`
            // takes its parent from the declared member type.
            // A listing whose element class the declaring class bound (the
            // type it names may not be visible here) builds its elements
            // from that class instead.
            let bound_class = scope.get(&listing_elem_class_binding(&prop.name)).is_some()
                && owns_listing_bindings(scope, &prop.name, body);
            // A body amending a parent's `null` is known by itself: a later
            // amendment of the same member records its own state under the name.
            // It makes a `Dynamic`, so the declared type gives it no members.
            let from_parent_null = self
                .parent_null_scopes
                .contains_key(&union_body_identity(body));
            let inferred = prop
                .type_ann
                .as_ref()
                .filter(|_| !bound_class && !from_parent_null)
                .and_then(|ty| infer_amendment_members(ty, body, scope));
            // Inferring rewrites the body, which then has another identity
            // than the one the amended class recorded its listing bindings for.
            let declared_body = body;
            let body = inferred.as_ref().unwrap_or(body);
            let mut nullable_default = prop
                .type_ann
                .as_ref()
                .and_then(|ty| nullable_inner_default(ty, scope));
            // An amendment of an inherited `Listing` property records its
            // element class where the class declared the type. The type name
            // may mean something else here (an alias the amending module
            // shadows with a class), so the default read from it is not the
            // listing the declaration gives.
            let declared_listing = matches!(&prop.type_ann, Some(crate::parser::TypeExpr::Nullable(inner))
                    if matches!(**inner, crate::parser::TypeExpr::Named(_)))
                && owns_listing_bindings(scope, &prop.name, declared_body);
            if declared_listing {
                nullable_default = None;
            }
            if let Some(default) = &mut nullable_default {
                apply_mapping_type_annotation(default, prop.type_ann.as_ref(), scope);
            }
            // A body amendment amends a member the receiver itself holds. A
            // same-named property of an enclosing object, declared or
            // inherited, is a different member and must not become the base.
            let scoped = scope
                .get(&prop.name)
                .filter(|_| scope.vars.contains_key(prop.name.as_ref()));
            // A constrained Mapping without a default of its own
            // (`items: Mapping<K, V>(!isEmpty)`) has no value here: its empty
            // default fails the constraint until an amendment fills it. The
            // body amends that default, typed by the declaration, so its
            // entries are built as `V`; the constraint is checked afterwards.
            let constrained_mapping_default = match (&prop.type_ann, scoped) {
                (Some(ty @ crate::parser::TypeExpr::Constrained(base, _, _)), None)
                    if base
                        .trim_start_matches('*')
                        .trim_end_matches('?')
                        .split('<')
                        .next()
                        == Some("Mapping") =>
                {
                    type_default_value(ty, scope).map(|mut default| {
                        apply_mapping_type_annotation(&mut default, Some(ty), scope);
                        default
                    })
                }
                _ => None,
            };
            let amendment_base = scoped
                .filter(|value| !is_null_value(value))
                .or(nullable_default.as_ref())
                .or(scoped)
                .or(constrained_mapping_default.as_ref());
            // A union without a `*` alternative has no default, so there is
            // nothing for the body to amend. A nullable one defaults to null,
            // and the Dynamic that amending null builds must itself satisfy
            // the union.
            // Nor is there anything to amend in a `Map`, which is a value. The
            // declared type tells one apart: a module, or a computed `Dynamic`,
            // is held the same way. The state was recorded where the type was
            // declared, whose aliases and classes may not be visible here.
            // A member that holds no value starts from its declared type, and
            // a default read from that type here is not the one the declaration
            // gives when its names mean something else in this scope.
            let recorded = if from_parent_null {
                Some(UnionAmendState::ParentNull)
            } else {
                prop.type_ann
                    .as_ref()
                    .and_then(|ty| recorded_union_amend(scope, &prop.name, ty, body))
            };
            let unheld = scoped.is_none_or(is_null_value);
            let declared_map = unheld && matches!(recorded, Some(UnionAmendState::ExternalMap));
            // The `null` a parent set is not in scope here, and the type's own
            // default must not stand in for it. Amending `null` amends an empty
            // `Dynamic`.
            let from_null = if unheld && from_parent_null {
                let empty = Expr::New(Some("Dynamic".to_string()), Vec::new().into(), Vec::new());
                Some(self.eval_expr(&empty, scope, depth)?)
            } else {
                None
            };
            let amendment_base = from_null.as_ref().or(amendment_base);
            if let Some(ty) = &prop.type_ann
                && (declared_map
                    || matches!(
                        amendment_base,
                        None | Some(Value::Object(_, None) | Value::Null)
                    ))
            {
                let empty = amendment_base.is_none_or(is_null_value);
                let state = recorded.unwrap_or_else(|| self.union_amend_state(ty, scope));
                match state {
                    UnionAmendState::NoDefault if amendment_base.is_none() => {
                        return Err(Error::eval(format!(
                            "Tried to read property `{}` but its value is undefined.",
                            prop.name
                        )));
                    }
                    UnionAmendState::NullDefault(union) if empty => {
                        return Err(Error::eval(format!(
                            "Expected value of type `{union}`, but got type `Dynamic`."
                        )));
                    }
                    UnionAmendState::ExternalMap => {
                        return Err(Error::Eval(
                            "Cannot instantiate, or amend an instance of, external class `Map`."
                                .into(),
                        ));
                    }
                    _ => {}
                }
            }
            if let Some(Value::List(items)) = amendment_base
                && matches!(items.kind(), ListKind::List | ListKind::Set)
            {
                let class = if items.kind() == ListKind::List {
                    "List"
                } else {
                    "Set"
                };
                return Err(Error::eval(format!(
                    "Cannot instantiate, or amend an instance of, external class `{class}`."
                )));
            }
            if let Some(function @ Value::Lambda(params, ..)) = amendment_base {
                return Ok(Some(amended_function(
                    params.len(),
                    function.clone(),
                    body,
                    scope,
                )));
            }
            // Members make an element-only `Dynamic` one with elements and
            // members.
            if let Some(base @ Value::List(items)) = amendment_base
                && items.kind() == ListKind::Dynamic
                && entries_define_members(body)
            {
                return Ok(Some(self.eval_value_amendment(
                    base.clone(),
                    body,
                    scope,
                    depth,
                )?));
            }
            if matches!(amendment_base, Some(Value::List(_)))
                || (!matches!(amendment_base, Some(Value::Object(..)))
                    && (declared_listing
                        || prop.type_ann.as_ref().is_some_and(type_is_listing)
                        || entries_are_listing_amendment(body)))
            {
                let items = match amendment_base {
                    Some(Value::List(existing)) => existing.clone(),
                    // Amending nothing makes a `Dynamic`, unless the declared
                    // type is a `Listing` (or an alias or `*` union of one),
                    // whose default the body amends. Any declared type that
                    // does not take a `Dynamic` is amended the same way.
                    _ if prop.type_ann.as_ref().is_some_and(|ty| {
                        type_is_listing(ty)
                            || self.union_amend_state(ty, scope) == UnionAmendState::HasDefault
                            || !self.type_takes_dynamic(ty, scope, &mut Vec::new())
                    }) =>
                    {
                        ListValue::new(ListKind::Listing, Vec::new())
                    }
                    _ => ListValue::new(ListKind::Dynamic, Vec::new()),
                };
                // A body that amends nothing and defines members besides its
                // elements makes a `Dynamic` with both, as it does on an
                // existing element-only one.
                if items.kind() == ListKind::Dynamic
                    && !matches!(amendment_base, Some(Value::List(_)))
                    && entries_define_members(body)
                {
                    return Ok(Some(self.eval_value_amendment(
                        Value::List(items),
                        body,
                        scope,
                        depth,
                    )?));
                }
                // `x: Listing<T>` makes each `new { ... }` element a `T`. A
                // listing the declaring class built already knows `T`, as does
                // an amendment of a class's `Listing<T>?` property.
                // The class the declaring class bound is resolved where the type
                // was declared, which an element class read from a default
                // built in this scope (aliases here may shadow it) is not.
                let bound = match scope
                    .get(&listing_elem_class_binding(&prop.name))
                    .filter(|_| owns_listing_bindings(scope, &prop.name, declared_body))
                {
                    Some(class @ (Value::Object(..) | Value::List(_))) => {
                        Some(Arc::new(class.clone()))
                    }
                    _ => None,
                };
                // A nested listing whose innermost class the declaring scope
                // could not see (a class naming itself) has no class bound
                // there: the amending scope may know it.
                let bound_is_complete = bound.as_deref().is_none_or(has_leaf_class)
                    || scope
                        .get(&listing_leaf_unresolved_binding(&prop.name))
                        .is_none();
                let elem_class = bound
                    .clone()
                    .filter(|_| bound_is_complete)
                    .or_else(|| items.elem_class().cloned())
                    .or_else(|| {
                        prop.type_ann
                            .as_ref()
                            .and_then(|ty| self.declared_elem_class(ty, scope))
                    })
                    .or(bound);
                return Ok(Some(Value::List(self.eval_listing_body(
                    Some(items),
                    body,
                    scope,
                    depth,
                    elem_class,
                )?)));
            }
            // `foo { ... }` — object body amendment.
            // If the property already has a value in scope (e.g., from a base class),
            // amend that value so its ObjectSource (type info, default template) is preserved.
            if let Some(Value::Object(existing_map, Some(src))) = amendment_base {
                if !src.mapping_value_types.is_empty() {
                    // Mapping ObjectSource entries are mapping body entries such as
                    // `default` and dynamic keys. Rebuild the entry map with the
                    // type-aware evaluator so single-type and union mappings both keep
                    // mapping defaults plus converter type metadata after amendment.
                    let (inherited_scope, mut amendment_scope) =
                        mapping_amendment_scopes(self, src, scope);
                    amendment_scope.set(
                        "super",
                        Value::Object(Arc::clone(existing_map), Some(Arc::clone(src))),
                    );
                    let mut receiver_entries = existing_map
                        .keys()
                        .map(|key| Entry::DynProperty(Expr::String(Arc::clone(key)), Expr::Null))
                        .collect::<Vec<_>>();
                    receiver_entries.extend_from_slice(body);
                    amendment_scope.receiver_entries = Some(Arc::new(receiver_entries));
                    let value_type_defaults = src
                        .mapping_value_types
                        .iter()
                        .filter_map(|name| {
                            let name = mapping_value_type_base(name);
                            resolve_dotted(&inherited_scope, name)
                                .map(|value| (name.to_string(), value))
                        })
                        .collect::<Vec<_>>();
                    let inherited_default =
                        self.find_default_template(&src.entries, &inherited_scope, depth)?;
                    let mut amended = ObjectMap::default();
                    self.eval_mapping_entries_with_type_default(
                        &src.entries,
                        &inherited_scope,
                        depth,
                        &mut amended,
                        &value_type_defaults,
                        &src.mapping_value_types,
                        MappingInheritedDefault::default(),
                    )?;
                    amended.extend(existing_map.iter().map(|(k, v)| (k.clone(), v.clone())));
                    self.eval_mapping_entries_with_type_default(
                        body,
                        &amendment_scope,
                        depth,
                        &mut amended,
                        &value_type_defaults,
                        &src.mapping_value_types,
                        MappingInheritedDefault {
                            value: inherited_default,
                            entries: find_default_body_entries(&src.entries),
                        },
                    )?;
                    return Ok(Some(Value::Object(
                        Arc::new(amended),
                        Some(Arc::clone(src)),
                    )));
                }
                return Ok(Some(self.eval_amended_object(
                    existing_map,
                    src,
                    body,
                    scope,
                    depth,
                )?));
            }
            // A body amending a property of a class type that holds no value
            // (one evaluated again after it failed) amends the class's
            // default, as it does when the value is there, not a `Dynamic`.
            if amendment_base.is_none()
                && let Some(ty) = &prop.type_ann
                && let Some(Value::Object(map, Some(source))) = type_default_value(ty, scope)
                && source.type_name.is_some()
                && matches!(source.kind, ObjectKind::Object | ObjectKind::Class)
            {
                return Ok(Some(
                    self.eval_amended_object(&map, &source, body, scope, depth)?,
                ));
            }
            let mut body_scope = scope.child();
            body_scope.set("super", Value::Object(Arc::default(), None));
            let val = self.eval_entries(body, &body_scope, depth)?;
            return Ok(Some(val));
        }
        if let Some(ty) = &prop.type_ann {
            if let Some(message) = type_default_error(ty, scope) {
                return Err(Error::eval(message));
            }
            // An abstract class, say, has no default for a property to hold,
            // though a body may still amend what it declares.
            let mut default =
                type_default_value(ty, scope).filter(|_| !type_lacks_default(ty, scope));
            // A class used as a property's implicit default denotes a fresh
            // instance, not its unchecked class template. Rebuild it so
            // member failures and declared types are checked before the
            // property can render.
            if let Some(Value::Object(map, Some(source))) = default.as_ref()
                && source.type_name.is_some()
            {
                let class_identity = source
                    .type_identity
                    .clone()
                    .or_else(|| source.type_name.clone())
                    .expect("typed class defaults always have an identity or name");
                if !self.active_typed_defaults.insert(nm(&class_identity)) {
                    return Err(Error::Eval("recursive typed default".into()));
                }
                let instance = self.eval_amended_object(map, source, &[], scope, depth);
                self.active_typed_defaults.remove(class_identity.as_str());
                let instance = instance?;
                default = Some(instance);
            }
            if let Some(default) = &mut default {
                apply_mapping_type_annotation(default, Some(ty), scope);
                if let Value::List(list) = default
                    && list.kind() == ListKind::Listing
                {
                    *list =
                        std::mem::take(list).with_elem_class(self.declared_elem_class(ty, scope));
                }
            }
            // The default of a constrained `Dynamic` is checked against its
            // constraint like any other value. (Other defaults are template
            // values that a subclass or amendment may replace.)
            // Only a module's own property: a class member's default is a
            // template that an instance replaces.
            if require_union_default
                && (names_constrained_dynamic(ty, scope) || names_constrained_collection(ty))
                && let Some(default) = &default
            {
                self.check_declared_value(default, ty, scope, depth)?;
            }
            if require_union_default
                && default.is_none()
                && matches!(ty, crate::parser::TypeExpr::Union(variants) if !variants.iter().any(is_default_type))
            {
                return Err(Error::eval(format!(
                    "union property '{}' has no selected default",
                    prop.name
                )));
            }
            return Ok(default);
        }
        Ok(None)
    }

    pub(super) fn eval_entries(
        &mut self,
        entries: &Body,
        scope: &Scope,
        depth: usize,
    ) -> Result<Value> {
        let mut receiver_scope = scope.clone();
        receiver_scope.receiver_entries = Some(entries.clone());
        receiver_scope.receiver_list_base = None;
        self.eval_entries_with_lexical_scopes(
            entries,
            &receiver_scope,
            depth,
            None,
            None,
            None,
            false,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)] // Mapping context is independent of inherited source.
    pub(super) fn eval_entries_with_lexical_scopes(
        &mut self,
        entries: &Body,
        scope: &Scope,
        depth: usize,
        entry_scopes: Option<&[Option<Arc<CapturedScope>>]>,
        inherited_source: Option<&ObjectSource>,
        initial_non_const_members: Option<&HashSet<Name>>,
        // Generator bodies do not inherit the receiver's source entries, but
        // they do inherit its mapping-key semantics.
        mapping_context: bool,
        // For a generator body, the members its receiver holds so far. Its
        // members are the receiver's, so a body amendment (`o { ... }` or
        // `["k"] { ... }`) amends the receiver's existing member.
        receiver_members: Option<&ReceiverMembers<'_>>,
    ) -> Result<Value> {
        self.open_bodies.push(entries.clone());
        let result = self.eval_open_body(
            entries,
            scope,
            depth,
            entry_scopes,
            inherited_source,
            initial_non_const_members,
            mapping_context,
            receiver_members,
        );
        self.open_bodies.pop();
        let open = self.open_bodies.len();
        self.settled_bodies.retain(|body| *body < open);
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_open_body(
        &mut self,
        entries: &Body,
        scope: &Scope,
        depth: usize,
        entry_scopes: Option<&[Option<Arc<CapturedScope>>]>,
        inherited_source: Option<&ObjectSource>,
        initial_non_const_members: Option<&HashSet<Name>>,
        mapping_context: bool,
        receiver_members: Option<&ReceiverMembers<'_>>,
    ) -> Result<Value> {
        // A Mapping may retain the first spelling of a native-unit key, while
        // Pkl identity is its normalized amount. Keep that rule in the shared
        // amendment evaluator rather than selecting a second evaluator from
        // the key's surface syntax.
        let mapping_entries = mapping_context
            || inherited_source.is_some_and(|source| source.kind == ObjectKind::Mapping);
        let mut child_scope = scope.open_body();
        child_scope.keeps_header |= headers_name_a_member(entries);
        if crate::parser::BARE_GET_CLASS.load(std::sync::atomic::Ordering::Relaxed) {
            child_scope.set(THIS_CLASS, this_class(inherited_source, mapping_entries));
        }
        let entry_owners = entry_scope_owners(entries, entry_scopes, inherited_source);
        let own_body = own_body_names(entries, entry_scopes, inherited_source);
        // Inherited members whose entries are evaluated again below. Until its
        // first entry runs, a member holds the parent's final value.
        let mut inherited_seeded: HashSet<&str> = HashSet::default();
        if let Some(source) = inherited_source {
            for entry in source.entries.iter() {
                if let Entry::Property(prop) = entry
                    && !has_modifier(&prop.modifiers, Modifier::Local)
                    && source.evaluated_properties.contains(&prop.name)
                    && let Some(value) = source.scope().get(prop.name.as_ref())
                {
                    child_scope.set(&prop.name, value.clone());
                    inherited_seeded.insert(prop.name.as_ref());
                }
            }
        }
        // Locals of an enclosing object that alias its `this` (`local self =
        // this`) hold the same snapshot. Drop the ones this body never names so
        // they are not captured by the object built here; `outer` keeps them
        // when the body uses `outer`, since `outer.self` would still reach them.
        let unused_this_aliases = {
            let aliases = scope.visible_this_aliases();
            if aliases.is_empty() {
                aliases
            } else {
                let refs = self.body_referenced_roots(entries);
                if refs.contains("outer") {
                    Vec::new()
                } else {
                    aliases
                        .into_iter()
                        .filter(|name| !refs.contains(name))
                        .collect()
                }
            }
        };
        // `outer` is only reachable by name, so a body that never mentions it
        // (the common case) skips flattening the enclosing scope for it.
        if entries_mention(entries, "outer") || scope.type_aliases_mention("outer") {
            bind_outer(&mut child_scope, scope, entries, &unused_this_aliases);
        }
        // Class-as-a-function definitions commonly use `local self = this` so
        // output properties can close over the amended instance. Bind `this`
        // before locals are evaluated, then keep direct aliases synchronized as
        // properties populate the instance.
        // A generator body is evaluated as a temporary object, but its `this`
        // is the enclosing receiver. Seed its receiver view without copying
        // those members into its output map.
        let all_props: Arc<ObjectMap> = receiver_members.map_or_else(Arc::default, |members| {
            let mut receiver = members
                .outer
                .map_or_else(ObjectMap::default, |outer| (*outer.own).clone());
            receiver.extend(
                members
                    .own
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
            // A member that failed has no value left over from an outer body.
            let failed = receiver_failures(scope, members);
            receiver.retain(|key, _| !failed.contains_key(&**key));
            Arc::new(receiver)
        });
        if let Some(members) = receiver_members {
            child_scope.set(RECEIVER_THIS, Value::Bool(true));
            // The receiver lacks its failed members; reading one raises.
            child_scope.set_this_failures(receiver_failures(scope, members));
        }
        let this_aliases = Vec::<Name>::new();
        // With `pkl:ref` in use, `this` of an instance body keeps the class it
        // is an instance of, so a Reference to it is a Reference to that type.
        let this_source = (self.refs.active
            && inherited_source.is_some_and(|source| source.type_identity.is_some()))
        .then(|| {
            inherited_source.map(|source| {
                let mut source = source.clone();
                source.kind = ObjectKind::Object;
                Arc::new(source)
            })
        })
        .flatten()
        // `this` of a `Mapping` has the properties of one, such as `length`,
        // also while it is being built.
        .or_else(|| mapping_entries.then(|| Arc::new(super::mapping::mapping_source())));
        refresh_this_aliases(
            &mut child_scope,
            &this_aliases,
            &all_props,
            this_source.as_ref(),
        );
        // Locals run before properties, so an untyped local may initially be
        // unable to read a member of this body. Keep only those locals for a
        // later retry as members bind; typed locals retain their existing
        // failure behavior.
        let failed_locals: Vec<usize> = Vec::new();
        // A property may depend on one of those locals. This is deliberately
        // narrower than a general object retry: only value properties that
        // failed while a local was pending are revisited.
        let failed_properties: Vec<(usize, EvalError)> = Vec::new();
        // Generators and other output entries can also read one of those
        // deferred properties. Keep the whole entry for the same retry phase
        // instead of treating the temporary poison as its final error.
        let mut failed_entries: Vec<FailedEntry> = Vec::new();
        // A const local may only read const members. Seed this with actual
        // inherited members, then add own and generated members as they bind.
        let mut non_const_members: HashSet<Name> = HashSet::default();
        if let Some(source) = inherited_source {
            for name in &source.evaluated_properties {
                if body_member_is_non_const(&source.entries, name) {
                    non_const_members.insert(nm(name));
                }
            }
        }
        if let Some(initial) = initial_non_const_members {
            non_const_members.extend(initial.iter().cloned());
        }
        // An own member shadows an enclosing binding even before evaluation.
        // Include generator bodies too: an untaken branch must not make a
        // const local capture an outer member of the same name.
        let pending_members = body_property_names(entries);
        super::expr::mark_pending_stdlib_names(&mut child_scope, pending_members.iter());
        let bound_members: HashSet<Name> = HashSet::default();
        let mut cx = BodyContext {
            entries,
            scope,
            depth,
            entry_scopes,
            inherited_source,
            receiver_members,
            mapping_entries,
            entry_owners,
            own_body,
            stale_members: inherited_source.map_or_else(Vec::new, |source| {
                if pending_members.is_empty() {
                    return Vec::new();
                }
                source
                    .entries
                    .iter()
                    .filter_map(|entry| match entry {
                        Entry::Property(prop) if pending_members.contains(&prop.name) => {
                            Some(prop.name.clone())
                        }
                        _ => None,
                    })
                    .collect()
            }),
            pending_members,
            deferred_lambdas: Vec::new(),
            default_template: None,
            track_dynamic_members: tracks_dynamic_members(entries),
        };
        let mut st = BodyState {
            child_scope,
            all_props,
            this_aliases,
            this_source,
            failed_locals,
            failed_properties,
            deferred_members: IndexMap::new(),
            non_const_members,
            bound_members,
            inherited_seeded,
            map: ObjectMap::default(),
            member_entry_indices: HashMap::default(),
            entry_names: HashSet::default(),
            elements: Vec::new(),
            shadow: None,
            failed_iteration: 0,
            resume_from: 0,
            generated: HashSet::default(),
            defined_by_layer: None,
            retries_done: false,
            awaits_key: false,
            awaits_member: false,
            awaiting: Vec::new(),
            amendments_done: false,
        };
        self.record_unset_members(&cx, &mut st);
        // First pass: collect locals, class definitions, and type aliases in
        // declaration order so they can reference each other correctly.
        // Non-lambda locals are evaluated eagerly; lambda locals are deferred
        // to a second pass so they capture the fully-populated scope.
        cx.deferred_lambdas = self.eval_body_declarations(&cx, &mut st)?;
        self.guard_const_local_lambdas(
            &mut st.child_scope,
            &cx.deferred_lambdas,
            &st.non_const_members,
        );
        cx.default_template = self.eval_default_template(&cx, &st)?;
        let cx = cx;
        // An element, spread or generator may read a member declared after it
        // (`new Dynamic { z; z = 1 }`). One that fails while a member follows
        // is retried once the members are bound.
        //
        // A bare element, a spread and a `when` change nothing when they fail.
        // A `for` may have emitted its earlier iterations, so it is resumed at
        // the iteration that failed. No copy of the state is made, and where
        // a member follows is looked up only for the first such entry.
        let mut last_member: Option<Option<usize>> = None;
        let mut shadow_epoch: Option<usize> = None;
        let mut last_key: Option<Option<usize>> = None;
        let mut deferred_elements: Vec<(usize, usize, usize)> = Vec::new();
        for (entry_index, entry) in entries.iter().enumerate() {
            // A spread, and the collection or condition of a generator, are
            // evaluated outside the body and cannot read its members.
            let element_like = matches!(
                entry,
                Entry::Elem(_) | Entry::ForGenerator(_) | Entry::WhenGenerator(_)
            );
            // The members of the body that are not bound yet shadow the
            // enclosing bindings of the same name, so the entry fails on them
            // and waits.
            // The set is built again only when a member has been bound since.
            let mut deferrable = false;
            if element_like {
                let last =
                    *last_member.get_or_insert_with(|| entries.iter().rposition(entry_is_member));
                deferrable = last.is_some_and(|last| entry_index < last);
            }
            if deferrable && !cx.pending_members.is_empty() {
                if shadow_epoch != Some(st.bound_members.len()) {
                    shadow_epoch = Some(st.bound_members.len());
                    let mut pending = cx
                        .pending_members
                        .iter()
                        .filter(|name| !st.bound_members.contains(*name))
                        .peekable();
                    st.shadow = pending.peek().is_some().then(|| {
                        let mut poisoned = (*st.child_scope.poisoned).clone();
                        for name in pending {
                            poisoned
                                .insert(name.clone(), format!("undefined variable: {name}").into());
                        }
                        Arc::new(poisoned)
                    });
                }
            } else if st.shadow.is_some() {
                st.shadow = None;
                shadow_epoch = None;
            }
            // A generator that fails before its body leaves the marker, which
            // keeps it from waiting; a `for` sets the iteration it stood at.
            st.failed_iteration =
                if matches!(entry, Entry::ForGenerator(_) | Entry::WhenGenerator(_)) {
                    usize::MAX
                } else {
                    0
                };
            // Only a failure while locals are still pending is deferred and
            // retried, so the state is snapshotted only then. Entries never add
            // to `failed_locals`, so empty before means empty after and the
            // rollback arm below cannot be taken.
            let last_key =
                *last_key.get_or_insert_with(|| entries.iter().rposition(entry_may_write_key));
            st.awaits_key = awaits_later_key(entries, entry_index, last_key)
                || awaits_waiting_key(entries, entry_index, &failed_entries);
            st.awaits_member = reads_awaiting(entry, &st.awaiting);
            let may_defer = !st.failed_locals.is_empty() || st.awaits_key || st.awaits_member;
            // A bare element changes nothing before it fails, so there is
            // nothing to restore: copying the elements so far for each would
            // take quadratic time.
            let rollback = (may_defer && !matches!(entry, Entry::Elem(_))).then(|| st.clone());
            let result = self.eval_output_entry(&cx, &mut st, entry_index, entry);
            let awaited = std::mem::take(&mut st.awaits_key);
            let awaited_member = std::mem::take(&mut st.awaits_member);
            match result {
                Ok(()) => {}
                Err(Error::Eval(message))
                    if may_defer
                        && (!st.failed_locals.is_empty()
                            || awaited_member
                            || (awaited && missing_key(&message).is_some())) =>
                {
                    if let Some(rollback) = rollback {
                        st = rollback;
                    }
                    st.awaits_key = false;
                    st.awaits_member = false;
                    if let Entry::Property(prop) = entry
                        && (awaited || awaited_member)
                    {
                        st.awaiting.push(prop.name.clone());
                        // Until it binds, a read of it waits too, instead of
                        // finding an enclosing or inherited member.
                        if cx.binds_declared(&prop.name) {
                            st.child_scope
                                .declare_poisoned(prop.name.clone(), message.clone());
                        } else {
                            st.child_scope.poison(prop.name.clone(), message.clone());
                        }
                    }
                    failed_entries.push(FailedEntry {
                        index: entry_index,
                        message,
                        element: st.elements.len(),
                        member: st.map.len(),
                        done: false,
                    });
                }
                Err(Error::Eval(_)) if deferrable && st.failed_iteration != usize::MAX => {
                    let resume = std::mem::take(&mut st.failed_iteration);
                    deferred_elements.push((entry_index, st.elements.len(), resume));
                }
                Err(error) => return Err(error),
            }
        }
        st.shadow = None;
        self.settled_bodies
            .push(self.open_bodies.len().saturating_sub(1));
        // A local that waited for a generator here keeps what is still not
        // found as the failure of its element.
        self.retry_failed_locals(&cx, &mut st)?;
        // A property and an entry waiting for a member may each need the other,
        // so both are retried until neither recovers.
        if !st.awaiting.is_empty() {
            while !st.failed_properties.is_empty() {
                let properties = self.retry_properties_once(&cx, &mut st)?;
                let entries = self.retry_entries_once(
                    &cx,
                    &mut st,
                    &mut failed_entries,
                    &mut deferred_elements,
                )?;
                if !(properties || entries) {
                    break;
                }
            }
        }
        // Revisit only the ordinary value properties deferred because they
        // read a still-pending local. Once no deferred property recovers, the
        // first current error is the one Pkl surfaces.
        self.retry_failed_properties(&cx, &mut st)?;
        // Elements that read a later member are evaluated now that it is
        // bound, and keep their place among the elements.
        let mut inserted = 0;
        st.amendments_done = failed_entries.is_empty();
        for (entry_index, position, resume) in deferred_elements {
            let before = st.elements.len();
            st.resume_from = resume;
            self.eval_output_entry(&cx, &mut st, entry_index, &entries[entry_index])?;
            let added = st.elements.split_off(before);
            let at = position + inserted;
            inserted += added.len();
            for failed in &mut failed_entries {
                if failed.index > entry_index {
                    failed.element += added.len();
                }
            }
            st.elements.splice(at..at, added);
        }
        // Retry non-property output entries only after ordinary properties
        // have had a chance to resolve their deferred local dependencies.
        // This includes nested generator bodies, spreads, elements, and
        // dynamic entries that encountered a temporary poisoned property.
        self.retry_failed_entries(&cx, &mut st, failed_entries)?;
        // Evaluate deferred local lambdas (function definitions) AFTER all
        // properties so they capture overridden values (late binding).
        self.bind_deferred_lambdas(&cx, &mut st)?;
        if self.rebind_member_lambdas(&cx, &mut st)? {
            // The local ones may have captured a lambda from before.
            self.bind_deferred_lambdas(&cx, &mut st)?;
        }
        let hidden_aliases = unused_this_aliases
            .iter()
            // A binding of the same name made by this body shadows the alias.
            .filter(|name| {
                !st.child_scope.vars.contains_key(&**name)
                    && !st.child_scope.poisoned.contains_key(&**name)
            })
            .map(|name| name_of(name))
            .collect();
        // A body that yields only elements (`...list`, a generator) makes an
        // element-only `Dynamic`, as `new Dynamic { 1; 2 }` does.
        // A `Dynamic` with a failed member, its own or its base's, is not
        // element-only.
        let keeps_failed = !st.deferred_members.is_empty()
            || cx.inherited_source.is_some_and(|source| {
                source.kind == ObjectKind::Dynamic && source.poisoned_members.is_some()
            });
        if st.map.is_empty() && st.all_props.is_empty() && !st.elements.is_empty() && !keeps_failed
        {
            return Ok(Value::List(ListValue::new(ListKind::Dynamic, st.elements)));
        }
        let source = ObjectSource {
            entries: entries.clone(),
            captured: SourceScope::lazy(&st.child_scope, hidden_aliases, Vec::new()),
            body_members: cx
                .own_body
                .clone()
                .unwrap_or_else(|| entries.iter().filter_map(entry_member_name).collect()),
            is_open: true, // default: allow new properties
            is_abstract: false,
            type_name: None,
            type_identity: None,
            parent_type_names: Vec::new(),
            parent_type_identities: Vec::new(),
            entry_scopes: cx.entry_scopes.map(<[_]>::to_vec).unwrap_or_default(),
            evaluated_properties: st.all_props.keys().cloned().collect(),
            entry_names: (!st.entry_names.is_empty()).then(|| Arc::new(st.entry_names)),
            elements: st.elements,
            mapping_value_types: Vec::new(),
            deprecated: collect_deprecated(entries),
            poisoned_members: (!st.deferred_members.is_empty())
                .then(|| Arc::new(std::mem::take(&mut st.deferred_members))),
            module_annotations: inherited_source
                .and_then(|source| source.module_annotations.clone()),
            declared_as: None,
            kind: ObjectKind::Object,
            is_parsed_json: false,
            is_module: false,
            hidden_members: None,
            prototype: None,
        };
        Ok(Value::Object(Arc::new(st.map), Some(Arc::new(source))))
    }

    /// Evaluate the locals, classes and type aliases of a body in declaration
    /// order so they can reference each other. Non-lambda locals are
    /// evaluated eagerly. Lambda locals are bound now for declaration-order
    /// visibility, and returned to be bound again once the properties are
    /// in scope.
    fn eval_body_declarations<'a>(
        &mut self,
        cx: &BodyContext<'a, '_>,
        st: &mut BodyState<'a>,
    ) -> Result<Vec<DeferredLambda<'a>>> {
        // Direct properties are known to be non-const from their declaration,
        // even before their value binds. Generator members stay absent here
        // until a branch actually yields them.
        let declared_direct_non_const_members: HashSet<Name> = cx
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(prop)
                    if !has_modifier(&prop.modifiers, Modifier::Local)
                        && !has_modifier(&prop.modifiers, Modifier::Const) =>
                {
                    Some(prop.name.clone())
                }
                _ => None,
            })
            .collect();
        let mut deferred_lambdas: Vec<(Name, &Property, &crate::parser::Expr, usize)> = Vec::new();
        for (entry_index, entry) in cx.entries.iter().enumerate() {
            // Only locals, classes and type aliases are handled in this pass,
            // so build the entry's scope only for those.
            if !matches!(
                entry,
                Entry::Property(prop)
                    if has_modifier(&prop.modifiers, Modifier::Local) && prop.value.is_some()
            ) && !matches!(entry, Entry::ClassDef(..) | Entry::TypeAlias(..))
            {
                continue;
            }
            let mut active_scope = scope_for_object_entry(
                entry_index,
                &st.child_scope,
                cx.entry_scopes,
                &cx.entry_owners,
                cx.own_body_scope(),
            );
            if matches!(entry, Entry::Property(prop)
                if has_modifier(&prop.modifiers, Modifier::Local)
                    && (!matches!(prop.value.as_ref(), Some(Expr::Lambda(..)))
                        || has_modifier(&prop.modifiers, Modifier::Const)))
            {
                for name in cx
                    .pending_members
                    .iter()
                    .filter(|name| !st.bound_members.contains(*name))
                {
                    active_scope.poison(name.clone(), format!("undefined variable: {name}").into());
                }
            }
            match entry {
                Entry::Property(prop)
                    if has_modifier(&prop.modifiers, Modifier::Local) && prop.value.is_some() =>
                {
                    let expr = prop.value.as_ref().unwrap();
                    // Bind every local in declaration order so later locals and
                    // entries can reference it (e.g. a non-lambda local that
                    // calls a lambda local defined just above it).
                    let is_lambda = matches!(expr, Expr::Lambda(..));
                    let const_message = if is_lambda {
                        let mut lambda_non_const_members = st.non_const_members.clone();
                        lambda_non_const_members
                            .extend(declared_direct_non_const_members.iter().cloned());
                        const_local_reads_non_const(prop, &lambda_non_const_members)
                    } else {
                        const_local_reads_non_const(prop, &st.non_const_members)
                    };
                    let result = if is_lambda {
                        self.eval_expr(expr, &active_scope, cx.depth)
                            .map(|value| self.const_local_lambda_guard(value, const_message))
                            .and_then(|value| match &prop.type_ann {
                                Some(ty) => self.check_local_value(
                                    value,
                                    ty,
                                    &active_scope,
                                    cx.depth,
                                    prop.at.location(),
                                ),
                                None => Ok(value),
                            })
                    } else {
                        match const_message {
                            Some(message) => Err(Error::eval(message)),
                            None => {
                                let mixin = prop
                                    .type_ann
                                    .as_ref()
                                    .and_then(|ty| parser::mixin_typed_new(expr, ty));
                                self.eval_expr(
                                    mixin.as_ref().unwrap_or(expr),
                                    &active_scope,
                                    cx.depth,
                                )
                                .and_then(|value| {
                                    // A declared type is checked when the local
                                    // is read, so a mismatch poisons it.
                                    match &prop.type_ann {
                                        Some(ty) => self.check_local_value(
                                            value,
                                            ty,
                                            &active_scope,
                                            cx.depth,
                                            prop.at.location(),
                                        ),
                                        None => Ok(value),
                                    }
                                })
                            }
                        }
                    }
                    .located(prop.at.location());
                    // Release the entry scope before binding, as for properties.
                    drop(active_scope);
                    match result {
                        Ok(val) => {
                            if cx.binds_declared(&prop.name) {
                                st.child_scope.declare(&prop.name, val);
                            } else {
                                st.child_scope.set(&prop.name, val);
                            }
                            if matches!(expr, Expr::Ident(name) if name == "this" || st.this_aliases.iter().any(|alias| **alias == **name))
                            {
                                st.this_aliases.push(prop.name.clone());
                                st.child_scope.mark_this_alias(&prop.name);
                            }
                        }
                        Err(Error::Eval(message)) => {
                            if prop.type_ann.is_none()
                                && const_local_reads_non_const(prop, &st.non_const_members)
                                    .is_none()
                            {
                                st.failed_locals.push(entry_index);
                            }
                            if cx.binds_declared(&prop.name) {
                                st.child_scope.declare_poisoned(prop.name.clone(), message);
                            } else {
                                st.child_scope.poison(prop.name.clone(), message);
                            }
                        }
                        Err(error) => return Err(error),
                    }
                    if matches!(expr, crate::parser::Expr::Lambda(..)) {
                        // Lambda evaluation only captures the current scope; it
                        // does not run the body. Bind once for declaration-order
                        // visibility, then re-bind after properties for late
                        // binding of overrides.
                        deferred_lambdas.push((prop.name.clone(), prop, expr, entry_index));
                    }
                }
                Entry::ClassDef(name, class_mods, parent, body) => {
                    let defaults = self.eval_class_def(
                        name,
                        class_mods,
                        parent.as_deref(),
                        body,
                        &active_scope,
                        cx.depth,
                    )?;
                    if cx.binds_declared(name) {
                        st.child_scope.declare(name, defaults);
                    } else {
                        st.child_scope.set(name, defaults);
                    }
                }
                Entry::TypeAlias(name, ty, generic) => {
                    let mut resolved_scope = active_scope;
                    self.eval_type_alias(name, ty, generic.as_ref(), &mut resolved_scope);
                    st.child_scope.set_type_alias(name.clone(), ty.clone());
                    if let Some(generic) = generic {
                        st.child_scope.set_type_alias(
                            generic_alias_key(name),
                            crate::parser::TypeExpr::Generic(
                                generic.0.join(","),
                                vec![generic.1.clone()],
                            ),
                        );
                    }
                    if let Some(value) = resolved_scope.vars.get(name.as_str()) {
                        st.child_scope.set(name, value.clone());
                    }
                }
                _ => {}
            }
        }
        Ok(deferred_lambdas)
    }

    /// Evaluate the body's `default` property, the template its other entries
    /// amend.
    fn eval_default_template(&mut self, cx: &BodyContext, st: &BodyState) -> Result<Option<Value>> {
        let mut default_template: Option<Value> = None;
        for (entry_index, entry) in cx.entries.iter().enumerate() {
            let Entry::Property(prop) = entry else {
                continue;
            };
            if &*prop.name != "default" || has_modifier(&prop.modifiers, Modifier::Local) {
                continue;
            }
            let mut active_scope = scope_for_object_entry(
                entry_index,
                &st.child_scope,
                cx.entry_scopes,
                &cx.entry_owners,
                cx.own_body_scope(),
            );
            if let Some(template) = &default_template {
                active_scope.set("default", template.clone());
            }
            default_template = self.eval_property(prop, &active_scope, cx.depth)?;
        }
        Ok(default_template)
    }

    /// Retry the untyped locals that failed because they read a member not
    /// yet bound, until a pass recovers none.
    fn retry_failed_locals(&mut self, cx: &BodyContext, st: &mut BodyState) -> Result<()> {
        let mut recovered = true;
        while recovered {
            recovered = false;
            let mut retry_index = 0;
            while retry_index < st.failed_locals.len() {
                let entry_index = st.failed_locals[retry_index];
                let Entry::Property(prop) = &cx.entries[entry_index] else {
                    unreachable!("only local properties are retried");
                };
                let Some(expr) = &prop.value else {
                    unreachable!("only valued local properties are retried");
                };
                if let Some(message) = const_local_reads_non_const(prop, &st.non_const_members) {
                    let mut message = EvalError::new(message);
                    message.locate(prop.at.location());
                    if cx.binds_declared(&prop.name) {
                        st.child_scope.declare_poisoned(prop.name.clone(), message);
                    } else {
                        st.child_scope.poison(prop.name.clone(), message);
                    }
                    st.failed_locals.swap_remove(retry_index);
                    continue;
                }
                let mut active_scope = scope_for_object_entry(
                    entry_index,
                    &st.child_scope,
                    cx.entry_scopes,
                    &cx.entry_owners,
                    cx.own_body_scope(),
                );
                for name in cx
                    .pending_members
                    .iter()
                    .filter(|name| !st.bound_members.contains(*name))
                {
                    active_scope.poison(name.clone(), format!("undefined variable: {name}").into());
                }
                let result = self
                    .eval_expr(expr, &active_scope, cx.depth)
                    .located(prop.at.location());
                drop(active_scope);
                match result {
                    Ok(value) => {
                        if cx.binds_declared(&prop.name) {
                            st.child_scope.declare(&prop.name, value);
                        } else {
                            st.child_scope.set(&prop.name, value);
                        }
                        if matches!(expr, Expr::Ident(name) if name == "this" || st.this_aliases.iter().any(|alias| **alias == **name))
                        {
                            st.this_aliases.push(prop.name.clone());
                            st.child_scope.mark_this_alias(&prop.name);
                        }
                        st.failed_locals.swap_remove(retry_index);
                        recovered = true;
                    }
                    Err(Error::Eval(message)) => {
                        if cx.binds_declared(&prop.name) {
                            st.child_scope.declare_poisoned(prop.name.clone(), message);
                        } else {
                            st.child_scope.poison(prop.name.clone(), message);
                        }
                        retry_index += 1;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }

    /// Bind a property's value in the body: in its scope, its members and,
    /// unless hidden, its output. A `recovered` property, one evaluated again
    /// after its local bound, returns to its declaration position.
    fn bind_object_property_value(
        &mut self,
        cx: &BodyContext,
        st: &mut BodyState,
        prop: &Property,
        value: Value,
        entry_index: usize,
        recovered: bool,
    ) -> Result<()> {
        st.generated.remove(prop.name.as_ref());
        // An assignment replaces a member an earlier generator failed to give.
        if !st.deferred_members.is_empty() {
            st.deferred_members.shift_remove(&*prop.name);
        }
        if cx.binds_declared(&prop.name) {
            st.child_scope.declare(&prop.name, value.clone());
        } else {
            st.child_scope.set(&prop.name, value.clone());
        }
        cx.entry_owners.release_this(&st.this_aliases);
        if recovered {
            let index = st
                .all_props
                .iter()
                .position(|(key, _)| {
                    st.member_entry_indices
                        .get(key)
                        .is_some_and(|existing| *existing > entry_index)
                })
                .unwrap_or_else(|| st.all_props.len());
            props_shift_insert(
                &mut st.child_scope,
                &st.this_aliases,
                &mut st.all_props,
                index,
                prop.name.clone(),
                value.clone(),
            );
        } else {
            props_insert(
                &mut st.child_scope,
                &st.this_aliases,
                &mut st.all_props,
                prop.name.clone(),
                value.clone(),
            );
        }
        if !has_modifier(&prop.modifiers, Modifier::Hidden) {
            st.entry_names.remove(&*prop.name);
            if recovered {
                let index = st
                    .map
                    .iter()
                    .position(|(key, _)| {
                        st.member_entry_indices
                            .get(key)
                            .is_some_and(|existing| *existing > entry_index)
                    })
                    .unwrap_or_else(|| st.map.len());
                shift_insert_at(&mut st.map, index, prop.name.as_ref().into(), value);
            } else {
                st.map.insert(prop.name.as_ref().into(), value);
            }
        }
        st.member_entry_indices
            .insert(prop.name.as_ref().into(), entry_index);
        if !has_modifier(&prop.modifiers, Modifier::Const) {
            st.non_const_members.insert(prop.name.clone());
        }
        st.bound_members.insert(prop.name.clone());
        self.guard_const_local_lambdas(
            &mut st.child_scope,
            &cx.deferred_lambdas,
            &st.non_const_members,
        );
        refresh_this_aliases(
            &mut st.child_scope,
            &st.this_aliases,
            &st.all_props,
            st.this_source.as_ref(),
        );
        self.retry_failed_locals(cx, st)?;
        Ok(())
    }

    /// Evaluate one output entry of a body: a property, a dynamic member, a
    /// spread, a generator or an element.
    fn eval_output_entry<'a>(
        &mut self,
        cx: &BodyContext<'a, '_>,
        st: &mut BodyState<'a>,
        entry_index: usize,
        entry: &'a Entry,
    ) -> Result<()> {
        self.eval_body_entry(cx, st, entry_index, entry)
            .located(entry.location())
    }

    #[inline]
    fn eval_body_entry<'a>(
        &mut self,
        cx: &BodyContext<'a, '_>,
        st: &mut BodyState<'a>,
        entry_index: usize,
        entry: &'a Entry,
    ) -> Result<()> {
        match entry {
            Entry::Property(prop) => {
                self.eval_property_entry(cx, st, entry_index, prop)?;
            }
            Entry::DynProperty(key_expr, val_expr) => {
                self.eval_dynamic_entry(cx, st, entry_index, key_expr, val_expr)?;
            }
            Entry::Spread(expr) => {
                let active_scope = scope_for_object_entry(
                    entry_index,
                    &st.child_scope,
                    cx.entry_scopes,
                    &cx.entry_owners,
                    cx.own_body_scope(),
                );
                let val = self.eval_expr(expr, &active_scope.header_for(expr), cx.depth)?;
                check_iterable(&val)?;
                // A spread copies every member, so it reads them all. The
                // elements an amendment inherits are not read.
                let inherited_elements =
                    matches!(expr, Expr::Ident(name) if name == super::amend::ELEMENTS);
                if !inherited_elements {
                    if let Value::Object(_, source) = &val
                        && let Some((_, member)) =
                            super::members::rendered_poisoned_members(source.as_deref()).next()
                    {
                        return Err(Error::eval(member.message.clone()));
                    }
                    self.raise_failed_spread(&val)?;
                }
                match val {
                    Value::Object(m, source) => {
                        if let Some(inherited) = cx.inherited_source
                            && let Some(message) =
                                immutable_copied_member_error(m.keys(), inherited)
                        {
                            return Err(Error::eval(message));
                        }
                        drop(active_scope);
                        check_spread_duplicates(cx, entry_index, &m)?;
                        // An instance of a closed class has no members its class
                        // does not declare, which a spread cannot add either.
                        if let Some(inherited) = cx.inherited_source
                            && !inherited.is_open
                            && matches!(inherited.kind, ObjectKind::Object | ObjectKind::Class)
                            && let Some(class) = &inherited.type_name
                            && let Some(key) = m.keys().find(|key| {
                                !inherited.entries.iter().any(|entry| {
                                    matches!(entry, Entry::Property(p)
                                        if *p.name == ***key
                                            && !p.is_method
                                            && !has_modifier(&p.modifiers, Modifier::Local))
                                })
                            })
                        {
                            return Err(Error::eval(format!(
                                "Cannot find property `{key}` in object of type `{class}`."
                            )));
                        }
                        cx.entry_owners.release_this(&st.this_aliases);
                        props_extend_mapping(
                            &mut st.child_scope,
                            &st.this_aliases,
                            &mut st.all_props,
                            m.iter().map(|(k, v)| (k.clone(), v.clone())),
                            cx.mapping_entries,
                        );
                        replace_failed_members(cx, st, &m);
                        note_copied_names(cx, st, &m, source.as_deref());
                        extend_object_entries(&mut st.map, &m, cx.mapping_entries);
                        st.member_entry_indices
                            .extend(m.keys().cloned().map(|key| (key, entry_index)));
                        if let Some(source) = source {
                            st.elements.extend(source.elements.iter().cloned());
                        }
                        refresh_this_aliases(
                            &mut st.child_scope,
                            &st.this_aliases,
                            &st.all_props,
                            st.this_source.as_ref(),
                        );
                    }
                    Value::List(items) => st.elements.extend(items.iter().cloned()),
                    _ => unreachable!("check_iterable accepted an unsupported value"),
                }
            }
            Entry::ForGenerator(fgen) => {
                let active_scope = scope_for_object_entry(
                    entry_index,
                    &st.child_scope,
                    cx.entry_scopes,
                    &cx.entry_owners,
                    cx.own_body_scope(),
                );
                let collection = self.eval_expr(
                    &fgen.collection,
                    &active_scope.header_for(&fgen.collection),
                    cx.depth,
                )?;
                let items = collection_to_items(collection).located(fgen.at.location())?;
                let resume = std::mem::take(&mut st.resume_from);
                for (iteration, (k, v)) in items.into_iter().enumerate().skip(resume) {
                    // Where the loop stands if this iteration fails.
                    st.failed_iteration = iteration;
                    let mut iter_scope = shadowed(active_scope.child(), &st.shadow);
                    iter_scope.set(&fgen.val_var, v.clone());
                    if let Some(key_var) = &fgen.key_var {
                        iter_scope.set(key_var, k.clone());
                    }
                    let variables = std::iter::once((fgen.val_var.as_str(), v))
                        .chain(fgen.key_var.as_deref().map(|name| (name, k)));
                    active_scope.open_generator(&mut iter_scope, variables);
                    let body_val = self.eval_entries_with_lexical_scopes(
                        &fgen.body,
                        &iter_scope,
                        cx.depth,
                        None,
                        None,
                        None,
                        cx.mapping_entries,
                        Some(&ReceiverMembers {
                            own: &st.all_props,
                            failed: &st.deferred_members,
                            outer: cx.receiver_members,
                        }),
                    )?;
                    match body_val {
                        Value::Object(m, source) => {
                            self.merge_generated_members(
                                cx,
                                st,
                                entry_index,
                                &fgen.body,
                                &m,
                                source,
                            )?;
                        }
                        // A body of only elements.
                        Value::List(items) => st.elements.extend(items.iter().cloned()),
                        _ => {}
                    }
                }
            }
            Entry::WhenGenerator(wgen) => {
                let condition_scope = scope_for_object_entry(
                    entry_index,
                    &st.child_scope,
                    cx.entry_scopes,
                    &cx.entry_owners,
                    cx.own_body_scope(),
                );
                let cond = self.eval_expr(
                    &wgen.condition,
                    &condition_scope.header_for(&wgen.condition),
                    cx.depth,
                )?;
                // From here a failure is in the body, which may read a later
                // member.
                st.failed_iteration = 0;
                let active_scope = shadowed(condition_scope.generator_scope(), &st.shadow);
                let holds = expect_bool(&cond)?;
                self.record_condition(wgen.at.location(), holds);
                if holds {
                    let body_val = self.eval_entries_with_lexical_scopes(
                        &wgen.body,
                        &active_scope,
                        cx.depth,
                        None,
                        None,
                        None,
                        cx.mapping_entries,
                        Some(&ReceiverMembers {
                            own: &st.all_props,
                            failed: &st.deferred_members,
                            outer: cx.receiver_members,
                        }),
                    )?;
                    match body_val {
                        Value::Object(m, source) => {
                            self.merge_generated_members(
                                cx,
                                st,
                                entry_index,
                                &wgen.body,
                                &m,
                                source,
                            )?;
                        }
                        Value::List(items) => st.elements.extend(items.iter().cloned()),
                        _ => {}
                    }
                } else if let Some(else_body) = &wgen.else_body {
                    let else_val = self.eval_entries_with_lexical_scopes(
                        else_body,
                        &active_scope,
                        cx.depth,
                        None,
                        None,
                        None,
                        cx.mapping_entries,
                        Some(&ReceiverMembers {
                            own: &st.all_props,
                            failed: &st.deferred_members,
                            outer: cx.receiver_members,
                        }),
                    )?;
                    match else_val {
                        Value::Object(m, source) => {
                            self.merge_generated_members(
                                cx,
                                st,
                                entry_index,
                                else_body,
                                &m,
                                source,
                            )?;
                        }
                        Value::List(items) => st.elements.extend(items.iter().cloned()),
                        _ => {}
                    }
                }
            }
            Entry::Elem(_) if cx.mapping_entries => {
                return Err(Error::Eval(
                    "Object of type `Mapping` cannot have an element.".into(),
                ));
            }
            Entry::Elem(expr) => {
                let active_scope = shadowed(
                    scope_for_object_entry(
                        entry_index,
                        &st.child_scope,
                        cx.entry_scopes,
                        &cx.entry_owners,
                        cx.own_body_scope(),
                    ),
                    &st.shadow,
                );
                // Like an entry, an element is evaluated only when read.
                let value = self.eval_expr(expr, &active_scope, cx.depth + 1);
                st.elements.push(self.defer_output_error(cx, st, value)?);
            }
            Entry::ClassDef(..) | Entry::TypeAlias(..) => {} // handled in scope setup
            Entry::Predicate(..) => return Err(member_predicates_unsupported()),
        }
        Ok(())
    }

    /// Evaluate a property entry of the body and bind its value.
    fn eval_property_entry(
        &mut self,
        cx: &BodyContext,
        st: &mut BodyState,
        entry_index: usize,
        prop: &Property,
    ) -> Result<()> {
        let mods = &prop.modifiers;
        if has_modifier(mods, Modifier::Local) {
            return Ok(());
        }
        // Skip the `default` property — it's a template, not an output entry
        if &*prop.name == "default" && cx.default_template.is_some() {
            return Ok(());
        }
        if has_modifier(mods, Modifier::Abstract) && prop.value.is_none() && prop.body.is_none() {
            return Ok(()); // abstract without value — skip (must be overridden)
        }
        // The first entry of a re-evaluated inherited member starts
        // its amendment chain. Amending the parent's final value
        // would apply the inherited bodies twice (`l { 1 }`
        // amended again with `1`), so it starts from no value.
        if st.inherited_seeded.remove(prop.name.as_ref())
            && prop.value.is_none()
            && prop.body.is_some()
        {
            st.child_scope.set(&prop.name, Value::Null);
        }
        refresh_this_aliases(
            &mut st.child_scope,
            &st.this_aliases,
            &st.all_props,
            st.this_source.as_ref(),
        );
        let mut active_scope = scope_for_object_entry(
            entry_index,
            &st.child_scope,
            cx.entry_scopes,
            &cx.entry_owners,
            cx.own_body_scope(),
        );
        // An amendment of a member whose own value is deferred waits for it.
        if prop.value.is_none()
            && prop.body.is_some()
            && !st.failed_properties.is_empty()
            && let Some(message) = st.failed_properties.iter().find_map(|(index, message)| {
                matches!(&cx.entries[*index], Entry::Property(failed) if failed.name == prop.name)
                    .then(|| message.clone())
            })
        {
            st.failed_properties.push((entry_index, message));
            return Ok(());
        }
        // Amending a member that failed raises its failure when it is read,
        // whether the member is this body's or its receiver's.
        if prop.value.is_none() && prop.body.is_some() {
            if st.deferred_members.contains_key(&*prop.name) {
                return Ok(());
            }
            if !st.all_props.contains_key(&*prop.name)
                && let Some(message) = cx
                    .receiver_members
                    .and_then(|members| members.failure(&prop.name))
            {
                let message = message.clone();
                self.defer_class_member(cx, st, prop, message);
                return Ok(());
            }
        }
        // eval_property amends the value bound for the name in the
        // receiver's own scope. A generator body can amend both a
        // member previously generated in this body and one held by
        // its enclosing receiver.
        if prop.value.is_none()
            && prop.body.is_some()
            && let Some(existing) = st.all_props.get(prop.name.as_ref()).or_else(|| {
                cx.receiver_members
                    .and_then(|members| members.get(prop.name.as_ref()))
            })
        {
            active_scope.set(&prop.name, existing.clone());
        }
        // A member declared later in this body shadows an enclosing or
        // inherited binding of the name, so a read of it waits for the member
        // rather than seeing the stale value.
        // A lambda or method only captures its scope, and a poisoned binding
        // would be captured with it.
        if !cx.stale_members.is_empty() {
            poison_stale_members(cx, st, prop, &mut active_scope);
        }
        if matches!(
            prop.value,
            Some(Expr::New(Some(_), ..) | Expr::If(..) | Expr::Let(..))
        ) && !cx.pending_members.is_empty()
        {
            poison_pending_reads(cx, st, prop, &mut active_scope);
        }
        let retryable = (prop.value.is_some() || prop.body.is_some())
            && (!st.failed_locals.is_empty()
                || cx
                    .pending_members
                    .iter()
                    .any(|name| *name != prop.name && !st.bound_members.contains(name)));
        let deferred_before = self.unresolved_deferred;
        let evaluated = self.eval_property(prop, &active_scope, cx.depth);
        // A member that failed on a bare name may resolve on a retry, so the
        // property is retried before the failed member is accepted.
        let evaluated = match evaluated {
            Ok(_) if retryable && self.unresolved_deferred != deferred_before => {
                Err(Error::eval(self.last_unresolved.clone()))
            }
            other => other,
        };
        let value = match evaluated {
            Ok(value) => value,
            // The whole entry waits for the key a later one writes.
            Err(Error::Eval(message))
                if st.awaits_member || (st.awaits_key && missing_key(&message).is_some()) =>
            {
                return Err(Error::Eval(message));
            }
            // What can never be found waits with them, to be kept as the
            // member's failure.
            Err(Error::Eval(message))
                if retryable
                    || self.never_binds(cx, &message)
                    || self.awaits_generator(&message, self.open_bodies.len()) =>
            {
                // This body declaration shadows an enclosing or
                // inherited property even while its local
                // dependency is unresolved. Keep later members
                // from binding that stale value before retry.
                drop(active_scope);
                if cx.binds_declared(&prop.name) {
                    st.child_scope
                        .declare_poisoned(prop.name.clone(), message.clone());
                } else {
                    st.child_scope.poison(prop.name.clone(), message.clone());
                }
                if !has_modifier(&prop.modifiers, Modifier::Local)
                    && (super::failed::is_deferrable_member_failure(&message)
                        || self.never_binds(cx, &message))
                {
                    st.child_scope.record_this_failure(&prop.name, &message);
                    forget_receiver_value(cx, st, &prop.name);
                }
                st.failed_properties.push((entry_index, message));
                return Ok(());
            }
            // Pkl evaluates a member only when it is read, so an object that
            // fails to evaluate one keeps the error: an amendment may change
            // what the member reads, or replace it.
            Err(Error::Eval(message)) if super::failed::is_deferrable_member_failure(&message) => {
                drop(active_scope);
                self.defer_class_member(cx, st, prop, message);
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        // Release the entry scope first: it may share the object
        // scope's bindings, which binding the value would then copy.
        drop(active_scope);
        if let Some(v) = value {
            self.bind_object_property_value(cx, st, prop, v, entry_index, false)?;
        }

        Ok(())
    }

    /// The value of an element or entry, keeping its failure until it is read.
    /// A name or property not found, or a failure while a `local` still waits,
    /// propagates so that the body can retry.
    fn defer_output_error(
        &mut self,
        cx: &BodyContext,
        st: &BodyState,
        result: Result<Value>,
    ) -> Result<Value> {
        match result {
            Err(Error::Eval(message))
                if (!st.failed_locals.is_empty() && !st.retries_done)
                    || (st.awaits_key && missing_key(&message).is_some())
                    // An enclosing body may be yet to amend what was read.
                    || self.awaits_generator(&message, self.open_bodies.len().saturating_sub(1))
                    || !(super::failed::is_deferrable_member_failure(&message)
                        // What can never be found is the failure of this value
                        // alone.
                        || (missing_key(&message).is_some_and(|key| {
                            self.open_bodies.iter().all(|body| never_writes(body, key))
                        }))
                        // A member this body declares may only be waiting, as
                        // may one it adds to a member it amends.
                        || (self.never_binds(cx, &message)
                            && !missing_name(&message).is_some_and(|name| {
                                declares(cx.entries, name)
                                    || (!(st.retries_done || st.amendments_done)
                                        && amendment_declares(cx.entries, name))
                            }))) =>
            {
                Err(Error::Eval(message))
            }
            other => self.defer_member_error(other),
        }
    }

    /// Whether what `message` says was not found can never be bound: it names
    /// a property or method that no body around the one being evaluated
    /// declares. Such a body may bind it later and evaluate this one again.
    fn never_binds(&self, cx: &BodyContext, message: &str) -> bool {
        let Some(name) = missing_name(message) else {
            return false;
        };
        // A class may be supplied what it reads by an instance or a subclass.
        let outer = self.open_bodies.len().saturating_sub(1);
        !self.is_class_body(cx)
            && !self.open_bodies[..outer]
                .iter()
                .any(|body| declares(body, name))
    }
    /// The value of a listing body's element, keeping its failure unless an
    /// enclosing body may be yet to amend what it did not find.
    pub(super) fn defer_listing_element(&mut self, result: Result<Value>) -> Result<Value> {
        match result {
            Err(Error::Eval(message))
                if self.awaits_generator(&message, self.open_bodies.len()) =>
            {
                Err(Error::Eval(message))
            }
            other => self.defer_member_error(other),
        }
    }

    /// Whether a generator of one of the first `bodies` open bodies, not yet
    /// run, amends a member with what `message` says was not found.
    fn awaits_generator(&self, message: &str, bodies: usize) -> bool {
        let name = missing_name(message);
        let key = missing_key(message);
        if name.is_none() && key.is_none() {
            return false;
        }
        self.open_bodies
            .iter()
            .take(bodies)
            .enumerate()
            .filter(|(index, _)| !self.settled_bodies.contains(index))
            .any(|(_, body)| {
                body.iter().any(|entry| {
                    matches!(entry, Entry::WhenGenerator(_))
                        && (name.is_some_and(|name| {
                            amendment_declares(std::slice::from_ref(entry), name)
                        }) || key
                            .is_some_and(|key| amendment_writes(std::slice::from_ref(entry), key)))
                })
            })
    }

    /// Evaluate a dynamic member, `[key] = value` or `[key] { ... }`, which
    /// amends an existing entry of that key.
    fn eval_dynamic_entry(
        &mut self,
        cx: &BodyContext,
        st: &mut BodyState,
        entry_index: usize,
        key_expr: &Expr,
        val_expr: &Expr,
    ) -> Result<()> {
        let active_scope = scope_for_object_entry(
            entry_index,
            &st.child_scope,
            cx.entry_scopes,
            &cx.entry_owners,
            cx.own_body_scope(),
        );
        let key_scope = &active_scope.header_for(key_expr);
        let class_key = self.class_key_of(key_expr, key_scope);
        let key = class_key
            .is_none()
            .then(|| self.eval_expr(key_expr, key_scope, cx.depth))
            .transpose()?;
        let key_str = match class_key {
            Some(key) => key,
            None => value_to_key(key.as_ref().expect("non-class mapping keys are evaluated"))?,
        };
        let storage_key = if cx.mapping_entries {
            equivalent_mapping_key(&st.map, &key_str).unwrap_or_else(|| key_str.clone())
        } else {
            key_str.clone()
        };
        if cx.mapping_entries
            && let Some(key) = key.as_ref()
        {
            self.remember_mapping_key(storage_key.clone(), key);
        }
        // A body may define each key once. An object body still
        // amends an inherited value, but it is a definition in
        // this body and must participate in duplicate detection.
        if cx.track_dynamic_members {
            let defined_by_layer = st.defined_by_layer.get_or_insert_default();
            let layer = entry_layer(cx.entry_scopes, entry_index);
            let duplicate = cx.mapping_entries
                && defined_by_layer.iter().any(|(defined_layer, defined_key)| {
                    *defined_layer == layer
                        && crate::value::mapping_storage_keys_equal(defined_key, &key_str)
                });
            if duplicate || !defined_by_layer.insert((layer, key_str.clone())) {
                let key = match key.as_ref() {
                    None => key_str.to_string(),
                    Some(Value::String(s)) => format!("{s:?}"),
                    Some(key) => value_to_display(key),
                };
                return Err(Error::eval(format!(
                    "Duplicate definition of member `{key}`."
                )));
            }
        }
        // `["key"] { ... }` amends an entry inherited from the parent
        // (for example when amending an untyped `Mapping`) rather than
        // replacing it. A generator body finds it in its receiver.
        let inherited = matches!(val_expr, Expr::ObjectBody(_))
            .then(|| {
                st.map.get(&storage_key).or_else(|| {
                    cx.receiver_members.and_then(|members| {
                        if cx.mapping_entries {
                            equivalent_mapping_key(members.own, &key_str)
                                .and_then(|key| members.own.get(&key))
                                .or_else(|| {
                                    members.outer.and_then(|outer| {
                                        equivalent_mapping_key(outer.own, &key_str)
                                            .and_then(|key| outer.own.get(&key))
                                    })
                                })
                        } else {
                            members.get(&key_str)
                        }
                    })
                })
            })
            .flatten()
            .cloned();
        if let Expr::ObjectBody(body) = val_expr
            && let Some(existing @ (Value::Object(..) | Value::List(_))) = &inherited
        {
            let existing = existing.clone();
            // A listing amendment only takes elements, so a property
            // would otherwise be dropped silently. Reject it as Pkl does.
            if matches!(existing, Value::List(_))
                && let Some(name) = find_listing_body_property(body)
            {
                return Err(Error::eval(format!(
                    "cannot amend listing entry '{key_str}' with property '{name}': \
                         object of type Listing cannot have a property (other than default)"
                )));
            }
            let val = self.eval_value_amendment(existing, body, &active_scope, cx.depth)?;
            drop(active_scope);
            cx.entry_owners.release_this(&st.this_aliases);
            props_insert_mapping(
                &mut st.child_scope,
                &st.this_aliases,
                &mut st.all_props,
                storage_key.clone(),
                val.clone(),
                cx.mapping_entries,
            );
            st.member_entry_indices
                .insert(storage_key.clone(), entry_index);
            note_entry_name(cx, st, &storage_key);
            st.map.insert(storage_key, val);
            refresh_this_aliases(
                &mut st.child_scope,
                &st.this_aliases,
                &st.all_props,
                st.this_source.as_ref(),
            );
            self.retry_failed_locals(cx, st)?;
            return Ok(());
        }
        // Amending an inherited entry that failed raises its error.
        let val = if let Some(Value::Failed(message)) = &inherited {
            Err(Error::eval(message.clone()))
        } else if let Some(Value::Object(template_map, Some(src))) = &cx.default_template
            && let Expr::ObjectBody(body) = val_expr
        {
            // Default template has ObjectSource — use eval_amended_object
            // so nested property amendments work properly.
            let amended =
                self.eval_amended_object(template_map, src, body, &active_scope, cx.depth);
            let mut result = self.defer_output_error(cx, st, amended)?;
            // Propagate the template's type_name so converters can match.
            if let Some(ref tn) = src.type_name
                && let Value::Object(_, ref mut result_src) = result
            {
                let new_src = match result_src.take() {
                    Some(s) => {
                        let mut ns = Arc::unwrap_or_clone(s);
                        ns.type_name = Some(tn.clone());
                        ns
                    }
                    None => ObjectSource {
                        entries: vec![].into(),
                        captured: SourceScope::default(),
                        body_members: HashSet::default(),
                        is_open: true,
                        is_abstract: false,
                        type_name: Some(tn.clone()),
                        type_identity: src.type_identity.clone(),
                        parent_type_names: src.parent_type_names.clone(),
                        parent_type_identities: src.parent_type_identities.clone(),
                        entry_scopes: Vec::new(),
                        evaluated_properties: Vec::new(),
                        entry_names: None,
                        elements: Vec::new(),
                        mapping_value_types: Vec::new(),
                        deprecated: merge_deprecated(&src.deprecated, body),
                        poisoned_members: None,
                        module_annotations: src.module_annotations.clone(),
                        declared_as: None,
                        kind: ObjectKind::Object,
                        is_parsed_json: false,
                        is_module: false,
                        hidden_members: None,
                        prototype: None,
                    },
                };
                *result_src = Some(std::sync::Arc::new(new_src));
            }
            Ok(result)
        } else {
            self.eval_expr(val_expr, &active_scope, cx.depth)
                .map(|val| match cx.default_template {
                    Some(ref tpl) => merge_values(tpl.clone(), val),
                    None => val,
                })
        };
        // An entry is evaluated only when read.
        let val = self.defer_output_error(cx, st, val)?;
        drop(active_scope);
        cx.entry_owners.release_this(&st.this_aliases);
        props_insert_mapping(
            &mut st.child_scope,
            &st.this_aliases,
            &mut st.all_props,
            storage_key.clone(),
            val.clone(),
            cx.mapping_entries,
        );
        st.member_entry_indices
            .insert(storage_key.clone(), entry_index);
        note_entry_name(cx, st, &storage_key);
        st.map.insert(storage_key, val);
        refresh_this_aliases(
            &mut st.child_scope,
            &st.this_aliases,
            &st.all_props,
            st.this_source.as_ref(),
        );
        self.retry_failed_locals(cx, st)?;

        Ok(())
    }
    /// Merge the members a generator body produced into this body: its
    /// members and output, its elements, and the members const locals may not
    /// read. Locals waiting on a member are then retried.
    fn merge_generated_members(
        &mut self,
        cx: &BodyContext,
        st: &mut BodyState,
        entry_index: usize,
        body: &Body,
        m: &ObjectMap,
        source: Option<Arc<ObjectSource>>,
    ) -> Result<()> {
        // A member that failed is defined by the generator all the same.
        let defined = with_failed_names(m, source.as_deref());
        if let Some(inherited) = cx.inherited_source {
            if let Some(message) = immutable_copied_member_error(defined.keys(), inherited) {
                return Err(Error::eval(message));
            }
            // A generator's properties are the amended instance's own, so a
            // closed class refuses one it does not declare.
            if !defined.is_empty() {
                check_generated_class_members(inherited, &defined)?;
            }
        }
        if cx.track_dynamic_members {
            check_generated_duplicates(cx, entry_index, &defined)?;
            record_generated_members(
                st.defined_by_layer.get_or_insert_default(),
                entry_layer(cx.entry_scopes, entry_index),
                &defined,
                body,
                cx.mapping_entries,
            )?;
        }
        cx.entry_owners.release_this(&st.this_aliases);
        props_extend_mapping(
            &mut st.child_scope,
            &st.this_aliases,
            &mut st.all_props,
            m.iter().map(|(k, v)| (k.clone(), v.clone())),
            cx.mapping_entries,
        );
        replace_failed_members(cx, st, m);
        for name in m.keys() {
            if body_member_is_non_const(body, name) {
                st.non_const_members.insert(nm(name));
            }
        }
        st.bound_members.extend(m.keys().cloned());
        // A member a generator emitted is read by its bare name from the
        // entries after it, as any other member of the body is.
        if !cx.mapping_entries {
            for (key, value) in m.iter() {
                st.child_scope.set(key, value.clone());
            }
            if let Some(source) = &source {
                let mut locals = Vec::new();
                collect_generated_locals(body, &mut locals);
                for name in locals {
                    if let Some(value) = source.scope().get(&name) {
                        st.child_scope.set(&name, value.clone());
                    }
                }
            }
        }
        self.guard_const_local_lambdas(
            &mut st.child_scope,
            &cx.deferred_lambdas,
            &st.non_const_members,
        );
        st.generated.extend(m.keys().cloned());
        note_copied_names(cx, st, m, source.as_deref());
        extend_object_entries(&mut st.map, m, cx.mapping_entries);
        if let Some(source) = &source {
            self.adopt_failed_members(cx, st, source);
        }
        // A generator that assigns a member the base declares `hidden` keeps
        // it out of the output, as assigning it directly does.
        if !cx.mapping_entries
            && let Some(inherited) = cx.inherited_source
        {
            drop_hidden_generated_members(&mut st.map, m, &inherited.entries);
        }
        st.member_entry_indices
            .extend(m.keys().cloned().map(|key| (key, entry_index)));
        if let Some(source) = source {
            st.elements.extend(source.elements.iter().cloned());
        }
        refresh_this_aliases(
            &mut st.child_scope,
            &st.this_aliases,
            &st.all_props,
            st.this_source.as_ref(),
        );
        self.retry_failed_locals(cx, st)?;

        Ok(())
    }

    /// Evaluate again the value properties deferred because they read a
    /// still-pending local. Once no deferred property recovers, the first
    /// current error is the one Pkl surfaces.
    /// Evaluate each deferred property again. Returns whether any bound.
    fn retry_properties_once(&mut self, cx: &BodyContext, st: &mut BodyState) -> Result<bool> {
        let mut retrying = std::mem::take(&mut st.failed_properties);
        let mut recovered_property = false;
        for (entry_index, _) in retrying.drain(..) {
            let Entry::Property(prop) = &cx.entries[entry_index] else {
                unreachable!("only properties are deferred");
            };
            let active_scope = scope_for_object_entry(
                entry_index,
                &st.child_scope,
                cx.entry_scopes,
                &cx.entry_owners,
                cx.own_body_scope(),
            );
            let deferred_before = self.unresolved_deferred;
            let evaluated = self.eval_property(prop, &active_scope, cx.depth);
            let evaluated = match evaluated {
                Ok(_)
                    if !self.defer_unresolved_names
                        && self.unresolved_deferred != deferred_before =>
                {
                    Err(Error::eval(self.last_unresolved.clone()))
                }
                other => other,
            };
            match evaluated {
                Ok(value) => {
                    drop(active_scope);
                    if let Some(value) = value {
                        self.bind_object_property_value(cx, st, prop, value, entry_index, true)?;
                    }
                    recovered_property = true;
                }
                Err(Error::Eval(message)) => {
                    drop(active_scope);
                    st.failed_properties.push((entry_index, message));
                }
                Err(error) => return Err(error),
            }
        }
        Ok(recovered_property)
    }

    fn retry_failed_properties(&mut self, cx: &BodyContext, st: &mut BodyState) -> Result<()> {
        while !st.failed_properties.is_empty() {
            let recovered_property = self.retry_properties_once(cx, st)?;
            if !recovered_property {
                // A bare name that still does not resolve is a failed member
                // once the retries have run out.
                if !self.defer_unresolved_names {
                    self.defer_unresolved_names = true;
                    let result = self.retry_failed_properties(cx, st);
                    self.defer_unresolved_names = false;
                    return result;
                }
                // A read of a sibling declared without a value (`m: Int`)
                // cannot resolve until an instance supplies it; the member
                // stays in the source and is evaluated then.
                // The error of reading the sibling declared without a value
                // that a failure reads.
                let valueless = |message: &str| {
                    message
                        .strip_prefix("Cannot find property `")
                        .and_then(|rest| rest.strip_suffix("`."))
                        .and_then(|name| {
                            cx.entries.iter().find_map(|entry| match entry {
                                Entry::Property(p)
                                    if &*p.name == name
                                        && p.value.is_none()
                                        && p.body.is_none()
                                        && !has_modifier(&p.modifiers, Modifier::Local) =>
                                {
                                    Some(undefined_property(p))
                                }
                                _ => None,
                            })
                        })
                };
                // Only a class's defaults and its instances wait for a member
                // to be supplied; an ordinary object has nothing to supply it.
                if self.is_class_body(cx) {
                    let template = self.is_class_template(cx);
                    for (entry_index, message) in std::mem::take(&mut st.failed_properties) {
                        let Some(undefined) = valueless(&message) else {
                            st.failed_properties.push((entry_index, message));
                            continue;
                        };
                        // An instance's member that read it keeps the error.
                        if !template && let Entry::Property(prop) = &cx.entries[entry_index] {
                            self.defer_class_member(cx, st, prop, undefined);
                        }
                    }
                }
                for (entry_index, message) in std::mem::take(&mut st.failed_properties) {
                    // With the retries exhausted, what no body can bind never
                    // will be, and the member keeps that failure too.
                    if let Entry::Property(prop) = &cx.entries[entry_index]
                        && (super::failed::is_deferrable_member_failure(&message)
                            || self.never_binds(cx, &message))
                    {
                        self.defer_class_member(cx, st, prop, message);
                    } else {
                        st.failed_properties.push((entry_index, message));
                    }
                }
                if st.failed_properties.is_empty() {
                    break;
                }
                return Err(Error::eval(st.failed_properties[0].1.clone()));
            }
        }
        Ok(())
    }

    /// Whether `cx` is the body of a class declaration.
    fn is_class_template(&self, cx: &BodyContext) -> bool {
        self.class_template_bodies
            .contains(&(Arc::as_ptr(cx.entries) as usize))
    }

    /// Whether `cx` is the body of a class or of an instance of one.
    fn is_class_body(&self, cx: &BodyContext) -> bool {
        self.is_class_template(cx)
            || cx
                .inherited_source
                .is_some_and(|source| source.type_name.is_some() || source.type_identity.is_some())
    }

    /// Record the error `this.name` raises for each member a class or instance
    /// body declares and nothing in it gives a value. (A bare read of one is
    /// left to the retries of the body.)
    fn record_unset_members(&self, cx: &BodyContext, st: &mut BodyState) {
        if !self.is_class_body(cx) {
            return;
        }
        let properties = || {
            cx.entries.iter().filter_map(|entry| match entry {
                Entry::Property(prop) if !has_modifier(&prop.modifiers, Modifier::Local) => {
                    Some(prop)
                }
                _ => None,
            })
        };
        let mut unset: ObjectMap = properties()
            .filter(|prop| {
                prop.value.is_none()
                    && prop.body.is_none()
                    && !has_modifier(&prop.modifiers, Modifier::Abstract)
                    && prop
                        .type_ann
                        .as_ref()
                        .is_some_and(|ty| type_lacks_default(ty, &st.child_scope))
            })
            .map(|prop| {
                let message = undefined_property(prop);
                ((*prop.name).into(), Value::Failed(message))
            })
            .collect();
        // Only a body that names `this` can read through it, and keeping the
        // failures copies them into every scope below this one.
        if unset.is_empty() || !super::entries_mention(cx.entries, "this") {
            return;
        }
        for prop in properties().filter(|prop| prop.value.is_some() || prop.body.is_some()) {
            unset.shift_remove(&*prop.name);
        }
        st.child_scope.set_this_failures(unset);
    }

    /// Take over the members that failed in a generator's body, which are the
    /// receiver's own.
    fn adopt_failed_members(&mut self, cx: &BodyContext, st: &mut BodyState, body: &ObjectSource) {
        for (name, member) in body
            .poisoned_members
            .iter()
            .flat_map(|failed| failed.iter())
        {
            let hidden = cx.inherited_source.is_some_and(|inherited| {
                inherited.entries.iter().any(|entry| {
                    matches!(entry, Entry::Property(prop)
                        if prop.name == *name
                            && has_modifier(&prop.modifiers, Modifier::Hidden)
                            && !has_modifier(&prop.modifiers, Modifier::Local))
                })
            });
            let mut member = member.clone();
            member.rendered &= !hidden;
            st.child_scope.poison(name.clone(), member.message.clone());
            st.child_scope.record_this_failure(name, &member.message);
            st.map.shift_remove(&**name);
            // Nor may `this` keep the value an earlier definition gave it.
            if st.all_props.contains_key(&**name) {
                cx.entry_owners.release_this(&st.this_aliases);
                release_this_aliases(&mut st.child_scope, &st.this_aliases);
                Arc::make_mut(&mut st.all_props).shift_remove(&**name);
            }
            st.deferred_members.insert(name.clone(), member);
        }
        refresh_this_aliases(
            &mut st.child_scope,
            &st.this_aliases,
            &st.all_props,
            st.this_source.as_ref(),
        );
    }

    /// Keep the failure of the member `prop`, to be raised when it is read, or
    /// when the object is rendered if the member is part of its output.
    fn defer_class_member(
        &mut self,
        cx: &BodyContext,
        st: &mut BodyState,
        prop: &Property,
        message: EvalError,
    ) {
        if cx.binds_declared(&prop.name) {
            st.child_scope
                .declare_poisoned(prop.name.clone(), message.clone());
        } else {
            st.child_scope.poison(prop.name.clone(), message.clone());
        }
        if has_modifier(&prop.modifiers, Modifier::Local) {
            return;
        }
        let rendered = !has_modifier(&prop.modifiers, Modifier::Hidden);
        // A class declaration is not output.
        self.rendered_member_failed |= rendered && !self.is_class_template(cx);
        // An operation that reads every member of a value looks for it.
        self.failed_seen |= rendered;
        st.child_scope.record_this_failure(&prop.name, &message);
        forget_receiver_value(cx, st, &prop.name);
        st.map.shift_remove(&*prop.name);
        st.deferred_members
            .insert(prop.name.clone(), PoisonedMember { message, rendered });
    }

    /// Evaluate each failed entry again, dropping those that recover. Returns
    /// whether any did.
    fn retry_entries_once<'a>(
        &mut self,
        cx: &BodyContext<'a, '_>,
        st: &mut BodyState<'a>,
        failed_entries: &mut Vec<FailedEntry>,
        deferred: &mut [(usize, usize, usize)],
    ) -> Result<bool> {
        let mut recovered_entry = false;
        for at in 0..failed_entries.len() {
            let entry_index = failed_entries[at].index;
            let entry = &cx.entries[entry_index];
            let before = st.clone();
            // Its own member is not poisoned while it is evaluated.
            if let Entry::Property(prop) = entry
                && st.awaiting.contains(&prop.name)
                && st.child_scope.poisoned.contains_key(&*prop.name)
            {
                Arc::make_mut(&mut st.child_scope.poisoned).shift_remove(&*prop.name);
            }
            st.awaits_key = !st.retries_done
                && (awaits_later_key(
                    cx.entries,
                    entry_index,
                    cx.entries.iter().rposition(entry_may_write_key),
                ) || awaits_waiting_key(cx.entries, entry_index, failed_entries));
            st.awaits_member = !st.retries_done && reads_awaiting(entry, &st.awaiting);
            let result = self.eval_output_entry(cx, st, entry_index, entry);
            st.awaits_key = false;
            st.awaits_member = false;
            match result {
                Ok(()) => {
                    recovered_entry = true;
                    failed_entries[at].done = true;
                    let elements = restore_places(cx.entries, st, &before, failed_entries, at);
                    // A generator still to run stands after what a failed
                    // entry before it added.
                    for (index, position, _) in &mut *deferred {
                        if *index > entry_index {
                            *position += elements;
                        }
                    }
                    restore_this_order(cx, st, &before);
                }
                Err(Error::Eval(message)) => {
                    *st = before;
                    failed_entries[at].message = message;
                }
                Err(error) => return Err(error),
            }
        }
        failed_entries.retain(|failed| !failed.done);
        Ok(recovered_entry)
    }

    /// Evaluate again the non-property output entries that failed while a
    /// local was pending, restoring the body's state after each that fails
    /// again. Once none recovers, the first current error is the one Pkl
    /// surfaces.
    fn retry_failed_entries<'a>(
        &mut self,
        cx: &BodyContext<'a, '_>,
        st: &mut BodyState<'a>,
        mut failed_entries: Vec<FailedEntry>,
    ) -> Result<()> {
        while !failed_entries.is_empty() {
            let recovered_entry = self.retry_entries_once(cx, st, &mut failed_entries, &mut [])?;
            if !recovered_entry {
                // What still waits for a `local` never gets it, so an element
                // or entry keeps its failure.
                if !st.retries_done {
                    st.retries_done = true;
                    continue;
                }
                return Err(Error::eval(failed_entries[0].message.clone()));
            }
        }
        Ok(())
    }

    /// Bind again each lambda property that reads a member a later entry
    /// bound, or another such lambda: it captured the object as it was when
    /// it was written. Returns whether any was.
    fn rebind_member_lambdas(&mut self, cx: &BodyContext, st: &mut BodyState) -> Result<bool> {
        let Some(last_bound) = st.member_entry_indices.values().copied().max() else {
            return Ok(false);
        };
        let mut lambdas = Vec::new();
        for (entry_index, entry) in cx.entries.iter().enumerate() {
            let Entry::Property(prop) = entry else {
                continue;
            };
            let Some(expr @ Expr::Lambda(..)) = &prop.value else {
                continue;
            };
            if has_modifier(&prop.modifiers, Modifier::Local)
                || prop.body.is_some()
                || !matches!(st.all_props.get(&*prop.name), Some(Value::Lambda(..)))
                || st.member_entry_indices.get(&*prop.name) != Some(&entry_index)
            {
                continue;
            }
            let mut refs = HashSet::default();
            collect_expr_refs(expr, &mut refs, &HashSet::default());
            let reads_later = entry_index < last_bound
                && refs.iter().any(|name| {
                    &**name == "this"
                        || st.this_aliases.contains(name)
                        || st
                            .member_entry_indices
                            .get(name)
                            .is_some_and(|bound| *bound > entry_index)
                });
            lambdas.push((entry_index, prop, refs, reads_later));
        }
        let mut stale: Vec<bool> = lambdas.iter().map(|lambda| lambda.3).collect();
        loop {
            let mut grew = false;
            for index in 0..lambdas.len() {
                if !stale[index]
                    && (0..lambdas.len()).any(|other| {
                        stale[other] && lambdas[index].2.contains(&lambdas[other].1.name)
                    })
                {
                    stale[index] = true;
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
        let stale: Vec<usize> = (0..lambdas.len()).filter(|index| stale[*index]).collect();
        // Last to first reaches a lambda before those that read it from
        // above; first to last, from below.
        for &index in stale.iter().rev().chain(&stale) {
            let (entry_index, prop) = (lambdas[index].0, lambdas[index].1);
            let active_scope = scope_for_object_entry(
                entry_index,
                &st.child_scope,
                cx.entry_scopes,
                &cx.entry_owners,
                cx.own_body_scope(),
            );
            let evaluated = self.eval_property(prop, &active_scope, cx.depth);
            drop(active_scope);
            let Some(value) = evaluated? else {
                continue;
            };
            if cx.binds_declared(&prop.name) {
                st.child_scope.declare(&prop.name, value.clone());
            } else {
                st.child_scope.set(&prop.name, value.clone());
            }
            if let Some(member) = st.map.get_mut(&*prop.name) {
                *member = value.clone();
            }
            cx.entry_owners.release_this(&st.this_aliases);
            release_this_aliases(&mut st.child_scope, &st.this_aliases);
            if let Some(member) = Arc::make_mut(&mut st.all_props).get_mut(&*prop.name) {
                *member = value.into_entry_value();
            }
            refresh_this_aliases(
                &mut st.child_scope,
                &st.this_aliases,
                &st.all_props,
                st.this_source.as_ref(),
            );
        }
        Ok(!stale.is_empty())
    }

    /// Bind the deferred local lambdas again, now that the properties are
    /// bound, so they capture overridden values (late binding).
    fn bind_deferred_lambdas(&mut self, cx: &BodyContext, st: &mut BodyState) -> Result<()> {
        refresh_this_aliases(
            &mut st.child_scope,
            &st.this_aliases,
            &st.all_props,
            st.this_source.as_ref(),
        );
        for &(ref name, prop, expr, entry_index) in &cx.deferred_lambdas {
            let active_scope = scope_for_object_entry(
                entry_index,
                &st.child_scope,
                cx.entry_scopes,
                &cx.entry_owners,
                cx.own_body_scope(),
            );
            let val = self.eval_expr(expr, &active_scope, cx.depth)?;
            drop(active_scope);
            // Lambda construction is lazy, so const-local validation must be
            // deferred until invocation too. At this point the final object
            // members are known; make a forbidden lambda body fail when it is
            // called without rejecting an otherwise unused local function.
            let val = self.const_local_lambda_guard(
                val,
                const_local_reads_non_const(prop, &st.non_const_members),
            );
            st.child_scope.set(name, val);
        }
        Ok(())
    }
}

/// `generated` with the names of the members that failed in the generator's
/// body, for the checks on what it defines.
fn with_failed_names<'a>(
    generated: &'a ObjectMap,
    source: Option<&ObjectSource>,
) -> std::borrow::Cow<'a, ObjectMap> {
    let Some(failed) = source.and_then(|source| source.poisoned_members.as_ref()) else {
        return std::borrow::Cow::Borrowed(generated);
    };
    let mut defined = generated.clone();
    for name in failed.keys() {
        defined.insert((**name).into(), Value::Null);
    }
    std::borrow::Cow::Owned(defined)
}

/// Values a spread or generator assigns replace members that failed, including
/// ones still waiting to be retried.
fn replace_failed_members(cx: &BodyContext, st: &mut BodyState, assigned: &ObjectMap) {
    if st.deferred_members.is_empty() && st.failed_properties.is_empty() {
        return;
    }
    for (name, value) in assigned {
        let deferred = st.deferred_members.shift_remove(&**name).is_some();
        let waiting = st.failed_properties.len();
        st.failed_properties.retain(|(index, _)| {
            !matches!(&cx.entries[*index], Entry::Property(prop) if *prop.name == **name)
        });
        if deferred || waiting != st.failed_properties.len() {
            st.child_scope.set(name, value.clone());
        }
    }
}

/// A local lambda of a body, bound again once the body's properties are:
/// its name, declaration, value and entry index.
type DeferredLambda<'a> = (Name, &'a Property, &'a Expr, usize);

/// What stays fixed while one object body is evaluated.
struct BodyContext<'a, 'r> {
    entries: &'a Body,
    /// The scope the body is evaluated in.
    scope: &'a Scope,
    depth: usize,
    entry_scopes: Option<&'a [Option<Arc<CapturedScope>>]>,
    inherited_source: Option<&'a ObjectSource>,
    receiver_members: Option<&'a ReceiverMembers<'r>>,
    /// Whether the body's keys follow Mapping identity: a Mapping may retain
    /// the first spelling of a native-unit key, while Pkl identity is its
    /// normalized amount.
    mapping_entries: bool,
    entry_owners: EntryOwners,
    /// The names of the body's own definition body, when it has one.
    own_body: Option<HashSet<Name>>,
    /// The body's own members, which shadow an enclosing binding even before
    /// they are evaluated.
    pending_members: HashSet<Name>,
    /// The own members that the amended object already holds. A read of such
    /// a member must wait for the member rather than take the inherited value.
    stale_members: Vec<Name>,
    deferred_lambdas: Vec<DeferredLambda<'a>>,
    default_template: Option<Value>,
    /// Whether member names must be tracked for duplicates. A single direct
    /// dynamic member cannot conflict with anything. Avoid the hash lookup on
    /// that common shape; tracking is needed only once a second dynamic member
    /// or a generator can produce another name.
    track_dynamic_members: bool,
}

impl BodyContext<'_, '_> {
    /// Entries without a captured scope belong to the object's own
    /// definition body. Bindings they see as declared are that body's
    /// members; members the object inherits from elsewhere (a parent class
    /// or an amendment) are not, so a nested object's inherited member of
    /// the same name still resolves through its own `this`.
    fn binds_declared(&self, name: &str) -> bool {
        self.own_body.as_ref().is_none_or(|own| own.contains(name))
    }

    fn own_body_scope(&self) -> Option<(&Scope, &HashSet<Name>)> {
        self.own_body.as_ref().map(|own| (self.scope, own))
    }
}

/// What evaluating an object body builds up. An entry that fails while a
/// local is still pending restores a copy of it, to be evaluated again.
#[derive(Clone)]
struct BodyState<'a> {
    child_scope: Scope,
    all_props: Arc<ObjectMap>,
    this_aliases: Vec<Name>,
    /// The class `this` is an instance of, while a `pkl:ref` module is in use.
    this_source: Option<Arc<ObjectSource>>,
    /// Untyped locals that failed, possibly because they read a member of
    /// this body not yet bound.
    failed_locals: Vec<usize>,
    /// Value properties that failed while a local was pending.
    failed_properties: Vec<(usize, EvalError)>,
    /// Members that failed to evaluate, with their errors. They stay out of
    /// the object and raise them when read or rendered.
    deferred_members: IndexMap<Name, PoisonedMember>,
    /// The members a const local may not read.
    non_const_members: HashSet<Name>,
    bound_members: HashSet<Name>,
    /// Inherited members whose entries are evaluated again. Until its first
    /// entry runs, a member holds the parent's final value.
    inherited_seeded: HashSet<&'a str>,
    map: ObjectMap,
    /// Source entry positions for members already emitted. A property that
    /// recovers after its local becomes available uses these to return to
    /// its declaration position instead of remaining appended at the end.
    member_entry_indices: HashMap<Arc<str>, usize>,
    /// The names in `map` that are keys of entries (`["name"] = 1`).
    entry_names: HashSet<Arc<str>>,
    /// A Dynamic body can contain bare elements as well as named members.
    /// Keep the former separately so XML elements can render precisely the
    /// values Pkl gives them, in source order.
    elements: Vec<Value>,
    /// The poisoned names an element, spread or generator evaluates with: its
    /// own scope's, and the members of the body not bound yet, which shadow
    /// the enclosing bindings of the same name.
    shadow: Option<Arc<FxIndexMap<Name, EvalError>>>,
    /// The iteration of the `for` generator that is evaluating, set as each
    /// begins, so one that fails can be resumed there.
    failed_iteration: usize,
    /// The iteration a `for` generator being evaluated again starts at.
    resume_from: usize,
    /// Names of members produced by generators and not since rebound by a
    /// property entry.
    generated: HashSet<Arc<str>>,
    /// The members each layer defines. The output map is keyed by its
    /// rendered member name, so duplicate bookkeeping must use that same
    /// identity. Sharing the set with generators makes direct-before-generator
    /// and generator-before-direct checks symmetric.
    defined_by_layer: Option<HashSet<(usize, Arc<str>)>>,
    /// Set once no retry can recover another entry: a failure while a `local`
    /// still waits is then final.
    retries_done: bool,
    /// The entry being evaluated reads `this` and a later one may write the
    /// key it reads, so a key it does not find is not yet its failure.
    awaits_key: bool,
    /// The entry being evaluated reads a member that waits for such a key,
    /// so no failure of it is final yet.
    awaits_member: bool,
    /// The members that wait for a key.
    awaiting: Vec<Name>,
    /// Set for the elements revisited once no entry still waits: every
    /// amendment of a member has run.
    amendments_done: bool,
}

/// Whether a body needs its dynamic member names tracked for duplicates: it
/// has a second dynamic member, or a generator that can produce one.
fn tracks_dynamic_members(entries: &[Entry]) -> bool {
    let mut direct_dynamic_members = 0;
    let mut track_dynamic_members = false;
    for entry in entries.iter() {
        match entry {
            Entry::DynProperty(..) => {
                direct_dynamic_members += 1;
                track_dynamic_members |= direct_dynamic_members > 1;
            }
            Entry::ForGenerator(..) | Entry::WhenGenerator(..) => {
                track_dynamic_members = true;
            }
            _ => {}
        }
    }
    track_dynamic_members
}

/// Set `outer` to a snapshot of the parent scope's variables as an object.
/// Also insert Null for any nullable-no-default properties declared in these
/// entries but absent from the parent scope, so that `outer.optionalProp`
/// resolves to Null rather than failing with "field not found".
pub(super) fn bind_outer(
    child_scope: &mut Scope,
    scope: &Scope,
    entries: &[Entry],
    unused_this_aliases: &[Name],
) {
    let mut outer_map = scope.flatten();
    // `this` inside the body is rebound to the new object, so the parent's
    // `this` snapshot is unreachable through `outer`. Leaving it out keeps
    // nested objects from holding a reference to the parent's property map,
    // which would otherwise force a full copy on every parent insert.
    outer_map.shift_remove("this");
    // The saved import identities of a function are no member of `outer`.
    if outer_map.contains_key(CAPTURED_IDENTITIES) {
        outer_map.shift_remove(CAPTURED_IDENTITIES);
    }
    if outer_map.contains_key(super::failed::INNER_BINDINGS) {
        outer_map.shift_remove(super::failed::INNER_BINDINGS);
    }
    for name in unused_this_aliases {
        outer_map.shift_remove(&**name);
    }
    for entry in entries.iter() {
        if let Entry::Property(prop) = entry
            && prop.value.is_none()
            && prop.body.is_none()
            && !has_modifier(&prop.modifiers, Modifier::Local)
            && !outer_map.contains_key(prop.name.as_ref())
            && matches!(prop.type_ann, Some(crate::parser::TypeExpr::Nullable(_)))
        {
            outer_map.insert(prop.name.as_ref().into(), Value::Null);
        }
    }
    let outer_obj = Value::Object(Arc::new(outer_map), None);
    child_scope.set("outer", outer_obj);
}

/// Whether a body (or a generator in it) has a member matching `is_kind`.
pub(super) fn body_has(entries: &[Entry], is_kind: &dyn Fn(&Entry) -> bool) -> bool {
    entries.iter().any(|entry| match entry {
        Entry::ForGenerator(generator) => body_has(&generator.body, is_kind),
        Entry::WhenGenerator(generator) => {
            body_has(&generator.body, is_kind)
                || generator
                    .else_body
                    .as_deref()
                    .is_some_and(|body| body_has(body, is_kind))
        }
        entry => is_kind(entry),
    })
}

/// Whether an evaluated member of `entries` is a non-const property. A name
/// is considered only after the entry that produced it actually ran, so a
/// member in an untaken generator branch does not turn a const-local lookup
/// into a const violation.
pub(super) fn body_member_is_non_const(entries: &[Entry], name: &str) -> bool {
    entries.iter().rev().any(|entry| match entry {
        Entry::Property(prop)
            if &*prop.name == name && !has_modifier(&prop.modifiers, Modifier::Local) =>
        {
            !has_modifier(&prop.modifiers, Modifier::Const)
        }
        Entry::ForGenerator(generator) => body_member_is_non_const(&generator.body, name),
        Entry::WhenGenerator(generator) => {
            body_member_is_non_const(&generator.body, name)
                || generator
                    .else_body
                    .as_deref()
                    .is_some_and(|body| body_member_is_non_const(body, name))
        }
        _ => false,
    })
}

/// Whether a body declares `name`, as a member or a `local`, in any branch.
fn missing_name(message: &str) -> Option<&str> {
    message
        .strip_prefix("Cannot find property `")
        .or_else(|| message.strip_prefix("Cannot find method `"))
        .and_then(|rest| rest.split('`').next())
}

fn entry_may_write_key(entry: &Entry) -> bool {
    matches!(
        entry,
        Entry::DynProperty(..)
            | Entry::Elem(_)
            | Entry::ForGenerator(_)
            | Entry::WhenGenerator(_)
            | Entry::Spread(_)
    )
}

/// Whether `entry` reads one of the members in `awaiting`, by name or through
/// `this`.
fn reads_awaiting(entry: &Entry, awaiting: &[Name]) -> bool {
    if awaiting.is_empty() {
        return false;
    }
    awaiting
        .iter()
        .any(|name| entries_mention(std::slice::from_ref(entry), name))
        || reads_this_member(entry, &awaiting.iter().cloned().collect())
}

/// Whether `entry` reads one of `members` as `this.member`, also from within a
/// generator, whose body has the same `this`.
fn reads_this_member(entry: &Entry, members: &HashSet<Name>) -> bool {
    let within = |body: &[Entry]| body.iter().any(|entry| reads_this_member(entry, members));
    let reads = |expr: &Expr| receiver_reads_non_const(expr, members, false).is_some();
    match entry {
        Entry::Elem(expr) | Entry::Spread(expr) => reads(expr),
        Entry::DynProperty(key, value) => reads(key) || reads(value),
        Entry::Property(prop) => prop.value.as_ref().is_some_and(reads),
        Entry::ForGenerator(generator) => reads(&generator.collection) || within(&generator.body),
        Entry::WhenGenerator(generator) => {
            reads(&generator.condition)
                || within(&generator.body)
                || generator
                    .else_body
                    .as_deref()
                    .is_some_and(|body| within(body))
        }
        _ => false,
    }
}

pub(super) fn entry_mentions_this(entry: &Entry) -> bool {
    entries_mention(std::slice::from_ref(entry), "this")
}

/// Whether the entry at `index` reads `this` before the last entry of the body
/// that may write a key.
fn awaits_later_key(entries: &[Entry], index: usize, last_key: Option<usize>) -> bool {
    last_key.is_some_and(|last| index < last) && entry_mentions_this(&entries[index])
}

/// Whether the entry at `index` reads through `this` while another that may
/// write a key is still waiting.
fn awaits_waiting_key(entries: &[Entry], index: usize, waiting: &[FailedEntry]) -> bool {
    waiting.iter().any(|other| {
        !other.done && other.index != index && entry_may_write_key(&entries[other.index])
    }) && entry_mentions_this(&entries[index])
}

pub(super) fn missing_key(message: &str) -> Option<&str> {
    message
        .strip_prefix("Cannot find key `")
        .and_then(|rest| rest.strip_suffix("`."))
}

/// Whether no entry of a body can define the key rendered as `key`: each key
/// it writes is a literal, and another.
fn never_writes(entries: &[Entry], key: &str) -> bool {
    entries.iter().all(|entry| match entry {
        // Compared as the message renders the key it did not find.
        Entry::DynProperty(Expr::String(written), _) => {
            super::stdlib::render_value(&Value::String(written.clone())) != key
        }
        Entry::Property(_) | Entry::Elem(_) | Entry::ClassDef(..) | Entry::TypeAlias(..) => true,
        _ => false,
    })
}

/// Whether a body these entries amend a member with, at any depth, writes the
/// key rendered as `key`.
fn amendment_writes(entries: &[Entry], key: &str) -> bool {
    let within = |body: &[Entry]| {
        body.iter().any(|entry| {
            matches!(entry, Entry::DynProperty(Expr::String(written), _)
                if super::stdlib::render_value(&Value::String(written.clone())) == key)
        }) || amendment_writes(body, key)
    };
    entries.iter().any(|entry| match entry {
        Entry::Property(prop) => prop.body.as_ref().is_some_and(|body| within(body)),
        Entry::DynProperty(_, Expr::ObjectBody(body)) => within(body),
        Entry::ForGenerator(generator) => amendment_writes(&generator.body, key),
        Entry::WhenGenerator(generator) => {
            amendment_writes(&generator.body, key)
                || generator
                    .else_body
                    .as_ref()
                    .is_some_and(|body| amendment_writes(body, key))
        }
        _ => false,
    })
}

/// Whether a body these entries amend a member with, at any depth, declares
/// `name`.
fn amendment_declares(entries: &[Entry], name: &str) -> bool {
    let within = |body: &[Entry]| declares(body, name) || amendment_declares(body, name);
    entries.iter().any(|entry| match entry {
        Entry::Property(prop) => prop.body.as_ref().is_some_and(|body| within(body)),
        Entry::DynProperty(_, Expr::ObjectBody(body)) => within(body),
        Entry::ForGenerator(generator) => amendment_declares(&generator.body, name),
        Entry::WhenGenerator(generator) => {
            amendment_declares(&generator.body, name)
                || generator
                    .else_body
                    .as_ref()
                    .is_some_and(|body| amendment_declares(body, name))
        }
        _ => false,
    })
}

fn declares(entries: &[Entry], name: &str) -> bool {
    entries.iter().any(|entry| match entry {
        Entry::Property(prop) => &*prop.name == name,
        Entry::ClassDef(declared, ..) | Entry::TypeAlias(declared, ..) => declared.as_str() == name,
        Entry::ForGenerator(generator) => declares(&generator.body, name),
        Entry::WhenGenerator(generator) => {
            declares(&generator.body, name)
                || generator
                    .else_body
                    .as_ref()
                    .is_some_and(|body| declares(body, name))
        }
        // What a spread supplies is known only once it is evaluated.
        Entry::Spread(_) => true,
        _ => false,
    })
}

/// Note that an entry of a `Dynamic` body binds `name`.
fn note_entry_name(cx: &BodyContext, st: &mut BodyState, name: &Arc<str>) {
    if !cx.mapping_entries && !st.map.contains_key(name) {
        st.entry_names.insert(name.clone());
    }
}

/// Note which of `members`, which a generator or a spread is about to copy from
/// the object with the source `source`, are entries. A `Map`, which has no
/// source, and a `Mapping` hold only entries.
fn note_copied_names(
    cx: &BodyContext,
    st: &mut BodyState,
    members: &ObjectMap,
    source: Option<&ObjectSource>,
) {
    if cx.mapping_entries {
        return;
    }
    let all = source.is_none_or(|source| source.kind == ObjectKind::Mapping);
    let entries = source.and_then(|source| source.entry_names.as_deref());
    if !all && entries.is_none() && st.entry_names.is_empty() {
        return;
    }
    for name in members.keys() {
        if all || entries.is_some_and(|entries| entries.contains(name)) {
            note_entry_name(cx, st, name);
        } else {
            st.entry_names.remove(name);
        }
    }
}

pub(super) fn body_property_names(entries: &[Entry]) -> HashSet<Name> {
    let mut names = HashSet::default();
    for entry in entries {
        match entry {
            Entry::Property(prop) if !has_modifier(&prop.modifiers, Modifier::Local) => {
                names.insert(prop.name.clone());
            }
            Entry::ForGenerator(generator) => names.extend(body_property_names(&generator.body)),
            Entry::WhenGenerator(generator) => {
                names.extend(body_property_names(&generator.body));
                if let Some(else_body) = &generator.else_body {
                    names.extend(body_property_names(else_body));
                }
            }
            _ => {}
        }
    }
    names
}

/// Pkl requires a const local to depend only on const members of its body.
/// Bare references are collected with the evaluator's normal lexical walker;
/// `this.member` and `super.member` need their own checks because the walker
/// records the receiver as the root rather than the selected member.
pub(super) fn const_local_reads_non_const(
    prop: &Property,
    non_const_members: &HashSet<Name>,
) -> Option<String> {
    if !has_modifier(&prop.modifiers, Modifier::Const) {
        return None;
    }
    let expr = prop.value.as_ref()?;
    let mut refs = HashSet::default();
    collect_expr_refs(expr, &mut refs, &HashSet::default());
    let name = refs
        .into_iter()
        .find(|name| non_const_members.contains(name))
        .map(|name| name.to_string())
        .or_else(|| receiver_reads_non_const(expr, non_const_members, true))?;
    Some(format!(
        "Cannot reference property `{name}` from here because it is not `const`."
    ))
}

/// Return the first non-const member read through a direct `this.member` or
/// `super.member` expression. Nested object bodies have their own receiver,
/// so only their headers are walked, where `this` is still this one and
/// `super` is not.
fn receiver_reads_non_const(
    expr: &Expr,
    non_const_members: &HashSet<Name>,
    supers: bool,
) -> Option<String> {
    match expr {
        Expr::Field(base, name) | Expr::NullSafeField(base, name)
            if matches!(base.as_ref(), Expr::Ident(root) if root == "this" || supers && root == "super")
                && non_const_members.contains(name.as_str()) =>
        {
            Some(name.clone())
        }
        Expr::Field(base, _) | Expr::NullSafeField(base, _) => {
            receiver_reads_non_const(base, non_const_members, supers)
        }
        Expr::Index(base, index) | Expr::Binop(_, base, index) => {
            receiver_reads_non_const(base, non_const_members, supers)
                .or_else(|| receiver_reads_non_const(index, non_const_members, supers))
        }
        Expr::Call(callee, args) => receiver_reads_non_const(callee, non_const_members, supers)
            .or_else(|| {
                args.iter()
                    .find_map(|arg| receiver_reads_non_const(arg, non_const_members, supers))
            }),
        Expr::If(condition, then_expr, else_expr) => {
            receiver_reads_non_const(condition, non_const_members, supers)
                .or_else(|| receiver_reads_non_const(then_expr, non_const_members, supers))
                .or_else(|| receiver_reads_non_const(else_expr, non_const_members, supers))
        }
        Expr::Let(_, value, body) => receiver_reads_non_const(value, non_const_members, supers)
            .or_else(|| receiver_reads_non_const(body, non_const_members, supers)),
        Expr::Is(value, _) | Expr::As(value, _) | Expr::Checked(value, _) => {
            receiver_reads_non_const(value, non_const_members, supers)
        }
        Expr::Lambda(_, value) => receiver_reads_non_const(value, non_const_members, supers),
        Expr::LateLocals(locals, value) => locals
            .0
            .iter()
            .find_map(|local| {
                local
                    .value
                    .as_ref()
                    .and_then(|expr| receiver_reads_non_const(expr, non_const_members, supers))
            })
            .or_else(|| receiver_reads_non_const(value, non_const_members, supers)),
        Expr::Unop(_, value)
        | Expr::Throw(value)
        | Expr::TemplateLocals(_, value)
        | Expr::Trace(value, _)
        | Expr::Constraint(value, _)
        | Expr::Read(value, _)
        | Expr::ReadOrNull(value, _)
        | Expr::ReadGlob(value, _) => receiver_reads_non_const(value, non_const_members, supers),
        Expr::StringInterpolation(parts) => parts.iter().find_map(|part| match part {
            StringInterpPart::Expr(expr) => {
                receiver_reads_non_const(expr, non_const_members, supers)
            }
            StringInterpPart::Literal(_) => None,
        }),
        // New and anonymous-object bodies create their own receivers, but
        // their headers still read this one.
        Expr::New(_, entries, _) | Expr::InferredNew(_, entries) | Expr::ObjectBody(entries) => {
            body_headers(entries)
                .into_iter()
                .find_map(|expr| receiver_reads_non_const(expr, non_const_members, false))
        }
        _ => None,
    }
}

/// Reject elements in the body of an object of type `type_display`, and
/// entries too when `typed` (a class instance has only properties).
pub(super) fn check_member_kinds(
    type_display: &str,
    entry_display: &str,
    entries: &[Entry],
    typed: bool,
) -> Result<()> {
    // A Mapping body checks the elements its generators produce as it runs, so
    // only a direct element counts here.
    let is_elem = |entry: &Entry| matches!(entry, Entry::Elem(_));
    if if typed {
        body_has(entries, &is_elem)
    } else {
        entries.iter().any(is_elem)
    } {
        return Err(Error::eval(format!(
            "Object of type `{type_display}` cannot have an element."
        )));
    }
    if typed && body_has(entries, &|entry| matches!(entry, Entry::DynProperty(..))) {
        return Err(Error::eval(format!(
            "Object of type `{entry_display}` cannot have an entry."
        )));
    }
    Ok(())
}

/// In a generator body, `this` is the receiver, whose value of a member the
/// body fails to assign must not be read in its place.
fn forget_receiver_value(cx: &BodyContext, st: &mut BodyState, name: &str) {
    if cx.receiver_members.is_none() || !st.all_props.contains_key(name) {
        return;
    }
    cx.entry_owners.release_this(&st.this_aliases);
    release_this_aliases(&mut st.child_scope, &st.this_aliases);
    Arc::make_mut(&mut st.all_props).shift_remove(name);
    refresh_this_aliases(
        &mut st.child_scope,
        &st.this_aliases,
        &st.all_props,
        st.this_source.as_ref(),
    );
}

/// The members a generator body's receiver holds so far: those of the object
/// it is directly in, over those of any generator body enclosing that. The
/// maps are borrowed rather than merged so nested generators copy nothing.
pub(super) struct ReceiverMembers<'a> {
    own: &'a ObjectMap,
    failed: &'a IndexMap<Name, PoisonedMember>,
    outer: Option<&'a ReceiverMembers<'a>>,
}

impl ReceiverMembers<'_> {
    /// The failure of `name`, when it is a member that failed rather than one
    /// holding a value.
    fn failure(&self, name: &str) -> Option<&EvalError> {
        if self.own.contains_key(name) {
            return None;
        }
        match self.failed.get(name) {
            Some(member) => Some(&member.message),
            None => self.outer.and_then(|outer| outer.failure(name)),
        }
    }

    /// The errors of the failed members, as `Scope::set_this_failures` takes
    /// them.
    fn failures(&self) -> ObjectMap {
        let mut failures = self.outer.map_or_else(ObjectMap::default, Self::failures);
        failures.retain(|name, _| !self.own.contains_key(name));
        for (name, member) in self.failed {
            if !self.own.contains_key(&**name) {
                failures.insert(Arc::from(&**name), Value::Failed(member.message.clone()));
            }
        }
        failures
    }

    fn get(&self, name: &str) -> Option<&Value> {
        self.own
            .get(name)
            .or_else(|| self.outer.and_then(|outer| outer.get(name)))
    }
}

/// Whether `entry` declares a member of its body that an earlier element can
/// read, as [`entries_define_members`] decides for the whole body: a property
/// that is not local, a dynamic one, or one a generator produces.
fn entry_is_member(entry: &Entry) -> bool {
    entries_define_members(std::slice::from_ref(entry))
}

/// `scope` with the poisoned names an entry evaluates with, if it has any.
fn shadowed(mut scope: Scope, shadow: &Option<Arc<FxIndexMap<Name, EvalError>>>) -> Scope {
    if let Some(poisoned) = shadow {
        scope.poisoned = Arc::clone(poisoned);
    }
    scope
}

/// A body may define each member once, so a spread cannot copy a member the
/// same body declares, before or after the spread. Only the body's own
/// declarations count, not those it inherits.
fn check_spread_duplicates(
    cx: &BodyContext,
    spread_index: usize,
    spread: &ObjectMap,
) -> Result<()> {
    let layer = entry_layer(cx.entry_scopes, spread_index);
    for (index, entry) in cx.entries.iter().enumerate() {
        if entry_layer(cx.entry_scopes, index) != layer {
            continue;
        }
        let (key, shown, what) = match entry {
            Entry::Property(prop)
                if !has_modifier(&prop.modifiers, Modifier::Local)
                    && (prop.value.is_some() || prop.body.is_some()) =>
            {
                (&*prop.name, prop.name.to_string(), "property")
            }
            Entry::DynProperty(Expr::String(key), _) => (&**key, format!("{key:?}"), "entry key"),
            _ => continue,
        };
        if !spread.contains_key(key) {
            continue;
        }
        return Err(Error::Eval(if index < spread_index {
            format!(
                "Cannot spread object because the enclosing object already has a declaration of {what} `{shown}`."
            ).into()
        } else {
            format!("Duplicate definition of member `{shown}`.").into()
        }));
    }
    Ok(())
}

/// A member a generator produced is a second definition when the body it is
/// in also declares it directly, before or after the generator.
fn check_generated_duplicates(
    cx: &BodyContext,
    generator_index: usize,
    generated: &ObjectMap,
) -> Result<()> {
    if generated.is_empty() {
        return Ok(());
    }
    let layer = entry_layer(cx.entry_scopes, generator_index);
    for (index, entry) in cx.entries.iter().enumerate() {
        if let Entry::Property(prop) = entry
            && !has_modifier(&prop.modifiers, Modifier::Local)
            && (prop.value.is_some() || prop.body.is_some())
            && generated.contains_key(&*prop.name)
            && entry_layer(cx.entry_scopes, index) == layer
        {
            return Err(Error::eval(format!(
                "Duplicate definition of member `{}`.",
                prop.name
            )));
        }
    }
    Ok(())
}

/// Poison the members the amended object already holds that `prop` reads, so
/// the read waits for the member instead of taking the inherited value. A
/// lambda or method only captures its scope, and a poisoned binding would be
/// captured with it.
#[inline(never)]
fn poison_stale_members(
    cx: &BodyContext,
    st: &BodyState,
    prop: &Property,
    active_scope: &mut Scope,
) {
    let Some(value) = &prop.value else {
        // A nested body reads the members of its enclosing object too.
        if prop.body.is_some() {
            let reads = property_reference_names(prop);
            for name in &cx.stale_members {
                // A property that only declares its type, as a class does, is
                // no member of the body: a local in an enclosing scope wins.
                let defined = |entry: &Entry| {
                    matches!(entry, Entry::Property(p)
                        if p.name == *name && (p.value.is_some() || p.body.is_some()))
                };
                if *name != prop.name
                    && !st.bound_members.contains(name)
                    && reads.contains(name)
                    && body_has(cx.entries, &defined)
                {
                    active_scope.poison(name.clone(), format!("undefined variable: {name}").into());
                }
            }
        }
        return;
    };
    if matches!(
        value,
        Expr::Lambda(..)
            | Expr::Null
            | Expr::Bool(_)
            | Expr::Int(_)
            | Expr::Float(_)
            | Expr::String(_)
    ) {
        return;
    }
    // One scan rules out the common property that names none of them.
    if !expr_mentions(value, &NeedleSet::new(&cx.stale_members)) {
        return;
    }
    for name in &cx.stale_members {
        if *name != prop.name && !st.bound_members.contains(name) && expr_mentions(value, name) {
            active_scope.poison(name.clone(), format!("undefined variable: {name}").into());
        }
    }
}

/// A `new Class { .. }` whose body reads a member declared later in this body
/// reads that member, not the class's own default of the name. The
/// constructor may be the result of an `if` or `let`.
#[inline(never)]
fn poison_pending_reads(
    cx: &BodyContext,
    st: &BodyState,
    prop: &Property,
    active_scope: &mut Scope,
) {
    let mut bodies = Vec::new();
    if let Some(value) = &prop.value {
        typed_new_bodies(value, &mut bodies, &HashSet::default());
    }
    if bodies.is_empty() {
        return;
    }
    let mut refs = HashSet::default();
    for (entries, bound) in bodies {
        collect_entry_refs(entries, &mut refs, &bound);
    }
    for name in &cx.pending_members {
        if *name != prop.name && !st.bound_members.contains(name) && refs.contains(name) {
            active_scope.poison(name.clone(), format!("undefined variable: {name}").into());
        }
    }
}

/// The bodies of the `new Class { .. }` expressions an expression can
/// evaluate to.
/// Each body is paired with the names the `let`s on its own path bind.
fn typed_new_bodies<'a>(
    expr: &'a Expr,
    bodies: &mut Vec<(&'a [Entry], HashSet<Name>)>,
    bound: &HashSet<Name>,
) {
    match expr {
        Expr::New(Some(_), entries, _) => bodies.push((entries, bound.clone())),
        Expr::If(_, then, otherwise) => {
            typed_new_bodies(then, bodies, bound);
            typed_new_bodies(otherwise, bodies, bound);
        }
        Expr::Let(name, _, body) => {
            let mut inner = bound.clone();
            inner.insert(nm(name));
            typed_new_bodies(body, bodies, &inner);
        }
        _ => {}
    }
}

/// The names of the `local` members a body declares, including those its
/// nested generators declare, which stay readable after the generator.
fn collect_generated_locals(body: &Body, out: &mut Vec<Name>) {
    for entry in body.iter() {
        match entry {
            Entry::Property(prop) if has_modifier(&prop.modifiers, Modifier::Local) => {
                out.push(prop.name.clone());
            }
            Entry::WhenGenerator(generator) => {
                collect_generated_locals(&generator.body, out);
                if let Some(else_body) = &generator.else_body {
                    collect_generated_locals(else_body, out);
                }
            }
            Entry::ForGenerator(generator) => collect_generated_locals(&generator.body, out),
            _ => {}
        }
    }
}

/// The binding of the class of the object body being evaluated, for a
/// `getClass()` called without a receiver.
pub(super) const THIS_CLASS: &str = "\0pklr:this-class";

#[inline(never)]
fn this_class(source: Option<&ObjectSource>, mapping: bool) -> Value {
    if let Some(source) = source
        && let Some(name) = source.type_name()
    {
        let identity = source
            .type_identity
            .clone()
            .unwrap_or_else(|| format!("pkl:base#{name}"));
        return stdlib::class_value(name, identity);
    }
    let name = if mapping { "Mapping" } else { "Dynamic" };
    stdlib::class_value(name, format!("pkl:base#{name}"))
}

/// Whether `ty`, directly or through type aliases, is a constrained `Dynamic`.
/// Whether `ty` is a `Listing` or `Mapping` with a constraint, whose empty
/// default the constraint checks.
fn names_constrained_collection(ty: &crate::parser::TypeExpr) -> bool {
    matches!(ty, crate::parser::TypeExpr::Constrained(base, ..)
        if matches!(base.split('<').next(), Some("Listing" | "Mapping")))
}

fn names_constrained_dynamic(ty: &crate::parser::TypeExpr, scope: &Scope) -> bool {
    use crate::parser::TypeExpr;
    let mut ty = ty;
    for _ in 0..32 {
        match ty {
            TypeExpr::Constrained(base, ..) => return base == "Dynamic",
            TypeExpr::Named(name) => match scope.get_type_alias(name) {
                Some(next) => ty = next,
                None => return false,
            },
            _ => return false,
        }
    }
    false
}

/// Remove from `map` the members of `generated` that `base` declares hidden.
#[inline(never)]
fn drop_hidden_generated_members(map: &mut ObjectMap, generated: &ObjectMap, base: &[Entry]) {
    for key in generated.keys() {
        let hidden = base.iter().any(|entry| {
            matches!(entry, Entry::Property(prop)
                if *prop.name == **key
                    && has_modifier(&prop.modifiers, Modifier::Hidden)
                    && !has_modifier(&prop.modifiers, Modifier::Local))
        });
        if hidden {
            map.shift_remove(key);
        }
    }
}

/// An output entry that failed while a `local` was pending, and where its
/// elements and members belong.
struct FailedEntry {
    index: usize,
    message: EvalError,
    element: usize,
    member: usize,
    done: bool,
}

/// Move what the entry `failed[at]` added, since `before`, to where the entry
/// was written, and the places of the entries after it along.
fn restore_places(
    entries: &[Entry],
    st: &mut BodyState,
    before: &BodyState,
    failed: &mut [FailedEntry],
    at: usize,
) -> usize {
    let (index, element, mut member) = (failed[at].index, failed[at].element, failed[at].member);
    // Pkl lists properties before entries, and one that recovered since the
    // entry failed may stand past its place. So may a member written before
    // the entry that recovered since.
    for (position, key) in before.map.keys().enumerate() {
        if st.member_entry_indices.get(&**key).is_some_and(|written| {
            matches!(entries.get(*written), Some(Entry::Property(_)))
                || (position == member && *written < index)
        }) {
            member = member.max(position + 1);
        }
    }
    let elements = st.elements.len().saturating_sub(before.elements.len());
    if elements > 0 {
        let added = st.elements.split_off(before.elements.len());
        let element = element.min(st.elements.len());
        st.elements.splice(element..element, added);
    }
    let members = st.map.len().saturating_sub(before.map.len());
    for offset in 0..members {
        let from = before.map.len() + offset;
        let to = (member + offset).min(from);
        st.map.move_index(from, to);
    }
    for later in failed.iter_mut().filter(|later| later.index > index) {
        later.element += elements;
        later.member += members;
    }
    elements
}

/// Move the members `this` gained since `before` to where they now stand in
/// the object, and show the aliases that order.
fn restore_this_order(cx: &BodyContext, st: &mut BodyState, before: &BodyState) {
    let added: Vec<Name> = st
        .map
        .keys()
        .filter(|key| !before.map.contains_key(&***key))
        .cloned()
        .collect();
    let mut moved = false;
    // The last first, so that each finds its successor in place.
    for name in added.iter().rev() {
        let Some(from) = st.all_props.get_index_of(&**name) else {
            continue;
        };
        let to = st.map.get_index_of(&**name).and_then(|at| {
            st.map
                .keys()
                .skip(at + 1)
                .find_map(|next| st.all_props.get_index_of(&**next))
        });
        let Some(to) = to.filter(|to| *to < from) else {
            continue;
        };
        if !moved {
            cx.entry_owners.release_this(&st.this_aliases);
            release_this_aliases(&mut st.child_scope, &st.this_aliases);
            moved = true;
        }
        Arc::make_mut(&mut st.all_props).move_index(from, to);
    }
    if moved {
        refresh_this_aliases(
            &mut st.child_scope,
            &st.this_aliases,
            &st.all_props,
            st.this_source.as_ref(),
        );
    }
}

fn starts_with_overlay_body(expr: &Expr) -> bool {
    overlay_bodies(expr).is_some()
}

/// The bodies of a value composed of nothing else, in order. The first amends
/// what the member holds where the value is evaluated.
pub(super) fn overlay_bodies(expr: &Expr) -> Option<Vec<&Body>> {
    match expr {
        Expr::Binop(BinOp::Add, left, right) => {
            let (last, _) = peel_overlay_body(right)?;
            let mut bodies = overlay_bodies(left)?;
            bodies.push(last);
            Some(bodies)
        }
        other => peel_overlay_body(other).map(|(body, _)| vec![body]),
    }
}

/// The failed members of the receiver of a generator body written in `scope`:
/// those already kept, and those still waiting for a retry.
fn receiver_failures(scope: &Scope, members: &ReceiverMembers<'_>) -> ObjectMap {
    let mut failures = scope.this_failures();
    failures.retain(|name, _| !members.own.contains_key(&**name));
    failures.extend(members.failures());
    failures
}

/// The keys, spreads, conditions and collections written in a body, which are
/// evaluated around it.
fn body_headers(entries: &[Entry]) -> Vec<&Expr> {
    fn headers<'a>(entries: &'a [Entry], found: &mut Vec<&'a Expr>) {
        for entry in entries {
            match entry {
                Entry::DynProperty(key, _) => found.push(key),
                Entry::Spread(expr) => found.push(expr),
                Entry::ForGenerator(generator) => {
                    found.push(&generator.collection);
                    headers(&generator.body, found);
                }
                Entry::WhenGenerator(generator) => {
                    found.push(&generator.condition);
                    headers(&generator.body, found);
                    if let Some(body) = &generator.else_body {
                        headers(body, found);
                    }
                }
                _ => {}
            }
        }
    }
    let mut found = Vec::new();
    headers(entries, &mut found);
    found
}

/// Whether a key, spread, condition or collection of this body names something
/// the body declares too, so that it reads differently around the body.
pub(super) fn headers_name_a_member(entries: &[Entry]) -> bool {
    body_headers(entries).into_iter().any(|expr| {
        let mut refs = HashSet::default();
        super::analysis::collect_expr_refs(expr, &mut refs, &HashSet::default());
        refs.iter()
            .any(|name| &**name == "this" || &**name == "outer" || declares(entries, name))
    })
}
