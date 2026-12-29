//! Reading members of objects: `super`, keys, lengths and field bases.

use super::*;

impl Evaluator {
    /// Whether the branch `generator` takes in `scope` assigns the property
    /// `field`. A condition that cannot be decided here counts as assigning.
    fn when_assigns(
        &mut self,
        generator: &crate::parser::WhenGenerator,
        field: &str,
        scope: &Scope,
        depth: usize,
    ) -> bool {
        if !super::amend::when_mentions(generator, field) {
            return false;
        }
        let branch = match self.eval_expr(
            &generator.condition,
            &scope.header_for(&generator.condition),
            depth,
        ) {
            Ok(Value::Bool(true)) => Some(&generator.body),
            Ok(Value::Bool(false)) => generator.else_body.as_ref(),
            _ => return true,
        };
        branch.is_some_and(|body| {
            body.iter().any(|entry| match entry {
                Entry::Property(prop) => {
                    &*prop.name == field && !has_modifier(&prop.modifiers, Modifier::Local)
                }
                Entry::WhenGenerator(nested) => self.when_assigns(nested, field, scope, depth + 1),
                _ => false,
            })
        })
    }

    pub(super) fn eval_super_member(
        &mut self,
        field: &str,
        scope: &Scope,
        depth: usize,
        property_access: bool,
    ) -> Result<Value> {
        if depth > self.max_depth || crate::stack::exhausted() {
            crate::stack::limit_hit();
            return Err(Error::Eval("maximum recursion depth exceeded".into()));
        }
        if let Some(Value::List(items)) = scope.get("super") {
            let mut length = scope.receiver_list_base.unwrap_or(items.len());
            if let Some(entries) = &scope.receiver_entries {
                self.eval_listing_length(entries, scope, depth + 1, &mut length)?;
            }
            return match field {
                "length" => Ok(Value::Int(length as i64)),
                "isEmpty" => Ok(Value::Bool(length == 0)),
                "isNotEmpty" => Ok(Value::Bool(length != 0)),
                "first" | "last" => {
                    if length == 0 {
                        return Err(Error::eval(format!("{field} called on an empty Listing")));
                    }
                    let target = if field == "first" { 0 } else { length - 1 };
                    let mut value = items.get(target).cloned();
                    if let Some(entries) = &scope.receiver_entries {
                        let mut position = scope.receiver_list_base.unwrap_or(items.len());
                        self.eval_listing_member(
                            entries,
                            scope,
                            depth + 1,
                            target,
                            &mut position,
                            &mut value,
                            &[],
                            items.elem_class(),
                        )?;
                    }
                    value.ok_or_else(|| {
                        Error::eval(format!("listing index {target} is out of bounds"))
                    })
                }
                "default" if items.kind() == ListKind::Listing => Ok(items
                    .layers()
                    .and_then(|layers| layers.default.clone())
                    .unwrap_or_else(|| implicit_listing_default(items.elem_class()))),
                _ => Err(Error::eval(format!("field not found: {field}"))),
            };
        }
        let Some(Value::Object(map, source)) = scope.get("super") else {
            return Err(Error::Eval("undefined variable: super".into()));
        };
        if let Some(source) = source {
            if let Some(message) = poisoned_member_error(Some(source.as_ref()), field) {
                return Err(Error::eval(message));
            }
            let entry = source
                .entries
                .iter()
                .enumerate()
                .rev()
                .find_map(|(index, entry)| match entry {
                    Entry::Property(prop)
                        if &*prop.name == field
                            && !has_modifier(&prop.modifiers, Modifier::Local) =>
                    {
                        Some((index, prop))
                    }
                    _ => None,
                });
            if let Some((index, prop)) = entry {
                let definition = restore_scope(&capture_object_source_scope(source));
                let owners =
                    entry_scope_owners(&source.entries, Some(&source.entry_scopes), Some(source));
                let mut receiver = Scope {
                    receiver_entries: scope.receiver_entries.clone(),
                    ..Scope::default()
                };
                if let Some(Value::Object(members, _)) = scope.get("this") {
                    for (name, value) in members.iter() {
                        receiver.set(name, value.clone());
                    }
                }
                if let Some(this) = scope.get("this") {
                    receiver.set("this", this.clone());
                }
                // The inherited member reads what the receiver defines, even
                // a member it has not bound yet (late binding).
                if let Some(entries) = &scope.receiver_entries {
                    for name in property_reference_names(prop) {
                        if receiver.get(&name).is_some() {
                            continue;
                        }
                        let late = entries.iter().rev().find_map(|entry| match entry {
                            Entry::Property(late)
                                if late.name == name
                                    && late.value.is_some()
                                    && !has_modifier(&late.modifiers, Modifier::Local)
                                    && &*late.name != field =>
                            {
                                Some(late)
                            }
                            _ => None,
                        });
                        if let Some(late) = late
                            && let Ok(Some(value)) = self.eval_property(late, scope, depth + 1)
                        {
                            receiver.set(&name, value);
                        }
                    }
                }
                // A later `when` that assigns the member has the final word,
                // which only the evaluated object holds.
                let overridden =
                    source
                        .entries
                        .iter()
                        .enumerate()
                        .skip(index + 1)
                        .any(|(position, entry)| {
                            let Entry::WhenGenerator(generator) = entry else {
                                return false;
                            };
                            let written = scope_for_object_entry(
                                position,
                                &receiver,
                                Some(&source.entry_scopes),
                                &owners,
                                Some((&definition, &source.body_members)),
                            );
                            self.when_assigns(generator, field, &written, depth + 1)
                        });
                if !overridden {
                    let mut active = scope_for_object_entry(
                        index,
                        &receiver,
                        Some(&source.entry_scopes),
                        &owners,
                        Some((&definition, &source.body_members)),
                    );
                    // Reconstruct a body amendment from its own parent, rather
                    // than reapplying it to the already-amended cached member.
                    if prop.body.is_some() {
                        let has_parent_member = matches!(active.get("super"),
                            Some(Value::Object(parent, _)) if parent.contains_key(field));
                        let inherited = if has_parent_member {
                            self.eval_super_member(field, &active, depth + 1, true)?
                        } else {
                            Value::Null
                        };
                        active.set(field, inherited);
                    }
                    if let Some(value) = self.eval_property(prop, &active, depth + 1)? {
                        return Ok(value);
                    }
                }
            }
        }
        match field {
            "length" | "keys" | "isEmpty" | "isNotEmpty"
                if property_access
                    && source
                        .as_ref()
                        .is_none_or(|source| source.type_name.is_none()) =>
            {
                let mut keys = IndexMap::new();
                if source.as_ref().is_some_and(|source| source.is_parsed_json) {
                    keys.extend(map.keys().map(|key| (key.clone(), ())));
                } else if let Some(entries) = &scope.receiver_entries {
                    self.eval_receiver_keys(entries, scope, depth + 1, &mut keys)?;
                } else {
                    keys.extend(map.keys().map(|key| (key.clone(), ())));
                }
                return Ok(match field {
                    "length" => Value::Int(keys.len() as i64),
                    "keys" => Value::List(ListValue::new(
                        ListKind::Set,
                        keys.into_keys()
                            .map(|key| crate::value::mapping_storage_value(&key))
                            .collect::<Vec<_>>(),
                    )),
                    "isEmpty" => Value::Bool(keys.is_empty()),
                    _ => Value::Bool(!keys.is_empty()),
                });
            }
            _ => {}
        }
        if let Some(value) = map.get(field) {
            return Ok(value.clone());
        }
        if field == "text"
            && source
                .as_ref()
                .is_some_and(|source| source.type_name.as_deref() == Some("ModuleOutput"))
        {
            let context = scope
                .get(MODULE_OUTPUT_TEXT_CONTEXT)
                .ok_or_else(|| Error::Eval("missing ModuleOutput text context".into()))?;
            return self.module_output_text(context, depth + 1);
        }
        // An untyped object's prototype supplies an empty Dynamic default
        // for a newly declared property, never a member of an outer object.
        if property_access
            && source
                .as_ref()
                .is_none_or(|source| source.type_name.is_none())
        {
            return Ok(Value::Object(Arc::default(), None));
        }
        Err(Error::eval(format!("field not found: {field}")))
    }

    /// Enumerate receiver members without evaluating their values. Mapping
    /// metadata such as super.length includes entries after the current one.
    pub(super) fn eval_receiver_keys(
        &mut self,
        entries: &[Entry],
        scope: &Scope,
        depth: usize,
        keys: &mut IndexMap<Arc<str>, ()>,
    ) -> Result<()> {
        if depth > self.max_depth || crate::stack::exhausted() {
            crate::stack::limit_hit();
            return Err(Error::Eval("maximum recursion depth exceeded".into()));
        }
        let scope = scope.rewalk_body();
        for entry in entries {
            match entry {
                // Locals are values, not members. Evaluating a local that
                // reads super.length while counting would re-enter this walk.
                Entry::Property(prop) if has_modifier(&prop.modifiers, Modifier::Local) => {}
                Entry::Property(prop)
                    if &*prop.name != "default"
                        && !has_modifier(&prop.modifiers, Modifier::Hidden) =>
                {
                    keys.insert(prop.name.as_ref().into(), ());
                }
                Entry::DynProperty(key, _) => {
                    let key = self.eval_expr(key, &scope.header_for(key), depth + 1)?;
                    keys.insert(value_to_key(&key)?, ());
                }
                Entry::Spread(expr) => {
                    let value = self.eval_expr(expr, &scope.header_for(expr), depth + 1)?;
                    check_iterable(&value)?;
                    if let Value::Object(map, _) = value {
                        keys.extend(map.keys().map(|key| (key.clone(), ())));
                    }
                }
                Entry::ForGenerator(generator) => {
                    let collection = self.eval_expr(
                        &generator.collection,
                        &scope.header_for(&generator.collection),
                        depth + 1,
                    )?;
                    for (key, value) in
                        collection_to_items(collection).located(generator.at.location())?
                    {
                        let mut iter = scope.child();
                        iter.set(&generator.val_var, value.clone());
                        if let Some(name) = &generator.key_var {
                            iter.set(name, key.clone());
                        }
                        let variables = std::iter::once((generator.val_var.as_str(), value))
                            .chain(generator.key_var.as_deref().map(|name| (name, key)));
                        scope.open_generator(&mut iter, variables);
                        self.eval_receiver_keys(&generator.body, &iter, depth + 1, keys)?;
                    }
                }
                Entry::WhenGenerator(generator) => {
                    let condition = self.eval_expr(
                        &generator.condition,
                        &scope.header_for(&generator.condition),
                        depth + 1,
                    )?;
                    let selected = if expect_bool(&condition)? {
                        Some(generator.body.as_slice())
                    } else {
                        generator.else_body.as_deref().map(Vec::as_slice)
                    };
                    if let Some(body) = selected {
                        self.eval_receiver_keys(body, &scope.generator_scope(), depth + 1, keys)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Count listing members without evaluating element values, so metadata
    /// can be read by an element itself without recursing into that element.
    pub(super) fn eval_listing_length(
        &mut self,
        entries: &[Entry],
        scope: &Scope,
        depth: usize,
        length: &mut usize,
    ) -> Result<()> {
        if depth > self.max_depth || crate::stack::exhausted() {
            crate::stack::limit_hit();
            return Err(Error::Eval("maximum recursion depth exceeded".into()));
        }
        let scope = scope.rewalk_body();
        for entry in entries {
            match entry {
                Entry::Elem(_) => *length += 1,
                Entry::DynProperty(index, _) => {
                    let index = self.eval_expr(index, &scope.header_for(index), depth + 1)?;
                    if let Value::Int(index) = index
                        && usize::try_from(index).ok() == Some(*length)
                    {
                        *length += 1;
                    }
                }
                // Locals are values, not members. Evaluating a local that
                // reads super.length while counting would re-enter this walk.
                Entry::Property(prop) if has_modifier(&prop.modifiers, Modifier::Local) => {}
                Entry::Spread(expr) => {
                    let value = self.eval_expr(expr, &scope.header_for(expr), depth + 1)?;
                    *length += listing_spread_values(value)?.len();
                }
                Entry::ForGenerator(generator) => {
                    let collection = self.eval_expr(
                        &generator.collection,
                        &scope.header_for(&generator.collection),
                        depth + 1,
                    )?;
                    for (key, value) in
                        collection_to_items(collection).located(generator.at.location())?
                    {
                        let mut iter = scope.child();
                        iter.set(&generator.val_var, value.clone());
                        if let Some(name) = &generator.key_var {
                            iter.set(name, key.clone());
                        }
                        let variables = std::iter::once((generator.val_var.as_str(), value))
                            .chain(generator.key_var.as_deref().map(|name| (name, key)));
                        scope.open_generator(&mut iter, variables);
                        self.eval_listing_length(&generator.body, &iter, depth + 1, length)?;
                    }
                }
                Entry::WhenGenerator(generator) => {
                    let condition = self.eval_expr(
                        &generator.condition,
                        &scope.header_for(&generator.condition),
                        depth + 1,
                    )?;
                    let selected = if expect_bool(&condition)? {
                        Some(generator.body.as_slice())
                    } else {
                        generator.else_body.as_deref().map(Vec::as_slice)
                    };
                    if let Some(body) = selected {
                        self.eval_listing_length(
                            body,
                            &scope.generator_scope(),
                            depth + 1,
                            length,
                        )?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Evaluate the object an `expr.field` / `expr?.field` access reads from.
    ///
    /// An `import("uri")` base is narrowed to the single field being read, so
    /// `import("mod.pkl").field` leaves the module's other properties
    /// unevaluated just as `import "mod.pkl" as Mod` + `Mod.field` does.
    pub(super) fn eval_field_base(
        &mut self,
        obj_expr: &Expr,
        field: &str,
        scope: &Scope,
        depth: usize,
    ) -> Result<Value> {
        if let Expr::Import(uri, module_path) = obj_expr {
            let requested = HashSet::from_iter([nm(field)]);
            return self.eval_import_expr(uri, Path::new(module_path), depth, Some(requested));
        }
        self.eval_expr(obj_expr, scope, depth + 1)
    }
}

#[cfg(not(feature = "native-io"))]
/// The error of the first failed member rendering `value` would output: a
/// failed property of a module object it contains.
pub(super) fn rendered_member_failure(value: &Value) -> Option<&EvalError> {
    rendered_member_failure_in(value, &mut HashSet::default())
}

#[cfg(not(feature = "native-io"))]
/// A module's value can hold amended copies of itself (`(this) { ... }`), so
/// its members share sub-objects and the same one is reachable many ways:
/// each shared object is searched once, or the walk is exponential.
fn rendered_member_failure_in<'a>(
    value: &'a Value,
    seen: &mut HashSet<usize>,
) -> Option<&'a EvalError> {
    match value {
        Value::Object(map, source) => {
            if !seen.insert(Arc::as_ptr(map) as *const () as usize) {
                return None;
            }
            source
                .as_ref()
                .and_then(|source| source.poisoned_members.as_ref())
                .and_then(|members| members.values().find(|member| member.rendered))
                .map(|member| &member.message)
                .or_else(|| {
                    map.values()
                        .find_map(|member| rendered_member_failure_in(member, seen))
                })
        }
        Value::List(items) => {
            if !seen.insert(items.items_ptr() as *const () as usize) {
                return None;
            }
            items
                .iter()
                .find_map(|item| rendered_member_failure_in(item, seen))
        }
        Value::Failed(message) => Some(message),
        _ => None,
    }
}

/// The members of an object that failed to evaluate and that it outputs.
pub(super) fn rendered_poisoned_members(
    source: Option<&ObjectSource>,
) -> impl Iterator<Item = (&Name, &PoisonedMember)> {
    source
        .and_then(|source| source.poisoned_members.as_deref())
        .into_iter()
        .flatten()
        .filter(|(_, member)| member.rendered)
}

/// Raise the error of the first of `names` that failed on `object`, for
/// built-in code that reads those members and would take one missing from the
/// object as unset.
pub(super) fn raise_failed_members(object: &Value, names: &[&str]) -> Result<()> {
    let Value::Object(_, source) = object else {
        return Ok(());
    };
    match names
        .iter()
        .find_map(|name| poisoned_member_error(source.as_deref(), name))
    {
        Some(message) => Err(Error::eval(message)),
        None => Ok(()),
    }
}

/// Return a deferred member error when that exact member is read.
pub(super) fn poisoned_member_error(
    source: Option<&ObjectSource>,
    field: &str,
) -> Option<EvalError> {
    source
        .and_then(|source| source.poisoned_members.as_ref())
        .and_then(|members| members.get(field))
        .map(|member| member.message.clone())
}

/// Whether `prop` reads the module's `super`, rather than an object's own
/// `super` in a nested body. Inherited properties with a module-super read
/// retain the value computed in their defining module when a child overrides
/// other members.
pub(super) fn property_reads_module_super(prop: &Property) -> bool {
    prop.value.as_ref().is_some_and(expr_reads_module_super)
}

/// Check object members copied at runtime (by a spread or generator) against
/// immutable members of the receiver they amend. A temporary property models
/// the assignment performed by copying the value into the receiver.
pub(super) fn immutable_copied_member_error<'a>(
    names: impl IntoIterator<Item = &'a Arc<str>>,
    inherited: &ObjectSource,
) -> Option<EvalError> {
    names.into_iter().find_map(|name| {
        inherited.entries.iter().find_map(|entry| match entry {
            Entry::Property(prop) if *prop.name == **name => immutable_member_error(
                &Property {
                    value: Some(Expr::Null),
                    modifiers: Vec::new(),
                    // Copied, so written nowhere.
                    at: Default::default(),
                    ..prop.as_ref().clone()
                },
                prop,
            ),
            _ => None,
        })
    })
}

pub(super) fn expr_reads_module_super(expr: &Expr) -> bool {
    match expr {
        Expr::Ident(name) => name == "super",
        Expr::TemplateLocals(bindings, value) => {
            !bindings.0.iter().any(|(name, _)| &**name == "super") && expr_reads_module_super(value)
        }
        Expr::LateLocals(locals, value) => {
            locals
                .0
                .iter()
                .any(|local| local.value.as_ref().is_some_and(expr_reads_module_super))
                || expr_reads_module_super(value)
        }
        Expr::Field(value, _)
        | Expr::NullSafeField(value, _)
        | Expr::Unop(_, value)
        | Expr::Throw(value)
        | Expr::Trace(value, _)
        | Expr::Constraint(value, _)
        | Expr::Read(value, _)
        | Expr::ReadOrNull(value, _)
        | Expr::ReadGlob(value, _) => expr_reads_module_super(value),
        Expr::Index(left, right) | Expr::Binop(_, left, right) => {
            expr_reads_module_super(left) || expr_reads_module_super(right)
        }
        Expr::Call(callee, args) => {
            expr_reads_module_super(callee) || args.iter().any(expr_reads_module_super)
        }
        Expr::If(condition, then_expr, else_expr) => {
            expr_reads_module_super(condition)
                || expr_reads_module_super(then_expr)
                || expr_reads_module_super(else_expr)
        }
        Expr::Let(_, value, body) => {
            expr_reads_module_super(value) || expr_reads_module_super(body)
        }
        Expr::Is(value, _) | Expr::As(value, _) | Expr::Checked(value, _) => {
            expr_reads_module_super(value)
        }
        Expr::Lambda(_, body) => expr_reads_module_super(body),
        Expr::StringInterpolation(parts) => parts.iter().any(
            |part| matches!(part, StringInterpPart::Expr(expr) if expr_reads_module_super(expr)),
        ),
        // Each of these owns a receiver, so its `super` is not the module's.
        Expr::New(..) | Expr::InferredNew(..) | Expr::ObjectBody(..) => false,
        Expr::Import(..)
        | Expr::ImportGlob(..)
        | Expr::Null
        | Expr::Bool(..)
        | Expr::Int(..)
        | Expr::Float(..)
        | Expr::String(..) => false,
    }
}

#[cfg(all(test, feature = "native-io"))]
mod super_deprecation_tests {
    #[test]
    fn super_property_access_warns_once() {
        let mut evaluator = super::Evaluator::default();
        let source = r#"
class Base {
  @Deprecated { message = "use replacement" }
  old: Int = 1
}
local base = new Base {}
result = (base) { old = super.old + super.old }
"#;
        let value = evaluator
            .eval_source(source, std::path::Path::new("super.pkl"))
            .unwrap();
        assert_eq!(value.to_json()["result"]["old"], 2);
        assert_eq!(evaluator.warned_deprecated.len(), 1);
        assert!(
            evaluator
                .warned_deprecated
                .contains(&("old".into(), Some("use replacement".into())))
        );
    }
}
