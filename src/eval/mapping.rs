use super::*;

pub(super) fn refresh_this_aliases(
    scope: &mut Scope,
    aliases: &[Name],
    properties: &Arc<ObjectMap>,
    source: Option<&Arc<ObjectSource>>,
) {
    let snapshot = Value::Object(Arc::clone(properties), source.cloned());
    scope.set("this", snapshot.clone());
    for alias in aliases {
        scope.set(alias, snapshot.clone());
        scope.mark_this_alias(alias);
    }
}

/// Drop the scope's references to the current `this` snapshot so the property
/// map is uniquely owned again and can grow in place instead of being copied.
/// Callers refresh the snapshot after the insert.
pub(super) fn release_this_aliases(scope: &mut Scope, aliases: &[Name]) {
    for name in std::iter::once("this").chain(aliases.iter().map(|name| &**name)) {
        if scope.vars.contains_key(name)
            && let Some(slot) = Arc::make_mut(&mut scope.vars).get_mut(name)
        {
            *slot = Value::Null;
        }
    }
}

/// Insert a module property, first releasing the module scope's `this` and
/// `module` snapshots of the property map so it grows in place.
pub(super) fn module_props_insert(
    scope: &mut Scope,
    properties: &mut Arc<ObjectMap>,
    key: impl Into<Arc<str>>,
    value: Value,
) {
    for name in ["this", "module"] {
        if scope.vars.contains_key(name)
            && let Some(slot) = Arc::make_mut(&mut scope.vars).get_mut(name)
        {
            match slot {
                // The next snapshot takes its source from this one.
                Value::Object(members, Some(source)) if source.is_module_binding() => {
                    *members = Arc::default();
                }
                slot => *slot = Value::Null,
            }
        }
    }
    Arc::make_mut(properties).insert(key.into(), value);
}

pub(super) fn props_insert(
    scope: &mut Scope,
    aliases: &[Name],
    properties: &mut Arc<ObjectMap>,
    key: impl Into<Arc<str>>,
    value: Value,
) {
    release_this_aliases(scope, aliases);
    Arc::make_mut(properties).insert(key.into(), value.into_entry_value());
}

/// Insert a recovered property at its declaration position after later body
/// members have already populated the receiver snapshot.
pub(super) fn props_shift_insert(
    scope: &mut Scope,
    aliases: &[Name],
    properties: &mut Arc<ObjectMap>,
    index: usize,
    key: impl Into<Arc<str>>,
    value: Value,
) {
    release_this_aliases(scope, aliases);
    shift_insert_at(
        Arc::make_mut(properties),
        index,
        key.into(),
        value.into_entry_value(),
    );
}

/// Place `key` at `index`, counted over the map as it stands before the call.
/// `IndexMap::shift_insert` panics when an existing key is moved to `len`, so
/// an existing entry is removed first and the index adjusted for the removal.
pub(super) fn shift_insert_at(map: &mut ObjectMap, mut index: usize, key: Arc<str>, value: Value) {
    if let Some(old) = map.get_index_of(&key) {
        map.shift_remove_index(old);
        if old < index {
            index -= 1;
        }
    }
    map.shift_insert(index.min(map.len()), key, value);
}

/// Insert a receiver member while preserving Mapping key identity for `this`
/// reads that occur later in the same generated body.
pub(super) fn props_insert_mapping(
    scope: &mut Scope,
    aliases: &[Name],
    properties: &mut Arc<ObjectMap>,
    key: Arc<str>,
    value: Value,
    mapping_entries: bool,
) {
    release_this_aliases(scope, aliases);
    let properties = Arc::make_mut(properties);
    let value = value.into_entry_value();
    if mapping_entries {
        super::insert_mapping_entry(properties, key, value);
    } else {
        properties.insert(key, value);
    }
}

/// Extend a receiver snapshot while retaining a Mapping's semantic key
/// identity for subsequent entries and `this` lookups.
pub(super) fn props_extend_mapping(
    scope: &mut Scope,
    aliases: &[Name],
    properties: &mut Arc<ObjectMap>,
    entries: impl Iterator<Item = (Arc<str>, Value)>,
    mapping_entries: bool,
) {
    release_this_aliases(scope, aliases);
    let properties = Arc::make_mut(properties);
    for (key, value) in entries {
        let value = value.into_entry_value();
        if mapping_entries {
            super::insert_mapping_entry(properties, key, value);
        } else {
            properties.insert(key, value);
        }
    }
}

/// Apply a mapping's default template to an `["key"] = expr` entry.
///
/// An untyped value (a `Dynamic`, a plain object body, a primitive) is merged
/// onto the template as before. A value that is already an instance of a class
/// is kept as-is: an instance of one of the declared value types has nothing to
/// inherit from the template, and an instance of an unrelated class must not be
/// turned into the template's class. When every declared value type is a known
/// class and none matches, this is the type error Apple Pkl reports.
///
/// `type_defaults` are the declared value types as resolved where the Mapping
/// was declared, which `scope`, where the entry is added, may shadow.
pub(super) fn apply_mapping_entry_template(
    template: Option<Value>,
    value: Value,
    value_type_names: &[String],
    type_defaults: &[(String, Value)],
    scope: &Scope,
) -> Result<Value> {
    let merge = |value: Value| match template {
        Some(template) => merge_values(template, value),
        None => value,
    };
    let Value::Object(_, Some(value_src)) = &value else {
        return Ok(merge(value));
    };
    let Some(actual) = value_src.type_name.as_deref() else {
        return Ok(merge(value));
    };
    // A class bound by value where the type was declared (see `typed_member`)
    // accepts an instance of that very class, whatever name this scope gives
    // its own `E`.
    let declared_class = |name: &str| match resolve_dotted(scope, name) {
        Some(Value::Object(_, Some(source))) if name.starts_with('\0') => Some(source),
        _ => None,
    };
    for name in value_type_names {
        if let Some(source) = declared_class(mapping_value_type_base(name))
            && let Some(identity) = &source.type_identity
            && (value_src.type_identity.as_ref() == Some(identity)
                || value_src.parent_type_identities.contains(identity))
        {
            return Ok(value);
        }
    }
    // When every declared value type names a user class where the Mapping was
    // declared, an alias of one included, those classes decide. An amending
    // module's own `class Step` is not the `Step` that an imported
    // `typealias S = Step` names, though the alias expands to that name here.
    let declared_classes = value_type_names
        .iter()
        .map(|name| {
            let name = mapping_value_type_base(name);
            type_defaults
                .iter()
                .find_map(|(declared, value)| match value {
                    Value::Object(_, Some(source))
                        if declared == name && source.kind == ObjectKind::Class =>
                    {
                        let identity = source.type_identity.as_ref()?;
                        let class = source.type_name.as_deref()?;
                        (!identity.starts_with("pkl:")).then_some((identity, class, name))
                    }
                    _ => None,
                })
        })
        .collect::<Option<Vec<_>>>();
    if let Some(classes) = declared_classes.filter(|classes| !classes.is_empty())
        && let Some(actual_identity) = &value_src.type_identity
    {
        // A class value carries its class's identity, but it is a `Class`,
        // not an instance of it.
        if value_src.kind != ObjectKind::Class
            && classes.iter().any(|(identity, ..)| {
                actual_identity == *identity || value_src.parent_type_identities.contains(identity)
            })
        {
            return Ok(value);
        }
        // pkl names a lone class with the module that declares it, and
        // writes a union as it was declared.
        let shown = match classes.as_slice() {
            [(identity, class, _)] => {
                super::classes::qualified_class_name(Some(identity.as_str()), class)
            }
            _ => classes
                .iter()
                .map(|(_, _, name)| *name)
                .collect::<Vec<_>>()
                .join(" | "),
        };
        return Err(Error::eval(format!(
            "Expected value of type `{shown}`, but got type `{}`.",
            object_class_name(Some(value_src), None)
        )));
    }
    let allowed = expand_type_alias_names(value_type_names, scope)
        .into_iter()
        .map(|name| mapping_value_type_base(&name).to_string())
        .collect::<Vec<_>>();
    if allowed.is_empty() {
        return Ok(merge(value));
    }
    if allowed
        .iter()
        .any(|name| matches!(name.as_str(), "Any" | "Dynamic" | "Object" | "Typed"))
    {
        return Ok(value);
    }
    // `new Alias {}` tags the value with the alias name; compare the expanded
    // class chain so an alias of a declared class is accepted.
    let chain = std::iter::once(actual.to_string())
        .chain(value_src.parent_type_names.iter().cloned())
        .collect::<Vec<_>>();
    let chain = expand_type_alias_names(&chain, scope);
    // The identity of the class a declared value type names, where the
    // Mapping was declared: an amending module's own `class E` does not
    // change what an imported `Mapping<String, E>` holds.
    let declared_identity = |name: &str| {
        type_defaults
            .iter()
            .find_map(|(declared, value)| match value {
                Value::Object(_, Some(source))
                    if declared == name && source.type_name.is_some() =>
                {
                    source.type_identity.clone()
                }
                _ => None,
            })
    };
    for name in &allowed {
        // A declared class is matched by identity, as a declared property
        // is: `Previous.EnvRegistry` is not `Current.EnvRegistry`, although
        // both classes are named `EnvRegistry`. A type with no declared class,
        // or a value that carries no identity, is compared by name.
        if let Some(actual) = &value_src.type_identity
            && let Some(expected) = declared_identity(name)
        {
            // A class value carries its class's identity, but it is a
            // `Class`, not an instance of it.
            if value_src.kind != ObjectKind::Class
                && (*actual == expected || value_src.parent_type_identities.contains(&expected))
            {
                return Ok(value);
            }
            continue;
        }
        if chain
            .iter()
            .any(|candidate| type_names_match(name, candidate))
        {
            return Ok(value);
        }
    }
    // Only fail when every alternative is understood: a class in scope, or a
    // primitive that an object can never satisfy. Anything unresolved (an
    // imported qualified alias, a generic collection type) stays lenient.
    let all_known = allowed.iter().all(|name| {
        is_object_incompatible_type_name(name)
            || declared_identity(name).is_some()
            || matches!(
                resolve_dotted(scope, name),
                Some(Value::Object(_, Some(src))) if src.type_name.is_some()
            )
    });
    if all_known {
        // pkl names a lone class with the module that declares it, and
        // writes a union as it was declared.
        let qualify = allowed.len() == 1;
        let shown = allowed
            .iter()
            .map(|name| match declared_class(name) {
                Some(source) => source.type_name.clone().unwrap_or_else(|| name.clone()),
                None => match declared_identity(name) {
                    Some(identity) if qualify && !identity.starts_with("pkl:") => {
                        super::classes::qualified_class_name(Some(&identity), name)
                    }
                    _ => name.clone(),
                },
            })
            .collect::<Vec<_>>();
        return Err(Error::eval(format!(
            "Expected value of type `{}`, but got type `{}`.",
            shown.join(" | "),
            object_class_name(Some(value_src), None)
        )));
    }
    Ok(value)
}

/// Type names an object value can never satisfy.
pub(super) fn is_object_incompatible_type_name(name: &str) -> bool {
    string_literal_type_value(name).is_some()
        || matches!(
            name,
            "Null"
                | "Boolean"
                | "Bool"
                | "Int"
                | "Int8"
                | "Int16"
                | "Int32"
                | "UInt"
                | "UInt8"
                | "UInt16"
                | "UInt32"
                | "Float"
                | "Number"
                | "String"
                | "Duration"
                | "DataSize"
                | "Regex"
                | "Char"
        )
}

/// Expand mapping value type names, replacing type aliases with the class
/// names they name. `Mapping<String, StepDefinition | Group>` with
/// `typealias StepDefinition = Step | BuiltinFactory` expands to
/// `Step`, `BuiltinFactory`, `Group`.
pub(super) fn expand_type_alias_names(names: &[String], scope: &Scope) -> Vec<String> {
    let mut out = Vec::new();
    for name in names {
        expand_type_alias_name(name, scope, &mut out, 0);
    }
    out
}

pub(super) fn expand_type_alias_name(
    name: &str,
    scope: &Scope,
    out: &mut Vec<String>,
    depth: usize,
) {
    let is_default = name.starts_with('*');
    let base = name.trim_start_matches('*').trim_end_matches('?');
    if depth < 8
        && let Some(alias) = alias_of(scope, base)
    {
        let offset = out.len();
        let alias = alias.clone();
        collect_type_expr_class_names(&alias, scope, out, depth + 1);
        if is_default {
            for name in &mut out[offset..] {
                if !name.starts_with('*') {
                    *name = format!("*{name}");
                }
            }
        }
        return;
    }
    let name = if is_default {
        format!("*{base}")
    } else {
        base.to_string()
    };
    if !out.iter().any(|existing| existing == &name) {
        out.push(name);
    }
}

pub(super) fn collect_type_expr_class_names(
    ty: &crate::parser::TypeExpr,
    scope: &Scope,
    out: &mut Vec<String>,
    depth: usize,
) {
    use crate::parser::TypeExpr;
    match ty {
        TypeExpr::Named(name) => expand_type_alias_name(name, scope, out, depth),
        TypeExpr::Constrained(base, _, _) => expand_type_alias_name(base, scope, out, depth),
        TypeExpr::Generic(name, _) => expand_type_alias_name(name, scope, out, depth),
        TypeExpr::Nullable(inner) => collect_type_expr_class_names(inner, scope, out, depth),
        TypeExpr::Union(variants) => {
            for variant in variants {
                collect_type_expr_class_names(variant, scope, out, depth);
            }
        }
    }
}

/// The runtime name of a Mapping value-type alternative. `*` marks the
/// selected alternative of a union but is not part of the type's name.
pub(super) fn mapping_value_type_base(name: &str) -> &str {
    name.trim_start_matches('*')
}

pub(super) fn select_mapping_type_default<'a>(
    type_defaults: &'a [(String, Value)],
    body: &[Entry],
) -> Option<&'a (String, Value)> {
    if type_defaults.len() <= 1 {
        return type_defaults.first();
    }

    let field_names = body.iter().filter_map(|entry| match entry {
        Entry::Property(prop) if !has_modifier(&prop.modifiers, Modifier::Local) => {
            Some(prop.name.as_ref())
        }
        Entry::DynProperty(Expr::String(name), _) => Some(&**name),
        _ => None,
    });

    let mut best = None;
    let mut best_score = 0;
    for candidate in type_defaults {
        let score = field_names
            .clone()
            .filter(|field| object_declares_field(&candidate.1, field))
            .count();
        if score > best_score {
            best = Some(candidate);
            best_score = score;
        }
    }

    // Empty bodies, unknown fields, and ties fall back to the declared union
    // order. This mirrors Pkl's first assignable type behavior when there is no
    // stronger structural signal in the entry body.
    best.or_else(|| type_defaults.first())
}

/// The value type default that `new type_name { ... }` in a typed Mapping
/// builds on. A default of another class never qualifies, even one with the
/// same name: `new Current.EnvRegistry {}` must not become a
/// `Previous.EnvRegistry` because both classes are named `EnvRegistry`.
pub(super) fn select_mapping_type_default_for_new<'a>(
    type_defaults: &'a [(String, Value)],
    type_name: &str,
    scope: &Scope,
) -> Option<&'a (String, Value)> {
    let new_identity = match resolve_dotted(scope, type_name) {
        Some(Value::Object(_, Some(src))) if src.kind == ObjectKind::Class => {
            src.type_identity.clone()
        }
        _ => None,
    };
    let same_class = |value: &Value| match (&new_identity, value) {
        (Some(expected), Value::Object(_, Some(src))) => src
            .type_identity
            .as_ref()
            .is_none_or(|identity| identity == expected),
        _ => true,
    };
    let type_defaults = || type_defaults.iter().filter(|(_, value)| same_class(value));
    type_defaults()
        .find(|(name, _)| name == type_name)
        .or_else(|| type_defaults().find(|(name, _)| type_names_match(name, type_name)))
        .or_else(|| {
            type_defaults().find(|(_, value)| {
                matches!(
                    value,
                    Value::Object(_, Some(src))
                        if src
                            .type_name
                            .as_deref()
                            .is_some_and(|tn| type_names_match(tn, type_name))
                )
            })
        })
}

pub(super) fn type_names_match(a: &str, b: &str) -> bool {
    a == b
        || (a.len() > b.len() && a.ends_with(b) && a.as_bytes()[a.len() - b.len() - 1] == b'.')
        || (b.len() > a.len() && b.ends_with(a) && b.as_bytes()[b.len() - a.len() - 1] == b'.')
}

/// Add to the base's view of an imported module the members only the
/// importer's view has. An import is evaluated only for the fields its importer
/// reads, so each view lacks the others' fields. The base's view stays as it is
/// for the members it has: inherited entries were evaluated against it. `None`
/// when the importer's view adds no member, failure or deprecation.
pub(super) fn merge_partial_module_values(base: &Value, current: &Value) -> Option<Value> {
    let (Value::Object(base_map, base_source), Value::Object(current_map, current_source)) =
        (base, current)
    else {
        return None;
    };
    let added: Vec<_> = current_map
        .iter()
        .filter(|(name, _)| !base_map.contains_key(*name))
        .collect();
    let adds_metadata = match (base_source, current_source) {
        (Some(base), Some(current)) => {
            current.deprecated.keys().any(|name| {
                !base_map.contains_key(name.as_str()) && !base.deprecated.contains_key(name)
            }) || current.poisoned_members.as_ref().is_some_and(|failed| {
                failed.keys().any(|name| {
                    !base_map.contains_key(name)
                        && !current_map.contains_key(name)
                        && !base
                            .poisoned_members
                            .as_ref()
                            .is_some_and(|b| b.contains_key(name))
                })
            })
        }
        _ => false,
    };
    if added.is_empty() && !adds_metadata {
        return None;
    }
    let mut merged = (**base_map).clone();
    merged.extend(
        added
            .iter()
            .map(|(name, value)| ((*name).clone(), (*value).clone())),
    );
    let source = match (base_source, current_source) {
        (Some(base), Some(current)) => {
            let mut source = Arc::clone(base);
            let merged_source = Arc::make_mut(&mut source);
            for (name, message) in &current.deprecated {
                if !base_map.contains_key(name.as_str()) {
                    merged_source
                        .deprecated
                        .entry(name.clone())
                        .or_insert_with(|| message.clone());
                }
            }
            if let Some(current_failed) = &current.poisoned_members {
                let mut failed = merged_source
                    .poisoned_members
                    .as_deref()
                    .cloned()
                    .unwrap_or_default();
                failed.retain(|name, _| base_map.contains_key(name) || !merged.contains_key(name));
                for (name, member) in current_failed.iter() {
                    if !merged.contains_key(name) {
                        failed.entry(name.clone()).or_insert_with(|| member.clone());
                    }
                }
                merged_source.poisoned_members = Some(Arc::new(failed));
            }
            Some(source)
        }
        (None, source) | (source, None) => source.clone(),
    };
    Some(Value::Object(Arc::new(merged), source))
}

/// The expression whose value is that of a mapping entry: a branch of an `if`,
/// the body of a `let` and what is traced give theirs.
#[derive(Clone, Copy)]
pub(super) struct EntryResult {
    /// The address of the expression, which is not evaluated again meanwhile.
    expr: usize,
    /// Whether it amends the mapping's default: it is a body, or a `new` without
    /// a type, which pkl infers from the default.
    amends_default: bool,
}

impl Evaluator {
    /// Evaluates the value of a mapping entry, and tells whether it amends the
    /// mapping's default.
    fn eval_entry_value(
        &mut self,
        expr: &Expr,
        scope: &Scope,
        depth: usize,
    ) -> (Result<Value>, bool) {
        let result = EntryResult {
            expr: std::ptr::from_ref(expr) as usize,
            amends_default: matches!(expr, Expr::New(None, ..))
                || mapping_entry_body(expr).is_some(),
        };
        let around = self.entry_result.replace(result);
        let value = self.eval_expr(expr, scope, depth);
        let result = std::mem::replace(&mut self.entry_result, around).unwrap_or(result);
        (value, result.amends_default)
    }

    /// Notes that the value of `expr` is the one of `result`, about to be
    /// evaluated.
    #[inline]
    pub(super) fn gives_value_of(&mut self, expr: &Expr, result: &Expr) {
        if let Some(entry) = &mut self.entry_result
            && entry.expr == std::ptr::from_ref(expr) as usize
        {
            *entry = EntryResult {
                expr: std::ptr::from_ref(result) as usize,
                amends_default: matches!(result, Expr::New(None, ..) | Expr::ObjectBody(_)),
            };
        }
    }
}

pub(super) fn mapping_entry_body(expr: &Expr) -> Option<&[Entry]> {
    match expr {
        Expr::ObjectBody(body) => Some(body),
        Expr::New(Some(_), body, _) => Some(body),
        _ => None,
    }
}

pub(super) fn apply_mapping_type_annotation(
    value: &mut Value,
    type_ann: Option<&crate::parser::TypeExpr>,
    scope: &Scope,
) {
    let Some(type_ann) = type_ann else {
        return;
    };
    let Value::Object(_, src_slot) = value else {
        return;
    };
    // A type alias of a `Mapping` (`typealias M = Mapping<String, E>`) records
    // the value types of the type it stands for, for a mapping that has none
    // yet: the alias is read in `scope`, which is where the property type was
    // declared only when the mapping is built there (a default). An assigned or
    // nullable value, handled in an amending scope, keeps what it was typed with.
    let untyped = src_slot
        .as_ref()
        .is_none_or(|source| source.mapping_value_types.is_empty());
    let resolved;
    let type_ann = if untyped
        && matches!(type_ann, crate::parser::TypeExpr::Named(_))
        && let Some(generic) = resolve_collection_type(type_ann, scope, 0)
    {
        resolved = generic;
        &resolved
    } else {
        type_ann
    };
    // An untagged object declared a `Mapping` is a mapping.
    if src_slot.is_none() && is_mapping_type(type_ann) {
        *src_slot = Some(Arc::new(mapping_source()));
    }
    let type_names = mapping_value_type_names(type_ann);
    if type_names.is_empty() {
        return;
    }

    // Usually the source already records these types (a property's value
    // re-tagged on every evaluation); copying it would duplicate its whole
    // captured scope for nothing.
    if let Some(src) = src_slot
        && type_names
            .iter()
            .all(|name| src.mapping_value_types.contains(name))
    {
        return;
    }
    let src = src_slot.get_or_insert_with(|| Arc::new(mapping_source()));
    let src = Arc::make_mut(src);
    // The value types are names, resolved later in whatever scope amends the
    // mapping. A class from an imported module is not visible there under
    // that name, so a metadata-only mapping remembers the scope its
    // annotation was written in. Like a `new Mapping`, it leaves out `this` and
    // `outer`: resolving a type name needs neither, and keeping them would pin
    // the declaring object's property map.
    if src.is_metadata_only() && src.mapping_value_types.is_empty() {
        src.captured = SourceScope::lazy(
            scope,
            vec![name_of("outer"), name_of("this")],
            vec!["outer", "this"],
        );
    }
    for name in type_names {
        if !src.mapping_value_types.contains(&name) {
            src.mapping_value_types.push(name);
        }
    }
}

/// The source of a mapping known only by its type: no entries to rebuild it
/// from, just its kind.
pub(super) fn mapping_source() -> ObjectSource {
    ObjectSource {
        entries: Vec::new().into(),
        captured: SourceScope::default(),
        body_members: HashSet::default(),
        is_open: true,
        is_abstract: false,
        type_name: None,
        type_identity: None,
        parent_type_names: Vec::new(),
        parent_type_identities: Vec::new(),
        entry_scopes: Vec::new(),
        evaluated_properties: Vec::new(),
        entry_names: None,
        elements: Vec::new(),
        mapping_value_types: Vec::new(),
        deprecated: IndexMap::new(),
        poisoned_members: None,
        module_annotations: None,
        declared_as: None,
        kind: ObjectKind::Mapping,
        is_parsed_json: false,
        is_module: false,
        hidden_members: None,
        prototype: None,
    }
}

/// Whether `ty` is `Mapping`, `Mapping<K, V>` or a nullable one.
fn is_mapping_type(ty: &crate::parser::TypeExpr) -> bool {
    use crate::parser::TypeExpr;
    match ty {
        TypeExpr::Named(name) | TypeExpr::Generic(name, _) => {
            name.trim_start_matches('*').trim_end_matches('?') == "Mapping"
        }
        TypeExpr::Nullable(inner) => is_mapping_type(inner),
        _ => false,
    }
}

pub(super) fn mapping_value_type_names(type_ann: &crate::parser::TypeExpr) -> Vec<String> {
    use crate::parser::TypeExpr;

    let mut names = Vec::new();
    match type_ann {
        TypeExpr::Generic(name, params) if name == "Mapping" => {
            if let Some(value_type) = params.get(1) {
                collect_mapping_value_type_names(value_type, &mut names);
            }
        }
        TypeExpr::Nullable(inner) => return mapping_value_type_names(inner),
        TypeExpr::Constrained(base, _, _) => {
            // The base is type text. A union value type is parsed so it splits
            // into its alternatives, as for an unconstrained `Mapping`; the
            // common single type needs no parse.
            let parsed = base.contains('|').then(|| {
                crate::parser::parse_type_name(base.trim_start_matches('*').trim_end_matches('?'))
            });
            if let Some(Ok(parsed @ TypeExpr::Generic(..))) = parsed {
                return mapping_value_type_names(&parsed);
            }
            if let Some(value_type) = mapping_value_type_from_name(base) {
                names.push(value_type);
            }
        }
        _ => {}
    }
    names
}

pub(super) fn mapping_value_type_from_name(name: &str) -> Option<String> {
    let name = name.trim_start_matches('*').trim_end_matches('?');
    let inner = name.strip_prefix("Mapping<")?.strip_suffix('>')?;
    let mut depth = 0usize;
    let bytes = inner.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        // Brackets inside a string literal of a constraint do not nest.
        if let Some(end) = string_literal_end(inner, index) {
            index = end;
            continue;
        }
        match bytes[index] {
            b'<' | b'(' => depth += 1,
            b'>' | b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                let value_type = inner[index + 1..].trim();
                return Some(
                    value_type
                        .split(['<', '('])
                        .next()
                        .unwrap_or(value_type)
                        .trim_end_matches('?')
                        .to_string(),
                );
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// The index just past the string literal that starts at `start` in `text`,
/// or `None` when no string literal starts there. Handles `#"..."#` raw
/// strings and `"""` multiline strings.
fn string_literal_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let hashes = bytes[start..].iter().take_while(|&&b| b == b'#').count();
    let quote = start + hashes;
    if bytes.get(quote) != Some(&b'"') {
        return None;
    }
    let quotes = if bytes[quote..].starts_with(b"\"\"\"") {
        3
    } else {
        1
    };
    let closing = [b"\"".repeat(quotes), b"#".repeat(hashes)].concat();
    let escape = [b"\\".to_vec(), b"#".repeat(hashes)].concat();
    let mut index = quote + quotes;
    while index < bytes.len() {
        if bytes[index..].starts_with(&closing) {
            return Some(index + closing.len());
        }
        if bytes[index..].starts_with(&escape) {
            // Skip the escaped byte, which may be a quote.
            index += escape.len() + 1;
        } else {
            index += 1;
        }
    }
    Some(bytes.len())
}

pub(super) fn collect_mapping_value_type_names(
    type_ann: &crate::parser::TypeExpr,
    names: &mut Vec<String>,
) {
    use crate::parser::TypeExpr;

    match type_ann {
        TypeExpr::Named(name) => {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        TypeExpr::Constrained(base, _, _) => {
            if !names.contains(base) {
                names.push(base.clone());
            }
        }
        // Keep only the top-level value type. For example,
        // Mapping<String, Mapping<String, Step>> needs a structured Mapping
        // default, not Step as the default for the outer mapping's entries.
        TypeExpr::Generic(name, _) => {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        TypeExpr::Nullable(inner) => collect_mapping_value_type_names(inner, names),
        TypeExpr::Union(variants) => {
            for variant in variants {
                collect_mapping_value_type_names(variant, names);
            }
        }
    }
}

pub(super) fn validate_new_object_body(
    type_name: &str,
    entries: &[Entry],
    base_src: &ObjectSource,
) -> Result<()> {
    if base_src.is_open {
        return Ok(());
    }

    let base_names: HashSet<Name> = base_src
        .entries
        .iter()
        .filter_map(|entry| {
            if let Entry::Property(prop) = entry {
                Some(prop.name.clone())
            } else {
                None
            }
        })
        .collect();

    for entry in entries {
        match entry {
            Entry::Property(prop)
                if !has_modifier(&prop.modifiers, Modifier::Local)
                    && !base_names.contains(&prop.name) =>
            {
                return Err(Error::eval(format!(
                    "cannot add property '{}' to non-open class {type_name}",
                    prop.name
                )))
                .located(entry.location());
            }
            Entry::DynProperty(Expr::String(key), _) if !base_names.contains(&**key) => {
                return Err(Error::eval(format!(
                    "cannot add property '{key}' to non-open class {type_name}"
                )))
                .located(entry.location());
            }
            _ => {}
        }
    }

    Ok(())
}

/// Whether `entries` (including what their generators produce) consist of
/// elements only, with no properties or keyed entries.
pub(super) fn is_element_only_body(entries: &[Entry]) -> bool {
    fn has_members(entries: &[Entry]) -> bool {
        entries.iter().any(|entry| match entry {
            Entry::DynProperty(..) => true,
            Entry::Property(prop) => !has_modifier(&prop.modifiers, Modifier::Local),
            Entry::ForGenerator(generator) => has_members(&generator.body),
            Entry::WhenGenerator(generator) => {
                has_members(&generator.body)
                    || generator
                        .else_body
                        .as_deref()
                        .is_some_and(|body| has_members(body))
            }
            _ => false,
        })
    }
    entries_are_listing_amendment(entries) && !has_members(entries)
}

/// Finds a property (other than `local`s and `default`) that a listing body
/// assigns, including inside `for` and `when` generators.
pub(super) fn find_listing_body_property(entries: &[Entry]) -> Option<&str> {
    entries.iter().find_map(|entry| match entry {
        Entry::Property(prop)
            if &*prop.name != "default" && !has_modifier(&prop.modifiers, Modifier::Local) =>
        {
            Some(prop.name.as_ref())
        }
        Entry::ForGenerator(generator) => find_listing_body_property(&generator.body),
        Entry::WhenGenerator(generator) => {
            find_listing_body_property(&generator.body).or_else(|| {
                generator
                    .else_body
                    .as_deref()
                    .and_then(|body| find_listing_body_property(body))
            })
        }
        _ => None,
    })
}

pub(super) fn find_default_body_entries(entries: &[Entry]) -> Option<crate::parser::Body> {
    entries.iter().find_map(|entry| {
        if let Entry::Property(prop) = entry
            && &*prop.name == "default"
            && !has_modifier(&prop.modifiers, Modifier::Local)
        {
            return prop.body.clone();
        }
        None
    })
}

pub(super) fn object_declares_field(value: &Value, field: &str) -> bool {
    let Value::Object(map, source) = value else {
        return false;
    };
    map.contains_key(field)
        || source.as_ref().is_some_and(|source| {
            source.entries.iter().any(|entry| match entry {
                Entry::Property(prop) => &*prop.name == field,
                Entry::DynProperty(Expr::String(name), _) => **name == *field,
                _ => false,
            })
        })
}

impl Evaluator {
    /// Find and evaluate a `default { ... }` property in an entry list.
    pub(super) fn find_default_template(
        &mut self,
        entries: &[Entry],
        scope: &Scope,
        depth: usize,
    ) -> Result<Option<Value>> {
        for entry in entries {
            if let Entry::Property(prop) = entry
                && &*prop.name == "default"
                && !has_modifier(&prop.modifiers, Modifier::Local)
            {
                return self.eval_property(prop, scope, depth);
            }
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn eval_mapping_entries_with_type_default(
        &mut self,
        entries: &[crate::parser::Entry],
        scope: &Scope,
        depth: usize,
        map: &mut ObjectMap,
        type_defaults: &[(String, Value)],
        value_type_names: &[String],
        inherited_default: MappingInheritedDefault,
    ) -> Result<()> {
        self.eval_mapping_body(
            entries,
            scope,
            depth,
            map,
            type_defaults,
            value_type_names,
            inherited_default,
            &mut HashSet::default(),
            true,
            None,
        )
    }

    /// Evaluate the entries of one mapping body into `map`. `defined_keys`
    /// holds the keys the body has defined so far, including those its
    /// generators produced: a body may amend its parent's entries, but may
    /// define each key only once.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn eval_mapping_body(
        &mut self,
        entries: &[crate::parser::Entry],
        scope: &Scope,
        depth: usize,
        map: &mut ObjectMap,
        type_defaults: &[(String, Value)],
        value_type_names: &[String],
        inherited_default: MappingInheritedDefault,
        defined_keys: &mut HashSet<Arc<str>>,
        bind_mapping_this: bool,
        // For a generator body, the enclosing one, and which of its late
        // locals no generator variable hides.
        enclosing: Option<(&LateLocals<'_>, Vec<Name>)>,
    ) -> Result<()> {
        let (outer, mut visible) = match enclosing {
            Some((outer, visible)) => (Some(outer), visible),
            None => (None, Vec::new()),
        };
        visible.retain(|name| {
            !entries.iter().any(|entry| {
                matches!(entry, Entry::Property(prop)
                    if has_modifier(&prop.modifiers, Modifier::Local) && prop.name == *name)
            })
        });
        let mut entry_scope = scope.open_body();
        entry_scope.keeps_header |= super::entries::headers_name_a_member(entries);
        let mut deferred_lambdas: Vec<(Name, &crate::parser::Expr)> = Vec::new();
        // Locals reading a key not written yet, and functions reading `this`
        // or one of those, which each entry reading one evaluates again.
        let mut late_locals: Vec<(Name, Expr)> = Vec::new();
        for entry in in_local_order(entries) {
            match entry {
                Entry::Property(prop)
                    if has_modifier(&prop.modifiers, Modifier::Local) && prop.value.is_some() =>
                {
                    let expr = prop.value.as_ref().unwrap();
                    // Bind every local after the locals it reads, so later
                    // locals and entries can reference it (e.g. a non-lambda
                    // local that calls a lambda local).
                    let mixin = prop
                        .type_ann
                        .as_ref()
                        .and_then(|ty| crate::parser::mixin_typed_new(expr, ty));
                    let value = mixin.as_ref().unwrap_or(expr);
                    // Lambda evaluation only captures the current scope; it
                    // does not run the body.
                    let lambda = matches!(expr, crate::parser::Expr::Lambda(..));
                    let late = bind_mapping_this && reads_late(value, &late_locals, &visible);
                    // A local reading the `Mapping` reads it as its `this`.
                    let this_scope = (late && !lambda)
                        .then(|| {
                            let late = LateLocals {
                                scope: &entry_scope,
                                visible: &visible,
                                locals: &late_locals,
                                outer,
                            };
                            self.mapping_this_scope(&late, map, depth)
                        })
                        .transpose()?;
                    let val =
                        self.eval_expr(value, this_scope.as_ref().unwrap_or(&entry_scope), depth);
                    if late {
                        late_locals.push((prop.name.clone(), value.clone()));
                    }
                    match val {
                        // Only reading it raises: it is evaluated again for each
                        // reader. A name not bound yet is retried with the body.
                        Err(Error::Eval(message))
                            if late && !message.starts_with("undefined variable") =>
                        {
                            entry_scope.poison(prop.name.clone(), message);
                        }
                        val => entry_scope.declare(&prop.name, val?),
                    }
                    if lambda {
                        // Bound once for its own readers, then again after the
                        // loop for late binding of overrides.
                        deferred_lambdas.push((prop.name.clone(), expr));
                    }
                }
                Entry::Property(prop)
                    if has_modifier(&prop.modifiers, Modifier::Local) && prop.body.is_some() =>
                {
                    let val =
                        self.eval_entries(prop.body.as_ref().unwrap(), &entry_scope, depth)?;
                    entry_scope.declare(&prop.name, val);
                }
                Entry::ClassDef(name, class_mods, parent, body) => {
                    let defaults = self.eval_class_def(
                        name,
                        class_mods,
                        parent.as_deref(),
                        body,
                        &entry_scope,
                        depth,
                    )?;
                    entry_scope.set(name, defaults);
                }
                Entry::TypeAlias(name, ty, generic) => {
                    self.eval_type_alias(name, ty, generic.as_ref(), &mut entry_scope);
                }
                _ => {}
            }
        }
        // A function may also read a local declared after it.
        loop {
            let found = late_locals.len();
            for (name, expr) in &deferred_lambdas {
                if bind_mapping_this
                    && !late_locals.iter().any(|(late, _)| late == name)
                    && reads_late(expr, &late_locals, &visible)
                {
                    late_locals.push((name.clone(), (*expr).clone()));
                }
            }
            if late_locals.len() == found {
                break;
            }
        }
        for (name, expr) in deferred_lambdas {
            let val = self.eval_expr(expr, &entry_scope, depth)?;
            entry_scope.set(name, val);
        }

        let explicit_default = self
            .find_default_template(entries, &entry_scope, depth)?
            .or(inherited_default.value);
        let explicit_default_entries =
            find_default_body_entries(entries).or(inherited_default.entries);

        let late = LateLocals {
            scope: &entry_scope,
            visible: &visible,
            locals: &late_locals,
            outer,
        };
        let eval_entry = |ev: &mut Self,
                          entry: &crate::parser::Entry,
                          map: &mut ObjectMap,
                          defined_keys: &mut HashSet<Arc<str>>|
         -> Result<()> {
            match entry {
                Entry::Predicate(..) => return Err(member_predicates_unsupported()),
                Entry::DynProperty(key_expr, val_expr) => {
                    // Direct Mapping entries see a snapshot of the entries
                    // evaluated before them through `this`. Generators retain
                    // their lexical `this`, and the cheap single-name probe
                    // keeps ordinary Mapping evaluation on its fast path.
                    let mapping_scope = (bind_mapping_this
                        && (reads_late(key_expr, &late_locals, &visible)
                            || reads_late(val_expr, &late_locals, &visible)))
                    .then(|| ev.mapping_this_scope(&late, map, depth))
                    .transpose()?;
                    let entry_scope = mapping_scope.as_ref().unwrap_or(&entry_scope);
                    let key_scope = &entry_scope.header_for(key_expr);
                    let class_key = ev.class_key_of(key_expr, key_scope);
                    let key = class_key
                        .is_none()
                        .then(|| ev.eval_expr(key_expr, key_scope, depth + 1))
                        .transpose()?;
                    let key_str = match class_key {
                        Some(key) => key,
                        None => value_to_key(
                            key.as_ref().expect("non-class mapping keys are evaluated"),
                        )?,
                    };
                    // Mapping storage preserves Pkl key identity: `1`, `1.0`
                    // and `"1"` are distinct mapping keys.
                    // Object-body entries may amend an earlier value from this
                    // body.
                    let storage_key =
                        equivalent_mapping_key(map, &key_str).unwrap_or_else(|| key_str.clone());
                    if let Some(key) = key.as_ref() {
                        ev.remember_mapping_key(storage_key.clone(), key);
                    }
                    // A value replacing an inherited entry cannot read what it
                    // replaces: its own key through `this` is itself.
                    let replacing = (bind_mapping_this
                        && !matches!(val_expr, Expr::ObjectBody(_))
                        && map.contains_key(&storage_key)
                        && !defined_keys.contains(&key_str)
                        && reads_late(val_expr, &late_locals, &visible))
                    .then(|| {
                        let mut masked = map.clone();
                        masked.insert(
                            storage_key.clone(),
                            Value::Failed("A stack overflow occurred.".into()),
                        );
                        ev.failed_seen = true;
                        // The locals it reads see the entry masked too.
                        ev.mapping_this_scope(&late, &masked, depth)
                    })
                    .transpose()?;
                    let entry_scope = replacing.as_ref().unwrap_or(entry_scope);
                    // A function `default` builds each entry's template from the
                    // entry's key.
                    let applied_default;
                    // Only an object body or an untyped `new { ... }` (possibly
                    // behind `if`, `let` or `trace`) reads the `default`. An entry
                    // body that amends an existing entry amends itself instead.
                    let explicit_default = if let Some(function @ Value::Lambda(..)) =
                        &explicit_default
                        && reads_mapping_default(val_expr)
                        && !(map.contains_key(&storage_key)
                            && matches!(val_expr, Expr::ObjectBody(_)))
                    {
                        let arg = key
                            .clone()
                            .unwrap_or_else(|| Value::String(key_str.clone()));
                        applied_default =
                            Some(ev.apply_function(function, &[arg], entry_scope, depth)?);
                        &applied_default
                    } else {
                        &explicit_default
                    };
                    if !insert_mapping_key(defined_keys, &key_str) {
                        let key = match key.as_ref() {
                            None => key_str.to_string(),
                            Some(Value::String(s)) => format!("{s:?}"),
                            Some(key) => value_to_display(key),
                        };
                        return Err(Error::eval(format!(
                            "Duplicate definition of member `{key}`."
                        )));
                    }
                    if let Some(Value::Object(existing_map, Some(existing_src))) =
                        map.get(&storage_key)
                        && let Expr::ObjectBody(body) = val_expr
                    {
                        let val = ev.eval_amended_object(
                            existing_map,
                            existing_src,
                            body,
                            entry_scope,
                            depth,
                        )?;
                        map.insert(storage_key, val.into_entry_value());
                        return Ok(());
                    }
                    // An entry body of a `Listing` value amends a listing: an
                    // inherited entry's, else the mapping's `default`, else an
                    // empty one. The declared value type decides: `Listing`, or
                    // a union containing `Listing` when the body has only
                    // elements. An untyped element-only body is a Dynamic
                    // rendered as a listing.
                    let expanded_value_type_names =
                        expand_type_alias_names(value_type_names, entry_scope);
                    let selected_value_type = |name: &String| {
                        expanded_value_type_names.len() == 1 || name.starts_with('*')
                    };
                    let listing_value_type = expanded_value_type_names.iter().any(|name| {
                        selected_value_type(name)
                            && mapping_value_type_base(name).split('<').next() == Some("Listing")
                    });
                    // A selected Dynamic alternative can render an
                    // element-only object body as a listing. A bare Mapping
                    // has no value type at all.
                    let dynamic_value_type = expanded_value_type_names.iter().any(|name| {
                        selected_value_type(name) && mapping_value_type_base(name) == "Dynamic"
                    });
                    // Amending an inherited entry that failed leaves its failure.
                    if matches!(val_expr, Expr::ObjectBody(_))
                        && matches!(map.get(&storage_key), Some(Value::Failed(_)))
                    {
                        return Ok(());
                    }
                    // `["a"] = new { 1 }` for a `Listing` value type builds the
                    // listing like the body `["a"] { 1 }` does.
                    let listing_body;
                    let val_expr = match val_expr {
                        Expr::New(None, body, _) if listing_value_type => {
                            listing_body = Expr::ObjectBody(body.clone());
                            &listing_body
                        }
                        _ => val_expr,
                    };
                    // An untyped `new` that an `if` or `let` picks as a
                    // `Listing` value amends the same listing a plain `new`
                    // does: an inherited entry's, else the `default`, else an
                    // empty one.
                    if listing_value_type
                        && matches!(
                            val_expr,
                            Expr::If(..)
                                | Expr::Let(..)
                                | Expr::Trace(..)
                                | Expr::TemplateLocals(..)
                                | Expr::LateLocals(..)
                        )
                    {
                        let base = match (map.get(&storage_key), &explicit_default) {
                            (Some(Value::List(items)), _) | (_, Some(Value::List(items))) => {
                                Value::List(items.clone().with_kind(ListKind::Listing))
                            }
                            _ => Value::List(ListValue::new(ListKind::Listing, Vec::new())),
                        };
                        let mut amended = val_expr.clone();
                        crate::parser::rewrite_untyped_result_new(&mut amended, &mut |entries| {
                            Expr::Binop(
                                BinOp::Add,
                                ExprBox::new(Expr::Ident("#parent:value".into())),
                                ExprBox::new(Expr::ObjectBody(entries)),
                            )
                        });
                        let mut amend_scope = entry_scope.child();
                        amend_scope.set("#parent:value", base);
                        let val = ev.eval_expr(&amended, &amend_scope, depth + 1);
                        let val = ev.defer_member_error(val)?;
                        map.insert(storage_key, val.into_entry_value());
                        return Ok(());
                    }
                    if let Expr::ObjectBody(body) = val_expr
                        && (matches!(map.get(&storage_key), Some(Value::List(_)))
                            || listing_value_type
                            || ((dynamic_value_type || value_type_names.is_empty())
                                && matches!(explicit_default, None | Some(Value::List(_)))
                                && is_element_only_body(body)))
                    {
                        let amends_dynamic = !listing_value_type
                            && matches!(
                                map.get(&storage_key),
                                Some(Value::List(items)) if items.kind() == ListKind::Dynamic
                            );
                        if !amends_dynamic && find_listing_body_property(body).is_some() {
                            return Err(Error::Eval(
                                "Object of type `Listing` cannot have a property (other than \
                                 `default`)."
                                    .into(),
                            ));
                        }
                        let base = match (map.get(&storage_key), &explicit_default) {
                            (Some(existing @ Value::List(_)), _) => existing.clone(),
                            (_, Some(default @ Value::List(_))) => default.clone(),
                            // Amending nothing makes the selected `Listing`,
                            // else a `Dynamic`.
                            _ if listing_value_type => {
                                Value::List(ListValue::new(ListKind::Listing, Vec::new()))
                            }
                            _ => Value::List(ListValue::new(ListKind::Dynamic, Vec::new())),
                        };
                        // A `default { 1 }` is evaluated without the value type,
                        // as an element-only `Dynamic`; amended as an entry of a
                        // `Listing` type it is a `Listing`.
                        let base = match base {
                            Value::List(items)
                                if listing_value_type && items.kind() == ListKind::Dynamic =>
                            {
                                Value::List(items.with_kind(ListKind::Listing))
                            }
                            other => other,
                        };
                        let val = ev.eval_value_amendment(base, body, entry_scope, depth);
                        let val = ev.defer_member_error(val)?;
                        map.insert(storage_key, val.into_entry_value());
                        return Ok(());
                    }
                    // A body for a `Mapping` value builds a `Mapping`, with the
                    // keys and values its type names.
                    // A bare body amends an inherited entry; `new` starts afresh.
                    let value_body = match val_expr {
                        Expr::ObjectBody(body) if !map.contains_key(&storage_key) => Some(body),
                        Expr::New(None, body, _) => Some(body),
                        _ => None,
                    };
                    if let Some(body) = value_body
                        && explicit_default.is_none()
                        // A class value type was resolved where it was written.
                        && type_defaults.is_empty()
                        && let [name] = expanded_value_type_names.as_slice()
                        && mapping_value_type_base(name).split('<').next() == Some("Mapping")
                        && let Some(mut base) = empty_mapping_or_listing("Mapping")
                    {
                        let ty = crate::parser::parse_type_name(name.trim_start_matches('*'))?;
                        apply_mapping_type_annotation(&mut base, Some(&ty), entry_scope);
                        let val = ev.eval_value_amendment(base, body, entry_scope, depth);
                        let val = ev.defer_member_error(val)?;
                        map.insert(storage_key, val.into_entry_value());
                        return Ok(());
                    }
                    // An element-only entry body is valid only for an
                    // untyped Mapping or a selected Listing/Dynamic value
                    // type. Otherwise Pkl tries to amend the selected value
                    // type and rejects the element, rather than silently
                    // constructing a Dynamic object.
                    if let Expr::ObjectBody(body) = val_expr
                        && is_element_only_body(body)
                        && !value_type_names.is_empty()
                        && !listing_value_type
                        && !dynamic_value_type
                        // A user class keeps the normal amendment path so
                        // it can report the class's qualified name.
                        && !type_defaults.iter().any(|(_, value)| {
                            matches!(value, Value::Object(_, Some(source)) if source.type_identity.is_some())
                        })
                    {
                        let value_type = expanded_value_type_names
                            .first()
                            .map(String::as_str)
                            .unwrap_or("Mapping value");
                        return Err(Error::eval(format!(
                            "Object of type `{value_type}` cannot have an element."
                        )));
                    }
                    // `new { ... }` for a `Mixin` value is a mixin, not an object.
                    let mixin_body = match val_expr {
                        Expr::New(None, body, params) => Some((body, params.clone())),
                        Expr::ObjectBody(body) => Some((body, Vec::new())),
                        _ => None,
                    };
                    if let Some((body, params)) = mixin_body
                        && expanded_value_type_names.iter().any(|name| {
                            selected_value_type(name) && mapping_value_type_base(name) == "Mixin"
                        })
                    {
                        let mixin = Expr::New(Some("Mixin".into()), body.clone(), params);
                        let val = ev.eval_expr(&mixin, entry_scope, depth + 1)?;
                        map.insert(storage_key, val.into_entry_value());
                        return Ok(());
                    }
                    // `new { ... }` takes its type from the Mapping's value type
                    // and amends its `default`, like a bare `[key] { ... }` body.
                    // A builtin value type such as `Dynamic` or `Listing` keeps its
                    // own `new` evaluation, and a union (of classes or with a
                    // builtin) has no single type to infer.
                    let inferred_body;
                    let val_expr = match val_expr {
                        Expr::New(None, body, _)
                            if expanded_value_type_names.len() == 1
                                && matches!(
                                    type_defaults,
                                    [(_, Value::Object(_, Some(source)))] if source.type_name.is_some()
                                ) =>
                        {
                            inferred_body = Expr::ObjectBody(body.clone());
                            &inferred_body
                        }
                        _ => val_expr,
                    };
                    let type_default = match val_expr {
                        Expr::ObjectBody(body) => select_mapping_type_default(type_defaults, body)
                            .map(|(name, value)| (Some(name.as_str()), value)),
                        Expr::New(Some(type_name), _, _) => select_mapping_type_default_for_new(
                            type_defaults,
                            type_name,
                            entry_scope,
                        )
                        .map(|(name, value)| (Some(name.as_str()), value)),
                        Expr::New(None, _, _) => None,
                        _ => type_defaults
                            .first()
                            .map(|(name, value)| (Some(name.as_str()), value)),
                    };
                    // `new T { ... }` constructs a fresh T. It never amends the
                    // mapping's `default`, so only T's own defaults apply. In
                    // particular a `default` of another class (the synthetic
                    // `new Step {}` of `new Mapping<String, Step> {}`) must not
                    // turn a `new Group {}` entry into a Step.
                    let is_typed_new = matches!(val_expr, Expr::New(Some(_), _, _));
                    let default_template = match (type_default, explicit_default.as_ref()) {
                        (Some((type_name, type_default)), _) if is_typed_new => {
                            Some((type_name, type_default.clone()))
                        }
                        (None, _) if is_typed_new => None,
                        (Some((type_name, type_default)), Some(explicit_default)) => Some((
                            type_name,
                            merge_values(type_default.clone(), explicit_default.clone()),
                        )),
                        (Some((type_name, type_default)), None) => {
                            Some((type_name, type_default.clone()))
                        }
                        (None, Some(explicit_default)) => Some((None, explicit_default.clone())),
                        (None, None) => None,
                    };
                    // If the default template has ObjectSource, amend its source entries
                    // so late-bound class properties are recomputed after overrides.
                    let val =
                        if let Some((default_type_name, Value::Object(template_map, Some(src)))) =
                            default_template.as_ref()
                            && let Some(body) = mapping_entry_body(val_expr)
                        {
                            if let Expr::New(Some(type_name), _, _) = val_expr {
                                validate_new_object_body(type_name, body, src)?;
                            }
                            let mut result = if let Some(default_entries) =
                                explicit_default_entries.as_ref().filter(|_| !is_typed_new)
                            {
                                let mut overlay_entries = default_entries.to_vec();
                                overlay_entries.extend(body.iter().cloned());
                                ev.eval_amended_object(
                                    template_map,
                                    src,
                                    &overlay_entries,
                                    entry_scope,
                                    depth,
                                )?
                            } else if !is_typed_new
                                && let Some(Value::Object(explicit_map, Some(explicit_src))) =
                                    explicit_default.as_ref()
                                && type_default.is_some()
                                && default_type_name.is_some_and(|expected| {
                                    let chain = explicit_src
                                        .type_name
                                        .iter()
                                        .chain(explicit_src.parent_type_names.iter())
                                        .cloned()
                                        .collect::<Vec<_>>();
                                    let expected = expand_type_alias_names(
                                        std::slice::from_ref(&expected.to_string()),
                                        entry_scope,
                                    );
                                    expand_type_alias_names(&chain, entry_scope).iter().any(
                                        |actual| {
                                            expected
                                                .iter()
                                                .any(|expected| type_names_match(actual, expected))
                                        },
                                    )
                                })
                            {
                                // The `default` is itself an instance of the selected
                                // value type (for example the synthetic `new Step {}`
                                // of a typed mapping literal). Amend its entries so the
                                // body's assignments late-bind sibling properties.
                                ev.eval_amended_object(
                                    explicit_map,
                                    explicit_src,
                                    body,
                                    entry_scope,
                                    depth,
                                )?
                            } else if !is_typed_new
                                && let Some(Value::Object(explicit_map, _)) =
                                    explicit_default.as_ref()
                                && type_default.is_some()
                            {
                                ev.eval_object_body_over_template(
                                    template_map,
                                    src,
                                    explicit_map,
                                    body,
                                    entry_scope,
                                    depth,
                                )?
                            } else {
                                ev.eval_amended_object(template_map, src, body, entry_scope, depth)?
                            };
                            let type_name = src.type_name.as_deref().or(*default_type_name);
                            if let Some(tn) = type_name
                                && let Value::Object(_, ref mut result_src) = result
                            {
                                let new_src = match result_src.take() {
                                    Some(s) => {
                                        let mut ns = Arc::unwrap_or_clone(s);
                                        ns.type_name = Some(tn.to_string());
                                        ns
                                    }
                                    None => ObjectSource {
                                        entries: vec![].into(),
                                        captured: SourceScope::default(),
                                        body_members: HashSet::default(),
                                        is_open: true,
                                        is_abstract: false,
                                        type_name: Some(tn.to_string()),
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
                            result
                        } else {
                            let (val, amends_default) =
                                ev.eval_entry_value(val_expr, entry_scope, depth + 1);
                            let val = ev.defer_member_error(val)?;
                            apply_mapping_entry_template(
                                // Only a body amends the default: a value that is
                                // assigned is the entry as it is.
                                default_template
                                    .filter(|_| amends_default)
                                    .map(|(_, template)| template),
                                val,
                                value_type_names,
                                type_defaults,
                                entry_scope,
                            )?
                        };
                    map.insert(storage_key, val.into_entry_value());
                }
                Entry::Property(prop) if has_modifier(&prop.modifiers, Modifier::Local) => {}
                Entry::Property(prop)
                    if &*prop.name == "default"
                        && (explicit_default.is_some() || !type_defaults.is_empty()) => {}
                Entry::Spread(e) => {
                    let val = ev.eval_expr(e, &entry_scope.header_for(e), depth + 1)?;
                    check_iterable(&val)?;
                    ev.raise_failed_spread(&val)?;
                    if let Value::List(items) = &val
                        && !(items.kind() == ListKind::Dynamic && items.is_empty())
                    {
                        return Err(match items.kind() {
                            ListKind::Listing | ListKind::Dynamic => Error::Eval(
                                "Cannot spread object containing elements into object of type \
                                 `Mapping`."
                                    .into(),
                            ),
                            _ => stdlib::error_with_values(
                                format!(
                                    "Cannot spread value of type `{}` into object of type \
                                     `Mapping`.",
                                    pkl_class_name(&val)
                                ),
                                &[("Value", &val)],
                            ),
                        });
                    }
                    if let Value::Object(m, Some(source)) = &val
                        && source.kind != ObjectKind::Mapping
                        && !m.is_empty()
                    {
                        // A `Dynamic` may hold only entries, which spread.
                        let entries_only_kind = source.kind == ObjectKind::Dynamic
                            || (source.kind == ObjectKind::Object && source.type_name.is_none());
                        let has_properties = !entries_only_kind
                            || source
                                .evaluated_properties
                                .iter()
                                .any(|name| declares_property(&source.entries, name));
                        if has_properties {
                            return Err(Error::Eval(
                                "Cannot spread object containing properties into object of type \
                                 `Mapping`."
                                    .into(),
                            ));
                        }
                        if !source.elements.is_empty() {
                            return Err(Error::Eval(
                                "Cannot spread object containing elements into object of type \
                                 `Mapping`."
                                    .into(),
                            ));
                        }
                    }
                    if let Value::Object(m, _) = val {
                        for (key, value) in m.iter() {
                            if !insert_mapping_key(defined_keys, key) {
                                return Err(Error::eval(format!(
                                    "Cannot spread object because the enclosing object already has a declaration of entry key `{:?}`.",
                                    crate::value::display_storage_key(key)
                                )));
                            }
                            insert_mapping_entry(map, key.clone(), value.clone());
                        }
                    }
                }
                Entry::ForGenerator(fgen) => {
                    let refreshed = (bind_mapping_this && entry_reads_late(entry, &late))
                        .then(|| ev.mapping_this_scope(&late, map, depth))
                        .transpose()?;
                    let entry_scope = refreshed.as_ref().unwrap_or(&entry_scope);
                    let collection = ev.eval_expr(
                        &fgen.collection,
                        &entry_scope.header_for(&fgen.collection),
                        depth + 1,
                    )?;
                    for (k, v) in collection_to_items(collection).located(fgen.at.location())? {
                        let mut iter_scope = entry_scope.child();
                        iter_scope.set(&fgen.val_var, v.clone());
                        if let Some(kv) = &fgen.key_var {
                            iter_scope.set(kv, k.clone());
                        }
                        let variables = std::iter::once((fgen.val_var.as_str(), v))
                            .chain(fgen.key_var.as_deref().map(|name| (name, k)));
                        entry_scope.open_generator(&mut iter_scope, variables);
                        let mut passed = late.names();
                        passed.retain(|name| {
                            **name != *fgen.val_var && fgen.key_var.as_deref() != Some(&**name)
                        });
                        ev.eval_mapping_body(
                            &fgen.body,
                            &iter_scope,
                            depth + 1,
                            map,
                            type_defaults,
                            value_type_names,
                            MappingInheritedDefault {
                                value: explicit_default.clone(),
                                entries: explicit_default_entries.clone(),
                            },
                            defined_keys,
                            bind_mapping_this,
                            Some((&late, passed)),
                        )?;
                    }
                }
                Entry::WhenGenerator(generator) => {
                    let refreshed = (bind_mapping_this && entry_reads_late(entry, &late))
                        .then(|| ev.mapping_this_scope(&late, map, depth))
                        .transpose()?;
                    let entry_scope = refreshed.as_ref().unwrap_or(&entry_scope);
                    let condition = ev.eval_expr(
                        &generator.condition,
                        &entry_scope.header_for(&generator.condition),
                        depth + 1,
                    )?;
                    let selected = if expect_bool(&condition)? {
                        Some(generator.body.as_slice())
                    } else {
                        generator.else_body.as_deref().map(Vec::as_slice)
                    };
                    if let Some(selected) = selected {
                        ev.eval_mapping_body(
                            selected,
                            &entry_scope.generator_scope(),
                            depth + 1,
                            map,
                            type_defaults,
                            value_type_names,
                            MappingInheritedDefault {
                                value: explicit_default.clone(),
                                entries: explicit_default_entries.clone(),
                            },
                            defined_keys,
                            bind_mapping_this,
                            Some((&late, late.names())),
                        )?;
                    }
                }
                Entry::Elem(_) => {
                    return Err(Error::Eval(
                        "Object of type `Mapping` cannot have an element.".into(),
                    ));
                }
                _ => {}
            }
            Ok(())
        };
        // A direct entry may read through `this` a key a later entry writes, so
        // one that does not find it waits for the entries after it, keeping
        // its place.
        // Each keeps its keys in the map meanwhile, with the inherited values
        // it is replacing, if any: until it succeeds those keys are unread, so
        // their readers wait with it.
        type Replaced = Vec<(Arc<str>, Option<Value>)>;
        let mut waiting: Vec<(&crate::parser::Entry, usize, Replaced)> = Vec::new();
        // Evaluate an entry, undoing it if it did not find a key.
        let attempt = |ev: &mut Self,
                       entry: &crate::parser::Entry,
                       map: &mut ObjectMap,
                       defined_keys: &mut HashSet<Arc<str>>|
         -> Result<Option<Replaced>> {
            let before = (map.clone(), defined_keys.clone());
            let missed = match eval_entry(ev, entry, map, defined_keys).located(entry.location()) {
                Err(Error::Eval(message)) if super::entries::missing_key(&message).is_some() => {
                    Some(message)
                }
                other => {
                    other?;
                    // The entry may keep the failure as its value, also in place
                    // of an inherited one.
                    map.iter().find_map(|(key, value)| match value {
                        Value::Failed(message)
                            if super::entries::missing_key(message).is_some()
                                && !matches!(before.0.get(key), Some(Value::Failed(old))
                                    if old.is(message)) =>
                        {
                            Some(message.clone())
                        }
                        _ => None,
                    })
                }
            };
            let Some(message) = missed else {
                return Ok(None);
            };
            let written: Vec<_> = defined_keys.difference(&before.1).cloned().collect();
            (*map, *defined_keys) = before;
            let replaced: Replaced = written
                .into_iter()
                .map(|key| {
                    let key = equivalent_mapping_key(map, &key).unwrap_or(key);
                    let inherited = map.insert(key.clone(), Value::Failed(message.clone()));
                    (key, inherited)
                })
                .collect();
            ev.failed_seen |= !replaced.is_empty();
            Ok(Some(replaced))
        };
        // An inherited entry that a later one replaces is unread by those
        // before, which wait for the replacement.
        let mut unreplaced = if bind_mapping_this && !map.is_empty() {
            self.hide_replaced_entries(entries, &late, map, &entry_scope, depth)
        } else {
            Vec::new()
        };
        for (index, entry) in entries.iter().enumerate() {
            if let Some(at) = unreplaced.iter().position(|(entry, ..)| *entry == index) {
                let (_, key, inherited) = unreplaced.swap_remove(at);
                map.insert(key, inherited);
            }
            // A spread writes keys nothing names, so it cannot wait. A
            // generator waits as a whole.
            let may_wait = bind_mapping_this
                && matches!(
                    entry,
                    crate::parser::Entry::DynProperty(..)
                        | crate::parser::Entry::ForGenerator(..)
                        | crate::parser::Entry::WhenGenerator(..)
                )
                && (index + 1 < entries.len() || !waiting.is_empty())
                && entry_reads_late(entry, &late);
            if !may_wait {
                eval_entry(self, entry, map, defined_keys).located(entry.location())?;
            } else if let Some(replaced) = attempt(self, entry, map, defined_keys)? {
                waiting.push((entry, map.len(), replaced));
            }
        }
        // Once none recovers, those left keep their failures.
        let mut retrying = true;
        while !waiting.is_empty() {
            let mut recovered = false;
            let mut at = 0;
            while at < waiting.len() {
                let (entry, position, replaced) = &waiting[at];
                let (entry, position) = (*entry, *position);
                // A key that only held its place is added again.
                let mut held = 0;
                for (key, inherited) in replaced {
                    match inherited {
                        Some(inherited) => {
                            map.insert(key.clone(), inherited.clone());
                        }
                        None => held += usize::from(map.shift_remove(key).is_some()),
                    }
                }
                // Where the entry's keys go, once what held their place is gone.
                let start = position - held;
                let before = map.len();
                if !retrying {
                    eval_entry(self, entry, map, defined_keys).located(entry.location())?;
                } else if let Some(replaced) = attempt(self, entry, map, defined_keys)? {
                    let again = map.len() - before;
                    for offset in 0..again {
                        let from = before + offset;
                        map.move_index(from, (start + offset).min(from));
                    }
                    waiting[at].1 = start + again;
                    waiting[at].2 = replaced;
                    for (_, later, _) in &mut waiting[at + 1..] {
                        *later = *later + again - held;
                    }
                    at += 1;
                    continue;
                }
                let added = map.len() - before;
                for offset in 0..added {
                    let from = before + offset;
                    map.move_index(from, (start + offset).min(from));
                }
                waiting.remove(at);
                for (_, later, _) in &mut waiting[at..] {
                    *later = *later + added - held;
                }
                recovered = true;
            }
            retrying &= recovered;
        }
        Ok(())
    }
}

/// `entries`, with each `local` moved after the locals of this body it reads.
fn in_local_order(entries: &[Entry]) -> Vec<&Entry> {
    let locals: HashMap<&str, usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| match entry {
            Entry::Property(prop)
                if has_modifier(&prop.modifiers, Modifier::Local) && prop.value.is_some() =>
            {
                Some((&*prop.name, index))
            }
            _ => None,
        })
        .collect();
    if locals.len() < 2 {
        return entries.iter().collect();
    }
    let mut order = Vec::with_capacity(entries.len());
    let mut seen = vec![false; entries.len()];
    // A stack rather than recursion: the chain of locals can be long. The flag
    // marks an entry whose reads are already ahead of it.
    let mut stack = Vec::new();
    for start in 0..entries.len() {
        stack.push((start, false));
        while let Some((index, ready)) = stack.pop() {
            if ready {
                order.push(&entries[index]);
                continue;
            }
            if std::mem::replace(&mut seen[index], true) {
                continue;
            }
            stack.push((index, true));
            let Entry::Property(prop) = &entries[index] else {
                continue;
            };
            if locals.get(&*prop.name) != Some(&index) {
                continue;
            }
            let mut names = HashSet::default();
            if let Some(value) = &prop.value {
                // Not a name the value binds itself, as a parameter or a
                // `let` or `for` variable.
                collect_expr_refs(value, &mut names, &HashSet::default());
            }
            let mut reads: Vec<usize> = names
                .iter()
                .filter_map(|name| locals.get(&**name).copied())
                .collect();
            reads.sort_unstable_by(|a, b| b.cmp(a));
            stack.extend(reads.into_iter().map(|read| (read, false)));
        }
    }
    order
}

/// The late locals a `Mapping` body's entries see: its own, and those of the
/// bodies enclosing it that it does not hide.
pub(super) struct LateLocals<'a> {
    scope: &'a Scope,
    visible: &'a [Name],
    locals: &'a [(Name, Expr)],
    outer: Option<&'a LateLocals<'a>>,
}

impl LateLocals<'_> {
    fn names(&self) -> Vec<Name> {
        let own = self.locals.iter().map(|(name, _)| name);
        self.visible.iter().chain(own).cloned().collect()
    }
}

/// Whether `expr` reads `this`, or a local waiting on what `this` gets.
fn reads_late(expr: &Expr, locals: &[(Name, Expr)], visible: &[Name]) -> bool {
    if mapping_entry_mentions_this(expr) {
        return true;
    }
    if locals.is_empty() && visible.is_empty() {
        return false;
    }
    let mut names = HashSet::default();
    collect_unshadowed_names(expr, &mut names);
    locals.iter().any(|(name, _)| names.contains(name))
        || visible.iter().any(|name| names.contains(name))
}

/// `reads_late`, of a whole entry.
fn entry_reads_late(entry: &Entry, late: &LateLocals<'_>) -> bool {
    super::entries::entry_mentions_this(entry)
        || late
            .locals
            .iter()
            .map(|(name, _)| name)
            .chain(late.visible)
            .any(|name| super::entries_mention(std::slice::from_ref(entry), name))
}

/// A late local's value, or the error reading it raises.
type LateValue = (Name, std::result::Result<Value, EvalError>);

fn bind_late(scope: &mut Scope, (name, value): &LateValue) {
    match value {
        Ok(value) => scope.declare(name, value.clone()),
        // The value it had before goes too: a capture of the scope would
        // otherwise still hold it.
        Err(message) => scope.fail(name.clone(), message.clone()),
    }
}

impl Evaluator {
    /// The scope of a `Mapping` body entry reading `this`: the entries in
    /// `map` so far, and each late local evaluated against them.
    fn mapping_this_scope(
        &mut self,
        late: &LateLocals<'_>,
        map: &ObjectMap,
        depth: usize,
    ) -> Result<Scope> {
        Ok(self.late_scope(late, map, depth)?.0)
    }

    fn late_scope(
        &mut self,
        late: &LateLocals<'_>,
        map: &ObjectMap,
        depth: usize,
    ) -> Result<(Scope, Vec<LateValue>)> {
        let mut scope = late.scope.clone();
        scope.set(
            "this",
            Value::Object(Arc::new(map.clone()), Some(Arc::new(mapping_source()))),
        );
        let mut values = Vec::new();
        if let Some(outer) = late.outer {
            values = self.late_scope(outer, map, depth)?.1;
            values.retain(|(name, _)| late.visible.contains(name));
            for value in &values {
                bind_late(&mut scope, value);
            }
        }
        // Functions again at the end: each may read a local declared after it.
        let functions = late
            .locals
            .iter()
            .filter(|(_, expr)| matches!(expr, Expr::Lambda(..)));
        for (name, expr) in late.locals.iter().chain(functions) {
            let value = match self.eval_expr(expr, &scope, depth + 1) {
                Ok(value) => Ok(value),
                Err(Error::Eval(message)) => Err(message),
                Err(error) => return Err(error),
            };
            let value = (name.clone(), value);
            bind_late(&mut scope, &value);
            values.retain(|(known, _)| known != name);
            values.push(value);
        }
        Ok((scope, values))
    }
}

impl Evaluator {
    /// Replaces each inherited value in `map` that a later entry of `entries`
    /// replaces by a missing key, if an entry before it reads `this`. Returns
    /// them, each with the entry replacing it.
    fn hide_replaced_entries(
        &mut self,
        entries: &[Entry],
        late: &LateLocals<'_>,
        map: &mut ObjectMap,
        scope: &Scope,
        depth: usize,
    ) -> Vec<(usize, Arc<str>, Value)> {
        let mut hidden = Vec::new();
        let mut read = false;
        for (index, entry) in entries.iter().enumerate() {
            if read
                && let Entry::DynProperty(key, value) = entry
                && !matches!(value, Expr::ObjectBody(_))
                && let Some(written) = self.replaced_key(key, scope, depth)
                && let Ok(key) = value_to_key(&written)
                && let Some(key) = equivalent_mapping_key(map, &key)
            {
                let missing = format!(
                    "Cannot find key `{}`.",
                    super::stdlib::render_value(&written)
                );
                if let Some(inherited) = map.insert(key.clone(), Value::Failed(missing.into())) {
                    self.failed_seen = true;
                    hidden.push((index, key, inherited));
                }
            }
            // A spread cannot wait for the replacement, and a local reads nothing
            // until an entry reads it.
            if matches!(entry, Entry::Spread(..)) && entry_reads_late(entry, late) {
                break;
            }
            read |= matches!(
                entry,
                Entry::DynProperty(..) | Entry::ForGenerator(..) | Entry::WhenGenerator(..)
            ) && entry_reads_late(entry, late);
        }
        hidden
    }

    /// The key `expr` writes, if finding it out ahead of its entry shows
    /// nothing. A failure is left for the entry to raise.
    fn replaced_key(&mut self, expr: &Expr, scope: &Scope, depth: usize) -> Option<Value> {
        if let Expr::String(written) = expr {
            return Some(Value::String(written.clone()));
        }
        if super::analysis::expr_mentions(expr, "trace") || mapping_entry_mentions_this(expr) {
            return None;
        }
        self.eval_expr(expr, &scope.header_for(expr), depth + 1)
            .ok()
    }
}

/// The backing map retains the first spelling of a native-unit key so `keys`
/// and renderer converters see the source unit. Every mapping operation,
/// however, resolves equivalent normalized amounts to that stored key.
pub(super) fn equivalent_mapping_key(map: &ObjectMap, key: &str) -> Option<Arc<str>> {
    map.get_key_value(key)
        .map(|(key, _)| key.clone())
        .or_else(|| {
            map.keys()
                .find(|stored| crate::value::mapping_storage_keys_equal(stored, key))
                .cloned()
        })
}

pub(super) fn insert_mapping_key(keys: &mut HashSet<Arc<str>>, key: &Arc<str>) -> bool {
    if keys.contains(key)
        || keys
            .iter()
            .any(|stored| crate::value::mapping_storage_keys_equal(stored, key))
    {
        false
    } else {
        keys.insert(key.clone());
        true
    }
}

pub(super) fn insert_mapping_entry(map: &mut ObjectMap, key: Arc<str>, value: Value) {
    let storage_key = equivalent_mapping_key(map, &key).unwrap_or(key);
    map.insert(storage_key, value.into_entry_value());
}

pub(super) fn extend_object_entries(
    target: &mut ObjectMap,
    entries: &ObjectMap,
    mapping_entries: bool,
) {
    for (key, value) in entries {
        if mapping_entries {
            insert_mapping_entry(target, key.clone(), value.clone());
        } else {
            target.insert(key.clone(), value.clone().into_entry_value());
        }
    }
}

#[cfg(all(test, feature = "native-io"))]
mod mapping_key_tests {
    use std::sync::Arc;

    use super::Evaluator;
    use crate::Value;

    #[test]
    fn evaluation_boundary_clears_mapping_key_provenance() {
        let mut evaluator = Evaluator::new();
        evaluator
            .mapping_key_values
            .insert(Arc::<str>::from("key"), Value::Int(1));

        evaluator.begin_evaluation();

        assert!(evaluator.mapping_key_values.is_empty());
    }
}

/// Whether an entry value is built from the mapping's `default`: an object
/// body or an untyped `new { ... }`. Other values, such as literals,
/// expressions, `new T { ... }` and `if`/`let` results, never get it.
fn reads_mapping_default(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::ObjectBody(_) | Expr::New(None, _, _) | Expr::InferredNew(..)
    )
}

/// Whether a body declares a non-local property `name`, directly or in a
/// `when` or `for` generator.
pub(super) fn declares_property(entries: &[Entry], name: &str) -> bool {
    entries.iter().any(|entry| match entry {
        Entry::Property(prop) => {
            prop.name.as_ref() == name && !has_modifier(&prop.modifiers, Modifier::Local)
        }
        Entry::WhenGenerator(w) => {
            declares_property(&w.body, name)
                || w.else_body
                    .as_ref()
                    .is_some_and(|b| declares_property(b, name))
        }
        Entry::ForGenerator(f) => declares_property(&f.body, name),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(keys: &[&str]) -> ObjectMap {
        keys.iter()
            .enumerate()
            .map(|(i, k)| (Arc::from(*k), Value::Int(i as i64)))
            .collect()
    }

    fn keys(map: &ObjectMap) -> Vec<&str> {
        map.keys().map(|k| &**k).collect()
    }

    #[test]
    fn shift_insert_at_existing_last_key_to_len_does_not_panic() {
        let mut m = map(&["a", "b", "c"]);
        shift_insert_at(&mut m, 3, "c".into(), Value::Int(9));
        assert_eq!(keys(&m), ["a", "b", "c"]);
        assert!(matches!(m.get("c"), Some(Value::Int(9))));
    }

    #[test]
    fn shift_insert_at_moves_existing_key_over_the_original_indexes() {
        // Moving `a` before `c`: `c` is at index 2 before the call.
        let mut m = map(&["a", "b", "c"]);
        shift_insert_at(&mut m, 2, "a".into(), Value::Int(9));
        assert_eq!(keys(&m), ["b", "a", "c"]);
        // Moving `c` before `a`.
        let mut m = map(&["a", "b", "c"]);
        shift_insert_at(&mut m, 0, "c".into(), Value::Int(9));
        assert_eq!(keys(&m), ["c", "a", "b"]);
    }

    #[test]
    fn shift_insert_at_places_a_new_key() {
        let mut m = map(&["a", "b"]);
        shift_insert_at(&mut m, 2, "z".into(), Value::Int(9));
        shift_insert_at(&mut m, 0, "y".into(), Value::Int(9));
        assert_eq!(keys(&m), ["y", "a", "b", "z"]);
    }
}
