//! Methods that take a class as a value: `filterIsInstance`, which asks
//! whether a value is an instance of it, and `toTyped`, which builds one.

use super::*;

/// The class argument of a method declared to take a `Class`.
pub(super) fn class_arg(args: &[Value]) -> Result<&Arc<ObjectSource>> {
    let [class] = args else {
        return Err(Error::eval(format!(
            "Expected 1 function argument but got {}.",
            args.len()
        )));
    };
    match class {
        Value::Object(_, Some(source)) if source.kind == ObjectKind::Class => Ok(source),
        Value::Null => Err(Error::Eval(
            "Expected value of type `Class`, but got `null`.".into(),
        )),
        Value::Object(_, Some(source))
            if source.type_identity.as_deref() == Some("pkl:base#TypeAlias") =>
        {
            Err(stdlib::error_with_values(
                "Expected value of type `Class`, but got type `TypeAlias`.",
                &[("Value", class)],
            ))
        }
        other => Err(stdlib::error_with_values(
            format!(
                "Expected value of type `Class`, but got type `{}`.",
                pkl_class_name(other)
            ),
            &[("Value", other)],
        )),
    }
}

/// The name of the `pkl:base` class with this identity. A class `new` builds
/// from a template is identified as a module's class is.
pub(super) fn base_class_name(identity: &str) -> Option<&str> {
    let name = identity.strip_prefix("pkl:base")?;
    name.strip_prefix(['#', '.'])
}

impl Evaluator {
    /// Whether the class of `value` is `class` or a subclass of it.
    pub(super) fn is_instance_of(&self, value: &Value, class: &ObjectSource) -> bool {
        let Some(wanted) = class.type_identity.as_deref() else {
            return false;
        };
        // A `Map` keeps no class.
        if matches!(value, Value::Object(_, None)) {
            return base_class_name(wanted)
                .is_some_and(|wanted| reflect_base::is_base_subclass("Map", wanted));
        }
        let Ok(Value::Object(_, Some(own))) = stdlib::get_class(value) else {
            return false;
        };
        let Some(identity) = own.type_identity.as_deref() else {
            return false;
        };
        let inherited = match value {
            Value::Object(_, Some(source)) if source.kind != ObjectKind::Class => {
                source.parent_type_identities.as_slice()
            }
            _ => &[],
        };
        self.class_extends(identity, inherited, wanted)
    }

    /// Whether the class with this identity, whose superclasses `inherited`
    /// names, is the class `wanted` identifies or a subclass of it.
    fn class_extends(&self, identity: &str, inherited: &[String], wanted: &str) -> bool {
        if identity == wanted || inherited.iter().any(|parent| parent == wanted) {
            return true;
        }
        let Some(wanted) = base_class_name(wanted) else {
            return false;
        };
        // The standard library class at the end of the superclasses that the
        // value's class records.
        let oldest = inherited.last().map_or(identity, String::as_str);
        let base = if stdlib::module_class_name(oldest).is_some() {
            "Module"
        } else {
            base_class_name(oldest).unwrap_or_else(|| self.declared_base_class(oldest))
        };
        reflect_base::is_base_subclass(base, wanted)
    }

    /// Whether the class value `class` is a `Class<ty>`: `ty` must name a class,
    /// alone or through type aliases, that it is or extends. An argument pklr
    /// cannot resolve accepts every class.
    pub(super) fn class_argument_accepts(
        &mut self,
        class: &Arc<ObjectSource>,
        ty: &crate::parser::TypeExpr,
        scope: &Scope,
        expanding: usize,
    ) -> bool {
        use crate::parser::TypeExpr;
        // An alias that refers to itself is reported elsewhere.
        if expanding > 64 {
            return true;
        }
        let name = match ty {
            TypeExpr::Named(name) => name.as_str(),
            TypeExpr::Generic(name, args) => {
                return match self.applied_alias(scope, name, args) {
                    Some((target, declaring)) => {
                        self.class_argument_accepts(class, &target, &declaring, expanding + 1)
                    }
                    None => reflect_base::base_class(name).is_none(),
                };
            }
            _ => return false,
        };
        if string_literal_type_value(name).is_some() || name == "nothing" {
            return false;
        }
        if name == "unknown" {
            return true;
        }
        if let Some((target, declaring)) = self
            .inherited_alias(scope, name)
            .or_else(|| self.imported_alias(scope, name))
        {
            return self.class_argument_accepts(class, &target, &declaring, expanding + 1);
        }
        if let Some(target) = scope.get_type_alias(name) {
            let target = target.clone();
            return self.class_argument_accepts(class, &target, scope, expanding + 1);
        }
        let definition = self.class_definition(class);
        let source = match &definition {
            Some(Value::Object(_, Some(definition))) => definition,
            _ => class,
        };
        let Some(identity) = source.type_identity.as_deref() else {
            return true;
        };
        let inherited = &source.parent_type_identities;
        if name == "module" {
            let namespace = scope.type_namespace.as_deref();
            return namespace.is_none()
                || std::iter::once(identity)
                    .chain(inherited.iter().map(String::as_str))
                    .any(|identity| stdlib::module_class_namespace(identity) == namespace);
        }
        if let Some(Value::Object(_, Some(wanted))) = resolve_dotted(scope, name)
            && wanted.kind == ObjectKind::Class
        {
            return wanted
                .type_identity
                .as_deref()
                .is_none_or(|wanted| self.class_extends(identity, inherited, wanted));
        }
        let name = match name.split_once('.') {
            Some((root, member))
                if scope.module_identity(root).map(String::as_str) == Some("pkl:base") =>
            {
                member
            }
            _ => name,
        };
        if reflect_base::is_base_alias(name) {
            return false;
        }
        reflect_base::base_class(name)
            .is_none_or(|name| self.class_extends(identity, inherited, &format!("pkl:base#{name}")))
    }

    /// The type that the generic alias `name` applied to `args` stands for, with
    /// the scope it resolves in. `None` when `name` is no such alias.
    fn applied_alias(
        &mut self,
        scope: &Scope,
        name: &str,
        args: &[crate::parser::TypeExpr],
    ) -> Option<(crate::parser::TypeExpr, Scope)> {
        use crate::parser::TypeExpr;
        let (declaring, name) = match name.split_once('.') {
            Some((module, member)) => {
                let identity = scope.module_identity(module)?.clone();
                (self.module_type_scope(&identity)?, member)
            }
            None => match self.inherited_alias(scope, name) {
                Some((_, declaring)) => (declaring, name),
                None => (scope.clone(), name),
            },
        };
        let written = declaring.get_type_alias(&typecheck::generic_alias_key(name))?;
        let TypeExpr::Generic(params, body) = written else {
            return None;
        };
        let params: Vec<&str> = params.split(',').collect();
        let body = body.first()?;
        if params.len() != args.len() {
            return None;
        }
        // A parameter alone is its argument, where that is written.
        if let TypeExpr::Named(body) = body
            && let Some(index) = params.iter().position(|param| param == body)
        {
            return Some((args[index].clone(), scope.clone()));
        }
        let inner = typecheck::alias_parameter_scope(&declaring, scope, &params, args);
        Some((body.clone(), inner))
    }

    /// The class of `pkl:base` that the class a module declares, with this
    /// identity, extends.
    fn declared_base_class(&self, identity: &str) -> &'static str {
        let parent = identity.rsplit_once('.').and_then(|(namespace, name)| {
            let declarations = self.module_declarations.get(namespace)?;
            let find = |name: &str, is_class: bool| {
                declarations
                    .iter()
                    .filter(|declared| declared.is_class == is_class && *declared.name == *name)
                    .min_by_key(|declared| declared.nested)
            };
            let mut parent = find(name, true)?.parent.as_deref()?;
            // The parent can be named by aliases, of which each is followed once.
            for _ in 0..declarations.len() {
                match find(parent, false).and_then(|alias| alias.target.as_ref()) {
                    Some(crate::parser::TypeExpr::Named(target)) => parent = target.as_str(),
                    _ => break,
                }
            }
            Some(parent)
        });
        let parent = parent.map(|parent| parent.rsplit('.').next().unwrap_or(parent));
        parent.and_then(reflect_base::base_class).unwrap_or("Typed")
    }

    /// The class as its module declares it, for a class value that may only
    /// name it, as the ones `getClass()` returns do.
    pub(super) fn class_definition(&mut self, class: &Arc<ObjectSource>) -> Option<Value> {
        if let Some(definition @ Value::Object(_, Some(source))) = &class.prototype
            && source.kind == ObjectKind::Class
        {
            return Some(definition.clone());
        }
        let (name, identity) = (class.type_name.as_deref()?, class.type_identity.as_deref()?);
        self.defined_class(identity, name)
    }

    /// `Map.toTyped(class)`: an instance of `class` with the entries of `map`
    /// whose keys name its properties.
    pub(super) fn map_to_typed(
        &mut self,
        map: &ObjectMap,
        args: &[Value],
        depth: usize,
    ) -> Result<Value> {
        self.typed_instance(args, depth, |name| match map.get(name)? {
            Value::Failed(message) => Some(Err(message.clone())),
            value => Some(Ok(value.clone())),
        })
    }

    /// `Dynamic.toTyped(class)`: an instance of `class` with the properties of
    /// the object. Its entries and elements are left out.
    pub(super) fn dynamic_to_typed(
        &mut self,
        members: &ObjectMap,
        source: &ObjectSource,
        args: &[Value],
        depth: usize,
    ) -> Result<Value> {
        self.typed_instance(args, depth, |name| {
            if let Some(message) = poisoned_member_error(Some(source), name) {
                return Some(Err(message));
            }
            let is_entry = source
                .entry_names
                .as_ref()
                .is_some_and(|entries| entries.contains(name));
            (!is_entry).then(|| members.get(name).cloned().map(Ok))?
        })
    }

    /// An instance of the class `args` holds. A property `given` has no value
    /// for keeps the value it has in the class: as in pkl, one that reads
    /// another property does not see the value given for it.
    fn typed_instance(
        &mut self,
        args: &[Value],
        depth: usize,
        given: impl Fn(&str) -> Option<std::result::Result<Value, EvalError>>,
    ) -> Result<Value> {
        let class = class_arg(args)?;
        check_typed_class(class)?;
        // The instances of a few classes, such as `RegexMatch`, are native values
        // whose class has no declaration here.
        let base_name = class.type_identity.as_deref().and_then(base_class_name);
        if base_name.is_some_and(|name| !output::BUILTIN_CLASS_NAMES.contains(&name)) {
            return Err(unsupported_class(class));
        }
        let definition = match (base_name, class.entries.is_empty()) {
            (Some(name), _) => self.builtin_class(name)?,
            (_, false) => args.first().cloned(),
            _ => self
                .class_definition(class)
                .or_else(|| args.first().cloned()),
        };
        let Some(Value::Object(defaults, Some(declared))) = definition else {
            return Err(unsupported_class(class));
        };
        if declared.is_abstract {
            return Err(abstract_class_error(&declared));
        }

        let name = declared.type_name.clone().unwrap_or_default();
        let mut scope = Scope::default();
        seed_builtins(&mut scope);
        scope.declare(
            &name,
            Value::Object(defaults.clone(), Some(declared.clone())),
        );
        // A class does not record why a default that reads an undefined
        // property has no value; an instance with nothing given does.
        let reads_undefined = declared.entries.iter().any(|entry| {
            matches!(entry, Entry::Property(property)
                if !property.is_method
                    && !has_modifier(&property.modifiers, Modifier::Local)
                    && (property.value.is_some() || property.body.is_some())
                    && !defaults.contains_key(&*property.name))
        });
        let blank = if reads_undefined {
            let new = Expr::New(Some(name.clone()), Vec::new().into(), Vec::new());
            Some(self.eval_expr(&new, &scope, depth + 1)?)
        } else {
            None
        };
        let blank = match &blank {
            Some(Value::Object(_, source)) => source.as_deref(),
            _ => None,
        };
        let mut body: Vec<Entry> = Vec::new();
        let mut assigned: HashSet<Name> = HashSet::default();
        for entry in declared.entries.iter().rev() {
            let Entry::Property(property) = entry else {
                continue;
            };
            // A hidden property keeps its default whatever is given for it.
            if property.is_method
                || has_modifier(&property.modifiers, Modifier::Local)
                || is_hidden(&declared, &property.name)
                || !assigned.insert(property.name.clone())
            {
                continue;
            }
            let value = given(&property.name).or_else(|| {
                let message = poisoned_member_error(Some(&declared), &property.name)
                    .or_else(|| poisoned_member_error(blank, &property.name));
                if let Some(message) = message {
                    let unset = message.ends_with(amend::UNDEFINED_SUFFIX)
                        && property.value.is_none()
                        && property.body.is_none();
                    return (!unset).then_some(Err(message));
                }
                match defaults.get(&*property.name)? {
                    Value::Failed(message) => Some(Err(message.clone())),
                    value => Some(Ok(value.clone())),
                }
            });
            let value = match value {
                None => continue,
                Some(Ok(value)) => {
                    let binding = format!("\0typed:{}", property.name);
                    scope.declare(&binding, value);
                    Expr::Ident(binding.into())
                }
                Some(Err(message)) => {
                    let text = Expr::String(message.as_str().into());
                    Expr::Throw(ExprBox::at(text, message.location().into()))
                }
            };
            body.push(Entry::Property(Arc::new(Property {
                annotations: Vec::new(),
                doc: None,
                // An assignment of a `fixed` property repeats the modifier.
                modifiers: property.modifiers.clone(),
                name: property.name.clone(),
                type_ann: None,
                value: Some(value),
                body: None,
                is_method: false,
                at: property.at.clone(),
            })));
        }
        body.reverse();
        self.eval_expr(
            &Expr::New(Some(name), body.into(), Vec::new()),
            &scope,
            depth + 1,
        )
    }
}

/// Whether the class `declared` declares its property `name` as `hidden`,
/// which a redeclaration of the property need not repeat.
fn is_hidden(declared: &ObjectSource, name: &str) -> bool {
    declared.entries.iter().any(|entry| {
        matches!(entry, Entry::Property(property)
            if *property.name == *name && has_modifier(&property.modifiers, Modifier::Hidden))
    })
}

/// The error for a class no instance can be made of: one that is no subclass
/// of `Typed`, or an abstract or external one.
fn check_typed_class(class: &ObjectSource) -> Result<()> {
    let Some(name) = class.type_identity.as_deref().and_then(base_class_name) else {
        return Ok(());
    };
    if !reflect_base::is_base_subclass(name, "Typed") {
        return Err(Error::eval(format!(
            "Class `{name}` is not a subtype of `Typed`."
        )));
    }
    check_instantiable(&Scope::default(), Some(name), None)
}

fn abstract_class_error(class: &ObjectSource) -> Error {
    Error::eval(format!(
        "Cannot instantiate abstract class `{}`.",
        qualified_class_name(
            class.type_identity.as_deref(),
            class.type_name.as_deref().unwrap_or_default()
        )
    ))
}

fn unsupported_class(class: &ObjectSource) -> Error {
    Error::eval(format!(
        "toTyped() is not supported for class `{}`: pklr does not track its declaration",
        stdlib::render::class_display_name(class)
    ))
}
