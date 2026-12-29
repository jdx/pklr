//! Members of a `Listing` or `Mapping` that failed, kept until they are read.
//!
//! pkl evaluates and type checks a `Listing` element or a `Mapping` value only
//! when it is read, so `.length` or an unread element never raises its error.
//! pklr evaluates both when the collection is made; a member whose evaluation
//! or type check raises an error is kept as a [`Value::Failed`] instead of
//! failing the collection, and the error is raised when the member is read or
//! when an operation reads every member.

use super::*;

/// Whether an error is a failure of the member itself, which pkl would raise
/// only when the member is read. The others belong to evaluation as a whole:
/// a name that a retry may bind later, the recursion limit that moves
/// evaluation to a larger stack, and cancellation.
pub(super) fn is_member_failure(error: &Error) -> bool {
    match error {
        Error::Eval(message) => {
            !message.starts_with("undefined variable")
                && !message.starts_with("maximum recursion depth")
                && !message.contains("cancelled")
                && !message.contains("canceled")
        }
        _ => false,
    }
}

/// Whether `message` is a failure that a member of an object can keep until it
/// is read. A name or property that was not found may be declared by
/// the time the body around it is evaluated again, so it propagates.
pub(super) fn is_deferrable_member_failure(message: &str) -> bool {
    is_member_failure(&Error::eval(message)) && !message.starts_with("Cannot find ")
}

/// An expression that raises `failure`, where it was first raised.
pub(super) fn throw_failure(failure: &EvalError) -> Expr {
    Expr::Throw(ExprBox::at(
        Expr::String(failure.message().into()),
        failure.location().into(),
    ))
}

/// The members of `value` that a read of the whole collection raises, as the
/// first failed one.
fn failed_member(value: &Value) -> Option<&EvalError> {
    fn failed(member: &Value) -> Option<&EvalError> {
        match member {
            Value::Failed(message) => Some(message),
            _ => None,
        }
    }
    match value {
        Value::List(items) => items.iter().find_map(failed),
        Value::Object(map, source)
            if source
                .as_ref()
                .is_none_or(|source| source.kind == ObjectKind::Mapping) =>
        {
            map.values().find_map(failed)
        }
        _ => None,
    }
}

impl Evaluator {
    /// The failed member `error` stands for, when it belongs to a member and
    /// not to the evaluation around it.
    pub(super) fn defer_member_error(&mut self, result: Result<Value>) -> Result<Value> {
        match result {
            Err(Error::Eval(message)) if is_member_failure(&Error::Eval(message.clone())) => {
                if is_unresolved_name(&message) {
                    self.unresolved_deferred += 1;
                    self.last_unresolved = message.to_string();
                }
                self.failed_seen = true;
                Ok(Value::Failed(message))
            }
            other => other,
        }
    }

    /// The error spreading `value` raises: a spread reads every member, entry
    /// and element.
    pub(super) fn raise_failed_spread(&self, value: &Value) -> Result<()> {
        if self.failed_seen
            && let Some(message) = failed_member(value).or_else(|| failed_in_dynamic(value))
        {
            return Err(Error::eval(message.clone()));
        }
        Ok(())
    }

    /// The error converting a `Dynamic` raises: `toList()` and `toMap()` read
    /// every member and element, which a property read of one does not.
    pub(super) fn raise_failed_conversion(&self, value: &Value, method: &str) -> Result<()> {
        if self.failed_seen
            && matches!(method, "toList" | "toMap")
            && let Some(message) = failed_in_dynamic(value)
        {
            return Err(Error::eval(message.clone()));
        }
        Ok(())
    }

    /// The error a failed member of `value` raises, for an operation that
    /// reads every member. `length`, `isEmpty`, `isNotEmpty` and the keys of a
    /// mapping read none.
    pub(super) fn raise_failed_members(&self, value: &Value, member: &str) -> Result<()> {
        if !self.failed_seen {
            return Ok(());
        }
        // These stop at the entry that answers, so they check each as it comes.
        if matches!(member, "containsValue" | "fold")
            && matches!(value, Value::Object(_, Some(source)) if source.kind == ObjectKind::Mapping)
        {
            return Ok(());
        }
        // These ask a `Dynamic` about its properties, which its elements are
        // not, so they read none.
        if matches!(value, Value::List(items) if items.kind() == ListKind::Dynamic)
            && matches!(
                member,
                "hasProperty" | "getPropertyOrNull" | "getProperty" | "getClass" | "toTyped"
            )
        {
            return Ok(());
        }
        if matches!(
            member,
            "length"
                | "isEmpty"
                | "isNotEmpty"
                | "keys"
                | "containsKey"
                | "getOrNull"
                | "first"
                | "firstOrNull"
                | "last"
                | "lastOrNull"
                | "getOrDefault"
        ) {
            return Ok(());
        }
        match failed_member(value) {
            Some(message) => Err(Error::eval(message.clone())),
            None => Ok(()),
        }
    }
}

/// The first failed member or element of a `Dynamic`, or of an object whose
/// body is not yet known to make one. A class instance keeps its failed
/// properties beside the map.
fn failed_in_dynamic(value: &Value) -> Option<&EvalError> {
    let Value::Object(map, Some(source)) = value else {
        return None;
    };
    if !matches!(source.kind, ObjectKind::Object | ObjectKind::Dynamic) {
        return None;
    }
    map.values()
        .chain(&source.elements)
        .find_map(|member| match member {
            Value::Failed(message) => Some(message),
            _ => None,
        })
}

pub(super) fn type_holds_lazy(ty: &crate::parser::TypeExpr) -> bool {
    ty.holds_lazy_collection()
}

/// The alternatives of a union, through nested unions and `?`.
pub(super) fn union_alternatives<'t>(
    ty: &'t crate::parser::TypeExpr,
    out: &mut Vec<&'t crate::parser::TypeExpr>,
) {
    use crate::parser::TypeExpr;
    match ty {
        TypeExpr::Union(alternatives) => {
            for alternative in alternatives {
                union_alternatives(alternative, out);
            }
        }
        TypeExpr::Nullable(inner) => union_alternatives(inner, out),
        other => out.push(other),
    }
}

/// Whether `ty` names only primitive types and the standard collections, which
/// mean the same wherever they are read.
pub(super) fn names_only_builtins(ty: &crate::parser::TypeExpr) -> bool {
    use crate::parser::TypeExpr;
    match ty {
        TypeExpr::Named(name) => matches!(
            name.as_str(),
            "String" | "Int" | "Float" | "Number" | "Boolean" | "Any"
        ),
        TypeExpr::Nullable(inner) => names_only_builtins(inner),
        TypeExpr::Union(alternatives) => alternatives.iter().all(names_only_builtins),
        TypeExpr::Generic(name, args) => {
            matches!(
                name.trim_start_matches('*'),
                "Listing" | "Mapping" | "List" | "Map" | "Set"
            ) && args.iter().all(names_only_builtins)
        }
        TypeExpr::Constrained(..) => false,
    }
}

fn is_lazy_generic(ty: &crate::parser::TypeExpr) -> bool {
    matches!(ty, crate::parser::TypeExpr::Generic(name, _)
        if matches!(name.trim_start_matches('*'), "Listing" | "Mapping"))
}

pub(super) fn is_empty_collection(value: &Value) -> bool {
    match value {
        Value::List(items) => items.is_empty(),
        Value::Object(map, _) => map.is_empty(),
        _ => false,
    }
}

/// Whether `value` is plainly a collection of the class `name`.
fn plainly_of_kind(name: &str, value: &Value) -> bool {
    match (name, value) {
        ("Listing", Value::List(items)) => items.kind() == ListKind::Listing,
        ("List", Value::List(items)) => {
            items.kind() == ListKind::List && !items.is_int_seq() && !items.is_bytes()
        }
        ("Mapping", Value::Object(_, Some(source))) => source.kind == ObjectKind::Mapping,
        _ => false,
    }
}

/// Whether `value` is plainly of the primitive type `ty`, without a check.
fn plainly_of_type(value: &Value, ty: &crate::parser::TypeExpr) -> bool {
    let crate::parser::TypeExpr::Named(name) = ty else {
        return false;
    };
    matches!(
        (name.as_str(), value),
        ("String", Value::String(_))
            | ("Int", Value::Int(_))
            | ("Boolean", Value::Bool(_))
            | ("Float", Value::Float(_))
    )
}

/// Whether two values are one collection, sharing their storage.
pub(super) fn same_storage(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::List(a), Value::List(b)) => a.same_items(b),
        (Value::Object(a, _), Value::Object(b, _)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

/// Whether two instances of a class are the same, down to the members that
/// failed. Pkl finds them equal, but reads every member of a `Dynamic`.
fn fail_alike(a: &Value, b: &Value) -> bool {
    let (Value::Object(a_map, Some(a_source)), Value::Object(b_map, Some(b_source))) = (a, b)
    else {
        return false;
    };
    // A failure further down is not compared, so it is read.
    let nested = |map: &ObjectMap| map.values().any(|value| deep_failed(value).is_some());
    a_source.type_name.is_some()
        && a_source.poisoned_members.is_some()
        && a_source.poisoned_members == b_source.poisoned_members
        && !nested(a_map)
        && !nested(b_map)
        && values_eq(a, b)
}

/// Whether one object is a module and the other plainly is not: a
/// `new Dynamic`, or an object with a member the module lacks. A module that
/// amends another is not marked as one, so the mark alone differing says
/// nothing, but it adds no member. It may have no source, like a `Map`, so an
/// empty `Map` cannot be told from it.
fn is_module_and_unlike(
    a: (&ObjectMap, Option<&ObjectSource>),
    b: (&ObjectMap, Option<&ObjectSource>),
) -> bool {
    let is_module = |source: Option<&ObjectSource>| source.is_some_and(|source| source.is_module);
    let (module, other) = match (is_module(a.1), is_module(b.1)) {
        (true, false) => (a, b),
        (false, true) => (b, a),
        _ => return false,
    };
    other
        .1
        .is_some_and(|source| source.kind == ObjectKind::Dynamic)
        || !member_names(other).is_subset(&member_names(module))
}

/// The names of an object's members, failed ones included.
fn member_names<'a>((map, source): (&'a ObjectMap, Option<&'a ObjectSource>)) -> HashSet<&'a str> {
    let failed = source
        .and_then(|source| source.poisoned_members.as_ref())
        .into_iter()
        .flat_map(|members| members.keys());
    map.keys().chain(failed).map(|name| &**name).collect()
}

/// Whether an object is a `Dynamic`, and not a class instance, a module or a
/// `Mapping`.
fn is_untyped_dynamic(source: Option<&ObjectSource>) -> bool {
    source.is_some_and(|source| {
        source.type_name.is_none()
            && !source.is_module
            && source.kind.dynamic_as_object() == ObjectKind::Object
    })
}

/// The first failed member anywhere inside `value`. A collection met again
/// through another path is not walked twice. The walk keeps its own stack, so
/// it reaches a failure however deeply it is nested.
fn deep_failed(value: &Value) -> Option<&EvalError> {
    failed_within(value, false)
}

/// The first failed member rendering `value` reads, which leaves out the
/// `hidden` members of a module.
pub(super) fn rendered_failure(value: &Value) -> Option<&EvalError> {
    failed_within(value, true)
}

fn failed_within(value: &Value, rendering: bool) -> Option<&EvalError> {
    let mut seen = HashSet::default();
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        let first_child = pending.len();
        match value {
            Value::Failed(message) => return Some(message),
            Value::List(items) => {
                if seen.insert(items.storage_addr()) {
                    pending.extend(items.iter());
                }
            }
            Value::Object(map, source) => {
                if !seen.insert(Arc::as_ptr(map) as *const () as usize) {
                    continue;
                }
                // A class declaration's members are only its defaults, and a
                // class is compared by identity.
                if source
                    .as_ref()
                    .is_some_and(|source| source.kind == ObjectKind::Class)
                {
                    continue;
                }
                // A failed member of an instance, which reading every member
                // raises.
                if let Some(member) = source
                    .as_ref()
                    .and_then(|source| source.poisoned_members.as_ref())
                    .and_then(|members| members.values().find(|member| member.rendered))
                {
                    return Some(&member.message);
                }
                match source {
                    Some(source) if rendering => pending.extend(source.shown_members(map)),
                    _ => pending.extend(map.values()),
                }
                pending.extend(source.iter().flat_map(|source| source.elements.iter()));
            }
            _ => {}
        }
        // Popped from the end, so the first child goes last.
        pending[first_child..].reverse();
    }
    None
}

impl Evaluator {
    /// The error of the member `obj[key]` names, when it failed.
    pub(super) fn raise_failed_at(&self, obj: &Value, key: &Value) -> Result<()> {
        let member = match (obj, key) {
            (Value::List(items), Value::Int(index)) => usize::try_from(*index)
                .ok()
                .and_then(|index| items.get(index)),
            (Value::Object(map, _), key) => crate::value::mapping_storage_key(key)
                .and_then(|stored| map.get(&*stored))
                .or_else(|| match key {
                    Value::String(name) => map.get(name.as_ref()),
                    _ => None,
                }),
            _ => None,
        };
        match member {
            Some(Value::Failed(message)) => Err(Error::eval(message.clone())),
            _ => Ok(()),
        }
    }

    /// Whether a member of `value` failed.
    pub(super) fn holds_failed(&self, value: &Value) -> bool {
        self.failed_seen && deep_failed(value).is_some()
    }

    /// The error comparing `a` with `b` raises. A value equals itself, and
    /// the elements of two lists are compared in pairs. `false` when that
    /// found the values different.
    pub(super) fn raise_compared_failures(&self, a: &Value, b: &Value) -> Result<bool> {
        if !self.failed_seen
            || (self.raise_deep_failed(a).is_ok() && self.raise_deep_failed(b).is_ok())
        {
            return Ok(true);
        }
        self.raise_paired_failures(a, b, &mut HashSet::default())
    }

    /// `raise_compared_failures` for values holding a failure, returning
    /// whether they are equal: like the comparison, it reads nothing past the
    /// first difference. A pair of lists met again through another path is not
    /// walked twice.
    fn raise_paired_failures(
        &self,
        a: &Value,
        b: &Value,
        seen: &mut HashSet<(usize, usize)>,
    ) -> Result<bool> {
        if crate::stack::exhausted() {
            crate::stack::limit_hit();
            return Err(Error::Eval("maximum recursion depth exceeded".into()));
        }
        if same_storage(a, b) || fail_alike(a, b) {
            return Ok(true);
        }
        match (a, b) {
            // `Dynamic`s of different lengths are still read.
            (Value::List(a_items), Value::List(b_items))
                if a_items.kind() != b_items.kind()
                    || (a_items.len() != b_items.len() && a_items.kind() != ListKind::Dynamic) =>
            {
                return Ok(false);
            }
            // The elements of a `Listing` or `Dynamic` are all read, like the
            // members of an object.
            (Value::List(a_items), Value::List(b_items))
                if !matches!(
                    a_items.kind(),
                    ListKind::Listing | ListKind::Set | ListKind::Dynamic
                ) =>
            {
                // The walk ends at a difference, so a pair met before was equal.
                if !seen.insert((a_items.storage_addr(), b_items.storage_addr())) {
                    return Ok(true);
                }
                for (a, b) in a_items.iter().zip(b_items.iter()) {
                    if !self.raise_paired_failures(a, b, seen)? {
                        return Ok(false);
                    }
                }
                return Ok(true);
            }
            // Values of different types or classes differ without being read.
            (Value::Object(a_map, a_source), Value::Object(b_map, b_source))
                if object_kinds_match(a_source.as_deref(), b_source.as_deref()) == Some(false)
                    || is_module_and_unlike(
                        (a_map, a_source.as_deref()),
                        (b_map, b_source.as_deref()),
                    ) =>
            {
                return Ok(false);
            }
            (Value::Failed(_), _) | (_, Value::Failed(_)) => {}
            (Value::List(_), Value::List(_)) | (Value::Object(..), Value::Object(..)) => {}
            // An element-only `Dynamic` is held as a list.
            (Value::List(list), Value::Object(_, source))
            | (Value::Object(_, source), Value::List(list))
                if list.kind() == ListKind::Dynamic && is_untyped_dynamic(source.as_deref()) => {}
            _ => return Ok(values_eq(a, b)),
        }
        self.raise_deep_failed(a)?;
        self.raise_deep_failed(b)?;
        Ok(values_eq(a, b))
    }

    /// The error of a failed member inside `value`, for an operation that
    /// reads every member, such as hashing it into a `Set` or a `Map` key.
    pub(super) fn raise_deep_failed(&self, value: &Value) -> Result<()> {
        if !self.failed_seen {
            return Ok(());
        }
        match deep_failed(value) {
            Some(message) => Err(Error::eval(message.clone())),
            None => Ok(()),
        }
    }

    /// [`coerce_lazy`](Self::coerce_lazy) for a value written or declared at
    /// `location`, which the members that fail the check are said to be at.
    /// Without one they are at the call or property being evaluated.
    pub(super) fn coerce_lazy_at(
        &mut self,
        val: Value,
        ty: &crate::parser::TypeExpr,
        scope: &Scope,
        depth: usize,
        location: Option<&crate::error::SourceLocation>,
    ) -> Result<Value> {
        if location.is_none() {
            return self.coerce_lazy(val, ty, scope, depth);
        }
        let outer = std::mem::replace(&mut self.checked_at, location.into());
        let result = self.coerce_lazy(val, ty, scope, depth);
        self.checked_at = outer;
        result
    }

    /// Check `val` against `ty` the way pkl does: the members of a `Listing`
    /// or `Mapping` are checked when read, everything else when the value is
    /// checked. A member that fails the check is replaced with its error, so
    /// the error is raised only when the member is read.
    pub(super) fn coerce_lazy(
        &mut self,
        val: Value,
        ty: &crate::parser::TypeExpr,
        scope: &Scope,
        depth: usize,
    ) -> Result<Value> {
        use crate::parser::TypeExpr;
        if !type_holds_lazy(ty) {
            self.check_declared_value(&val, ty, scope, depth)?;
            return Ok(val);
        }
        match ty {
            TypeExpr::Nullable(inner) => {
                if matches!(val, Value::Null) {
                    return Ok(val);
                }
                self.coerce_lazy(val, inner, scope, depth)
            }
            TypeExpr::Union(_) => {
                let mut alternatives = Vec::new();
                union_alternatives(ty, &mut alternatives);
                let lazy: Vec<_> = alternatives
                    .iter()
                    .copied()
                    .filter(|alt| is_lazy_generic(alt))
                    .collect();
                let holds_lazy_value = match &val {
                    Value::List(items) => items.kind() == ListKind::Listing,
                    Value::Object(_, source) => source
                        .as_ref()
                        .is_some_and(|s| s.kind == ObjectKind::Mapping),
                    _ => false,
                };
                if holds_lazy_value
                    && let [only] = lazy.as_slice()
                    && let TypeExpr::Generic(name, _) = only
                    && (matches!(&val, Value::List(_))
                        == (name.trim_start_matches('*') == "Listing"))
                {
                    return self.coerce_lazy(val, only, scope, depth);
                }
                self.check_declared_value(&val, ty, scope, depth)?;
                Ok(val)
            }
            TypeExpr::Generic(name, args) => {
                let name = name.trim_start_matches('*');
                // An empty collection of the right kind has no member to check.
                if is_empty_collection(&val) && plainly_of_kind(name, &val) {
                    return Ok(val);
                }
                self.coerce_generic(val, ty, name, args, scope, depth)
            }
            _ => {
                self.check_declared_value(&val, ty, scope, depth)?;
                Ok(val)
            }
        }
    }

    fn coerce_generic(
        &mut self,
        val: Value,
        ty: &crate::parser::TypeExpr,
        name: &str,
        args: &[crate::parser::TypeExpr],
        scope: &Scope,
        depth: usize,
    ) -> Result<Value> {
        use crate::parser::TypeExpr;
        let usable = |ty: Option<&TypeExpr>, scope: &Scope| {
            ty.filter(|ty| !type_is_any(ty) && type_is_runtime_checkable(ty, scope))
                .cloned()
        };
        // The collection itself must be of the right kind before its members
        // are looked at.
        if !plainly_of_kind(name, &val) {
            self.check_declared_value(&val, &TypeExpr::Named(name.to_string()), scope, depth)?;
        }
        match (name, val) {
            ("List" | "Listing" | "Set" | "Collection", Value::List(items)) => {
                let Some(element_ty) = usable(args.first(), scope) else {
                    return Ok(Value::List(items));
                };
                let kind = items.kind();
                // A `Set` hashes its members, so they are checked at once.
                if kind == ListKind::Set {
                    for item in items.iter() {
                        self.raise_deep_failed(item)?;
                        self.check_declared_value(item, &element_ty, scope, depth)?;
                    }
                    return Ok(Value::List(items));
                }
                let lazy_members = name == "Listing";
                // A flat element type leaves a member as it is or fails it,
                // so the list is rebuilt only for a member that fails.
                if !type_holds_lazy(&element_ty) {
                    let mut coerced: Option<Vec<Value>> = None;
                    for (index, item) in items.iter().enumerate() {
                        if matches!(item, Value::Failed(_)) && lazy_members {
                            continue;
                        }
                        if plainly_of_type(item, &element_ty) {
                            continue;
                        }
                        let result = self.check_declared_value(item, &element_ty, scope, depth);
                        let failure = match result {
                            Ok(()) => continue,
                            Err(error) if lazy_members => {
                                let error = Err(error).located(self.checked_at.location());
                                match self.defer_member_error(error)? {
                                    failed @ Value::Failed(_) => failed,
                                    _ => continue,
                                }
                            }
                            Err(error) => return Err(error),
                        };
                        coerced.get_or_insert_with(|| items.iter().cloned().collect())[index] =
                            failure;
                    }
                    return Ok(match coerced {
                        None => Value::List(items),
                        Some(coerced) => Value::List(
                            ListValue::new(kind, coerced)
                                .with_elem_class(items.elem_class().cloned())
                                .with_layers(items.layers().cloned()),
                        ),
                    });
                }
                let mut coerced = Vec::with_capacity(items.len());
                for item in items.iter() {
                    if matches!(item, Value::Failed(_)) && lazy_members {
                        coerced.push(item.clone());
                        continue;
                    }
                    let result = self
                        .coerce_lazy(item.clone(), &element_ty, scope, depth)
                        .located(self.checked_at.location());
                    coerced.push(if lazy_members {
                        self.defer_member_error(result)?
                    } else {
                        result?
                    });
                }
                Ok(Value::List(
                    ListValue::new(kind, coerced)
                        .with_elem_class(items.elem_class().cloned())
                        .with_layers(items.layers().cloned()),
                ))
            }
            ("Pair", Value::Object(members, Some(source)))
                if source.type_identity.as_deref() == Some("pkl:base#Pair") =>
            {
                let mut members = Arc::unwrap_or_clone(members);
                for (member, ty) in [("first", args.first()), ("second", args.get(1))] {
                    if let Some(ty) = usable(ty, scope)
                        && let Some(slot) = members.get_mut(member)
                    {
                        *slot = self.coerce_lazy(slot.clone(), &ty, scope, depth)?;
                    }
                }
                Ok(Value::Object(Arc::new(members), Some(source)))
            }
            ("Map" | "Mapping", Value::Object(entries, source))
                if source
                    .as_ref()
                    .is_none_or(|source| source.type_name.is_none()) =>
            {
                let key_ty = usable(args.first(), scope);
                let value_ty = usable(args.get(1), scope);
                if key_ty.is_none() && value_ty.is_none() {
                    return Ok(Value::Object(entries, source));
                }
                let lazy_members = name == "Mapping";
                let mut failures: Vec<(Arc<str>, Value)> = Vec::new();
                let mut rebuilt: Option<ObjectMap> = None;
                for (stored_key, slot) in entries.iter() {
                    if let Some(key_ty) = &key_ty {
                        let key = self.entry_key_value(stored_key);
                        self.check_declared_value(&key, key_ty, scope, depth)?;
                        if name == "Map" {
                            self.raise_deep_failed(&key)?;
                        }
                    }
                    let Some(value_ty) = &value_ty else {
                        continue;
                    };
                    if matches!(slot, Value::Failed(_)) && lazy_members {
                        continue;
                    }
                    if !type_holds_lazy(value_ty) {
                        if plainly_of_type(slot, value_ty) {
                            continue;
                        }
                        match self.check_declared_value(slot, value_ty, scope, depth) {
                            Ok(()) => {}
                            Err(error) if lazy_members => {
                                let error = Err(error).located(self.checked_at.location());
                                if let failed @ Value::Failed(_) = self.defer_member_error(error)? {
                                    failures.push((stored_key.clone(), failed));
                                }
                            }
                            Err(error) => return Err(error),
                        }
                        continue;
                    }
                    let result = self
                        .coerce_lazy(slot.clone(), value_ty, scope, depth)
                        .located(self.checked_at.location());
                    let value = if lazy_members {
                        self.defer_member_error(result)?
                    } else {
                        result?
                    };
                    rebuilt
                        .get_or_insert_with(|| (*entries).clone())
                        .insert(stored_key.clone(), value);
                }
                if rebuilt.is_none() && failures.is_empty() {
                    return Ok(Value::Object(entries, source));
                }
                let mut rebuilt = rebuilt.unwrap_or_else(|| (*entries).clone());
                for (key, failed) in failures {
                    rebuilt.insert(key, failed);
                }
                Ok(Value::Object(Arc::new(rebuilt), source))
            }
            (_, val) => {
                self.check_declared_value(&val, ty, scope, depth)?;
                Ok(val)
            }
        }
    }
}

/// `value` as an error message shows it once every member has been read: a
/// collection lists its members, where `display_value` shows `?` for those
/// that were not evaluated.
pub(super) fn display_forced(value: &Value) -> String {
    match value {
        Value::List(items) => {
            let shown: Vec<String> = items.iter().map(display_forced).collect();
            match items.kind() {
                ListKind::List => format!("List({})", shown.join(", ")),
                ListKind::Set => format!("Set({})", shown.join(", ")),
                ListKind::Listing | ListKind::Dynamic if shown.is_empty() => {
                    if items.kind() == ListKind::Listing {
                        "new Listing {}".into()
                    } else {
                        "new Dynamic {}".into()
                    }
                }
                ListKind::Listing => format!("new Listing {{ {} }}", shown.join("; ")),
                ListKind::Dynamic => format!("new Dynamic {{ {} }}", shown.join("; ")),
            }
        }
        Value::Object(map, Some(source))
            if source.kind == ObjectKind::Mapping && !map.is_empty() =>
        {
            let shown: Vec<String> = map
                .iter()
                .map(|(key, member)| {
                    format!(
                        "[{}] = {}",
                        display_forced(&crate::value::mapping_storage_value(key)),
                        display_forced(member)
                    )
                })
                .collect();
            format!("new Mapping {{ {} }}", shown.join("; "))
        }
        other => crate::eval::render::display_value(other),
    }
}

/// A bare name that did not resolve (`Cannot find property `x`.`). It can
/// resolve once a sibling or an enclosing local is declared, so it
/// propagates to the retries of its body until the last one, which makes it a
/// failed member.
pub(super) fn is_unresolved_name(message: &str) -> bool {
    message
        .strip_prefix("Cannot find property `")
        .or_else(|| message.strip_prefix("Cannot find method `"))
        .and_then(|rest| rest.strip_suffix("`."))
        .is_some_and(|name| !name.contains('`'))
}

/// Members of the module being output that failed. Its functions can have
/// captured the values these members had before, and other members can hold a
/// copy of the module that still has them.
pub(super) struct LateFailures {
    /// Each failed member with its error.
    members: Vec<(Name, EvalError)>,
    /// The names of failed members that are a `local` of the module, which is
    /// what its functions read by that name.
    locals: HashSet<Name>,
    /// The copies of the module made while it was evaluated.
    copies: HashSet<usize>,
    /// Keeps the addresses in `copies` from being used again.
    _held: Vec<std::sync::Weak<ObjectMap>>,
    /// The other members, except those that hold the module, with the values
    /// they have in the end.
    settled: ObjectMap,
    /// What `module` names, which records the failures.
    module: Value,
}

/// The names a function or an object captured from scopes inside the module's.
/// Only the scope of the module being output has it from the start, empty: no
/// other module is asked for it.
pub(super) const INNER_BINDINGS: &str = "\0pklr:inner.bindings";

fn inner_bindings(captured: &ScopeMap) -> Option<&Arc<ObjectMap>> {
    match captured.get(INNER_BINDINGS) {
        Some(Value::Object(names, _)) => Some(names),
        _ => None,
    }
}

impl LateFailures {
    fn is_copy(&self, value: &Value) -> bool {
        matches!(value, Value::Object(map, _) if self.copies.contains(&map_address(map)))
    }

    /// `value` with each copy of the module inside it replaced with the one
    /// that records the failures, or `None` when it holds none.
    pub(super) fn replace_copies(&self, value: &Value) -> Result<Option<Value>> {
        if self.copies.is_empty() {
            return Ok(None);
        }
        self.replaced(value, &mut Default::default())
    }

    fn replaced(
        &self,
        value: &Value,
        seen: &mut HashMap<usize, Option<Value>>,
    ) -> Result<Option<Value>> {
        let address = match value {
            // Objects without members share a map, and can still have elements.
            Value::Object(map, Some(source)) if map.is_empty() => {
                Arc::as_ptr(source) as *const () as usize
            }
            Value::Object(map, _) => map_address(map),
            Value::List(items) => items.storage_addr(),
            _ => return Ok(None),
        };
        if let Some(known) = seen.get(&address) {
            return Ok(known.clone());
        }
        if crate::stack::exhausted() {
            crate::stack::limit_hit();
            return Err(Error::Eval("maximum recursion depth exceeded".into()));
        }
        let result = match value {
            Value::List(items) => {
                let mut changed = None;
                for (index, item) in items.iter().enumerate() {
                    if let Some(item) = self.replaced(item, seen)? {
                        changed.get_or_insert_with(|| items.to_vec())[index] = item;
                    }
                }
                changed.map(|changed| {
                    Value::List(
                        ListValue::new(items.kind(), changed)
                            .with_elem_class(items.elem_class().cloned())
                            .with_layers(items.layers().cloned()),
                    )
                })
            }
            // Like the copy, it holds what the module had when it was made: no
            // member holds the module that has that member.
            Value::Object(map, _) if self.is_copy(value) => {
                let mut members = ObjectMap::clone(map);
                for (name, _) in &self.members {
                    members.shift_remove(name);
                }
                for (name, member) in &mut members {
                    if let Some(replaced) = self.replaced(member, seen)? {
                        *member = replaced;
                    } else if let Some(last) = self.settled.get(name) {
                        *member = last.clone();
                    }
                }
                let source = match &self.module {
                    Value::Object(_, source) => source.clone(),
                    _ => None,
                };
                Some(Value::Object(Arc::new(members), source))
            }
            // A class is known by its declaration, not by what it holds.
            Value::Object(_, Some(source)) if source.kind == ObjectKind::Class => None,
            Value::Object(map, source) => {
                let mut members = None;
                for (name, member) in map.iter() {
                    if let Some(member) = self.replaced(member, seen)? {
                        members
                            .get_or_insert_with(|| ObjectMap::clone(map))
                            .insert(name.clone(), member);
                    }
                }
                let mut elements = None;
                if let Some(source) = source {
                    for (index, item) in source.elements.iter().enumerate() {
                        if let Some(item) = self.replaced(item, seen)? {
                            elements.get_or_insert_with(|| source.elements.clone())[index] = item;
                        }
                    }
                }
                (members.is_some() || elements.is_some()).then(|| {
                    let source = source.as_ref().map(|source| match elements {
                        Some(elements) => {
                            let mut source = ObjectSource::clone(source);
                            source.elements = elements;
                            Arc::new(source)
                        }
                        None => Arc::clone(source),
                    });
                    Value::Object(members.map_or_else(|| Arc::clone(map), Arc::new), source)
                })
            }
            _ => None,
        };
        seen.insert(address, result.clone());
        Ok(result)
    }

    #[cold]
    fn refreshed(&self, scope: &Scope) -> Result<Option<Scope>> {
        if !scope
            .get("module")
            .is_some_and(|module| self.is_copy(module))
        {
            return Ok(None);
        }
        let mut fresh = scope.clone();
        for (name, held) in &scope.flatten() {
            let value = if self.is_copy(held) {
                Some(self.module.clone())
            } else {
                self.replace_copies(held)?
            };
            match value {
                Some(value) if scope.is_declared(name) => fresh.declare(name, value),
                Some(value) => fresh.set_name(name.clone(), value),
                None => {}
            }
        }
        for (name, message) in &self.members {
            fresh.set_member_poison(name, Some(message.clone()));
            let is_member = !self.locals.contains(name)
                && scope.get(name).is_some()
                && !scope.is_bound_inside_module(name);
            if is_member {
                if fresh.vars.contains_key(&**name) {
                    Arc::make_mut(&mut fresh.vars).shift_remove(&**name);
                }
                fresh.poison(name.clone(), message.clone());
            }
        }
        Ok(Some(fresh))
    }

    #[cold]
    fn poison_lost(&self, scope: &mut Scope, captured: &ScopeMap) {
        let is_module = match (captured.get("module"), &self.module) {
            (Some(held @ Value::Object(map, _)), Value::Object(module, _)) => {
                self.is_copy(held) || Arc::ptr_eq(map, module)
            }
            _ => false,
        };
        if !is_module {
            return;
        }
        for (name, message) in &self.members {
            if !captured.contains_key(&**name) && !self.locals.contains(name) {
                scope.fail(name.clone(), message.clone());
            }
        }
    }

    /// Makes a read of a failed member in a function of the module raise its
    /// error, where the function has captured the value it had.
    #[cold]
    fn poison(&self, scope: &mut Scope, captured: &ScopeMap) -> Result<()> {
        let is_module = captured
            .get("module")
            .is_some_and(|module| self.is_copy(module));
        if !is_module {
            return Ok(());
        }
        for (name, held) in captured.iter() {
            // A function reads the module as it is in the end.
            if self.is_copy(held) {
                scope.set(name, self.module.clone());
            } else if let Some(value) = self.replace_copies(held)? {
                scope.set(name, value);
            }
        }
        let inner = inner_bindings(captured);
        for (name, message) in &self.members {
            scope.set_member_poison(name, Some(message.clone()));
            if captured.contains_key(&**name)
                && !self.locals.contains(name)
                && !inner.is_some_and(|names| names.contains_key(&**name))
            {
                scope.poison(name.clone(), message.clone());
            }
        }
        Ok(())
    }
}

fn map_address(map: &Arc<ObjectMap>) -> usize {
    Arc::as_ptr(map) as *const () as usize
}

impl Scope {
    /// Whether this level, inside the one of the module, binds `name` to
    /// something else than the module's member of that name.
    fn binds_inside(&self, name: &str) -> bool {
        // A call binds the members of its receiver again, which can be the
        // module.
        let of_module = self.is_call
            && !self.declared.contains(name)
            && !matches!(
                self.vars.get("this"),
                Some(Value::Object(_, Some(source))) if !source.is_module
            );
        self.vars.contains_key(name) && !of_module
    }

    /// Whether `name` is bound inside the module's scope, which also holds what
    /// was bound inside it when it was flattened.
    fn is_bound_inside_module(&self, name: &str) -> bool {
        let mut level = Some(self);
        while let Some(scope) = level {
            if scope.vars.contains_key("module") {
                return inner_bindings(&scope.vars).is_some_and(|names| names.contains_key(name));
            }
            if scope.binds_inside(name) {
                return true;
            }
            level = scope.parent.as_deref();
        }
        false
    }

    /// Records which names are bound inside the module's scope in this one, which
    /// holds the bindings of `inner` over those of `outer`, except the names that
    /// `is_outer` tells.
    pub(super) fn merge_inner_bindings(
        &mut self,
        inner: &ScopeMap,
        outer: &ScopeMap,
        is_outer: impl Fn(&str) -> bool,
    ) {
        let (own, other) = (inner_bindings(inner), inner_bindings(outer));
        let is_empty = |names: Option<&Arc<ObjectMap>>| names.is_none_or(|names| names.is_empty());
        if is_empty(own) && is_empty(other) {
            if let Some(names) = own.or(other) {
                self.set(INNER_BINDINGS, Value::Object(Arc::clone(names), None));
            }
            return;
        }
        let from_outer = |name: &str| is_outer(name) || !inner.contains_key(name);
        let own = own.into_iter().flat_map(|names| names.keys());
        let other = other.into_iter().flat_map(|names| names.keys());
        let names: ObjectMap = own
            .filter(|name| !from_outer(name))
            .chain(other.filter(|name| from_outer(name)))
            .map(|name| (name.clone(), Value::Null))
            .collect();
        self.set(INNER_BINDINGS, Value::Object(Arc::new(names), None));
    }

    /// Marks this scope as the one of the module being output.
    pub(super) fn track_inner_bindings(&mut self) {
        self.set(INNER_BINDINGS, Value::Object(Arc::default(), None));
    }

    /// Records in `captured`, the bindings of this scope, which of its names are
    /// bound inside the scope of the module, if that is the one being output. The
    /// module can get a member of such a name later.
    pub(super) fn record_inner_bindings(&self, captured: &mut ScopeMap) {
        // Flattened from this scope, so it has the mark too.
        if captured.contains_key(INNER_BINDINGS) {
            self.capture_inner_bindings(captured);
        }
    }

    /// [`Scope::record_inner_bindings`] for a function of the module being
    /// output, which captures only the names it reads.
    pub(super) fn capture_inner_bindings(&self, captured: &mut ScopeMap) {
        let mut inside = Vec::new();
        let mut module = self;
        while !module.vars.contains_key("module") {
            inside.push(module);
            let Some(parent) = module.parent.as_deref() else {
                return;
            };
            module = parent;
        }
        // The function being called, or the object around this one, had recorded
        // some already.
        let known = inner_bindings(&module.vars);
        let bound = inside
            .into_iter()
            .flat_map(|scope| scope.vars.keys().filter(|name| scope.binds_inside(name)))
            .filter(|name| !matches!(&***name, "this" | "super" | "outer"))
            .filter(|name| {
                !known.is_some_and(|known| known.contains_key(&***name))
                    && captured.contains_key(&***name)
            })
            .collect::<Vec<_>>();
        let names = match known {
            Some(known) if bound.is_empty() => Arc::clone(known),
            // An object the function makes looks for the record.
            None if bound.is_empty() && !captured.contains_key("module") => return,
            _ => {
                let mut names =
                    known.map_or_else(ObjectMap::default, |names| ObjectMap::clone(names));
                names.extend(bound.into_iter().map(|name| (name.clone(), Value::Null)));
                Arc::new(names)
            }
        };
        captured.insert(nm(INNER_BINDINGS), Value::Object(names, None));
    }
}

impl Evaluator {
    /// [`Scope::for_call`], where the members of the module being output that
    /// failed raise their errors.
    #[inline]
    pub(super) fn call_scope(&self, captured: &Arc<ScopeMap>) -> Result<Scope> {
        let mut scope = Scope::for_call(captured);
        if let Some(failures) = &self.late_failures {
            failures.poison(&mut scope, captured)?;
        }
        Ok(scope)
    }

    /// Makes the members of the module being output that failed raise their errors
    /// in `scope`, made from the bindings an object `captured` and others: a name
    /// that had failed has no binding there, and is not one of the others.
    #[inline]
    pub(super) fn poison_lost_members(&self, scope: &mut Scope, captured: &ScopeMap) {
        if let Some(failures) = &self.late_failures {
            failures.poison_lost(scope, captured);
        }
    }

    /// `scope` with the module as it is in the end, if it holds an earlier copy
    /// of it: an object that is amended evaluates its body again in the scope
    /// it was written in.
    #[inline]
    pub(super) fn without_stale_module(&self, scope: &Scope) -> Result<Option<Scope>> {
        match &self.late_failures {
            Some(failures) => failures.refreshed(scope),
            None => Ok(None),
        }
    }

    /// Whether the function that captured `captured` is the method `name` of
    /// `this`, and `this` is not the module being output.
    pub(super) fn is_method_of_object(
        &self,
        this: &Value,
        name: &str,
        captured: &Arc<ScopeMap>,
    ) -> bool {
        let Value::Object(members, source) = this else {
            return false;
        };
        !self.module_copies.is_empty()
            && matches!(members.get(name), Some(Value::Lambda(_, _, own))
                if Arc::ptr_eq(own, captured))
            && !source.as_ref().is_some_and(|source| source.is_module)
            // An object being built has no source either.
            && !matches!(captured.get("module"), Some(Value::Object(module, _))
                if Arc::ptr_eq(module, members))
            && !self
                .module_copies
                .iter()
                .any(|copy| std::ptr::eq(copy.as_ptr(), Arc::as_ptr(members)))
    }

    /// Remember `members` as those of a copy of the module being output, which
    /// is at `depth` 0.
    #[inline]
    pub(super) fn keep_module_copy(&mut self, depth: usize, members: &Arc<ObjectMap>) {
        if depth == 0 {
            self.module_copies.push(Arc::downgrade(members));
        }
    }

    /// Make every read of the module's failed members, each with its error and
    /// whether the module renders it, raise that error: by name, through
    /// `module`, and through what captured or holds an earlier copy of it.
    #[cold]
    pub(super) fn record_late_failures(
        &mut self,
        failed: IndexMap<Name, PoisonedMember>,
        module: &Module,
        scope: &mut Scope,
        all_props: &mut Arc<ObjectMap>,
    ) -> Result<()> {
        let held = std::mem::take(&mut self.module_copies);
        let mut copies: HashSet<usize> = held
            .iter()
            .filter(|copy| copy.strong_count() > 0)
            .map(|copy| copy.as_ptr() as *const () as usize)
            .collect();
        let has_local = |module: &Module, name: &str| {
            module.body.iter().any(|entry| {
                matches!(entry, Entry::Property(prop) if &*prop.name == name
                    && has_modifier(&prop.modifiers, Modifier::Local))
            })
        };
        let mut locals = HashSet::default();
        let mut members = ObjectMap::clone(all_props);
        for (name, member) in &failed {
            members.shift_remove(name);
            // A `local` of the same name is a binding of its own.
            if has_local(module, name) {
                locals.insert(name.clone());
                continue;
            }
            scope.poison(name.clone(), member.message.clone());
        }
        let mut source = match self.module_with_class(all_props, scope) {
            Value::Object(_, Some(source)) => ObjectSource::clone(&source),
            _ => ObjectSource::clone(&super::module::module_source(None)),
        };
        let late = failed
            .iter()
            .map(|(name, member)| (name.clone(), member.message.clone()))
            .collect();
        // Rendering the binding, or reading all of it, reports them.
        source.poisoned_members = Some(Arc::new(failed));
        // It is still what `module` names here.
        let names = match scope.get("module") {
            Some(Value::Object(_, Some(source))) => source
                .hidden_members
                .as_ref()
                .map(|hidden| hidden.names.clone()),
            _ => None,
        };
        source.hidden_members = Some(Arc::new(crate::value::HiddenMembers {
            names: names.unwrap_or_default(),
            is_binding: true,
        }));
        self.failed_seen = true;
        copies.insert(map_address(all_props));
        let mut failures = LateFailures {
            members: late,
            locals,
            copies,
            _held: held,
            settled: ObjectMap::default(),
            module: Value::Object(Arc::default(), Some(Arc::new(source))),
        };
        for (name, value) in members {
            if failures.replace_copies(&value)?.is_none() {
                failures.settled.insert(name, value);
            }
        }
        let last = Value::Object(Arc::clone(all_props), None);
        if let Some(module) = failures.replace_copies(&last)? {
            failures.module = module;
        }
        let names: Vec<Name> = scope.vars.keys().cloned().collect();
        for name in names {
            if matches!(&*name, "this" | "module") {
                continue;
            }
            let replaced = match scope.get(&name) {
                Some(held) => failures.replace_copies(held)?,
                None => None,
            };
            if let Some(value) = replaced {
                scope.set(name, value);
            }
        }
        let binding = failures.module.clone();
        if let Value::Object(members, _) = &binding {
            *all_props = Arc::clone(members);
        }
        scope.set("this", binding.clone());
        scope.set("module", binding);
        self.late_failures = Some(Arc::new(failures));
        Ok(())
    }
}
