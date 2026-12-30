//! Amending objects and values: layering an amendment body over its parent.

use super::listing::bind_listing_member;
use super::*;
use crate::parser::TypeExpr;

/// The variable that carries the elements of an element-only `Dynamic` into the
/// body that adds members to it.
pub(super) const ELEMENTS: &str = "\0pklr:elements";

/// What every undefined-property message ends with.
pub(super) const UNDEFINED_SUFFIX: &str = "but its value is undefined.";

impl Evaluator {
    /// Rewrite assignments of untyped `new` on an instance to amend the
    /// corresponding property of its class default object.
    pub(super) fn amend_prototype_members(
        &self,
        prototype: &Value,
        overlay_entries: &[Entry],
        amendment_scope: &mut CapturedScope,
    ) -> Option<Vec<Entry>> {
        let Value::Object(prototype_map, prototype_source) = prototype else {
            return None;
        };
        let class_default = |name: &str| {
            prototype_map
                .get(name)
                .or_else(|| {
                    let source = prototype_source.as_ref()?;
                    source
                        .evaluated_properties
                        .iter()
                        .any(|evaluated| &**evaluated == name)
                        .then(|| source.scope().get(name))
                        .flatten()
                })
                .filter(|value| matches!(value, Value::Object(..) | Value::List(_)))
        };
        let amended_default = |entry: &Entry| match entry {
            Entry::Property(prop)
                if !has_modifier(&prop.modifiers, Modifier::Local)
                    && prop
                        .value
                        .as_ref()
                        .is_some_and(parser::has_untyped_result_new) =>
            {
                class_default(&prop.name).cloned()
            }
            _ => None,
        };
        if !overlay_entries
            .iter()
            .any(|entry| amended_default(entry).is_some())
        {
            return None;
        }
        Some(
            overlay_entries
                .iter()
                .map(|entry| {
                    let (Entry::Property(prop), Some(value)) = (entry, amended_default(entry))
                    else {
                        return entry.clone();
                    };
                    let binding = format!("#parent:{}", prop.name);
                    amendment_scope
                        .values
                        .insert(binding.as_str().into(), value);
                    let mut prop = (**prop).clone();
                    // The members of the new body take their parents from the
                    // type the class declares for the property.
                    let declared = prototype_source.as_ref().and_then(|source| {
                        let ty = source.entries.iter().rev().find_map(|entry| match entry {
                            Entry::Property(declared)
                                if declared.name == prop.name
                                    && !has_modifier(&declared.modifiers, Modifier::Local) =>
                            {
                                declared.type_ann.clone()
                            }
                            _ => None,
                        })?;
                        Some((ty, source))
                    });
                    if let Some(expr) = &mut prop.value {
                        parser::rewrite_untyped_result_new(expr, &mut |entries| {
                            let entries = declared
                                .as_ref()
                                .and_then(|(ty, source)| {
                                    let scope = restore_scope(&capture_object_source_scope(source));
                                    infer_amendment_members(ty, &entries, &scope)
                                })
                                .unwrap_or(entries);
                            Expr::Binop(
                                BinOp::Add,
                                ExprBox::new(Expr::Ident(binding.as_str().into())),
                                ExprBox::new(Expr::ObjectBody(entries)),
                            )
                        });
                    }
                    Entry::Property(Arc::new(prop))
                })
                .collect(),
        )
    }

    pub(super) fn eval_amended_object(
        &mut self,
        base_map: &Arc<ObjectMap>,
        base_source: &Arc<ObjectSource>,
        overlay_entries: &[Entry],
        current_scope: &Scope,
        depth: usize,
    ) -> Result<Value> {
        // Another instance made meanwhile may run the same generators.
        let outer = self.conditions.replace(HashMap::default());
        let result = self.eval_amended_object_in(
            base_map,
            base_source,
            overlay_entries,
            current_scope,
            depth,
        );
        self.conditions = outer;
        result
    }

    fn eval_amended_object_in(
        &mut self,
        base_map: &Arc<ObjectMap>,
        base_source: &Arc<ObjectSource>,
        overlay_entries: &[Entry],
        current_scope: &Scope,
        depth: usize,
    ) -> Result<Value> {
        // Class defaults can recursively materialize more class defaults
        // without passing through `eval_expr`. Keep that path under the same
        // depth ceiling as ordinary expression evaluation.
        if depth > self.max_depth || crate::stack::exhausted() {
            crate::stack::limit_hit();
            return Err(Error::Eval("maximum recursion depth exceeded".into()));
        }
        // A module object's source can carry only error metadata. It has no
        // entries to rebuild the object from, so amend the evaluated members.
        if base_source.is_metadata_only() {
            return self.eval_value_amendment(
                Value::Object(Arc::clone(base_map), Some(Arc::clone(base_source))),
                &Arc::new(overlay_entries.to_vec()),
                current_scope,
                depth,
            );
        }
        check_stale_class_read(base_map, base_source, overlay_entries, current_scope)?;
        let unlifted_overlay = overlay_entries;
        let lifted = lift_when_overrides(&base_source.entries, overlay_entries);
        let overlay_entries = lifted.as_deref().unwrap_or(overlay_entries);
        // A failing replay starts from here, before the rewrites that need
        // bindings of their own.
        let written_overlay = overlay_entries;
        if let Some(value) = self.try_eval_simple_class_amendment(
            base_map,
            base_source,
            overlay_entries,
            current_scope,
            depth,
        )? {
            return Ok(value);
        }
        // Every amendment of a class instance goes through here: `new C {}`,
        // property bodies, and entries of typed Mappings and Listings.
        check_no_elements(base_source, overlay_entries)?;
        check_closed_class_members(base_map, base_source, overlay_entries)?;
        let base_entries = &base_source.entries;
        let base_scope = base_source.scope();
        // Build merged entry list preserving base order.
        // Overridden properties are replaced in-place so that later
        // properties that reference them see the new value.
        let mut merged: Vec<Entry> = Vec::new();
        let mut merged_entry_scopes = Vec::new();
        let mut amendment_scope = capture_scope(current_scope);
        let mut parent_members = (**base_map).clone();
        // Hidden properties are absent from the rendered map but still
        // accessible through super. Mapping keys, in contrast, need the map:
        // they need not have a binding in the lexical scope.
        for name in &base_source.evaluated_properties {
            if !parent_members.contains_key(&**name)
                && let Some(value) = base_source.scope().get(&**name)
            {
                parent_members.insert(name.clone(), value.clone());
            }
        }
        amendment_scope.values.insert(
            "super".into(),
            Value::Object(Arc::new(parent_members), Some(Arc::clone(base_source))),
        );
        // `nested { new { ... } }` amends a property declared `Listing<T>?`, whose
        // default is null. `T` is resolved where the class declares it, which
        // the amending scope may not see.
        let mut listing_bound: Vec<(Name, Scope)> = Vec::new();
        // The members of a `Mapping`, or of listings holding one, are inferred
        // from the type as declared: its aliases and classes are resolved in
        // the scope that declared it, which the amending scope may not see or
        // may mean something else by. The amending scope only evaluates the
        // body expressions.
        let inferred_overlay =
            self.infer_declared_members(base_source, overlay_entries, &mut listing_bound);
        let overlay_entries = inferred_overlay.as_deref().unwrap_or(overlay_entries);
        for entry in overlay_entries {
            let Entry::Property(prop) = entry else {
                continue;
            };
            if prop.body.is_none() || prop.value.is_some() {
                continue;
            }
            // An inherited property's type is written where its class
            // declares it, which `entry_scopes` records for each entry.
            let declared = base_entries
                .iter()
                .enumerate()
                .find_map(|(index, base)| match base {
                    Entry::Property(inherited) if inherited.name == prop.name => inherited
                        .type_ann
                        .as_ref()
                        .map(|ty| (ty, base_source.entry_scopes.get(index))),
                    _ => None,
                });
            if let Some((ty, entry_scope)) = declared
                && let Some((class, declaring)) =
                    self.inherited_elem_class(base_source, ty, entry_scope.and_then(Option::as_ref))
            {
                // The class stands for the whole type only when it is
                // `Listing`s down to a non-collection type, judged by the
                // aliases where the type was declared; a `Mapping` among them
                // needs its values inferred instead.
                if let Some(class) = class.filter(|_| is_listing_chain(ty, &declaring)) {
                    amendment_scope
                        .values
                        .insert(listing_elem_class_binding(&prop.name).into(), class);
                }
                // A nested listing whose innermost class the declaring scope
                // could not resolve (a class naming itself) is completed by the
                // amending scope; one that resolves to a built-in type there is
                // left as it is.
                if class_unresolved(ty, &declaring) {
                    amendment_scope.values.insert(
                        listing_leaf_unresolved_binding(&prop.name).into(),
                        Value::Bool(true),
                    );
                }
                // The marker records which amending body owns the bindings, so
                // a same-named property of a body nested inside it does not
                // reuse them.
                amendment_scope.values.insert(
                    declared_listing_binding(&prop.name).into(),
                    Value::Int(prop.body.as_ref().map_or(0, body_identity)),
                );
                listing_bound.push((prop.name.clone(), declaring));
            }
        }
        let prototype = base_source.prototype.clone().or_else(|| {
            (base_source.kind == ObjectKind::Class)
                .then(|| Value::Object(Arc::clone(base_map), Some(Arc::clone(base_source))))
        });
        let rewritten_overlay = prototype.as_ref().and_then(|prototype| {
            self.amend_prototype_members(prototype, overlay_entries, &mut amendment_scope)
        });
        let overlay_entries = rewritten_overlay.as_deref().unwrap_or(overlay_entries);
        let overlay_assigned_properties = overlay_entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(prop) if prop.value.is_some() || prop.body.is_some() => {
                    Some(prop.name.as_ref())
                }
                _ => None,
            })
            .collect::<HashSet<_>>();
        // A body amendment of a union-typed property is checked against the
        // aliases of the class that declared it, which the amending scope may
        // not see (`typealias Args = ...` private to an imported module).
        // The same holds for an instance, which keeps its class's entries.
        {
            let mut declaring = None;
            for entry in overlay_entries {
                let Entry::Property(prop) = entry else {
                    continue;
                };
                let Some(overlay_body) = &prop.body else {
                    continue;
                };
                if prop.value.is_some() || prop.type_ann.is_some() {
                    continue;
                }
                let Some((index, ty)) =
                    base_entries
                        .iter()
                        .enumerate()
                        .rev()
                        .find_map(|(index, base)| match base {
                            Entry::Property(base) if base.name == prop.name => {
                                base.type_ann.as_ref().map(|ty| (index, ty))
                            }
                            _ => None,
                        })
                else {
                    continue;
                };
                // An inherited property keeps the scope of the class that
                // declared it, which can be another module with private aliases.
                let declaring = match base_source.entry_scopes.get(index).and_then(Clone::clone) {
                    Some(captured) => restore_scope(&captured),
                    None => declaring
                        .get_or_insert_with(|| {
                            restore_scope(&capture_object_source_scope(base_source))
                        })
                        .clone(),
                };
                let declaring = &declaring;
                let state = self.union_amend_state(ty, declaring);
                amendment_scope.values.insert(
                    union_amend_marker(&prop.name).as_str().into(),
                    Value::String(encode_union_amend(ty, overlay_body, &state).into()),
                );
            }
        }
        let amendment_captured = Arc::new(CapturedScope {
            body_members: overlay_entries
                .iter()
                .filter_map(entry_member_name)
                .collect(),
            ..amendment_scope
        });
        let amendment_entry_scope = Some(Arc::clone(&amendment_captured));
        let mut overlay_by_name: FxIndexMap<&str, &Entry> = FxIndexMap::default();
        // A `local` overlay member does not override the base's member of that
        // name. When nothing in the overlay reads it, it has no effect at all.
        let overlay_reads: HashSet<Name> = overlay_entries
            .iter()
            .flat_map(|entry| referenced_roots(std::slice::from_ref(entry)))
            .collect();
        let overrides_nothing = |prop: &Property| {
            has_modifier(&prop.modifiers, Modifier::Local)
                && !overlay_reads.contains(&prop.name)
                && base_entries.iter().any(|base| {
                    matches!(base, Entry::Property(inherited)
                        if inherited.name == prop.name
                            && !has_modifier(&inherited.modifiers, Modifier::Local))
                })
        };
        for entry in overlay_entries {
            if let Entry::Property(prop) = entry {
                if overrides_nothing(prop) {
                    continue;
                }
                if let Some(message) = base_entries
                    .iter()
                    .filter_map(|base| match base {
                        Entry::Property(inherited) if inherited.name == prop.name => {
                            Some(inherited)
                        }
                        _ => None,
                    })
                    .find_map(|inherited| immutable_member_error(prop, inherited))
                {
                    return Err(Error::eval(message));
                }
                overlay_by_name.insert(prop.name.as_ref(), entry);
            }
        }
        let last_base_property_index = base_entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| match entry {
                Entry::Property(prop) => Some((prop.name.as_ref(), index)),
                _ => None,
            })
            .collect::<HashMap<_, _>>();

        // Walk base entries: substitute overridden properties in-place.
        // If the overlay has a body amendment (no `=`), keep the base entry first
        // so its value is in scope, then add the overlay body entry after.
        let mut used_overlay: HashSet<&str> = HashSet::default();
        // An entry `["key"] = value` of the overlay replaces the base's entry
        // of that key in place, as a property does, so that the base's other
        // entries read the new value (`this["key"]`).
        let mut overlay_entry_values: FxIndexMap<String, &Entry> = FxIndexMap::default();
        for entry in overlay_entries {
            if let Some(key) = literal_entry_key(entry) {
                overlay_entry_values.insert(key, entry);
            }
        }
        let mut replaced_entries: HashSet<String> = HashSet::default();
        // The base's `local` members that an overlay member of the same name
        // must not capture.
        let shadowed: Vec<(Name, Value)> = base_entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(prop) => match overlay_by_name.get(prop.name.as_ref()) {
                    Some(Entry::Property(_)) if has_modifier(&prop.modifiers, Modifier::Local) => {
                        Some((prop.name.clone(), base_scope.get(&prop.name)?.clone()))
                    }
                    // The base keeps reading its own member where a `local`
                    // overlay member takes the name over.
                    Some(Entry::Property(overlay_prop))
                        if has_modifier(&overlay_prop.modifiers, Modifier::Local) =>
                    {
                        Some((prop.name.clone(), base_scope.get(&prop.name)?.clone()))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        // The base members the overlay assigns a new value.
        let replaced_properties: HashSet<&str> = overlay_by_name
            .iter()
            .filter(|(name, replacement)| {
                matches!(replacement, Entry::Property(prop)
                    if prop.value.is_some() && !has_modifier(&prop.modifiers, Modifier::Local))
                    && last_base_property_index.contains_key(**name)
            })
            .map(|(name, _)| *name)
            .collect();
        for (entry_index, entry) in base_entries.iter().enumerate() {
            let inherited_entry_scope = base_source
                .entry_scopes
                .get(entry_index)
                .cloned()
                .unwrap_or(None);
            // A `local` member of the base is not overridden: the base's own
            // expressions keep reading it.
            if let Entry::Property(prop) = entry
                && let Some(replacement) = overlay_by_name.get(prop.name.as_ref())
                && !has_modifier(&prop.modifiers, Modifier::Local)
            {
                if let Entry::Property(overlay_prop) = replacement
                    && overlay_prop.body.is_some()
                    && overlay_prop.value.is_none()
                    && (prop.value.is_some() || prop.body.is_some() || prop.type_ann.is_some())
                    && !is_null_default(prop)
                {
                    // Body amendment: keep base entry (for its value) AND overlay
                    // entry (for body amendment). eval_property will see the base
                    // value in scope and amend it.
                    merged.push(entry.clone());
                    merged_entry_scopes.push(inherited_entry_scope.clone());
                    // A prior amendment leaves the original property and its
                    // body entry in ObjectSource. Preserve that chain, but add
                    // this amendment only once after its final entry.
                    if last_base_property_index.get(prop.name.as_ref()) != Some(&entry_index) {
                        continue;
                    }
                }
                let mut replacement = (*replacement).clone();
                if let Entry::Property(overlay_prop) = &mut replacement {
                    let overlay_prop = Arc::make_mut(overlay_prop);
                    if overlay_prop.type_ann.is_none() {
                        overlay_prop.type_ann = prop.type_ann.clone();
                    }
                    // `x = null` amended with `x { ... }` amends the `null`,
                    // which makes a `Dynamic` (that a declared type then
                    // checks). Without the `= null`, the property has the
                    // default of its type, which the body amends instead.
                    if is_null_default(prop)
                        && overlay_prop.value.is_none()
                        && let Some(body) = overlay_prop.body.take()
                    {
                        overlay_prop.value = Some(Expr::New(Some("Dynamic".into()), body, vec![]));
                    }
                    // `hidden` is declared on the class property. An overlay
                    // that assigns it (`new Step { staged = true }` or
                    // `(step) { staged = true }`) keeps it out of the output.
                    if has_modifier(&prop.modifiers, Modifier::Hidden)
                        && !has_modifier(&overlay_prop.modifiers, Modifier::Hidden)
                    {
                        overlay_prop.modifiers.push(Modifier::Hidden);
                    }
                }
                merged.push(replacement);
                merged_entry_scopes.push(amendment_entry_scope.clone());
                used_overlay.insert(prop.name.as_ref());
                continue;
            }
            if let Some(key) = literal_entry_key(entry)
                && let Some(replacement) = overlay_entry_values.get(&key)
                && replaced_entries.insert(key)
            {
                merged.push((*replacement).clone());
                merged_entry_scopes.push(amendment_entry_scope.clone());
                continue;
            }
            // A body amendment `["key"] { ... }` of an entry the overlay
            // replaced would amend the replacement, so it is dropped.
            if let Entry::DynProperty(key, Expr::ObjectBody(_)) = entry
                && let Some(key) = literal_key(key)
                && replaced_entries.contains(&key)
            {
                continue;
            }
            merged.push(without_replaced_assignments(
                shadow_local_reads(entry, &shadowed),
                &replaced_properties,
                &overlay_entry_values,
            ));
            merged_entry_scopes.push(inherited_entry_scope);
        }

        // Append overlay entries that are genuinely new (not replacing a base entry)
        for entry in overlay_entries {
            if let Entry::Property(prop) = entry
                && (used_overlay.contains(prop.name.as_ref()) || overrides_nothing(prop))
            {
                continue; // already placed in-order above, or overrides nothing
            }
            if let Some(key) = literal_entry_key(entry)
                && replaced_entries.contains(&key)
                && overlay_entry_values
                    .get(&key)
                    .is_some_and(|value| std::ptr::eq(*value, entry))
            {
                continue;
            }
            merged.push(entry.clone());
            merged_entry_scopes.push(amendment_entry_scope.clone());
        }

        // Build scope: start with the base's captured scope, then layer current scope
        // The new scope starts empty, so the base's maps are copied whole
        // rather than rebinding each name.
        let mut eval_scope = Scope {
            type_namespace: object_source_type_namespace(base_source),
            // The base's entries keep the header their body had.
            generator_header: base_source.scope_header().0.clone(),
            ..Scope::default()
        };
        if !base_scope.is_empty() {
            eval_scope.vars = Arc::new(base_scope.clone());
            let base_declared = base_source.scope_declared();
            if !base_declared.is_empty() {
                eval_scope.declared = Arc::new(
                    base_declared
                        .iter()
                        .filter(|name| base_scope.contains_key(&***name))
                        .cloned()
                        .collect(),
                );
            }
        }
        for (name, identity) in base_source.scope_module_identities() {
            eval_scope.set_module_identity(name.clone(), identity.clone());
        }
        let base_type_aliases = base_source.scope_type_aliases();
        if !base_type_aliases.is_empty() {
            eval_scope.type_aliases = Arc::new(base_type_aliases.clone());
        }
        // Layer in current scope values (imports, module-level locals, etc.).
        // The same imported module can be field-pruned differently at its
        // definition and use sites. Preserve both partial views so methods
        // retain the classes captured by their definition-site import.
        // A different binding with the same name must not replace a free name
        // used by an inherited entry: those names are lexically bound where
        // the base object was defined, not where it is amended.
        let mut inherited_references = self.body_referenced_roots(base_entries);
        // An inherited annotation also reads the free names in the aliases it
        // reaches. Keep those definition-site bindings when the caller has an
        // unrelated value (or module) of the same name. The reference set also
        // guards recursive aliases while following them transitively.
        let mut pending: Vec<Name> = inherited_references
            .iter()
            .filter(|name| base_type_aliases.contains_key(name.as_ref()))
            .cloned()
            .collect();
        while let Some(name) = pending.pop() {
            if let Some(ty) = base_type_aliases.get(&*name) {
                for root in type_reference_names(ty) {
                    if Arc::make_mut(&mut inherited_references).insert(root.clone()) {
                        pending.push(root);
                    }
                }
            }
        }
        let mut preserved_inherited_bindings = HashSet::default();
        // Resolved once rather than walking each scope's chain per binding.
        let base_identities = eval_scope.flatten_module_identities();
        let current_identities = current_scope.flatten_module_identities();
        // The amendment's captured scope is `current_scope` flattened, plus
        // the `super` binding skipped here.
        for (k, v) in &amendment_captured.values {
            // Inherited entries retain their original parent. The overlay's
            // parent is captured separately in amendment_entry_scope.
            if matches!(&**k, "super" | super::failed::INNER_BINDINGS) {
                continue;
            }
            let (k, v) = (k.clone(), v.clone());
            let same_module = base_identities
                .get(&*k)
                .zip(current_identities.get(&*k))
                .is_some_and(|(base, current)| base == current);
            let value = if same_module {
                // Still the base's own import, so it keeps the base's mark.
                match eval_scope.get(&k) {
                    // The current view adds nothing, so the base's view, which
                    // has every field the inherited entries read, stays.
                    Some(base @ Value::Object(..)) if matches!(v, Value::Object(..)) => {
                        merge_partial_module_values(base, &v).unwrap_or_else(|| base.clone())
                    }
                    Some(base) => merge_partial_module_values(base, &v).unwrap_or(v),
                    None => v,
                }
            } else if inherited_references.contains(&*k) && eval_scope.get(&k).is_some() {
                preserved_inherited_bindings.insert(k.clone());
                continue;
            } else {
                // A use-site binding is not declared in the base's body.
                if eval_scope.declared.contains(&*k) {
                    Arc::make_mut(&mut eval_scope.declared).remove(&*k);
                }
                v
            };
            eval_scope.set_name(k, value);
        }
        // An object of an imported module has no record to keep.
        if base_source
            .scope()
            .contains_key(super::failed::INNER_BINDINGS)
        {
            eval_scope.merge_inner_bindings(
                &amendment_captured.values,
                base_source.scope(),
                |name| preserved_inherited_bindings.contains(name),
            );
        }
        self.poison_lost_members(&mut eval_scope, base_source.scope());
        for (name, identity) in &amendment_captured.module_identities {
            if !preserved_inherited_bindings.contains(name.as_str()) {
                eval_scope.set_module_identity(name.clone(), identity.clone());
            }
        }
        // Preserve definition-site aliases used by inherited entries. Overlay
        // entries are evaluated against `current_scope` separately below.
        for (k, ty) in &amendment_captured.type_aliases {
            if !inherited_references.contains(&**k) || eval_scope.get_type_alias(k).is_none() {
                eval_scope.set_type_alias(k.clone(), Arc::clone(ty));
            }
        }
        // Seed Null for nullable-no-default base properties absent from eval_scope.
        // This ensures `outer.optProp` resolves to Null rather than "field not found"
        // when the property was never assigned a value in the base class or any overlay.
        for entry in base_entries.iter() {
            if let Entry::Property(prop) = entry
                && prop.value.is_none()
                && prop.body.is_none()
                && !has_modifier(&prop.modifiers, Modifier::Local)
                && eval_scope.get(&prop.name).is_none()
                && matches!(prop.type_ann, Some(crate::parser::TypeExpr::Nullable(_)))
            {
                eval_scope.set(&prop.name, Value::Null);
            }
        }

        // Evaluate the merged entries (eval_entries handles locals, classes,
        // and evaluates properties in order with each added to scope)
        let merged: Body = Arc::new(merged);
        eval_scope.receiver_entries = Some(merged.clone());
        let mut result = self.eval_entries_with_lexical_scopes(
            &merged,
            &eval_scope,
            depth + 1,
            Some(&merged_entry_scopes),
            Some(base_source),
            None,
            false,
            None,
        )?;
        if let Value::Object(map, Some(source)) = result {
            let mut source = Arc::unwrap_or_clone(source);
            source.entry_scopes = merged_entry_scopes;
            result = Value::Object(map, Some(Arc::new(source)));
        }
        let assigned_property_names = merged
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(prop) if prop.value.is_some() || prop.body.is_some() => {
                    Some(prop.name.as_ref())
                }
                _ => None,
            })
            .collect::<HashSet<_>>();
        let mut type_failures = IndexMap::new();
        let mut mistyped_overrides = IndexMap::new();
        let mut newly_mistyped = IndexMap::new();
        if let Value::Object(map, source) = &result {
            let mut member_scope: Option<Scope> = None;
            for entry in base_entries.iter() {
                let Entry::Property(prop) = entry else {
                    continue;
                };
                let Some(type_ann) = &prop.type_ann else {
                    continue;
                };
                // A `local` can't be amended, and was checked as it was made.
                if has_modifier(&prop.modifiers, Modifier::Local) {
                    continue;
                }
                if prop.value.is_none()
                    && prop.body.is_none()
                    && !assigned_property_names.contains(prop.name.as_ref())
                    && !map.contains_key(prop.name.as_ref())
                    && ![Modifier::Hidden, Modifier::Abstract]
                        .into_iter()
                        .any(|m| has_modifier(&prop.modifiers, m))
                    && type_lacks_default(type_ann, &eval_scope)
                {
                    type_failures.insert(
                        prop.name.clone(),
                        PoisonedMember {
                            message: undefined_property(prop),
                            rendered: true,
                        },
                    );
                    continue;
                }
                // A member that already failed has no value to check; what the
                // scope holds for it is not its own.
                if !map.contains_key(prop.name.as_ref())
                    && source
                        .as_ref()
                        .and_then(|source| source.poisoned_members.as_ref())
                        .is_some_and(|failed| failed.contains_key(&*prop.name))
                {
                    continue;
                }
                // A name the class declares as a listing alias may mean
                // another type in the amending scope (a class of the same
                // name). The declaring scope resolved it as a listing, so
                // check the value, constraints included, where it was declared.
                let declaring_scope = listing_bound
                    .iter()
                    .find_map(|(name, scope)| (*name == prop.name).then_some(scope));
                let value = map.get(prop.name.as_ref()).or_else(|| {
                    assigned_property_names
                        .contains(prop.name.as_ref())
                        .then(|| {
                            source
                                .as_ref()
                                .and_then(|source| source.scope().get(prop.name.as_ref()))
                        })
                        .flatten()
                });
                let Some(value) = value else {
                    continue;
                };
                // `map` omits hidden members, while an object's saved scope
                // keeps their final values. Both are visible to a property
                // constraint on this instance.
                let add_members = |members: &mut Scope| {
                    if let Some(source) = source {
                        let object_scope = source.scope();
                        for name in &source.evaluated_properties {
                            if let Some(value) = object_scope.get(&**name) {
                                members.set(name, value.clone());
                            }
                        }
                        // A `local` member is read by the constraint too.
                        for entry in source.entries.iter() {
                            if let Entry::Property(local) = entry
                                && has_modifier(&local.modifiers, Modifier::Local)
                                && let Some(value) = object_scope.get(&*local.name)
                            {
                                members.set(&local.name, value.clone());
                            }
                        }
                    }
                    for (name, value) in map.iter() {
                        members.set_name(Arc::clone(name), value.clone());
                    }
                    // A failed member has no value; the class default must
                    // not stand in for it.
                    if let Some(failed) = source
                        .as_ref()
                        .and_then(|source| source.poisoned_members.as_deref())
                    {
                        for (name, member) in failed {
                            if !map.contains_key(&**name) {
                                members.poison(name.clone(), member.message.clone());
                            }
                        }
                    }
                };
                // The declaring scope supplies types and aliases; the final
                // members of this instance win over its saved values.
                let declared_scope = declaring_scope.map(|declaring| {
                    let mut members = declaring.child();
                    add_members(&mut members);
                    members
                });
                let check_scope: &Scope = if let Some(declared) = &declared_scope {
                    declared
                } else if type_has_constraint(type_ann, &eval_scope) {
                    member_scope.get_or_insert_with(|| {
                        let mut members = eval_scope.child();
                        add_members(&mut members);
                        members
                    })
                } else {
                    &eval_scope
                };
                if !type_is_runtime_checkable(type_ann, check_scope) {
                    continue;
                }
                let failure = match self.eval_type_check(value, type_ann, check_scope, depth + 1) {
                    Ok(true) => None,
                    Ok(false) => {
                        let mut mismatch = self.type_mismatch_message(
                            type_ann,
                            value,
                            Some(&prop.name),
                            check_scope,
                        );
                        // The value is wrong, not the declaration.
                        let assigned = self
                            .value_at(unlifted_overlay, &prop.name)
                            .or_else(|| self.base_value_at(base_source, &prop.name))
                            .unwrap_or_else(|| prop.at.clone());
                        mismatch.locate(assigned.location());
                        Some(mismatch)
                    }
                    // A constraint that reads a failed member fails with it.
                    Err(Error::Eval(message))
                        if super::failed::is_deferrable_member_failure(&message) =>
                    {
                        Some(message)
                    }
                    Err(error) => return Err(error),
                };
                if let Some(message) = failure {
                    // So does one an earlier amendment assigned, which
                    // was put back to be evaluated again.
                    // A value no assignment gives, as from a generator,
                    // cannot be replayed and only keeps its failure.
                    let inherited = !overlay_assigned_properties.contains(prop.name.as_ref())
                        && last_assignment(base_entries, &prop.name).is_some();
                    let failed_before = base_source
                        .poisoned_members
                        .as_deref()
                        .is_some_and(|failed| failed.contains_key(&*prop.name));
                    if assigns(written_overlay, &prop.name) || (inherited && failed_before) {
                        mistyped_overrides.insert(prop.name.clone(), message);
                        continue;
                    }
                    if inherited {
                        newly_mistyped.insert(prop.name.clone(), message.clone());
                    }
                    type_failures.insert(
                        prop.name.clone(),
                        PoisonedMember {
                            message,
                            rendered: !has_modifier(&prop.modifiers, Modifier::Hidden),
                        },
                    );
                }
            }
        }
        // An inherited member that only now fails its check may fail because
        // of an assignment above: that one is replayed first, which checks it
        // again.
        if mistyped_overrides.is_empty() {
            mistyped_overrides = newly_mistyped;
        }
        // Pkl checks an assigned value only when the property is read. Evaluate
        // again with each mistyped assignment failing, so that the members
        // reading it fail with it.
        if !mistyped_overrides.is_empty() {
            let failing = fail_mistyped_overrides(written_overlay, &mistyped_overrides);
            // An inherited assignment is replaced where it is, so that it
            // keeps the scope it was written in.
            let mut failing_base = Arc::clone(base_source);
            for (name, message) in &mistyped_overrides {
                if assigns(written_overlay, name) {
                    continue;
                }
                if let Some((index, prop)) = last_assignment(base_entries, name) {
                    let source = Arc::make_mut(&mut failing_base);
                    Arc::make_mut(&mut source.entries)[index] =
                        Entry::Property(Arc::new(failed_property(prop, message)));
                }
            }
            let replayed =
                self.eval_amended_object(base_map, &failing_base, &failing, current_scope, depth)?;
            return Ok(restore_assignments(replayed, &result, &mistyped_overrides));
        }
        // An amendment that now gives a member its value ends its earlier
        // undefined state.
        let has_stale_undefined = |source: &ObjectSource, map: &ObjectMap| {
            source.poisoned_members.as_deref().is_some_and(|members| {
                members.iter().any(|(name, member)| {
                    map.contains_key(&**name) && member.message.ends_with(UNDEFINED_SUFFIX)
                })
            })
        };
        if (!type_failures.is_empty()
            || matches!(&result, Value::Object(map, Some(source)) if has_stale_undefined(source, map)))
            && let Value::Object(map, Some(source)) = result
        {
            let rendered = type_failures.values().any(|member| member.rendered);
            self.rendered_member_failed |= rendered;
            // `==` and hashing look for failed members only once one is seen.
            self.failed_seen |= rendered;
            let mut source = Arc::unwrap_or_clone(source);
            let mut poisoned = source
                .poisoned_members
                .as_deref()
                .cloned()
                .unwrap_or_default();
            poisoned.retain(|name, member| {
                !(map.contains_key(&**name) && member.message.ends_with(UNDEFINED_SUFFIX))
            });
            poisoned.extend(type_failures);
            source.poisoned_members = Some(Arc::new(poisoned));
            result = Value::Object(map, Some(Arc::new(source)));
        }
        // A `Dynamic` made from a typed object has no body that would fail
        // again, so a failed member it keeps lasts until something assigns it.
        if base_source.kind == ObjectKind::Dynamic
            && let Some(failed) = &base_source.poisoned_members
            && let Value::Object(map, Some(source)) = &mut result
        {
            let kept: Vec<_> = failed
                .iter()
                .filter(|(name, _)| {
                    !map.contains_key(&***name)
                        // A body evaluated again may now give it a value.
                        && !source.evaluated_properties.contains(*name)
                        // A `local` of the same name overrides nothing.
                        && !overlay_entries.iter().any(|entry| {
                            matches!(entry, Entry::Property(prop)
                                if prop.name == **name
                                    && (prop.value.is_some() || prop.body.is_some())
                                    && !has_modifier(&prop.modifiers, Modifier::Local))
                        })
                })
                .collect();
            if !kept.is_empty() {
                let source = Arc::make_mut(source);
                let mut poisoned = source
                    .poisoned_members
                    .as_deref()
                    .cloned()
                    .unwrap_or_default();
                for (name, member) in kept {
                    self.rendered_member_failed |= member.rendered;
                    self.failed_seen |= member.rendered;
                    poisoned
                        .entry(name.clone())
                        .or_insert_with(|| member.clone());
                }
                source.poisoned_members = Some(Arc::new(poisoned));
            }
        }
        // Amending an object preserves its class identity (so `is Foo` and
        // output converters still match). eval_entries does not know the base
        // type, so re-tag the result here.
        match (object_type_metadata(base_source), result) {
            (Some(base_type), Value::Object(map, Some(src))) => {
                let mut new_src = Arc::unwrap_or_clone(src);
                new_src.type_name = Some(base_type.name);
                new_src.type_identity = base_type.identity;
                new_src.parent_type_names = base_type.parent_names;
                new_src.parent_type_identities = base_type.parent_identities;
                new_src.prototype = prototype;
                // An instance of a closed class stays closed when amended.
                new_src.is_open = base_source.is_open;
                Ok(Value::Object(map, Some(Arc::new(new_src))))
            }
            // An amended `Dynamic` is still a `Dynamic`, not a `Mapping`.
            (None, Value::Object(map, Some(src)))
                if base_source.kind == ObjectKind::Dynamic && src.kind == ObjectKind::Object =>
            {
                let mut new_src = Arc::unwrap_or_clone(src);
                new_src.kind = ObjectKind::Dynamic;
                Ok(Value::Object(map, Some(Arc::new(new_src))))
            }
            // An amended mapping is still a mapping.
            (None, Value::Object(map, Some(src)))
                if base_source.kind == ObjectKind::Mapping && src.kind != ObjectKind::Mapping =>
            {
                let mut new_src = Arc::unwrap_or_clone(src);
                new_src.kind = ObjectKind::Mapping;
                Ok(Value::Object(map, Some(Arc::new(new_src))))
            }
            (_, other) => Ok(other),
        }
    }

    /// Amend a class default without re-evaluating every unchanged member.
    ///
    /// Typed Mapping entries commonly start from the same class template. If
    /// an overlay consists exclusively of direct replacements and neither the
    /// overlay nor an unchanged base property reads a replaced member, the
    /// already-evaluated defaults are still valid. Reusing them avoids a full
    /// class reconstruction per mapping entry while preserving the source
    /// metadata needed for later amendments. Anything that could require late
    /// binding stays on the complete `eval_amended_object` path below.
    pub(super) fn try_eval_simple_class_amendment(
        &mut self,
        base_map: &Arc<ObjectMap>,
        base_source: &Arc<ObjectSource>,
        overlay_entries: &[Entry],
        current_scope: &Scope,
        depth: usize,
    ) -> Result<Option<Value>> {
        let static_default = |expr: &Expr| {
            matches!(
                expr,
                Expr::Null | Expr::Bool(_) | Expr::Int(_) | Expr::Float(_) | Expr::String(_)
            ) || matches!(
                expr,
                Expr::New(Some(name), body, _) if (name == "Mapping" || name == "Map") && body.is_empty()
            ) || matches!(
                expr,
                Expr::Call(callee, args)
                    if args.is_empty()
                        && matches!(callee.as_ref(), Expr::Ident(name)
                            if matches!(name.as_str(), "List" | "Listing" | "Set" | "Map"))
            )
        };
        let reusable_default = |prop: &Property| {
            prop.value.as_ref().is_some_and(static_default)
                || (prop.value.is_none()
                    && matches!(prop.type_ann, Some(crate::parser::TypeExpr::Nullable(_))))
        };
        if base_source.kind != ObjectKind::Class
            || base_source.is_abstract
            || overlay_entries.is_empty()
            || base_source.entries.iter().any(|entry| {
                !matches!(entry, Entry::Property(prop)
                        if prop.modifiers.is_empty()
                            && prop.body.is_none()
                            && reusable_default(prop))
            })
        {
            return Ok(None);
        }

        // Property annotations belong to the definition site of the class.
        // An imported class's aliases and sibling classes may not be visible
        // in the scope that amends one of its instances.
        let type_scope = definition_type_scope(base_source);

        let base_properties = base_source
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| match entry {
                Entry::Property(prop) if !has_modifier(&prop.modifiers, Modifier::Local) => {
                    Some((prop.name.as_ref(), (index, Arc::clone(prop))))
                }
                _ => None,
            })
            .collect::<HashMap<_, _>>();
        let mut overlays = IndexMap::new();
        for entry in overlay_entries {
            let Entry::Property(prop) = entry else {
                return Ok(None);
            };
            if prop.is_method
                || !prop.modifiers.is_empty()
                || prop.type_ann.is_some()
                || prop.value.is_none()
                || prop.body.is_some()
                || overlays.contains_key(prop.name.as_ref())
            {
                return Ok(None);
            }
            let Some((_, base_prop)) = base_properties.get(prop.name.as_ref()) else {
                return Ok(None);
            };
            if let Some(message) = immutable_member_error(prop, base_prop) {
                return Err(Error::eval(message));
            }
            overlays.insert(prop.name.as_ref(), Arc::clone(prop));
        }
        if overlays.is_empty()
            || base_source.entries.iter().any(|entry| match entry {
                Entry::Property(prop) => {
                    prop.type_ann
                        .as_ref()
                        .is_some_and(|ty| type_has_constraint(ty, &type_scope))
                        || (!overlays.contains_key(prop.name.as_ref())
                            && property_reference_names(prop).iter().any(|name| {
                                &**name == DYNAMIC_SIBLING_REF
                                    || overlays.contains_key(name.as_ref())
                            }))
                }
                _ => true,
            })
            || overlay_entries.iter().any(|entry| {
                property_reference_names(match entry {
                    Entry::Property(prop) => prop,
                    _ => unreachable!("overlay entries were checked above"),
                })
                .iter()
                .any(|name| {
                    &**name == "this"
                        || &**name == "super"
                        || &**name == "outer"
                        || &**name == DYNAMIC_SIBLING_REF
                        || base_properties.contains_key(name.as_ref())
                })
            })
        {
            return Ok(None);
        }

        let overlay_scope = Arc::new(capture_scope(current_scope));
        let mut map = (**base_map).clone();
        let mut source = (**base_source).clone();
        let entries = Arc::make_mut(&mut source.entries);
        let entry_scopes = &mut source.entry_scopes;
        entry_scopes.resize(entries.len(), None);
        for (name, overlay) in overlays {
            let (index, base_prop) = base_properties
                .get(name)
                .expect("eligible overlay has a base property");
            let mut prop = (*overlay).clone();
            prop.type_ann = base_prop.type_ann.clone();
            if has_modifier(&base_prop.modifiers, Modifier::Hidden) {
                prop.modifiers.push(Modifier::Hidden);
            }
            let value = match self.eval_property(&prop, current_scope, depth) {
                Ok(value) => value.expect("valued overlay properties evaluate to a value"),
                // The full evaluation keeps the failure on the member.
                Err(Error::Eval(message))
                    if super::failed::is_deferrable_member_failure(&message) =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
            match self.check_declared_property_type(&prop, &value, &type_scope, depth) {
                Ok(()) => {}
                Err(Error::Eval(message))
                    if super::failed::is_deferrable_member_failure(&message) =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
            map.insert(prop.name.clone(), value);
            entries[*index] = Entry::Property(Arc::new(prop));
            entry_scopes[*index] = Some(Arc::clone(&overlay_scope));
        }
        source.kind = ObjectKind::Object;
        source.prototype = base_source.prototype.clone().or_else(|| {
            Some(Value::Object(
                Arc::clone(base_map),
                Some(Arc::clone(base_source)),
            ))
        });
        Ok(Some(Value::Object(Arc::new(map), Some(Arc::new(source)))))
    }

    pub(super) fn eval_object_body_over_template(
        &mut self,
        template_map: &Arc<ObjectMap>,
        template_src: &Arc<ObjectSource>,
        explicit_map: &ObjectMap,
        body: &[Entry],
        scope: &Scope,
        depth: usize,
    ) -> Result<Value> {
        // This template combines already-evaluated type and explicit defaults.
        // Its original source describes only the type default, so retain the
        // explicit values as source bindings before applying the entry body.
        // Keep untouched class expressions for late binding to entry overrides.
        let mut source = (**template_src).clone();
        for key in explicit_map.keys() {
            let Some(value) = template_map.get(key) else {
                continue;
            };
            let binding = format!("\0mapping_template:{key}");
            source
                .captured
                .parts_mut()
                .values
                .insert(binding.as_str().into(), value.clone());
            let mut replaced = false;
            for (index, entry) in Arc::make_mut(&mut source.entries).iter_mut().enumerate() {
                if let Entry::Property(prop) = entry
                    && *prop.name == **key
                    && !has_modifier(&prop.modifiers, Modifier::Local)
                {
                    let prop = Arc::make_mut(prop);
                    prop.value = Some(Expr::Ident(binding.as_str().into()));
                    prop.body = None;
                    if let Some(entry_scope) = source.entry_scopes.get_mut(index) {
                        *entry_scope = None;
                    }
                    replaced = true;
                }
            }
            if !replaced {
                Arc::make_mut(&mut source.entries).push(Entry::Property(Arc::new(Property {
                    at: Default::default(),
                    annotations: Vec::new(),
                    doc: None,
                    modifiers: Vec::new(),
                    name: key.clone(),
                    type_ann: None,
                    value: Some(Expr::Ident(binding.into())),
                    body: None,
                    is_method: false,
                })));
                source.entry_scopes.resize(source.entries.len(), None);
            }
            source.body_members.insert(nm(key));
        }
        self.eval_amended_object(template_map, &Arc::new(source), body, scope, depth)
    }

    /// Replace each member predicate (`[[cond]] body`) of an amendment of a
    /// `Dynamic` object's elements by an entry per element it matches.
    /// The condition sees the element as `this`, and an object element's
    /// members by name.
    fn expand_member_predicates(
        &mut self,
        base: &Value,
        entries: &Body,
        scope: &Scope,
        depth: usize,
    ) -> Result<Body> {
        let Value::List(items) = base else {
            return Err(member_predicates_unsupported());
        };
        if !matches!(items.kind(), ListKind::Dynamic | ListKind::Listing) {
            return Err(member_predicates_unsupported());
        }
        let mut expanded = Vec::with_capacity(entries.len());
        // An index the amendment defines twice, by `[0]` and a predicate or by
        // two predicates, is a conflicting override.
        let mut defined: std::collections::HashSet<i64> = std::collections::HashSet::new();
        for entry in entries.iter() {
            if let Entry::DynProperty(index, _) = entry {
                // An index written as an expression, such as `[1 - 1]`, counts
                // by its value; one that fails is reported where it is defined.
                let index = match index {
                    Expr::Int(index) => Some(*index),
                    other => match self.eval_expr(other, scope, depth + 1) {
                        Ok(Value::Int(index)) => Some(index),
                        _ => None,
                    },
                };
                if let Some(index) = index
                    && !defined.insert(index)
                {
                    return Err(Error::eval(format!(
                        "Duplicate definition of member `{index}`."
                    )));
                }
            }
        }
        for entry in entries.iter() {
            let Entry::Predicate(cond, value) = entry else {
                expanded.push(entry.clone());
                continue;
            };
            let read: Vec<&str> = LISTING_PROPERTIES
                .iter()
                .copied()
                .filter(|name| !scope.is_declared(name) && expr_mentions(cond, *name))
                .collect();
            for (index, item) in items.iter().enumerate() {
                let mut cond_scope = scope.child();
                if let Value::Object(map, _) = item {
                    for (key, member) in map.iter() {
                        cond_scope.set(key, member.clone());
                    }
                }
                cond_scope.set("this", item.clone());
                if matches!(item, Value::List(_)) {
                    bind_listing_receiver(&mut cond_scope, item, &read);
                }
                if expect_bool(&self.eval_expr(cond, &cond_scope, depth + 1)?)? {
                    if !defined.insert(index as i64) {
                        return Err(Error::eval(format!(
                            "Duplicate definition of member `{index}`."
                        )));
                    }
                    expanded.push(Entry::DynProperty(Expr::Int(index as i64), value.clone()));
                }
            }
        }
        Ok(Arc::new(expanded))
    }

    /// Evaluate a `Mapping` default with amendments layered on it
    /// (`new Mapping<K, A> { ... } + { ... }`), typing the default by the
    /// declared type `ty` before each layer is applied. The default keeps its
    /// own entry template; the declared value types are only added to what
    /// its entries may be.
    pub(super) fn eval_declared_mapping_amendment(
        &mut self,
        expr: &Expr,
        ty: &crate::parser::TypeExpr,
        scope: &Scope,
        depth: usize,
    ) -> Result<Value> {
        let Expr::Binop(BinOp::Add, left, right) = expr else {
            return self.eval_expr(expr, scope, depth);
        };
        let Some((overlay_entries, layers)) = peel_overlay_body(right) else {
            return self.eval_expr(expr, scope, depth);
        };
        let mut base = if matches!(**left, Expr::Binop(BinOp::Add, ..)) {
            self.eval_declared_mapping_amendment(left, ty, scope, depth + 1)?
        } else {
            self.eval_expr(left, scope, depth + 1)?
        };
        // A declared alias of a `Mapping` is read where the declaration is.
        let resolved = match ty {
            crate::parser::TypeExpr::Named(_) => resolve_collection_type(ty, scope, 0),
            _ => None,
        };
        apply_mapping_type_annotation(&mut base, Some(resolved.as_ref().unwrap_or(ty)), scope);
        let overlay_scope = self.eval_local_layers(&layers, scope, depth)?;
        let scope = overlay_scope.as_ref().unwrap_or(scope);
        self.eval_value_amendment(base, overlay_entries, scope, depth)
    }

    pub(super) fn eval_value_amendment(
        &mut self,
        base: Value,
        overlay_entries: &Body,
        scope: &Scope,
        depth: usize,
    ) -> Result<Value> {
        if overlay_entries
            .iter()
            .any(|entry| matches!(entry, Entry::Predicate(..)))
        {
            let expanded = self.expand_member_predicates(&base, overlay_entries, scope, depth)?;
            return self.eval_value_amendment(base, &expanded, scope, depth);
        }
        // Entries keyed by an index of an element-only `Dynamic` replace or
        // amend that element.
        if let Value::List(items) = &base
            && items.kind() == ListKind::Dynamic
            && overlay_entries
                .iter()
                .any(|entry| matches!(entry, Entry::DynProperty(key, _) if !matches!(key, Expr::String(_))))
        {
            // The amendment's `local`s and `super` are visible to its entries.
            let mut amend_scope = scope.child();
            amend_scope.set("super", base.clone());
            for entry in overlay_entries.iter() {
                // Only `local`s: other properties are evaluated with the
                // amended object as `this` further on.
                if let Entry::Property(prop) = entry
                    && has_modifier(&prop.modifiers, Modifier::Local)
                    && let Some(expr) = &prop.value
                {
                    let value = self.eval_expr(expr, &amend_scope, depth + 1)?;
                    bind_listing_member(&mut amend_scope, prop, value);
                }
            }
            let mut elements = items.clone();
            let mut rest = Vec::new();
            let mut replaced = false;
            for entry in overlay_entries.iter() {
                let mut index = None;
                if let Entry::DynProperty(key, _) = entry
                    && !matches!(key, Expr::String(_))
                {
                    match self.eval_expr(key, &amend_scope, depth + 1) {
                        Ok(Value::Int(i)) => {
                            index = usize::try_from(i).ok().filter(|i| *i < items.len());
                        }
                        Ok(_) => {}
                        // A key that reads a sibling property is not known yet:
                        // leave it to the object path, which binds them. Any
                        // other failure is final, so it does not run twice.
                        Err(Error::Eval(message))
                            if is_missing_name_error(&message) => {}
                        Err(err) => return Err(err),
                    }
                }
                if let Entry::DynProperty(_, value) = entry
                    && let Some(index) = index
                {
                    let current = elements[index].clone();
                    let updated = match value {
                        Expr::ObjectBody(body) => {
                            self.eval_value_amendment(current, body, &amend_scope, depth + 1)?
                        }
                        _ => self.eval_expr(value, &amend_scope, depth + 1)?,
                    };
                    elements.make_mut()[index] = updated;
                    replaced = true;
                } else {
                    rest.push(entry.clone());
                }
            }
            if replaced {
                let base = Value::List(elements);
                if rest.is_empty() {
                    return Ok(base);
                }
                // What is left names no element, so it cannot come back here.
                return self.eval_value_amendment(base, &Arc::new(rest), scope, depth);
            }
        }
        if let Value::Object(_, Some(source)) = &base
            && source.kind != ObjectKind::Class
            && reflect::is_external_class(source)
        {
            return Err(Error::eval(format!(
                "Cannot instantiate, or amend an instance of, external class `{}`.",
                pkl_class_name(&base)
            )));
        }
        // Amending an abstract module's object instantiates it.
        if let Value::Object(_, Some(source)) = &base
            && source.is_abstract
            && source.type_name.is_none()
        {
            return Err(Error::eval(format!(
                "Cannot instantiate abstract class `{}`.",
                source.type_identity.as_deref().unwrap_or_default()
            )));
        }
        if let Some(amended) = self.amend_module_value(&base, overlay_entries, scope, depth) {
            return amended;
        }
        // `(Mapping) { ... }`, `(Listing) { ... }` and `(Dynamic) { ... }` amend an empty one.
        if let Value::Object(_, Some(source)) = &base
            && source.kind == ObjectKind::Class
            && let Some(class @ ("Mapping" | "Listing" | "Dynamic")) = source
                .type_identity
                .as_deref()
                .and_then(|identity| identity.strip_prefix("pkl:base#"))
            && let Some(empty) = empty_mapping_or_listing(class)
        {
            return self.eval_value_amendment(empty, overlay_entries, scope, depth);
        }
        if let Value::Object(_, Some(source)) = &base
            && let Some(class) = self.amendable_stdlib_class(source)?
        {
            return self.eval_value_amendment(class, overlay_entries, scope, depth);
        }
        // A standard library class value (`Duration`, `1.getClass()`) is an
        // external class's value: it has no members to amend.
        if let Value::Object(_, Some(source)) = &base
            && source.kind == ObjectKind::Class
            && let Some(class) = source
                .type_identity
                .as_deref()
                .and_then(|identity| identity.strip_prefix("pkl:base#"))
        {
            return Err(Error::eval(format!(
                "Cannot instantiate, or amend an instance of, external class `{class}`."
            )));
        }
        if let Value::Lambda(params, ..) = &base {
            return Ok(amended_function(
                params.len(),
                base.clone(),
                overlay_entries,
                scope,
            ));
        }
        if let Value::Null | Value::Int(_) | Value::Float(_) | Value::Bool(_) | Value::String(_) =
            base
        {
            return Err(Error::eval(format!(
                "Cannot instantiate, or amend an instance of, external class `{}`.",
                value_type_name(&base)
            )));
        }
        if let Value::Object(base_map, Some(base_src)) = &base
            && base_src.kind == ObjectKind::Mapping
        {
            check_no_elements(base_src, overlay_entries)?;
            let defines_members = body_has(overlay_entries, &|entry| {
                matches!(entry, Entry::Spread(_))
                    || matches!(entry, Entry::Property(prop) if &*prop.name == "default")
            });
            // A body that amends an existing object entry amends it member
            // by member, which the general path (replacing whatever the body
            // redefines) does not. A computed key is not evaluated here (its
            // bindings do not exist yet), so it counts when the mapping holds
            // any entry that member-wise amendment matters for: an object or
            // a `Listing`, but not an element-only `Dynamic`.
            let amendable = |value: &Value| match value {
                Value::Object(_, Some(_)) => true,
                Value::List(items) => matches!(items.kind(), ListKind::Listing),
                _ => false,
            };
            let amends_entry = body_has(overlay_entries, &|entry| match entry {
                Entry::DynProperty(Expr::String(key), Expr::ObjectBody(_)) => {
                    base_map.get(&**key).is_some_and(amendable)
                }
                Entry::DynProperty(_, Expr::ObjectBody(_)) => base_map.values().any(amendable),
                _ => false,
            });
            let needs_mapping_evaluation = defines_members || amends_entry;
            if !base_src.is_metadata_only() || !needs_mapping_evaluation {
                // Unannotated mapping entries with bodies still use the general
                // amendment path, which preserves Listing-shaped entry bodies.
            } else {
                let (inherited_scope, mut amendment_scope) =
                    mapping_amendment_scopes(self, base_src, scope);
                amendment_scope.set("super", base.clone());
                let mut receiver_entries = base_map
                    .keys()
                    .map(|key| Entry::DynProperty(Expr::String(Arc::clone(key)), Expr::Null))
                    .collect::<Vec<_>>();
                receiver_entries.extend_from_slice(overlay_entries);
                amendment_scope.receiver_entries = Some(Arc::new(receiver_entries));
                let value_type_defaults = base_src
                    .mapping_value_types
                    .iter()
                    .filter_map(|name| {
                        let name = mapping_value_type_base(name);
                        resolve_dotted(&inherited_scope, name)
                            .map(|value| (name.to_string(), value))
                    })
                    .collect::<Vec<_>>();
                let inherited_default =
                    self.find_default_template(&base_src.entries, &inherited_scope, depth)?;
                let mut amended = ObjectMap::default();
                self.eval_mapping_entries_with_type_default(
                    &base_src.entries,
                    &inherited_scope,
                    depth,
                    &mut amended,
                    &value_type_defaults,
                    &base_src.mapping_value_types,
                    MappingInheritedDefault::default(),
                )?;
                amended.extend(
                    base_map
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone())),
                );
                self.eval_mapping_entries_with_type_default(
                    overlay_entries,
                    &amendment_scope,
                    depth,
                    &mut amended,
                    &value_type_defaults,
                    &base_src.mapping_value_types,
                    MappingInheritedDefault {
                        value: inherited_default,
                        entries: find_default_body_entries(&base_src.entries),
                    },
                )?;
                // A metadata-only Mapping has no entries of its own, so this
                // specialized first amendment must retain the overlay as its
                // future source. Otherwise a later ordinary amendment loses
                // an introduced `default` (and any captured bindings it uses).
                // An amendment that only amends entries stays metadata-only:
                // its values are all in the map, which rebuilding from the
                // overlay would drop.
                if !defines_members {
                    return Ok(Value::Object(Arc::new(amended), Some(Arc::clone(base_src))));
                }
                let mut source = Arc::unwrap_or_clone(Arc::clone(base_src));
                source.entries = base_src
                    .entries
                    .iter()
                    .cloned()
                    .chain(overlay_entries.iter().cloned())
                    .collect::<Vec<_>>()
                    .into();
                source.captured = SourceScope::lazy(scope, Vec::new(), Vec::new());
                return Ok(Value::Object(Arc::new(amended), Some(Arc::new(source))));
            }
        }
        // Values of external classes have no members to amend.
        let external_class = match &base {
            Value::List(items) if items.kind() == ListKind::List => Some("List"),
            Value::List(items) if items.kind() == ListKind::Set => Some("Set"),
            _ => None,
        };
        if let Some(class) = external_class {
            return Err(Error::eval(format!(
                "Cannot instantiate, or amend an instance of, external class `{class}`."
            )));
        }
        if let Value::List(existing) = &base
            && existing.kind() == ListKind::Dynamic
            && entries_define_members(overlay_entries)
        {
            // Members make an element-only `Dynamic` one with both, which
            // keeps its elements ahead of the amendment's.
            // The elements enter the body as a spread of a bound variable, so
            // a later amendment, which re-evaluates the body, still has them.
            let mut body_scope = scope.child();
            body_scope.set("super", base.clone());
            body_scope.set(ELEMENTS, base.clone());
            let mut entries = vec![Entry::Spread(Expr::Ident(ELEMENTS.into()))];
            entries.extend(overlay_entries.iter().cloned());
            let amended = self.eval_entries(&Arc::new(entries), &body_scope, depth + 1)?;
            return Ok(match amended {
                Value::Object(map, Some(source)) => {
                    let mut source = Arc::unwrap_or_clone(source);
                    source.kind = ObjectKind::Dynamic;
                    Value::Object(map, Some(Arc::new(source)))
                }
                other => other,
            });
        }
        if let Value::List(existing) = base {
            if overlay_entries.iter().any(|entry| {
                matches!(entry, Entry::Property(prop)
                    if &*prop.name != "default" && !has_modifier(&prop.modifiers, Modifier::Local))
            }) {
                return Err(Error::Eval(
                    "Object of type `Listing` cannot have a property (other than `default`)."
                        .into(),
                ));
            }
            let elem_class = existing.elem_class().cloned();
            return Ok(Value::List(self.eval_listing_body(
                Some(existing),
                overlay_entries,
                scope,
                depth,
                elem_class,
            )?));
        }
        if let Value::Object(base_map, Some(base_src)) = &base
            && !base_src.is_metadata_only()
            && !base_src.is_parsed_json
        {
            check_no_elements(base_src, overlay_entries)?;
            let has_mapping_default = base_src
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Property(prop) if &*prop.name == "default"));
            if !base_src.mapping_value_types.is_empty()
                || (base_src.kind == ObjectKind::Mapping && has_mapping_default)
            {
                let (inherited_scope, mut amendment_scope) =
                    mapping_amendment_scopes(self, base_src, scope);
                amendment_scope.set("super", base.clone());
                let mut receiver_entries = base_map
                    .keys()
                    .map(|key| Entry::DynProperty(Expr::String(Arc::clone(key)), Expr::Null))
                    .collect::<Vec<_>>();
                receiver_entries.extend_from_slice(overlay_entries);
                amendment_scope.receiver_entries = Some(Arc::new(receiver_entries));
                let value_type_defaults = base_src
                    .mapping_value_types
                    .iter()
                    .filter_map(|name| {
                        let name = mapping_value_type_base(name);
                        resolve_dotted(&inherited_scope, name)
                            .map(|value| (name.to_string(), value))
                    })
                    .collect::<Vec<_>>();
                let inherited_default =
                    self.find_default_template(&base_src.entries, &inherited_scope, depth)?;
                let mut amended = ObjectMap::default();
                self.eval_mapping_entries_with_type_default(
                    &base_src.entries,
                    &inherited_scope,
                    depth,
                    &mut amended,
                    &value_type_defaults,
                    &base_src.mapping_value_types,
                    MappingInheritedDefault::default(),
                )?;
                if let Value::Object(existing_map, _) = &base {
                    amended.extend(existing_map.iter().map(|(k, v)| (k.clone(), v.clone())));
                }
                let applied_default = self.rebase_entries_on_amended_default(
                    base_src,
                    overlay_entries,
                    &inherited_scope,
                    &amendment_scope,
                    &value_type_defaults,
                    inherited_default.clone(),
                    depth,
                    &mut amended,
                )?;
                self.eval_mapping_entries_with_type_default(
                    overlay_entries,
                    &amendment_scope,
                    depth,
                    &mut amended,
                    &value_type_defaults,
                    &base_src.mapping_value_types,
                    MappingInheritedDefault {
                        value: inherited_default,
                        entries: find_default_body_entries(&base_src.entries),
                    },
                )?;
                // The mapping's default is now the one just applied; a later
                // amendment compares its entries against it.
                let source = match applied_default {
                    Some(default) => {
                        let replaced: HashSet<&str> = overlay_entries
                            .iter()
                            .filter_map(|entry| match entry {
                                Entry::DynProperty(Expr::String(key), value)
                                    if !matches!(value, Expr::ObjectBody(_)) =>
                                {
                                    Some(&**key)
                                }
                                _ => None,
                            })
                            .collect();
                        // A replaced entry is saved as its evaluated value, so
                        // later replays neither rebuild the discarded body nor
                        // let other entries read a placeholder. Other values are
                        // blanked only if no entry reads its siblings.
                        let reads_siblings = {
                            let refs = property_reference_names(&Property {
                                at: Default::default(),
                                annotations: Vec::new(),
                                doc: None,
                                modifiers: Vec::new(),
                                name: "".into(),
                                type_ann: None,
                                value: None,
                                body: Some(base_src.entries.clone()),
                                is_method: false,
                            });
                            ["this", "module", DYNAMIC_SIBLING_REF]
                                .iter()
                                .any(|name| refs.contains(*name))
                        };
                        let mut replayable = true;
                        let entries: Vec<Entry> = base_src
                            .entries
                            .iter()
                            .map(|entry| match entry {
                                Entry::Property(prop) if &*prop.name == "default" => {
                                    Entry::Property(default.clone())
                                }
                                Entry::DynProperty(key @ Expr::String(name), _)
                                    if replaced.contains(&**name) =>
                                {
                                    let literal = match amended.get(&**name) {
                                        Some(Value::Null) => Some(Expr::Null),
                                        Some(Value::Bool(b)) => Some(Expr::Bool(*b)),
                                        Some(Value::Int(n)) => Some(Expr::Int(*n)),
                                        Some(Value::Float(f)) => Some(Expr::Float(*f)),
                                        Some(Value::String(text)) => {
                                            Some(Expr::String(Arc::clone(text)))
                                        }
                                        _ => None,
                                    };
                                    replayable &= literal.is_some() || !reads_siblings;
                                    Entry::DynProperty(key.clone(), literal.unwrap_or(Expr::Null))
                                }
                                entry => entry.clone(),
                            })
                            .collect();
                        if replayable {
                            let mut source = Arc::unwrap_or_clone(Arc::clone(base_src));
                            source.entries = entries.into();
                            Arc::new(source)
                        } else {
                            // The replaced entries cannot be saved, but the
                            // default still is.
                            let mut source = Arc::unwrap_or_clone(Arc::clone(base_src));
                            source.entries = base_src
                                .entries
                                .iter()
                                .map(|entry| match entry {
                                    Entry::Property(prop) if &*prop.name == "default" => {
                                        Entry::Property(default.clone())
                                    }
                                    entry => entry.clone(),
                                })
                                .collect::<Vec<_>>()
                                .into();
                            Arc::new(source)
                        }
                    }
                    None => Arc::clone(base_src),
                };
                return Ok(Value::Object(Arc::new(amended), Some(source)));
            }
            return self.eval_amended_object(base_map, base_src, overlay_entries, scope, depth);
        }
        let mut amendment_scope = scope.child();
        if let Value::Object(existing, _) = &base {
            for (name, value) in existing.iter() {
                amendment_scope.set(name, value.clone());
            }
            amendment_scope.set("super", base.clone());
        }
        let overlay = self.eval_entries(overlay_entries, &amendment_scope, depth + 1)?;
        Ok(merge_values(base, overlay))
    }

    /// An amendment that assigns a new `default` also applies it to the
    /// entries the base declared without a value of their own: pkl builds
    /// those entries from the final default. This runs before the amendment's
    /// own entries, so one that amends a base entry sees the rebuilt value.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn rebase_entries_on_amended_default(
        &mut self,
        base_src: &ObjectSource,
        overlay_entries: &Body,
        inherited_scope: &Scope,
        amendment_scope: &Scope,
        value_type_defaults: &[(String, Value)],
        old_default: Option<Value>,
        depth: usize,
        amended: &mut ObjectMap,
    ) -> Result<Option<Arc<Property>>> {
        let assigned_default = overlay_entries.iter().find_map(|entry| match entry {
            Entry::Property(prop)
                if &*prop.name == "default"
                    && (prop.value.is_some() || prop.body.is_some())
                    && !has_modifier(&prop.modifiers, Modifier::Local) =>
            {
                Some(prop.clone())
            }
            _ => None,
        });
        // Only a base made of a `default` and literal-key entries is rebuilt:
        // locals, generators and computed keys are left as they were.
        let plain_base = base_src.entries.iter().all(|entry| match entry {
            Entry::Property(prop) => {
                &*prop.name == "default" && !has_modifier(&prop.modifiers, Modifier::Local)
            }
            Entry::DynProperty(key, _) => matches!(key, Expr::String(_)),
            // The entries a generator makes keep the value they had.
            Entry::WhenGenerator(_) | Entry::ForGenerator(_) => true,
            _ => false,
        });
        let Some(assigned_default) = assigned_default else {
            return Ok(None);
        };
        // The default may read the locals the amendment declares.
        let mut default_scope = amendment_scope.clone();
        // Whether `default_scope` holds everything the amendment declares: a
        // function default recorded from a partial scope would mis-bind names.
        let mut complete = true;
        for entry in overlay_entries.iter() {
            match entry {
                Entry::Property(prop) if has_modifier(&prop.modifiers, Modifier::Local) => {
                    let evaluated = match (&prop.value, &prop.body) {
                        (Some(expr), _) => self.eval_expr(expr, &default_scope, depth + 1).ok(),
                        (None, Some(body)) => {
                            self.eval_entries(body, &default_scope, depth + 1).ok()
                        }
                        _ => None,
                    };
                    match evaluated {
                        Some(value) => default_scope.declare(&prop.name, value),
                        None => complete = false,
                    }
                }
                Entry::ClassDef(name, mods, parent, body) => {
                    match self.eval_class_def(
                        name,
                        mods,
                        parent.as_deref(),
                        body,
                        &default_scope,
                        depth + 1,
                    ) {
                        Ok(defaults) => default_scope.set(name, defaults),
                        Err(_) => complete = false,
                    }
                }
                Entry::TypeAlias(name, ty, generic) => {
                    self.eval_type_alias(name, ty, generic.as_ref(), &mut default_scope)
                }
                _ => {}
            }
        }
        let Some(default) = self.find_default_template(overlay_entries, &default_scope, depth)?
        else {
            return Ok(None);
        };
        // A body default amends the inherited one instead of replacing it.
        let body_only = assigned_default.value.is_none();
        let fresh_entries = match (
            find_default_body_entries(&base_src.entries),
            &assigned_default.body,
        ) {
            (Some(old), Some(new)) if body_only => Some(
                old.iter()
                    .chain(new.iter())
                    .cloned()
                    .collect::<Vec<_>>()
                    .into(),
            ),
            _ => None,
        };
        let recorded = default.clone();
        let recorded_entries = fresh_entries.clone();
        // Entries the amendment replaces outright are never built from the base.
        let replaced: HashSet<&str> = overlay_entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::DynProperty(Expr::String(key), value)
                    if !matches!(value, Expr::ObjectBody(_)) =>
                {
                    Some(&**key)
                }
                _ => None,
            })
            .collect();
        let rebased: Vec<Entry> = base_src
            .entries
            .iter()
            .filter(|entry| {
                plain_base
                    && matches!(
                        entry,
                        Entry::DynProperty(Expr::String(key), Expr::ObjectBody(_) | Expr::New(None, ..))
                            if !replaced.contains(&**key)
                    )
            })
            .cloned()
            .collect();
        if !rebased.is_empty() {
            // Build them apart from `amended`, whose entries already hold the old
            // default: a body entry would amend that value instead of the default.
            let mut fresh = ObjectMap::default();
            self.eval_mapping_entries_with_type_default(
                &rebased,
                inherited_scope,
                depth,
                &mut fresh,
                value_type_defaults,
                &base_src.mapping_value_types,
                MappingInheritedDefault {
                    value: Some(default),
                    entries: fresh_entries.clone(),
                },
            )?;
            // An entry an earlier amendment changed is no longer what the base
            // built from its own default; keep it.
            let mut original = ObjectMap::default();
            self.eval_mapping_entries_with_type_default(
                &rebased,
                inherited_scope,
                depth,
                &mut original,
                value_type_defaults,
                &base_src.mapping_value_types,
                MappingInheritedDefault {
                    value: old_default,
                    entries: None,
                },
            )?;
            for (key, value) in fresh {
                let unchanged = match (original.get(&key), amended.get(&key)) {
                    (Some(original), Some(current)) => {
                        original.identity_json() == current.identity_json()
                    }
                    _ => false,
                };
                if unchanged {
                    amended.insert(key, value);
                }
            }
        }
        // The default can only be recorded on the mapping if it also means
        // the same thing where the mapping was declared.
        let declared = self
            .find_default_template(overlay_entries, inherited_scope, depth)
            .ok()
            .flatten();
        let same =
            declared.is_some_and(|declared| declared.identity_json() == recorded.identity_json());
        // A function default is recorded as the function itself: it already
        // holds the bindings where the amendment is written, which the saved
        // source cannot rebind, and it reads the default it amends through
        // `super` as it did when it was made.
        if let Value::Lambda(..) = recorded {
            if !complete {
                return Ok(None);
            }
            let mut saved = (*assigned_default).clone();
            saved.value = Some(Expr::TemplateLocals(
                LocalBindings(Arc::new(vec![(Arc::from(RECORDED_DEFAULT), recorded)])),
                ExprBox::new(Expr::Ident(RECORDED_DEFAULT.into())),
            ));
            saved.body = None;
            return Ok(Some(Arc::new(saved)));
        }
        if !same || !plain_base {
            return Ok(None);
        }
        // The recorded default is the inherited body followed by the new one.
        Ok(match (body_only, recorded_entries) {
            (false, _) => Some(assigned_default),
            (true, Some(entries)) => {
                let mut merged = (*assigned_default).clone();
                merged.body = Some(entries);
                Some(Arc::new(merged))
            }
            (true, None) => None,
        })
    }
}

/// The name a recorded function default is bound to in its saved source.
const RECORDED_DEFAULT: &str = "#recorded-default";

/// Refuses a property that an amendment adds to an instance (or the default)
/// of a non-open class, which declares every member such an object can have.
/// `new C { ... }` reports this before amending; this covers the other ways an
/// instance is amended, such as an entry of a typed `Mapping` or a typed
/// property amended from another module.
fn check_closed_class_members(
    base_map: &ObjectMap,
    base_source: &ObjectSource,
    overlay_entries: &[Entry],
) -> Result<()> {
    let Some(type_name) = closed_class_name(base_source) else {
        return Ok(());
    };
    for entry in overlay_entries {
        let name = match entry {
            Entry::Property(prop) if !has_modifier(&prop.modifiers, Modifier::Local) => &*prop.name,
            Entry::DynProperty(Expr::String(key), _) => &**key,
            _ => continue,
        };
        if !base_map.contains_key(name) && !class_declares(base_source, name) {
            return Err(undeclared_property(name, type_name)).located(entry.location());
        }
    }
    Ok(())
}

/// Refuses a property that a `when` generator of an amendment adds to an
/// instance of a non-open class, as [`check_closed_class_members`] refuses
/// one written in the amendment itself. A generator's members are known only
/// once its condition is evaluated, so they are checked as they are merged.
#[inline(never)]
pub(super) fn check_generated_class_members(
    base_source: &ObjectSource,
    generated: &ObjectMap,
) -> Result<()> {
    let Some(type_name) = closed_class_name(base_source) else {
        return Ok(());
    };
    match generated
        .keys()
        .find(|name| !class_declares(base_source, name))
    {
        Some(name) => Err(undeclared_property(name, type_name)),
        None => Ok(()),
    }
}

/// The class of an object whose amendments may add no property: an instance
/// (or the default) of a non-open class.
fn closed_class_name(base_source: &ObjectSource) -> Option<&str> {
    // A class extending `module` inherits declarations its source may not
    // carry, so it is left alone, as `new C { ... }` leaves it.
    if base_source.is_open
        || base_source.is_module
        || !matches!(base_source.kind, ObjectKind::Object | ObjectKind::Class)
        || base_source.parent_type_names.iter().any(|n| n == "module")
    {
        return None;
    }
    base_source.type_name.as_deref()
}

/// Whether the source of a class instance declares or holds property `name`.
fn class_declares(base_source: &ObjectSource, name: &str) -> bool {
    base_source
        .entries
        .iter()
        .any(|entry| matches!(entry, Entry::Property(prop) if &*prop.name == name))
        || base_source
            .evaluated_properties
            .iter()
            .any(|evaluated| &**evaluated == name)
}

fn undeclared_property(name: &str, type_name: &str) -> Error {
    Error::eval(format!(
        "cannot add property '{name}' to non-open class {type_name}"
    ))
}

/// The function `(function) { body }` evaluates to: one that calls `function`
/// with its `arity` arguments and amends the result with `body`, evaluated
/// where the amendment is written.
/// Add a property declared in a base module's source to the inherited late
/// properties. A body-only amendment is skipped when the base's snapshot
/// already holds the property: the snapshot has that body composed onto its
/// base expression, and applying the raw body again would pin the object to
/// the value it had when the base was evaluated.
pub(super) fn push_base_property(inherited: &mut Vec<Arc<Property>>, prop: &Arc<Property>) {
    if prop.value.is_none()
        && prop.body.is_some()
        && inherited.iter().any(|known| known.name == prop.name)
    {
        return;
    }
    inherited.push(prop.clone());
}

/// Whether `expr` builds a fresh object, so that amending it with a body is
/// the same as evaluating the body over that object again.
pub(super) fn builds_amendable_object(expr: &Expr) -> bool {
    match expr {
        Expr::New(..) | Expr::InferredNew(..) | Expr::ObjectBody(..) => true,
        Expr::TemplateLocals(_, inner) | Expr::LateLocals(_, inner) | Expr::Checked(inner, _) => {
            builds_amendable_object(inner)
        }
        Expr::Binop(BinOp::Add, left, right) => {
            peel_overlay_body(right).is_some() && builds_amendable_object(left)
        }
        _ => false,
    }
}

/// One wrapper layer of module locals around an expression.
pub(super) enum LocalLayer<'a> {
    Static(&'a LocalBindings),
    Late(&'a LateLocalBindings),
}

/// Peel any number of nested `TemplateLocals` and `LateLocals` layers around
/// an `Expr::ObjectBody`, returning the inner body and the layers from
/// outermost to innermost.
pub(super) fn peel_overlay_body<'a>(mut expr: &'a Expr) -> Option<(&'a Body, Vec<LocalLayer<'a>>)> {
    let mut layers = Vec::new();
    loop {
        match expr {
            Expr::ObjectBody(body) => return Some((body, layers)),
            Expr::TemplateLocals(locals, inner) => {
                layers.push(LocalLayer::Static(locals));
                expr = inner;
            }
            Expr::LateLocals(late, inner) => {
                layers.push(LocalLayer::Late(late));
                expr = inner;
            }
            _ => return None,
        }
    }
}

/// Partition a module's `local` properties and methods into:
/// 1. static bindings whose values cannot change when the module is amended,
/// 2. late-bound declarations whose bodies depend on members an amending or
///    extending module may override (or that failed to evaluate in this module),
/// 3. the set of dynamic local names.
pub(super) fn partition_module_locals(
    body: &[Entry],
    late_inherited_properties: &[Arc<Property>],
    scope: &Scope,
    super_bound: bool,
) -> (Option<LocalBindings>, Vec<Arc<Property>>, HashSet<Arc<str>>) {
    let local_props: Vec<&Arc<Property>> = body
        .iter()
        .filter_map(|entry| match entry {
            Entry::Property(prop)
                if has_modifier(&prop.modifiers, Modifier::Local)
                    && (prop.value.is_some() || prop.type_ann.is_some()) =>
            {
                Some(prop)
            }
            _ => None,
        })
        .collect();
    if local_props.is_empty() {
        return (None, Vec::new(), HashSet::default());
    }
    let mut mutable_names: HashSet<Name> = HashSet::default();
    for prop in late_inherited_properties {
        mutable_names.insert(prop.name.clone());
    }
    for entry in body {
        if let Entry::Property(prop) = entry
            && !has_modifier(&prop.modifiers, Modifier::Local)
            && &*prop.name != "output"
        {
            mutable_names.insert(prop.name.clone());
        }
    }
    for special in ["this", "module", "outer", DYNAMIC_SIBLING_REF] {
        mutable_names.insert(Name::from(special));
    }
    let prop_refs: Vec<HashSet<Name>> = local_props
        .iter()
        .map(|prop| property_and_type_reference_names(prop))
        .collect();
    let mut dynamic_names: HashSet<Arc<str>> = HashSet::default();
    for (prop, refs) in local_props.iter().zip(&prop_refs) {
        if refs.iter().any(|r| mutable_names.contains(r)) {
            dynamic_names.insert(prop.name.clone());
        }
    }
    loop {
        let before = dynamic_names.len();
        for (prop, refs) in local_props.iter().zip(&prop_refs) {
            if !dynamic_names.contains(&prop.name) && refs.iter().any(|r| dynamic_names.contains(r))
            {
                dynamic_names.insert(prop.name.clone());
            }
        }
        if dynamic_names.len() == before {
            break;
        }
    }
    let mut static_locals: Vec<(Name, Value)> = Vec::new();
    let mut late_locals: Vec<Arc<Property>> = Vec::new();
    let super_val = super_bound
        .then(|| scope.get("super"))
        .flatten()
        .filter(|base| matches!(base, Value::Object(..)));
    for prop in local_props {
        if dynamic_names.contains(&prop.name) {
            let prop = match (&prop.value, super_val) {
                (Some(value), Some(base)) if property_reads_module_super(prop) => {
                    let bindings = LocalBindings(Arc::new(vec![(nm("super"), base.clone())]));
                    Arc::new(Property {
                        value: Some(Expr::TemplateLocals(bindings, ExprBox::new(value.clone()))),
                        ..(**prop).clone()
                    })
                }
                _ => (*prop).clone(),
            };
            late_locals.push(prop);
        } else if let Some(val) = scope.get(&prop.name) {
            static_locals.push((prop.name.clone(), val.clone()));
        } else if let Some(msg) = scope.poison_of(&prop.name) {
            // Preserve a failed static local's error as a `Throw` so it still
            // shadows any same-named child local if read, without re-evaluating
            // its expression against child-only bindings.
            dynamic_names.insert(prop.name.clone());
            late_locals.push(Arc::new(Property {
                value: Some(super::failed::throw_failure(msg)),
                body: None,
                type_ann: None,
                ..(**prop).clone()
            }));
        }
    }
    let static_bindings =
        (!static_locals.is_empty()).then(|| LocalBindings(Arc::new(static_locals)));
    (static_bindings, late_locals, dynamic_names)
}

/// Collect the transitive closure of `late_locals` referenced by `refs`,
/// preserving declaration order.
fn needed_late_locals(refs: &HashSet<Name>, late_locals: &[Arc<Property>]) -> Vec<Arc<Property>> {
    if late_locals.is_empty() {
        return Vec::new();
    }
    let mut needed: HashSet<Name> = late_locals
        .iter()
        .filter(|local| refs.contains(&local.name))
        .map(|local| local.name.clone())
        .collect();
    if needed.is_empty() {
        return Vec::new();
    }
    loop {
        let before = needed.len();
        for local in late_locals {
            if needed.contains(&local.name) {
                for r in property_and_type_reference_names(local) {
                    if late_locals.iter().any(|l| l.name == r) {
                        needed.insert(r);
                    }
                }
            }
        }
        if needed.len() == before {
            break;
        }
    }
    late_locals
        .iter()
        .filter(|local| needed.contains(&local.name))
        .cloned()
        .collect()
}

/// Wrap `expr` so it sees any late-bound and static `local` members of its
/// declaring module that `refs` (directly or transitively) reads.
pub(super) fn wrap_expr_with_module_locals(
    static_locals: Option<&LocalBindings>,
    late_locals: &[Arc<Property>],
    refs: &HashSet<Name>,
    mut expr: Expr,
) -> Expr {
    let needed_late = needed_late_locals(refs, late_locals);
    let needs_static = static_locals.is_some_and(|locals| {
        locals.0.iter().any(|(name, _)| refs.contains(name))
            || needed_late.iter().any(|local| {
                let local_refs = property_and_type_reference_names(local);
                locals.0.iter().any(|(name, _)| local_refs.contains(name))
            })
    });
    if !needed_late.is_empty() {
        expr = Expr::LateLocals(LateLocalBindings(Arc::new(needed_late)), ExprBox::new(expr));
    }
    if needs_static && let Some(locals) = static_locals {
        expr = Expr::TemplateLocals(locals.clone(), ExprBox::new(expr));
    }
    expr
}

/// Wrap `expr` so it sees `static_locals` and `late_locals` when `prop` reads
/// one of them.
pub(super) fn with_template_locals(
    static_locals: Option<&LocalBindings>,
    late_locals: &[Arc<Property>],
    prop: &Property,
    expr: Expr,
) -> Expr {
    if static_locals.is_none() && late_locals.is_empty() {
        return expr;
    }
    let refs = property_reference_names(prop);
    wrap_expr_with_module_locals(static_locals, late_locals, &refs, expr)
}

/// `ty` with any constraint that reads a late-bound module `local` wrapped in
/// `LateLocals` (and any static `local`s it also reads), or `None` if no
/// constraint reads one.
pub(super) fn wrap_type_late_locals(
    ty: &TypeExpr,
    static_locals: Option<&LocalBindings>,
    late_locals: &[Arc<Property>],
) -> Option<TypeExpr> {
    if late_locals.is_empty() {
        return None;
    }
    match ty {
        TypeExpr::Constrained(base, constraint, form) => {
            let mut refs = HashSet::default();
            collect_expr_refs(constraint, &mut refs, &HashSet::default());
            let needed = needed_late_locals(&refs, late_locals);
            if needed.is_empty() {
                return None;
            }
            let late_bindings = LateLocalBindings(Arc::new(needed));
            let static_used = static_locals.filter(|locals| {
                locals.0.iter().any(|(name, _)| refs.contains(name))
                    || late_bindings.0.iter().any(|local| {
                        let local_refs = property_and_type_reference_names(local);
                        locals.0.iter().any(|(name, _)| local_refs.contains(name))
                    })
            });
            Some(TypeExpr::Constrained(
                base.clone(),
                ExprBox::new(wrap_constraint_late_locals(
                    constraint,
                    static_used,
                    &late_bindings,
                )),
                *form,
            ))
        }
        TypeExpr::Nullable(inner) => wrap_type_late_locals(inner, static_locals, late_locals)
            .map(|inner| TypeExpr::Nullable(Box::new(inner))),
        TypeExpr::Union(alternatives) => {
            wrap_type_list_late_locals(alternatives, static_locals, late_locals)
                .map(TypeExpr::Union)
        }
        TypeExpr::Generic(name, args) => {
            wrap_type_list_late_locals(args, static_locals, late_locals)
                .map(|args| TypeExpr::Generic(name.clone(), args))
        }
        _ => None,
    }
}

fn wrap_constraint_late_locals(
    constraint: &Expr,
    static_locals: Option<&LocalBindings>,
    late_locals: &LateLocalBindings,
) -> Expr {
    let wrap = |expr: &Expr| {
        let wrapped = Expr::LateLocals(late_locals.clone(), ExprBox::new(expr.clone()));
        match static_locals {
            Some(locals) => Expr::TemplateLocals(locals.clone(), ExprBox::new(wrapped)),
            None => wrapped,
        }
    };
    match constraint {
        Expr::Constraint(inner, text) => Expr::Constraint(inner.with(wrap(inner)), text.clone()),
        Expr::Binop(BinOp::And, left, right) => Expr::Binop(
            BinOp::And,
            left.with(wrap_constraint_late_locals(
                left,
                static_locals,
                late_locals,
            )),
            ExprBox::new(wrap_constraint_late_locals(
                right,
                static_locals,
                late_locals,
            )),
        ),
        other => wrap(other),
    }
}

fn wrap_type_list_late_locals(
    types: &[TypeExpr],
    static_locals: Option<&LocalBindings>,
    late_locals: &[Arc<Property>],
) -> Option<Vec<TypeExpr>> {
    let wrapped: Vec<Option<TypeExpr>> = types
        .iter()
        .map(|ty| wrap_type_late_locals(ty, static_locals, late_locals))
        .collect();
    if wrapped.iter().all(Option::is_none) {
        return None;
    }
    Some(
        types
            .iter()
            .zip(wrapped)
            .map(|(orig, next)| next.unwrap_or_else(|| orig.clone()))
            .collect(),
    )
}

/// Replace the base members that `body` overrides with `null`, so building the
/// base never evaluates a value the amendment is about to replace. The member
/// keeps its position. Nothing is replaced when another base member could read
/// the overridden one.
pub(super) fn without_overridden_members(base: &Expr, body: &Body) -> Expr {
    let mut properties: HashSet<&str> = HashSet::default();
    let mut keys: HashSet<&str> = HashSet::default();
    let reads_super = |value: &Expr| {
        let mut refs = HashSet::default();
        collect_expr_refs(value, &mut refs, &HashSet::default());
        refs.contains("super")
    };
    for entry in body.iter() {
        match entry {
            Entry::Property(prop)
                if !has_modifier(&prop.modifiers, Modifier::Local)
                    && prop.type_ann.is_none()
                    && prop.body.is_none()
                    && prop.value.as_ref().is_some_and(|value| !reads_super(value)) =>
            {
                properties.insert(&prop.name);
            }
            Entry::DynProperty(Expr::String(key), value)
                if !matches!(value, Expr::ObjectBody(_)) && !reads_super(value) =>
            {
                keys.insert(key);
            }
            _ => {}
        }
    }
    if properties.is_empty() && keys.is_empty() {
        return base.clone();
    }
    let mut layers = Vec::new();
    if !collect_prunable_layers(base, &mut layers) {
        return base.clone();
    }
    // A Mapping's `default` still shapes the entries the base declares.
    if builds_mapping(base) {
        properties.remove("default");
    }
    let overridden = |entry: &Entry| match entry {
        Entry::Property(prop) => {
            !has_modifier(&prop.modifiers, Modifier::Local)
                && prop.type_ann.is_none()
                && prop.body.is_none()
                && prop.value.is_some()
                && properties.contains(&*prop.name)
        }
        Entry::DynProperty(Expr::String(key), value) => {
            !matches!(value, Expr::ObjectBody(_)) && keys.contains(&**key)
        }
        _ => false,
    };
    let mut refs = HashSet::default();
    for layer in &layers {
        let kept: Vec<Entry> = layer
            .iter()
            .filter(|entry| !overridden(entry))
            .cloned()
            .collect();
        refs.extend(property_reference_names(&Property {
            at: Default::default(),
            annotations: Vec::new(),
            doc: None,
            modifiers: Vec::new(),
            name: "".into(),
            type_ann: None,
            value: None,
            body: Some(Arc::new(kept)),
            is_method: false,
        }));
    }
    if ["this", "super", "module", DYNAMIC_SIBLING_REF]
        .iter()
        .any(|name| refs.contains(*name))
        || properties.iter().any(|name| refs.contains(*name))
    {
        return base.clone();
    }
    let blank = |body: &Body| -> Body {
        Arc::new(
            body.iter()
                .map(|entry| match entry {
                    Entry::Property(prop) if overridden(entry) => {
                        Entry::Property(Arc::new(Property {
                            value: Some(Expr::Null),
                            ..(**prop).clone()
                        }))
                    }
                    Entry::DynProperty(key, _) if overridden(entry) => {
                        Entry::DynProperty(key.clone(), Expr::Null)
                    }
                    entry => entry.clone(),
                })
                .collect(),
        )
    };
    rebuild_layers(base, &blank)
}

pub(super) fn builds_mapping(expr: &Expr) -> bool {
    match expr {
        Expr::New(type_name, ..) => type_name.as_deref() == Some("Mapping"),
        Expr::TemplateLocals(_, inner) | Expr::LateLocals(_, inner) | Expr::Checked(inner, _) => {
            builds_mapping(inner)
        }
        Expr::Binop(BinOp::Add, left, _) => builds_mapping(left),
        _ => false,
    }
}

/// The bodies of the object `expr` builds and of the amendments layered on it,
/// when the object is plain enough to blank out a member of: untyped or a
/// Dynamic, Mapping or Listing, with no generic arguments to check.
pub(super) fn collect_prunable_layers<'a>(expr: &'a Expr, layers: &mut Vec<&'a Body>) -> bool {
    match expr {
        Expr::New(type_name, body, generics) => {
            layers.push(body);
            generics.is_empty()
                && matches!(
                    type_name.as_deref(),
                    None | Some("Dynamic" | "Mapping" | "Listing")
                )
        }
        Expr::TemplateLocals(_, inner) | Expr::LateLocals(_, inner) => {
            collect_prunable_layers(inner, layers)
        }
        Expr::Binop(BinOp::Add, left, right) => match peel_overlay_body(right) {
            Some((body, _)) => {
                layers.push(body);
                collect_prunable_layers(left, layers)
            }
            None => false,
        },
        _ => false,
    }
}

pub(super) fn rebuild_layers(expr: &Expr, blank: &dyn Fn(&Body) -> Body) -> Expr {
    match expr {
        Expr::New(type_name, body, generics) => {
            Expr::New(type_name.clone(), blank(body), generics.clone())
        }
        Expr::TemplateLocals(locals, inner) => {
            Expr::TemplateLocals(locals.clone(), ExprBox::new(rebuild_layers(inner, blank)))
        }
        Expr::LateLocals(locals, inner) => {
            Expr::LateLocals(locals.clone(), ExprBox::new(rebuild_layers(inner, blank)))
        }
        Expr::Binop(BinOp::Add, left, right) => {
            let right = match peel_overlay_body(right) {
                Some((body, layers)) => {
                    let mut inner = Expr::ObjectBody(blank(body));
                    for layer in layers.into_iter().rev() {
                        inner = match layer {
                            LocalLayer::Static(locals) => {
                                Expr::TemplateLocals(locals.clone(), ExprBox::new(inner))
                            }
                            LocalLayer::Late(late) => {
                                Expr::LateLocals(late.clone(), ExprBox::new(inner))
                            }
                        };
                    }
                    inner
                }
                None => right.as_ref().clone(),
            };
            Expr::Binop(
                BinOp::Add,
                left.with(rebuild_layers(left, blank)),
                ExprBox::new(right),
            )
        }
        expr => expr.clone(),
    }
}

/// What the body of an amendment amends, for [`compose_amended_object`].
#[derive(Clone, Copy)]
pub(super) struct AmendedBase<'a> {
    pub(super) value: &'a Value,
    /// The type it was declared with does not mean the same here.
    pub(super) foreign: bool,
}

/// The binding that holds the default of a type only its module can name.
const DECLARED_DEFAULT: &str = "\0pklr:declared-default";

/// The late-bound form of `prop` once it amends the inherited `inherited`.
///
/// `foo { ... }` amends the value its base computed. A module further down
/// the chain that overrides something `foo` reads must see that override, so
/// the amendment keeps the base expression and layers its body on top of it:
/// evaluating the result later rebuilds the object in the final scope.
///
/// `locals` and `late_locals` are the `local` members of the module declaring
/// `prop`, which its body keeps reading even where an amending module declares
/// the same names. `amended` is the value the base computed, when that is an
/// object `inherited` still makes, whatever its expression. `scope` resolves
/// the type aliases of the member's declared type.
pub(super) fn compose_amended_object(
    inherited: &Arc<Property>,
    prop: &Arc<Property>,
    locals: Option<&LocalBindings>,
    late_locals: &[Arc<Property>],
    amended: Option<AmendedBase<'_>>,
    scope: &Scope,
) -> Arc<Property> {
    if let (None, Some(earlier), Some(body), None) =
        (&inherited.value, &inherited.body, &prop.body, &prop.value)
    {
        // The second body adds to what the first made, so the member is
        // rebuilt from both, in order. Each body stays a layer of its own, so
        // the `local`s of one never replace the other's. The first body amends the default
        // of the type it carried over from a type-only declaration, so the
        // member keeps its class and its entries their declared types.
        // A type that names no one parent, such as `(Dynamic|Int)?`, has no
        // class to build: the body amends its default (null) into a
        // `Dynamic`, as it does when the member is evaluated in place.
        let base = match &inherited.type_ann {
            Some(ty) if super::types::inferred_new_type(ty, scope, 0).is_ok() => {
                Expr::InferredNew(ty.clone(), earlier.clone())
            }
            _ => Expr::New(None, earlier.clone(), Vec::new()),
        };
        let overlay =
            with_template_locals(locals, late_locals, prop, Expr::ObjectBody(body.clone()));
        return Arc::new(Property {
            type_ann: prop.type_ann.clone().or_else(|| inherited.type_ann.clone()),
            value: Some(Expr::Binop(
                BinOp::Add,
                ExprBox::new(base),
                ExprBox::new(overlay),
            )),
            body: None,
            ..(**prop).clone()
        });
    }
    let (Some(base), Some(body), None) = (&inherited.value, &prop.body, &prop.value) else {
        // A body amending a member declared with only a type keeps that type,
        // so evaluating the member anew builds the declared class.
        if let (None, None, Some(ty), None) = (
            &inherited.value,
            &inherited.body,
            &inherited.type_ann,
            &prop.value,
        ) && let Some(body) = &prop.body
        {
            let eff_ty = prop.type_ann.as_ref().unwrap_or(ty);
            // Only the module declaring the type can build its default, which
            // is all that module gave the member.
            if let Some(AmendedBase {
                value: default,
                foreign: true,
            }) = amended
                && prop.type_ann.is_none()
            {
                let bindings =
                    LocalBindings(Arc::new(vec![(nm(DECLARED_DEFAULT), default.clone())]));
                let default = Expr::Ident(DECLARED_DEFAULT.into());
                let base = Expr::TemplateLocals(bindings, ExprBox::new(default));
                let overlay =
                    with_template_locals(locals, late_locals, prop, Expr::ObjectBody(body.clone()));
                return Arc::new(Property {
                    type_ann: Some(ty.clone()),
                    value: Some(Expr::Binop(
                        BinOp::Add,
                        ExprBox::new(base),
                        ExprBox::new(overlay),
                    )),
                    body: None,
                    ..(**prop).clone()
                });
            }
            if !late_locals.is_empty()
                && late_locals
                    .iter()
                    .any(|l| property_reference_names(prop).contains(&l.name))
            {
                if super::types::inferred_new_type(eff_ty, scope, 0).is_ok() {
                    let base_expr = Expr::InferredNew(eff_ty.clone(), body.clone());
                    return Arc::new(Property {
                        type_ann: Some(eff_ty.clone()),
                        value: Some(with_template_locals(locals, late_locals, prop, base_expr)),
                        body: None,
                        ..(**prop).clone()
                    });
                }
                return Arc::new(Property {
                    type_ann: Some(eff_ty.clone()),
                    value: Some(with_template_locals(
                        locals,
                        late_locals,
                        prop,
                        Expr::ObjectBody(body.clone()),
                    )),
                    body: None,
                    ..(**prop).clone()
                });
            }
            if prop.type_ann.is_none() {
                return Arc::new(Property {
                    type_ann: Some(ty.clone()),
                    ..(**prop).clone()
                });
            }
        }
        if let Some(value) = &prop.value
            && (locals.is_some() || !late_locals.is_empty())
        {
            return Arc::new(Property {
                value: Some(with_template_locals(
                    locals,
                    late_locals,
                    prop,
                    value.clone(),
                )),
                ..(**prop).clone()
            });
        }
        return prop.clone();
    };
    if amended.is_none() && !builds_amendable_object(base) {
        return prop.clone();
    }
    let type_ann = prop.type_ann.clone().or_else(|| inherited.type_ann.clone());
    let base = if type_ann.is_none() {
        without_overridden_members(base, body)
    } else {
        base.clone()
    };
    let overlay = with_template_locals(locals, late_locals, prop, Expr::ObjectBody(body.clone()));
    // The type arguments of `new Listing<T> { ... }` keep checking the original
    // entries, as pkl does; the overlay's own entries stay outside the check.
    let value = Expr::Binop(BinOp::Add, ExprBox::new(base), ExprBox::new(overlay));
    Arc::new(Property {
        type_ann,
        value: Some(value),
        body: None,
        ..(**prop).clone()
    })
}

pub(super) fn amended_function(arity: usize, function: Value, body: &Body, scope: &Scope) -> Value {
    const FUNCTION: &str = "\0pklr:amended-function";
    let params: Vec<String> = (0..arity).map(|i| format!("\0pklr:arg{i}")).collect();
    let call = Expr::Call(
        ExprBox::new(Expr::Ident(FUNCTION.into())),
        params
            .iter()
            .map(|name| Expr::Ident(name.as_str().into()))
            .collect(),
    );
    let mut captured = scope.flatten();
    captured.insert(FUNCTION.into(), function);
    // The body is amended where the function was written, so the bindings
    // that scope declared still win over the base's members.
    scope.capture_declared(&mut captured);
    Value::Lambda(
        params.into(),
        Arc::new(Expr::Binop(
            BinOp::Add,
            ExprBox::new(call),
            ExprBox::new(Expr::ObjectBody(body.clone())),
        )),
        Arc::new(captured),
    )
}

/// The scope a class instance's property annotations are resolved in: the
/// definition site of the class.
pub(super) fn definition_type_scope(base_source: &ObjectSource) -> Scope {
    let mut type_scope = Scope {
        type_namespace: object_source_type_namespace(base_source),
        ..Scope::default()
    };
    let base_scope = base_source.scope();
    if !base_scope.is_empty() {
        type_scope.vars = Arc::new(base_scope.clone());
        let declared = base_source.scope_declared();
        if !declared.is_empty() {
            type_scope.declared = Arc::new(
                declared
                    .iter()
                    .filter(|name| base_scope.contains_key(&***name))
                    .cloned()
                    .collect(),
            );
        }
    }
    for (name, identity) in base_source.scope_module_identities() {
        type_scope.set_module_identity(name.clone(), identity.clone());
    }
    let aliases = base_source.scope_type_aliases();
    if !aliases.is_empty() {
        type_scope.type_aliases = Arc::new(aliases.clone());
    }
    type_scope
}

/// The name under which an amendment scope carries the element class of the
/// `Listing<T>` property `name` that the amended class declares.
pub(super) fn listing_elem_class_binding(name: &str) -> String {
    format!("\0listing_elem_class_of:{name}")
}

/// The name under which an amendment scope marks that the amended class
/// declares the property `name` as a listing, whatever its element type.
pub(super) fn body_identity(body: &crate::parser::Body) -> i64 {
    Arc::as_ptr(body) as usize as i64
}

/// Whether the listing bindings of `name` in `scope` belong to the amending
/// body `body`.
pub(super) fn owns_listing_bindings(scope: &Scope, name: &str, body: &crate::parser::Body) -> bool {
    matches!(
        scope.get(&declared_listing_binding(name)),
        Some(Value::Int(owner)) if *owner == body_identity(body)
    )
}

pub(super) fn declared_listing_binding(name: &str) -> String {
    format!("\0declared_listing_of:{name}")
}

/// Whether `prop` is declared with an explicit `null` default, which a body
/// amendment amends as the `null` it is.
fn is_null_default(prop: &Property) -> bool {
    matches!(prop.value, Some(Expr::Null))
}

impl Evaluator {
    /// `overlay_entries` with the untyped `new` members of each body
    /// amendment of an inherited `Mapping` property (or listing of mappings)
    /// built from the type where it was declared. `None` when no body needs
    /// it. The declaring scope of each rewritten property is added to
    /// `declaring_scopes`, where its declared type is checked afterwards.
    fn infer_declared_members(
        &self,
        base_source: &Arc<ObjectSource>,
        overlay_entries: &[Entry],
        declaring_scopes: &mut Vec<(Name, Scope)>,
    ) -> Option<Vec<Entry>> {
        let mut rewritten: Option<Vec<Entry>> = None;
        for (position, entry) in overlay_entries.iter().enumerate() {
            let Entry::Property(prop) = entry else {
                continue;
            };
            let Some(body) = &prop.body else {
                continue;
            };
            if prop.value.is_some() || prop.type_ann.is_some() {
                continue;
            }
            let Some((index, ty)) =
                base_source
                    .entries
                    .iter()
                    .enumerate()
                    .find_map(|(index, base)| match base {
                        Entry::Property(inherited)
                            if inherited.name == prop.name
                                && !has_modifier(&inherited.modifiers, Modifier::Local) =>
                        {
                            // The first entry with a type is the declaration;
                            // a later one is an amendment that copied the
                            // annotation, with the scope of whoever amended it.
                            inherited.type_ann.as_ref().map(|ty| (index, ty))
                        }
                        _ => None,
                    })
            else {
                continue;
            };
            if never_collection_by_text(ty) {
                continue;
            }
            let entry_scope = base_source.entry_scopes.get(index).and_then(Clone::clone);
            let mut declaring = match &entry_scope {
                Some(captured) => restore_scope(captured),
                None => definition_type_scope(base_source),
            };
            if let Some(namespace) = declaring.type_namespace.clone() {
                self.layer_evaluated_module_scope(Path::new(&namespace), &mut declaring);
            }
            // A chain of listings down to a class is covered by the element
            // class the declaring class saves for the property; a top-level
            // `Mapping` keeps the value types it was typed with.
            let top_is_mapping = matches!(
                resolve_collection_type(ty, &declaring, 0),
                Some(crate::parser::TypeExpr::Generic(name, _)) if name == "Mapping"
            );
            if top_is_mapping || is_listing_chain(ty, &declaring) {
                continue;
            }
            match infer_declared_members(ty, body, &declaring) {
                Some(inferred) => {
                    let mut prop = (**prop).clone();
                    prop.body = Some(inferred);
                    rewritten.get_or_insert_with(|| overlay_entries.to_vec())[position] =
                        Entry::Property(Arc::new(prop));
                }
                None => continue,
            }
            declaring_scopes.push((prop_name(entry), declaring));
        }
        rewritten
    }
}

fn prop_name(entry: &Entry) -> Name {
    match entry {
        Entry::Property(prop) => prop.name.clone(),
        _ => unreachable!("only properties are rewritten"),
    }
}

/// Whether `ty` cannot be a `Listing` or `Mapping` by its text alone: a
/// primitive or a generic of something else. A constrained type is not, and a
/// built-in name may still be an alias in the declaring scope, so the caller
/// only skips what no alias can change (a generic is never an alias).
fn never_collection_by_text(ty: &crate::parser::TypeExpr) -> bool {
    use crate::parser::TypeExpr;
    match ty {
        TypeExpr::Nullable(inner) => never_collection_by_text(inner),
        TypeExpr::Generic(name, _) => !matches!(name.as_str(), "Listing" | "Mapping"),
        _ => false,
    }
}

/// The binding that marks the saved element class of the listing property
/// `name` as lacking its innermost class because that class name did not
/// resolve where the type was declared.
pub(super) fn listing_leaf_unresolved_binding(name: &str) -> String {
    format!("\0listing_leaf_unresolved_of:{name}")
}

/// Whether a nested listing type ends in a class name that does not resolve in
/// `declaring`.
fn class_unresolved(ty: &crate::parser::TypeExpr, declaring: &Scope) -> bool {
    listing_leaf_name(ty, declaring).is_some_and(|leaf| resolve_dotted(declaring, &leaf).is_none())
}

/// `entry` as the base wrote it, reading `shadowed` members as the base held
/// them even where an amendment declares a `local` of the same name.
pub(super) fn shadow_local_reads(entry: &Entry, shadowed: &[(Name, Value)]) -> Entry {
    shadow_entry_reads(entry, shadowed, false)
}

/// `body` with each expression and type in it naming `classes`. It stays a
/// body, so it still amends what the member it belongs to was before.
pub(super) fn bind_classes_in_body(body: &Body, classes: &[(Name, Value)]) -> Body {
    let mut entries: Vec<Entry> = Vec::with_capacity(body.len() + classes.len());
    for (key, class) in classes {
        let Some(name) = crate::parser::alias_class_name(key) else {
            continue;
        };
        let bindings = LocalBindings(Arc::new(vec![(key.clone(), class.clone())]));
        let read = Expr::Ident(key.to_string().into());
        entries.push(Entry::Property(Arc::new(Property {
            annotations: Vec::new(),
            doc: None,
            modifiers: vec![Modifier::Local],
            name: key.clone(),
            type_ann: None,
            value: Some(Expr::TemplateLocals(bindings, ExprBox::new(read))),
            body: None,
            is_method: false,
            at: Default::default(),
        })));
        let class = TypeExpr::Named(key.to_string());
        entries.push(Entry::TypeAlias(name.into(), class, None));
    }
    // An element can read the members of the body, which hide a class.
    let mut members = classes.to_vec();
    members.retain(|(name, _)| !declares_member(body, name));
    entries.extend(
        body.iter()
            .map(|entry| bind_classes_around(entry, classes, &members)),
    );
    entries.into()
}

fn declares_member(body: &[Entry], name: &str) -> bool {
    body.iter().any(|entry| match entry {
        Entry::Property(prop) => &*prop.name == name,
        Entry::ForGenerator(generator) => declares_member(&generator.body, name),
        Entry::WhenGenerator(generator) => {
            declares_member(&generator.body, name)
                || generator
                    .else_body
                    .as_ref()
                    .is_some_and(|body| declares_member(body, name))
        }
        _ => false,
    })
}

/// `entry` with what is not evaluated in the scope of the body holding it
/// naming the classes: its key, spread, condition or collection those of
/// `around`, and an element those of `members`.
fn bind_classes_around(
    entry: &Entry,
    around: &[(Name, Value)],
    members: &[(Name, Value)],
) -> Entry {
    let wrap = |expr: &Expr, classes: &[(Name, Value)]| {
        Expr::TemplateLocals(
            LocalBindings(Arc::new(classes.to_vec())),
            ExprBox::new(expr.clone()),
        )
    };
    let all = |body: &Body, around: &[(Name, Value)], members: &[(Name, Value)]| -> Body {
        body.iter()
            .map(|entry| bind_classes_around(entry, around, members))
            .collect::<Vec<_>>()
            .into()
    };
    match entry {
        Entry::DynProperty(key, value) => Entry::DynProperty(wrap(key, around), value.clone()),
        Entry::Spread(expr) => Entry::Spread(wrap(expr, around)),
        Entry::Elem(expr) => Entry::Elem(wrap(expr, members)),
        Entry::Predicate(test, value) => Entry::Predicate(wrap(test, members), value.clone()),
        Entry::ForGenerator(generator) => {
            let mut generator = generator.clone();
            generator.collection = wrap(&generator.collection, around);
            // The loop's own variables hide a class of the same name.
            let unbound = |classes: &[(Name, Value)]| {
                let mut classes = classes.to_vec();
                classes.retain(|(name, _)| {
                    **name != *generator.val_var && generator.key_var.as_deref() != Some(&**name)
                });
                classes
            };
            generator.body = all(&generator.body, &unbound(around), &unbound(members));
            Entry::ForGenerator(generator)
        }
        Entry::WhenGenerator(generator) => {
            let mut generator = generator.clone();
            generator.condition = wrap(&generator.condition, around);
            generator.body = all(&generator.body, around, members);
            generator.else_body = generator
                .else_body
                .as_ref()
                .map(|body| all(body, around, members));
            Entry::WhenGenerator(generator)
        }
        _ => entry.clone(),
    }
}

/// [`shadow_local_reads`] of an entry, whose key, spread, condition or
/// collection reads the locals too when the body holding it is `nested` in the
/// base's: those of the base's own body read the scope around it.
fn shadow_entry_reads(entry: &Entry, shadowed: &[(Name, Value)], nested: bool) -> Entry {
    if shadowed.is_empty() {
        return entry.clone();
    }
    let wrap = |expr: &Expr| {
        Expr::TemplateLocals(
            LocalBindings(Arc::new(shadowed.to_vec())),
            ExprBox::new(expr.clone()),
        )
    };
    let header = |expr: &Expr| if nested { wrap(expr) } else { expr.clone() };
    let prop = match entry {
        Entry::Property(prop) => prop,
        Entry::DynProperty(key, value) => {
            // A body stays visible, so it still amends an inherited entry.
            let value = match value {
                Expr::ObjectBody(body) => Expr::ObjectBody(shadow_body(body, shadowed, true)),
                value => wrap(value),
            };
            return Entry::DynProperty(header(key), value);
        }
        Entry::Elem(expr) => return Entry::Elem(wrap(expr)),
        Entry::Spread(expr) => return Entry::Spread(header(expr)),
        Entry::Predicate(test, value) => return Entry::Predicate(wrap(test), wrap(value)),
        Entry::ForGenerator(generator) => {
            let mut generator = generator.clone();
            generator.collection = header(&generator.collection);
            // The loop's own variables hide a saved local of the same name.
            let inner: Vec<(Name, Value)> = shadowed
                .iter()
                .filter(|(name, _)| {
                    **name != *generator.val_var && generator.key_var.as_deref() != Some(&**name)
                })
                .cloned()
                .collect();
            generator.body = shadow_body(&generator.body, &inner, nested);
            return Entry::ForGenerator(generator);
        }
        Entry::WhenGenerator(generator) => {
            let mut generator = generator.clone();
            generator.condition = header(&generator.condition);
            generator.body = shadow_body(&generator.body, shadowed, nested);
            generator.else_body = generator
                .else_body
                .as_ref()
                .map(|body| shadow_body(body, shadowed, nested));
            return Entry::WhenGenerator(generator);
        }
        _ => return entry.clone(),
    };
    let reads = property_reference_names(prop);
    let seen: Vec<(Name, Value)> = shadowed
        .iter()
        .filter(|(name, _)| reads.contains(crate::parser::method_name(name)) && *name != prop.name)
        .cloned()
        .collect();
    let type_ann = prop
        .type_ann
        .as_ref()
        .and_then(|ty| shadow_type_reads(ty, shadowed));
    if seen.is_empty() && type_ann.is_none() {
        return entry.clone();
    }
    let mut prop = (**prop).clone();
    if type_ann.is_some() {
        prop.type_ann = type_ann;
    }
    if seen.is_empty() {
        return Entry::Property(Arc::new(prop));
    }
    if let Some(value) = prop.value.take() {
        let bindings = LocalBindings(Arc::new(seen));
        prop.value = Some(match value {
            // A method stays a lambda, so it is still bound and rebound as
            // one; the saved locals wrap its body.
            Expr::Lambda(params, body) => {
                // A parameter hides a saved local of the same name.
                let kept: Vec<(Name, Value)> = bindings
                    .0
                    .iter()
                    .filter(|(name, _)| !params.iter().any(|param| **param == **name))
                    .cloned()
                    .collect();
                let body = if kept.is_empty() {
                    (*body).clone()
                } else {
                    Expr::TemplateLocals(
                        LocalBindings(Arc::new(kept)),
                        ExprBox::new((*body).clone()),
                    )
                };
                Expr::Lambda(params, Arc::new(body))
            }
            value => Expr::TemplateLocals(bindings, ExprBox::new(value)),
        });
    } else if let Some(body) = prop.body.take() {
        // Keep the body a body, so it still amends the declared type's
        // default and any inherited member; shadow the reads inside it.
        let inner = without_declared(&seen, &body);
        prop.body = Some(Arc::new(
            body.iter()
                .map(|entry| shadow_entry_reads(entry, &inner, true))
                .collect(),
        ));
    }
    Entry::Property(Arc::new(prop))
}

/// `ty` with each constraint that reads a `shadowed` member reading it as the
/// base held it, or `None` when no constraint reads one. A constraint inherited
/// from the base is checked where the amendment is, which cannot see the
/// base's `local` members.
fn shadow_type_reads(ty: &TypeExpr, shadowed: &[(Name, Value)]) -> Option<TypeExpr> {
    match ty {
        TypeExpr::Constrained(base, constraint, form) => {
            let mut refs = HashSet::default();
            collect_expr_refs(constraint, &mut refs, &HashSet::default());
            let seen: Vec<(Name, Value)> = shadowed
                .iter()
                .filter(|(name, _)| refs.contains(name))
                .cloned()
                .collect();
            if seen.is_empty() {
                return None;
            }
            let bindings = LocalBindings(Arc::new(seen));
            Some(TypeExpr::Constrained(
                base.clone(),
                ExprBox::new(shadow_constraint_reads(constraint, &bindings)),
                *form,
            ))
        }
        TypeExpr::Nullable(inner) => {
            shadow_type_reads(inner, shadowed).map(|inner| TypeExpr::Nullable(Box::new(inner)))
        }
        TypeExpr::Union(alternatives) => {
            shadow_type_list(alternatives, shadowed).map(TypeExpr::Union)
        }
        TypeExpr::Generic(name, args) => {
            shadow_type_list(args, shadowed).map(|args| TypeExpr::Generic(name.clone(), args))
        }
        _ => None,
    }
}

/// `constraint` reading `bindings`, keeping the chain of `&&`-joined
/// `Expr::Constraint` nodes the type check splits to name a violated one.
fn shadow_constraint_reads(constraint: &Expr, bindings: &LocalBindings) -> Expr {
    match constraint {
        Expr::Constraint(inner, text) => Expr::Constraint(
            inner.with(Expr::TemplateLocals(bindings.clone(), inner.clone())),
            text.clone(),
        ),
        Expr::Binop(BinOp::And, left, right) => Expr::Binop(
            BinOp::And,
            left.with(shadow_constraint_reads(left, bindings)),
            ExprBox::new(shadow_constraint_reads(right, bindings)),
        ),
        other => Expr::TemplateLocals(bindings.clone(), ExprBox::new(other.clone())),
    }
}

fn shadow_type_list(types: &[TypeExpr], shadowed: &[(Name, Value)]) -> Option<Vec<TypeExpr>> {
    let shadowed_types: Vec<Option<TypeExpr>> = types
        .iter()
        .map(|ty| shadow_type_reads(ty, shadowed))
        .collect();
    if shadowed_types.iter().all(Option::is_none) {
        return None;
    }
    Some(
        types
            .iter()
            .zip(shadowed_types)
            .map(|(ty, shadowed)| shadowed.unwrap_or_else(|| ty.clone()))
            .collect(),
    )
}

fn shadow_body(body: &Body, shadowed: &[(Name, Value)], nested: bool) -> Body {
    let inner = without_declared(shadowed, body);
    body.iter()
        .map(|entry| shadow_entry_reads(entry, &inner, nested))
        .collect::<Vec<_>>()
        .into()
}

/// The saved locals a body does not declare itself: a local the body declares
/// hides a saved one of the same name for the body's own reads.
fn without_declared(shadowed: &[(Name, Value)], body: &[Entry]) -> Vec<(Name, Value)> {
    shadowed
        .iter()
        .filter(|(name, _)| {
            !body.iter().any(|entry| {
                matches!(entry, Entry::Property(prop)
                    if prop.name == *name && has_modifier(&prop.modifiers, Modifier::Local))
            })
        })
        .cloned()
        .collect()
}

/// The identity of an entry `[key] = value` whose key is a string or integer
/// literal and whose value is not a body amendment, for matching an overlay
/// entry to the base entry it replaces.
/// An inherited generator without its assignments to members and entries the
/// amendment replaces. The replacement takes the place of the base's member,
/// ahead of the generator, which would otherwise assign over it.
fn without_replaced_assignments(
    entry: Entry,
    properties: &HashSet<&str>,
    keys: &FxIndexMap<String, &Entry>,
) -> Entry {
    if properties.is_empty() && keys.is_empty() {
        return entry;
    }
    let prune = |body: &Body| -> Body {
        Arc::new(
            body.iter()
                .filter(|entry| match entry {
                    Entry::Property(prop) => {
                        has_modifier(&prop.modifiers, Modifier::Local)
                            || !properties.contains(&*prop.name)
                    }
                    // A body amending the replaced entry goes with it.
                    Entry::DynProperty(key, _) => {
                        literal_key(key).is_none_or(|key| !keys.contains_key(&key))
                    }
                    _ => true,
                })
                .map(|entry| without_replaced_assignments(entry.clone(), properties, keys))
                .collect(),
        )
    };
    match entry {
        Entry::WhenGenerator(mut generator) => {
            generator.body = prune(&generator.body);
            generator.else_body = generator.else_body.as_ref().map(prune);
            Entry::WhenGenerator(generator)
        }
        Entry::ForGenerator(mut generator) => {
            generator.body = prune(&generator.body);
            Entry::ForGenerator(generator)
        }
        entry => entry,
    }
}

fn literal_entry_key(entry: &Entry) -> Option<String> {
    let Entry::DynProperty(key, value) = entry else {
        return None;
    };
    if matches!(value, Expr::ObjectBody(_)) {
        return None;
    }
    literal_key(key)
}

fn literal_key(key: &Expr) -> Option<String> {
    match key {
        Expr::String(s) => Some(format!("s:{s}")),
        Expr::Int(n) => Some(format!("i:{n}")),
        _ => None,
    }
}

/// The properties of a `Listing` that a member predicate can read by bare name.
const LISTING_PROPERTIES: &[&str] = &[
    "length",
    "isEmpty",
    "isNotEmpty",
    "lastIndex",
    "first",
    "firstOrNull",
    "last",
    "lastOrNull",
    "single",
    "singleOrNull",
    "isDistinct",
];

/// Let a member predicate's condition read the properties `names` of a
/// `Listing` element by bare name, as it reads those of an object element.
/// `names` leaves out what an enclosing body declares, which comes first.
fn bind_listing_receiver(scope: &mut Scope, item: &Value, names: &[&str]) {
    let Value::List(items) = item else {
        return;
    };
    // A `Dynamic` has no `length` or other collection members.
    if items.kind() != ListKind::Listing {
        return;
    }
    for name in names {
        match list_property(item, items, name) {
            Some(Ok(value)) => scope.set(name, value),
            Some(Err(Error::Eval(message))) => scope.declare_poisoned(*name, message),
            _ => {}
        }
    }
}

/// A body member declared later still shadows the class's own member of the
/// same name for an amendment that reads it, so the read waits for that member
/// rather than finding the class default.
#[inline(never)]
fn check_stale_class_read(
    base_map: &ObjectMap,
    base_source: &ObjectSource,
    overlay_entries: &[Entry],
    current_scope: &Scope,
) -> Result<()> {
    for (name, message) in current_scope.poisoned_bindings() {
        // A nearer binding of the name hides the pending member.
        if current_scope.get(name).is_some() {
            continue;
        }
        if (base_map.contains_key(&**name) || base_source.evaluated_properties.contains(name))
            && !overlay_entries
                .iter()
                .any(|entry| entry_member_name(entry).is_some_and(|member| member == *name))
            && {
                // A name an inner binding shadows is not a read of the member.
                let mut refs = HashSet::default();
                super::analysis::collect_entry_refs(
                    overlay_entries,
                    &mut refs,
                    &HashSet::default(),
                );
                refs.contains(name)
            }
        {
            return Err(Error::eval(message.clone()));
        }
    }
    Ok(())
}

/// The overlay with each `when` generator that only assigns properties the
/// base declares rewritten as those properties, each choosing its value by
/// the generator's condition, or `None` when no generator qualifies.
///
/// `when (c) { h = 5 }` overrides the base's `h` as `h = 5` does: it takes the
/// base member's place, so the base members that read `h` see the new value,
/// and keeps the base member's `hidden`. As a generated member it would be
/// added after the base's members instead, too late for them to read.
#[inline(never)]
fn lift_when_overrides(base: &[Entry], overlay: &[Entry]) -> Option<Vec<Entry>> {
    if !overlay
        .iter()
        .any(|entry| matches!(entry, Entry::WhenGenerator(_)))
    {
        return None;
    }
    let declared = |name: &str| {
        base.iter().any(|entry| {
            matches!(entry, Entry::Property(prop)
            if &*prop.name == name
                && !prop.is_method
                // A `fixed` or `const` member rejects an override only
                // where the generator's branch that assigns it is taken.
                && !prop.modifiers.iter().any(|modifier| {
                    matches!(modifier, Modifier::Local | Modifier::Fixed | Modifier::Const)
                }))
        })
    };
    // Where the base gives a member its value.
    let base_value = |name: &str| {
        base.iter().rev().find_map(|entry| match entry {
            Entry::Property(prop)
                if &*prop.name == name && (prop.value.is_some() || prop.body.is_some()) =>
            {
                Some(&prop.at)
            }
            _ => None,
        })
    };
    let assigned_directly = |name: &str| {
        overlay
            .iter()
            .any(|entry| matches!(entry, Entry::Property(prop) if &*prop.name == name))
    };
    let assigned_by_another = |this: &Entry, name: &str| {
        overlay.iter().any(|other| {
            !std::ptr::eq(other, this)
                && matches!(other, Entry::WhenGenerator(generator) if when_mentions(generator, name))
        })
    };
    // A rewritten condition is evaluated as part of the member, where a name
    // the object declares means that member, not what the generator's head
    // would read.
    let reads_member = |ident: &str| {
        matches!(ident, "this" | "super")
            || base
                .iter()
                .chain(overlay)
                .any(|entry| matches!(entry, Entry::Property(prop) if &*prop.name == ident))
    };
    let mut lifted_any = false;
    let mut out = Vec::with_capacity(overlay.len());
    for entry in overlay {
        let Entry::WhenGenerator(generator) = entry else {
            out.push(entry.clone());
            continue;
        };
        let mut names = Vec::new();
        // A generator that assigns nothing keeps its condition, which must
        // still be a Boolean. One that shares a member with another generator
        // stays one, so the duplicate is reported only when both branches
        // that assign it are taken.
        if !when_assigns_only(generator, &mut names)
            || names.is_empty()
            || names.iter().any(|name| {
                !declared(name) || assigned_directly(name) || assigned_by_another(entry, name)
            })
            || !conditions_read_outside(generator, &reads_member)
        {
            out.push(entry.clone());
            continue;
        }
        // A branch that leaves a member alone keeps the base's value, which a
        // member declared with only a type may not have.
        let values: Option<Vec<Expr>> = names
            .iter()
            .map(|name| when_value(generator, name, base_value(name)))
            .collect();
        let Some(values) = values else {
            out.push(entry.clone());
            continue;
        };
        lifted_any = true;
        for (name, value) in names.into_iter().zip(values) {
            out.push(Entry::Property(Arc::new(Property {
                at: assigned_at(generator, &name),
                annotations: Vec::new(),
                doc: None,
                modifiers: Vec::new(),
                value: Some(value),
                name,
                type_ann: None,
                body: None,
                is_method: false,
            })));
        }
    }
    lifted_any.then_some(out)
}

/// Whether `generator`'s branches hold only plain property assignments and
/// generators like it, each member assigned at most once per branch. The
/// names assigned are added to `names` in the order they first appear.
fn when_assigns_only(generator: &crate::parser::WhenGenerator, names: &mut Vec<Arc<str>>) -> bool {
    [Some(&generator.body), generator.else_body.as_ref()]
        .into_iter()
        .flatten()
        .all(|body| {
            let mut branch = Vec::new();
            branch_assigns_only(body, &mut branch) && {
                for name in branch {
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
                true
            }
        })
}

fn branch_assigns_only(body: &Body, names: &mut Vec<Arc<str>>) -> bool {
    liftable_locals(body)
        && body.iter().all(|entry| match entry {
            // A branch's locals go with the values that read them.
            Entry::Property(prop) if has_modifier(&prop.modifiers, Modifier::Local) => true,
            Entry::Property(prop) => {
                prop.modifiers.is_empty()
                && prop.annotations.is_empty()
                && prop.type_ann.is_none()
                && !prop.is_method
                // `h { ... }` amends what `h` is at that point, which for a
                // null default is a new `Dynamic`; it stays a generator.
                && prop.value.is_some()
                && prop.body.is_none()
                && !names.contains(&prop.name)
                && {
                    names.push(prop.name.clone());
                    true
                }
            }
            Entry::WhenGenerator(nested) => {
                let mut inner = Vec::new();
                // A nested generator that assigns nothing would lose its
                // condition, which must still be a Boolean.
                when_assigns_only(nested, &mut inner)
                    && !inner.is_empty()
                    && inner.iter().all(|name| !names.contains(name))
                    && {
                        names.extend(inner);
                        true
                    }
            }
            _ => false,
        })
}

/// Whether each `local` of a branch can become a `let` around a value that
/// reads it: a plain value that reads no local at or after itself, and whose
/// name the branch does not also assign.
fn liftable_locals(body: &Body) -> bool {
    let locals: Vec<&Arc<Property>> = body_locals(body).collect();
    locals.iter().enumerate().all(|(index, local)| {
        local.type_ann.is_none()
            && local.annotations.is_empty()
            && local.body.is_none()
            && !local.is_method
            && local.modifiers.len() == 1
            && local.value.as_ref().is_some_and(|value| {
                let mut refs = HashSet::default();
                collect_expr_refs(value, &mut refs, &HashSet::default());
                !locals[index..]
                    .iter()
                    .any(|later| refs.contains(&later.name))
            })
            && !body.iter().any(|entry| {
                matches!(entry, Entry::Property(prop)
                    if prop.name == local.name && !has_modifier(&prop.modifiers, Modifier::Local))
            })
    })
}

fn body_locals(body: &Body) -> impl Iterator<Item = &Arc<Property>> {
    body.iter().filter_map(|entry| match entry {
        Entry::Property(prop) if has_modifier(&prop.modifiers, Modifier::Local) => Some(prop),
        _ => None,
    })
}

/// Marks the value of a `let` made from a branch local: a failure in it is
/// raised where the local is read, as the local's own would be.
pub(super) const DEFERRED_LOCAL: &str = "\0local";

/// `value` inside a `let` for each local of `body` it reads, directly or
/// through another of them.
fn with_branch_locals(body: &Body, mut value: Expr) -> Expr {
    let mut refs = HashSet::default();
    collect_expr_refs(&value, &mut refs, &HashSet::default());
    let locals: Vec<&Arc<Property>> = body_locals(body).collect();
    for local in locals.into_iter().rev() {
        if let Some(bound) = &local.value
            && refs.contains(&local.name)
        {
            collect_expr_refs(bound, &mut refs, &HashSet::default());
            value = Expr::Let(
                local.name.to_string(),
                ExprBox::new(Expr::Call(
                    ExprBox::new(Expr::Ident(DEFERRED_LOCAL.into())),
                    vec![bound.clone()],
                )),
                ExprBox::new(value),
            );
        }
    }
    value
}

/// The value `generator` gives the member `name`: what the branch taken
/// assigns, or the base's value, assigned at `base`, where that branch leaves it
/// alone. `None` where a branch leaves it alone and the base gives it no value
/// to keep. Each branch has the place of what it gives.
fn when_value(
    generator: &crate::parser::WhenGenerator,
    name: &str,
    base: Option<&At>,
) -> Option<Expr> {
    let branch = |body: Option<&Body>| -> Option<ExprBox> {
        let assigned = body.and_then(|body| {
            body.iter()
                .find_map(|entry| match entry {
                    Entry::Property(prop)
                        if &*prop.name == name
                            && !has_modifier(&prop.modifiers, Modifier::Local) =>
                    {
                        Some((prop.value.clone(), &prop.at))
                    }
                    Entry::WhenGenerator(nested) if when_mentions(nested, name) => {
                        Some((when_value(nested, name, base), &nested.at))
                    }
                    _ => None,
                })
                .map(|(value, at)| {
                    value.map(|value| ExprBox::at(with_branch_locals(body, value), at.clone()))
                })
        });
        match assigned {
            Some(value) => value,
            None => base.map(|at| ExprBox::at(super_member(name), at.clone())),
        }
    };
    Some(Expr::If(
        ExprBox::at(generator.condition.clone(), generator.at.clone()),
        branch(Some(&generator.body))?,
        branch(generator.else_body.as_ref())?,
    ))
}

/// Where `generator` assigns the member `name`. Where several branches do, which
/// one runs is not known here, so it is where the generator's condition is.
fn assigned_at(generator: &crate::parser::WhenGenerator, name: &str) -> At {
    fn collect<'a>(
        generator: &'a crate::parser::WhenGenerator,
        name: &str,
        out: &mut Vec<&'a Property>,
    ) {
        for body in [Some(&generator.body), generator.else_body.as_ref()]
            .into_iter()
            .flatten()
        {
            for entry in body.iter() {
                match entry {
                    Entry::WhenGenerator(nested) => collect(nested, name, out),
                    entry => out.extend(assignment(entry, name)),
                }
            }
        }
    }
    let mut assignments = Vec::new();
    collect(generator, name, &mut assignments);
    match assignments.as_slice() {
        [assigned] => assigned.at.clone(),
        _ => generator.at.clone(),
    }
}

pub(super) fn when_mentions(generator: &crate::parser::WhenGenerator, name: &str) -> bool {
    [Some(&generator.body), generator.else_body.as_ref()]
        .into_iter()
        .flatten()
        .flat_map(|body| body.iter())
        .any(|entry| match entry {
            Entry::Property(prop) => {
                &*prop.name == name && !has_modifier(&prop.modifiers, Modifier::Local)
            }
            Entry::WhenGenerator(nested) => when_mentions(nested, name),
            _ => false,
        })
}

fn super_member(name: &str) -> Expr {
    Expr::Field(ExprBox::new(Expr::Ident("super".into())), name.into())
}

/// Whether no condition of `generator`, nested ones included, names anything
/// `reads_member` says the object itself declares.
fn conditions_read_outside(
    generator: &crate::parser::WhenGenerator,
    reads_member: &dyn Fn(&str) -> bool,
) -> bool {
    !super::analysis::expr_mentions(&generator.condition, &MemberNames(reads_member))
        && [Some(&generator.body), generator.else_body.as_ref()]
            .into_iter()
            .flatten()
            .flat_map(|body| body.iter())
            .all(|entry| match entry {
                Entry::WhenGenerator(nested) => conditions_read_outside(nested, reads_member),
                _ => true,
            })
}

struct MemberNames<'a>(&'a dyn Fn(&str) -> bool);

impl super::analysis::Needle for MemberNames<'_> {
    fn is(&self, ident: &str) -> bool {
        (self.0)(ident)
    }
}

/// `overlay` with each assignment named in `failures` replaced by one that
/// raises its failure. A property assigned some other way, such as by a
/// generator, cannot be replaced, so its failure is raised now.
fn fail_mistyped_overrides(overlay: &[Entry], failures: &IndexMap<Name, EvalError>) -> Vec<Entry> {
    overlay
        .iter()
        .map(|entry| match entry {
            Entry::Property(prop)
                if !has_modifier(&prop.modifiers, Modifier::Local)
                    && (prop.value.is_some() || prop.body.is_some()) =>
            {
                let Some(message) = failures.get(prop.name.as_ref()) else {
                    return entry.clone();
                };
                Entry::Property(Arc::new(failed_property(prop, message)))
            }
            _ => entry.clone(),
        })
        .collect()
}

/// The last assignment of `name` in `entries`, where no later `when` may
/// assign it again.
fn last_assignment<'a>(entries: &'a [Entry], name: &str) -> Option<(usize, &'a Property)> {
    for (index, entry) in entries.iter().enumerate().rev() {
        if let Some(prop) = assignment(entry, name) {
            return Some((index, prop));
        }
        if matches!(entry, Entry::WhenGenerator(generator) if when_mentions(generator, name)) {
            return None;
        }
    }
    None
}

/// What identifies the condition at `location`.
fn condition_key(location: &crate::error::SourceLocation) -> (usize, u32) {
    (Arc::as_ptr(&location.source) as usize, location.offset)
}

impl Evaluator {
    /// Note what the condition at `location` was, for [`value_at`](Self::value_at).
    pub(super) fn record_condition(
        &mut self,
        location: Option<&crate::error::SourceLocation>,
        holds: bool,
    ) {
        if let (Some(conditions), Some(location)) = (&mut self.conditions, location) {
            conditions.insert(condition_key(location), holds);
        }
    }

    /// What the condition at `at` was, where that is known.
    fn condition_held(&self, at: Option<&crate::error::SourceLocation>) -> Option<bool> {
        let conditions = self.conditions.as_ref()?;
        conditions.get(&condition_key(at?)).copied()
    }

    /// Where `entries`, which have been evaluated, give the member `name` its
    /// value. Of a `when`, only the branch that ran does. Where it is not known
    /// whether one ran, it is where the generator may assign the member.
    fn value_at(&self, entries: &[Entry], name: &str) -> Option<At> {
        entries.iter().rev().find_map(|entry| {
            let Entry::WhenGenerator(generator) = entry else {
                let prop = assignment(entry, name)?;
                return Some(match &prop.value {
                    Some(value) => self.lifted_value(value, &prop.at).at,
                    None => prop.at.clone(),
                });
            };
            if !when_mentions(generator, name) {
                return None;
            }
            match self.condition_held(generator.at.location()) {
                Some(true) => self.value_at(&generator.body, name),
                Some(false) => self.value_at(generator.else_body.as_ref()?, name),
                None => Some(assigned_at(generator, name)),
            }
        })
    }

    /// [`value_at`](Self::value_at) for an object that is amended. A `when` of
    /// an earlier amendment that left the member alone took the place of what
    /// it kept, which is in the object that amendment amended.
    fn base_value_at(&self, source: &ObjectSource, name: &str) -> Option<At> {
        for (index, entry) in source.entries.iter().enumerate().rev() {
            let Some(at) = self.value_at(std::slice::from_ref(entry), name) else {
                continue;
            };
            let kept = match entry {
                Entry::Property(prop) => prop
                    .value
                    .as_ref()
                    .is_some_and(|value| self.lifted_value(value, &prop.at).keeps_base),
                _ => false,
            };
            if kept
                && let Some(Some(scope)) = source.entry_scopes.get(index)
                && let Some(Value::Object(_, Some(amended))) = scope.values.get("super")
            {
                return self.base_value_at(amended, name).or(Some(at));
            }
            return Some(at);
        }
        None
    }

    /// Where `value`, assigned at `at`, is from: the branch that ran of a `when`
    /// that [`when_value`] made an `if`, and `at` for any other value.
    fn lifted_value(&self, value: &Expr, at: &At) -> Lifted {
        // An `if` in the source is after the name it is assigned to. The
        // condition of a `when` is before what the generator assigns.
        if let Expr::If(condition, then_expr, else_expr) = without_locals(value)
            && let (Some(condition), Some(assigned)) = (condition.location(), at.location())
            && Arc::ptr_eq(&condition.source, &assigned.source)
            && condition.offset <= assigned.offset
            && let Some(held) = self.condition_held(Some(condition))
        {
            let branch = if held { then_expr } else { else_expr };
            let at = branch.location().into();
            // The `super.x` of [`super_member`], which the source has no place for.
            if matches!(without_locals(branch), Expr::Field(base, _)
                if matches!(&**base, Expr::Ident(base) if base == "super" && base.location().is_none()))
            {
                return Lifted {
                    at,
                    keeps_base: true,
                };
            }
            return self.lifted_value(branch, &at);
        }
        Lifted {
            at: at.clone(),
            keeps_base: false,
        }
    }
}

/// Where a value is from, and whether it is what the amended object had.
struct Lifted {
    at: At,
    keeps_base: bool,
}

/// `expr` without the locals bound around it.
fn without_locals(mut expr: &Expr) -> &Expr {
    while let Expr::Let(_, _, inner) | Expr::TemplateLocals(_, inner) | Expr::LateLocals(_, inner) =
        expr
    {
        expr = inner;
    }
    expr
}

/// The property `entry` is, where it gives the member `name` a value.
fn assignment<'a>(entry: &'a Entry, name: &str) -> Option<&'a Property> {
    match entry {
        Entry::Property(prop)
            if &*prop.name == name
                && !has_modifier(&prop.modifiers, Modifier::Local)
                && (prop.value.is_some() || prop.body.is_some()) =>
        {
            Some(prop)
        }
        _ => None,
    }
}

fn assigns(entries: &[Entry], name: &str) -> bool {
    entries
        .iter()
        .any(|entry| assignment(entry, name).is_some())
}

fn failed_property(prop: &Property, message: &EvalError) -> Property {
    let mut prop = prop.clone();
    prop.type_ann = None;
    prop.body = None;
    prop.value = Some(super::failed::throw_failure(message));
    prop
}

/// Put back into the source of `value` the assignments that `written` records
/// where `value` has their failures, so that a later amendment evaluates them
/// again.
fn restore_assignments(
    value: Value,
    written: &Value,
    failures: &IndexMap<Name, EvalError>,
) -> Value {
    let Value::Object(map, Some(mut source)) = value else {
        return value;
    };
    let Value::Object(_, Some(written)) = written else {
        return Value::Object(map, Some(source));
    };
    // Whether `entry` is the failure that replaced an assignment, and of what.
    let replaced = |entry: &Entry| {
        let Entry::Property(prop) = entry else {
            return None;
        };
        let failure = failures.get(prop.name.as_ref())?;
        matches!(&prop.value, Some(Expr::Throw(message))
            if matches!(&**message, Expr::String(message) if **message == *failure.message()))
        .then(|| prop.name.clone())
    };
    let names: Vec<Name> = source.entries.iter().filter_map(replaced).collect();
    let restored = Arc::make_mut(&mut source);
    let mut entries = Vec::new();
    let mut scopes = Vec::new();
    for (index, entry) in restored.entries.iter().enumerate() {
        let scope = restored.entry_scopes.get(index).cloned().flatten();
        let Some(name) = names.iter().find(|name| assignment(entry, name).is_some()) else {
            entries.push(entry.clone());
            scopes.push(scope);
            continue;
        };
        // The chain goes in once, where the last failure stood.
        if replaced(entry).is_none()
            || restored.entries[index + 1..]
                .iter()
                .any(|later| replaced(later).as_ref() == Some(name))
        {
            continue;
        }
        // Every assignment as the first pass recorded it: a body amends the
        // ones before it, each in the scope it was written in.
        for (at, entry) in written.entries.iter().enumerate() {
            if assignment(entry, name).is_some() {
                entries.push(entry.clone());
                scopes.push(written.entry_scopes.get(at).cloned().flatten());
            }
        }
    }
    restored.entries = entries.into();
    restored.entry_scopes = scopes;
    Value::Object(map, Some(source))
}
