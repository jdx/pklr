//! Evaluating a module body, including the late-binding passes that settle
//! properties which read members a later module overrides.

use super::output::OutputUse;
use super::*;
use crate::value::HiddenMembers;

/// What a module inherits from the module it amends or extends.
#[derive(Default)]
struct ModuleBase {
    /// The base module's members: this module's starting values.
    members: ObjectMap,
    /// The base's properties, evaluated again once this module's overrides
    /// are in scope.
    late_properties: Vec<Arc<Property>>,
    /// The base module's members, which `super` reads.
    super_members: Option<ObjectMap>,
    /// The name of the module `super` stands for.
    super_name: Option<String>,
}

/// The members a module body evaluated.
struct ModuleMembers<'b> {
    /// The classes, and type aliases to classes, the body declares.
    class_names: std::collections::HashSet<Name>,
    /// The non-local properties that evaluated, by name.
    evaluated: HashMap<&'b str, Value>,
    /// The members that failed, with their errors.
    failed: HashMap<&'b str, EvalError>,
}

/// What a union property without a selected default fails with.
const NO_SELECTED_DEFAULT: &str = "has no selected default";

impl Evaluator {
    /// The `module` binding's value, which has no source of its own, carrying
    /// the module's class so `module.getClass()` can name it. A scope that
    /// does not know its module (a lambda body) keeps the plain value.
    /// `val` as a type check sees it: the scope's own `module` snapshot, which
    /// has no source and would pass for a `Map`, becomes a module value. A
    /// `this` bound to something else (a constraint's receiver) is untouched.
    pub(super) fn module_for_type_check(&self, val: &Value, scope: &Scope) -> Option<Value> {
        let Value::Object(props, _) = val else {
            return None;
        };
        match scope.get("module") {
            Some(binding @ Value::Object(module, _))
                if Arc::ptr_eq(props, module) && binding.has_no_source() => {}
            _ => return None,
        }
        Some(match self.module_with_class(props, scope) {
            Value::Object(props, None) => Value::Object(props, Some(module_source(None))),
            with_class => with_class,
        })
    }

    pub(super) fn module_with_class(&self, props: &Arc<ObjectMap>, scope: &Scope) -> Value {
        let Some(namespace) = scope.type_namespace.as_deref() else {
            return Value::Object(Arc::clone(props), None);
        };
        let name = self.module_names.get(namespace).map_or_else(
            || {
                let file = namespace.rsplit(['/', '\\']).next().unwrap_or(namespace);
                file.strip_suffix(".pkl").unwrap_or(file)
            },
            String::as_str,
        );
        Value::Object(
            Arc::clone(props),
            Some(module_binding_source(name, namespace)),
        )
    }

    /// What a module with this type namespace is described by when a script
    /// asks for its class.
    pub(super) fn import_source(&self, namespace: &str) -> Arc<ObjectSource> {
        module_binding_source(module_name_of(namespace, &self.module_names), namespace)
    }

    /// Parse a module, keeping the declarations `pkl:reflect` describes for
    /// when it is evaluated. They stay outside the public `Module`.
    pub(super) fn parse_registered(
        &mut self,
        tokens: &[crate::lexer::Token],
        source: &str,
        name: &str,
    ) -> Result<Module> {
        let parsed = parser::parse_named_declarations(tokens, source, name)?;
        Ok(self.register_declarations(parsed))
    }

    pub(super) fn register_declarations(
        &mut self,
        (module, declarations): (Module, Arc<Vec<parser::Declaration>>),
    ) -> Module {
        if !declarations.is_empty() {
            if self.parsed_declarations.len() >= 64 {
                self.parsed_declarations
                    .retain(|_, (body, _)| body.strong_count() > 0);
            }
            self.parsed_declarations.insert(
                Arc::as_ptr(&module.body) as usize,
                (Arc::downgrade(&module.body), declarations),
            );
        }
        module
    }

    /// The annotations of the module's classes and type aliases as entries
    /// for import analysis, which its own entries do not carry.
    fn declaration_annotation_entries(&self, module: &Module) -> Vec<Entry> {
        let key = Arc::as_ptr(&module.body) as usize;
        let Some((body, declarations)) = self.parsed_declarations.get(&key) else {
            return Vec::new();
        };
        if !body
            .upgrade()
            .is_some_and(|b| Arc::ptr_eq(&b, &module.body))
        {
            return Vec::new();
        }
        declarations
            .iter()
            .flat_map(|declaration| {
                let methods = declaration
                    .bodyless_methods
                    .iter()
                    .flat_map(|method| &method.annotations);
                declaration.annotations.iter().chain(methods)
            })
            .map(|annotation| Entry::Elem(annotation_instance(annotation)))
            .chain(declarations.iter().flat_map(|declaration| {
                // A bodyless method's types name imports its entries do not;
                // a type test walks them as any other type.
                declaration.signatures.iter().flat_map(|signature| {
                    signature
                        .parameters
                        .iter()
                        .filter_map(|(_, ty)| ty.as_ref())
                        .chain(signature.return_type.as_ref())
                        .map(|ty| {
                            Entry::Elem(Expr::Is(
                                ExprBox::new(Expr::Null),
                                without_default_marks(ty),
                            ))
                        })
                })
            }))
            .collect()
    }

    pub(super) fn eval_module(
        &mut self,
        module: &Module,
        path: &Path,
        depth: usize,
    ) -> Result<Value> {
        self.eval_module_with_scope(module, path, depth, None, None)
    }

    /// The key of the saved scope of the local module `module` amends or
    /// extends.
    fn parent_module_key(&mut self, module: &Module, path: &Path) -> Option<PathBuf> {
        let uri = module.amends.as_ref().or(module.extends.as_ref())?;
        // The base the module loaded, however it was found. A module that
        // no longer amends or extends anything has none, whatever an earlier
        // load of it recorded.
        if let Some(base) = self.inherited_bases.get(path) {
            return Some(base.clone());
        }
        if uri.contains("://") && !uri.starts_with("file://") {
            return None;
        }
        self.local_file_path(path, uri).ok()
    }

    /// The names of the classes and type aliases an importer can use as
    /// `m.Name`: the module's own that are not `local`, and those it inherits.
    fn exported_types(&mut self, module: &Module, path: &Path) -> HashSet<Arc<str>> {
        let mut exported: HashSet<Arc<str>> = self
            .parent_module_key(module, path)
            .and_then(|parent| self.module_scopes.get(&parent))
            .map(|base| base.exported_types.clone())
            .unwrap_or_default();
        for entry in module.body.iter() {
            match entry {
                Entry::ClassDef(name, modifiers, ..) if !modifiers.contains(&Modifier::Local) => {
                    exported.insert(name.as_str().into());
                }
                Entry::TypeAlias(name, ..)
                    if !module.local_type_aliases.contains(name.as_str()) =>
                {
                    exported.insert(name.as_str().into());
                }
                _ => {}
            }
        }
        exported
    }

    /// For each type alias `path` inherits from the module it amends or
    /// extends, the module that declares it. Aliases the module declares
    /// itself, and those of a base that is not a local file, are left out.
    fn inherited_alias_definers(
        &mut self,
        module: &Module,
        path: &Path,
        type_aliases: &crate::value::TypeAliasMap,
    ) -> HashMap<Arc<str>, PathBuf> {
        let mut definers = HashMap::default();
        let Some(parent) = self.parent_module_key(module, path) else {
            return definers;
        };
        let Some(base) = self.module_scopes.get(&parent) else {
            return definers;
        };
        for name in type_aliases.keys() {
            let own = module
                .body
                .iter()
                .any(|entry| matches!(entry, Entry::TypeAlias(own, ..) if own == &**name));
            if own || !base.type_aliases.contains_key(name) {
                continue;
            }
            let definer = base
                .alias_definers
                .get(name)
                .cloned()
                .unwrap_or_else(|| parent.clone());
            definers.insert(name.clone(), definer);
        }
        definers
    }

    /// Layer the scope of the base `base` that `child` amends or extends into
    /// `scope`, and remember it as the child's base.
    ///
    /// An import is evaluated only for the fields its importer reads, so when
    /// the child imports the same module as the base under the same name, the
    /// base's value lacks the fields only the child reads. Both views are kept,
    /// the base's winning for members both have. A name bound to a different module keeps the
    /// base's binding, which the base's inherited type aliases resolve through.
    fn layer_inherited_scope(
        &mut self,
        module: &Module,
        child: &Path,
        base: &Path,
        scope: &mut Scope,
    ) {
        self.inherited_bases
            .insert(child.to_path_buf(), base.to_path_buf());
        // Only names the base binds too can lose fields, so look at those.
        let mut shared: Vec<Name> = Vec::new();
        if self.module_scopes.contains_key(base) {
            // The alias is the one `bind_imports` binds: the stem of the file
            // the import resolves to, so a query or fragment on the URI is not
            // in it.
            for import in module.imports.iter().filter(|import| !import.is_glob) {
                let alias = match (&import.alias, remote_import_alias(&import.uri)) {
                    (Some(alias), _) => alias.clone(),
                    (None, Some(alias)) => alias,
                    (None, None)
                        if import.uri.contains("://") && !import.uri.starts_with("file://") =>
                    {
                        continue;
                    }
                    (None, None) => {
                        let resolved = self.resolve_relative(child, &import.uri);
                        let uri = resolved.as_deref().unwrap_or(&import.uri);
                        let Ok(import_path) = self.local_file_path(child, uri) else {
                            continue;
                        };
                        default_import_alias(&import_path)
                    }
                };
                let name = name_of(&alias);
                if self
                    .module_scopes
                    .get(base)
                    .is_some_and(|inherited| inherited.values.contains_key(&*name))
                {
                    shared.push(name);
                }
            }
        }
        if shared.is_empty() {
            self.layer_module_scope(base, scope, true);
            return;
        }
        let identities = scope.flatten_module_identities();
        let own: Vec<(Name, Value, String)> = shared
            .into_iter()
            .filter_map(|name| {
                let value = scope.get(&name)?.clone();
                let identity = identities.get(&*name)?.clone();
                Some((name, value, identity))
            })
            .collect();
        self.layer_module_scope(base, scope, true);
        let identities = scope.flatten_module_identities();
        for (name, own_value, own_identity) in own {
            if identities.get(&*name) != Some(&own_identity) {
                continue;
            }
            let Some(inherited) = scope.get(&name) else {
                continue;
            };
            if let Some(merged) = merge_partial_module_values(inherited, &own_value) {
                scope.declare_name(name.clone(), merged);
                scope.set_module_identity(name, own_identity);
            }
        }
    }

    /// `path` is the key a module is saved under, or its namespace.
    pub(super) fn layer_evaluated_module_scope(&self, path: &Path, scope: &mut Scope) {
        let key = match path.to_str().and_then(|name| self.scope_keys.get(name)) {
            Some(key) if !self.module_scopes.contains_key(path) => key,
            _ => path,
        };
        self.layer_module_scope(key, scope, false);
    }

    /// Bind the `local` members the module saved for `path` declares into
    /// `scope`, so its classes evaluated for a module inheriting them still
    /// read them.
    fn bind_module_locals(&self, path: &Path, scope: &mut Scope) {
        self.bind_module_locals_except(path, scope, |_| false);
    }

    /// [`Self::bind_module_locals`], leaving out each name `skip` accepts.
    fn bind_module_locals_except(
        &self,
        path: &Path,
        scope: &mut Scope,
        skip: impl Fn(&str) -> bool,
    ) {
        let Some(saved) = self.module_scopes.get(path) else {
            return;
        };
        for name in &saved.local_names {
            if skip(name) {
                continue;
            }
            if let Some(value) = saved.values.get(&**name) {
                scope.set_name(name_of(name), value.clone());
            }
            if let Some(ty) = saved.type_aliases.get(&**name) {
                scope.set_type_alias(name.clone(), ty.clone());
                let marker = type_alias_marker(name);
                if let Some(value) = saved.values.get(marker.as_str()) {
                    scope.set_name(name_of(&marker), value.clone());
                }
            }
        }
    }

    /// `scope` with the `local` members of every module `path` amends or
    /// extends, for checking a value against a type one of them declared, or
    /// `None` when they declare no `local` member. The nearest base's members
    /// win. The module's own expressions never see this scope.
    fn inherited_type_scope(&self, path: &Path, scope: &Scope) -> Option<Scope> {
        let mut chain: Vec<&Path> = Vec::new();
        let mut current = path;
        while let Some(base) = self.inherited_bases.get(current) {
            if chain.contains(&base.as_path()) {
                break;
            }
            chain.push(base);
            current = base;
        }
        if !chain.iter().any(|base| {
            self.module_scopes
                .get(*base)
                .is_some_and(|saved| !saved.local_names.is_empty())
        }) {
            return None;
        }
        let mut check_scope = scope.child();
        for (index, base) in chain.iter().enumerate().rev() {
            // A public member of a nearer module keeps its name: the types
            // that module declares name it, not a farther base's `local`.
            let nearer = &chain[..index];
            self.bind_module_locals_except(base, &mut check_scope, |name| {
                nearer.iter().any(|near| {
                    // Only the classes, type aliases and properties a module
                    // declares or inherits count, never a built-in such as
                    // `Duration` that its saved scope also holds.
                    self.module_scopes.get(*near).is_some_and(|saved| {
                        !saved.local_names.contains(name)
                            && (saved.exported_types.contains(name)
                                || saved.late_properties.iter().any(|prop| {
                                    *prop.name == *name
                                        && !has_modifier(&prop.modifiers, Modifier::Local)
                                }))
                    })
                })
            });
        }
        Some(check_scope)
    }

    /// Layer the scope saved for `path` into `scope`. A module that amends or
    /// extends it (`inheriting`) gets all but the members it declares `local`.
    fn layer_module_scope(&self, path: &Path, scope: &mut Scope, inheriting: bool) {
        let Some(inherited) = self.module_scopes.get(path) else {
            return;
        };
        // A type alias is bound under a marker name too.
        let hidden = |name: &str| {
            inheriting
                && inherited
                    .local_names
                    .contains(name.strip_prefix(TYPE_ALIAS_MARKER_PREFIX).unwrap_or(name))
        };
        for (name, value) in inherited.values.iter() {
            if &**name != "this" && &**name != "module" && !hidden(name) {
                scope.set_name(name.clone(), value.clone());
            }
        }
        for (name, ty) in inherited.type_aliases.iter() {
            if !hidden(name) {
                scope.set_type_alias(name.clone(), ty.clone());
            }
        }
        // The imports the inherited aliases name keep their modules.
        for (name, identity) in &inherited.module_identities {
            if scope.vars.contains_key(&**name) {
                scope.set_module_identity(name.clone(), identity.clone());
            }
        }
    }

    /// Make the type aliases the module imported as `alias` declares
    /// available as `alias.Name`. Each is written for the importer: names the
    /// module declares in its body become `alias.Name` too, so the alias
    /// resolves from here to what it meant there.
    pub(super) fn bind_import_type_aliases(
        &mut self,
        scope: &mut Scope,
        alias: &str,
        path: &Path,
        imported: &Value,
        used: Option<&HashSet<Name>>,
    ) {
        // The common case: the importer's key is the module's own.
        let key = if self.module_scopes.contains_key(path) {
            path.to_path_buf()
        } else {
            self.canonicalize_io(path)
                .ok()
                .filter(|key| self.module_scopes.contains_key(key))
                .unwrap_or_else(|| path.to_path_buf())
        };
        let Some(snapshot) = self.module_scopes.get(&key) else {
            return;
        };
        let all_aliases = &snapshot.type_aliases;
        if all_aliases.is_empty() {
            return;
        }
        // When the importer reads only some fields of the module, bind the
        // aliases it names, and those their bodies name in turn. Binding the
        // rest only grows every scope that captures this one.
        let selected: Option<TypeAliasMap> = used.map(|used| {
            let mut chosen = TypeAliasMap::default();
            for field in used {
                let head = field.split('.').next().unwrap_or(field);
                if let Some((name, ty)) = all_aliases.get_key_value(head) {
                    chosen.insert(name.clone(), ty.clone());
                }
            }
            let mut grown = !chosen.is_empty();
            while grown {
                grown = false;
                for (name, ty) in all_aliases.iter() {
                    if !chosen.contains_key(name)
                        && chosen.values().any(|body| type_mentions(body, name))
                    {
                        chosen.insert(name.clone(), ty.clone());
                        grown = true;
                    }
                }
            }
            chosen
        });
        let aliases = selected.as_ref().unwrap_or(all_aliases);
        if aliases.is_empty() {
            return;
        }
        let members = match imported {
            Value::Object(members, _) => Some(members),
            _ => None,
        };
        // A class the module declares is not always among the members the
        // importer asked for, or is not one it can name, so bind the ones an
        // alias names under a key that only the alias holds.
        let classes = std::cell::RefCell::new(Vec::new());
        let qualified_name = |name: &str| {
            if aliases.contains_key(name) || members.is_some_and(|m| m.contains_key(name)) {
                return Some(format!("{alias}.{name}"));
            }
            let found = snapshot
                .values
                .get(name)
                .or_else(|| dotted_snapshot_value(&snapshot.values, name));
            match found {
                Some(class @ Value::Object(_, Some(source)))
                    if source.kind == ObjectKind::Class =>
                {
                    let key = alias_class_key(&format!("{alias}.{name}"));
                    classes.borrow_mut().push((key.clone(), class.clone()));
                    Some(key)
                }
                _ => None,
            }
        };
        let qualified: Vec<_> = aliases
            .iter()
            .filter(|(name, _)| !name.contains('.'))
            .map(|(name, ty)| (name, qualify_alias_body(ty, &qualified_name)))
            .collect();
        let bound = classes.into_inner();
        for (name, ty) in qualified {
            scope.set_type_alias(format!("{alias}#{name}"), ty);
        }
        for (key, class) in bound {
            scope.declare(key, class);
        }
    }

    pub(super) fn inherited_late_properties(&self, path: &Path) -> Vec<Arc<Property>> {
        self.module_scopes
            .get(path)
            .map(|snapshot| snapshot.late_properties.clone())
            .unwrap_or_default()
    }

    /// The object member `prop` builds without the members that read `prop`
    /// itself, directly or through other members: what `foo.b` and
    /// `module.foo.b` can see while `foo` is still being built. `None` when
    /// `prop` does not read itself or the rest does not build.
    fn partial_self_reading_member(
        &mut self,
        prop: &Property,
        scope: &Scope,
        depth: usize,
    ) -> Option<Value> {
        let body = prop.body.as_ref()?;
        if !property_reference_names(prop).contains(&prop.name) {
            return None;
        }
        let refs: Vec<(Name, HashSet<Name>)> = body
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(member) => {
                    Some((member.name.clone(), property_reference_names(member)))
                }
                _ => None,
            })
            .collect();
        let mut excluded: HashSet<Name> = HashSet::default();
        loop {
            let before = excluded.len();
            for (name, reads) in &refs {
                if reads.contains(&prop.name) || reads.iter().any(|read| excluded.contains(read)) {
                    excluded.insert(name.clone());
                }
            }
            if excluded.len() == before {
                break;
            }
        }
        let kept: Vec<Entry> = body
            .iter()
            .filter(|entry| !matches!(entry, Entry::Property(member) if excluded.contains(&member.name)))
            .cloned()
            .collect();
        let partial = Property {
            body: Some(Arc::new(kept)),
            ..prop.clone()
        };
        self.eval_property_with(&partial, scope, depth, true)
            .ok()
            .flatten()
    }

    /// A base module's own expressions keep reading the members they were
    /// written against: a `local` member is never overridden, whether the base
    /// or this module declares it. Bind those members' base values around the
    /// inherited properties that read them.
    fn shadow_inherited_locals(
        &mut self,
        module: &Module,
        path: &Path,
        late_inherited: &mut [Arc<Property>],
    ) {
        if late_inherited.is_empty() {
            return;
        }
        let Some(base_path) = self.parent_module_key(module, path) else {
            return;
        };
        let Some(base) = self.module_scopes.get(&base_path) else {
            return;
        };
        let mut shadowed: Vec<(Name, Value)> = Vec::new();
        let mut undefined: Vec<Name> = Vec::new();
        for entry in module.body.iter() {
            let (name, child_local, is_class) = match entry {
                Entry::Property(prop) => (
                    prop.name.clone(),
                    has_modifier(&prop.modifiers, Modifier::Local),
                    false,
                ),
                Entry::ClassDef(name, modifiers, ..) => (
                    Name::from(name.as_str()),
                    modifiers.contains(&Modifier::Local),
                    true,
                ),
                _ => continue,
            };
            let Some(value) = base.values.get(name.as_ref()) else {
                // The base's own reads still fail on a property it left
                // undefined, rather than finding this module's local.
                if child_local
                    && !is_class
                    && base.late_properties.iter().any(|prop| {
                        prop.name == name && prop.value.is_none() && prop.body.is_none()
                    })
                {
                    undefined.push(name);
                }
                continue;
            };
            let base_member = if is_class {
                base.exported_types.contains(name.as_ref())
            } else {
                base.late_properties.iter().any(|prop| prop.name == name)
            };
            if base_member && !child_local {
                continue;
            }
            shadowed.push((name, value.clone()));
        }
        // The base's own `local` members are out of this module's scope, so
        // only these bindings reach them. Dynamic locals (which read
        // overridable module members) are evaluated late via `Expr::LateLocals`
        // rather than frozen to their pre-amendment values.
        for name in &base.local_names {
            if base.dynamic_local_names.contains(name)
                || shadowed.iter().any(|(bound, _)| **bound == **name)
            {
                continue;
            }
            if let Some(value) = base.values.get(&**name) {
                shadowed.push((name_of(name), value.clone()));
            }
        }
        for name in undefined {
            if self.inherited_property_is_undefined(path, &name, late_inherited) {
                let message = undefined_property_message(&name);
                shadowed.push((name, Value::Failed(message.into())));
            }
        }
        if shadowed.is_empty() {
            return;
        }
        for prop in late_inherited.iter_mut() {
            if let Entry::Property(wrapped) =
                shadow_local_reads(&Entry::Property(prop.clone()), &shadowed)
            {
                *prop = wrapped;
            }
        }
    }

    /// `module` with each property that amends an inherited explicit `null`
    /// made to amend that `null`, or `None` when it has none. Amending `null`
    /// gives a `Dynamic`, whatever the declared type, which that type then
    /// judges. A property of a nullable type that no module gave a value is
    /// not such a `null`: it amends the type's own default.
    #[inline(never)]
    fn amend_explicit_nulls(
        &mut self,
        module: &Module,
        path: &Path,
        inherited: &[Arc<Property>],
        base_members: &ObjectMap,
    ) -> Option<Module> {
        let mut amended = Vec::new();
        for (index, entry) in module.body.iter().enumerate() {
            let Entry::Property(prop) = entry else {
                continue;
            };
            if prop.is_method
                || prop.type_ann.is_some()
                || has_modifier(&prop.modifiers, Modifier::Local)
                || !inherited
                    .iter()
                    .rfind(|base| base.name == prop.name)
                    .is_some_and(|base| base.value.is_some())
                || !matches!(base_members.get(&*prop.name), Some(Value::Null))
                || reads_overridden_member(&prop.name, inherited, &module.body)
            {
                continue;
            }
            let ty = inherited
                .iter()
                .rev()
                .filter(|base| base.name == prop.name)
                .find_map(|base| base.type_ann.as_ref());
            let mut prop = (**prop).clone();
            match (&mut prop.value, &prop.body, ty) {
                // An extending module's `new` is of the declared type.
                (Some(value), _, _)
                    if module.amends.is_some() && parser::has_untyped_result_new(value) =>
                {
                    parser::rewrite_untyped_result_new(value, &mut |entries| {
                        Expr::New(Some("Dynamic".into()), entries, Vec::new())
                    });
                }
                (None, Some(body), Some(ty)) => {
                    let key = self.parent_module_key(module, path)?;
                    let mut declaring = self.layered_module_scope(&key);
                    if let Some(locals) = self.inherited_type_scope(path, &declaring) {
                        declaring = locals;
                    }
                    self.parent_null_scopes
                        .insert(union_body_identity(body), (Arc::clone(body), declaring));
                    prop.type_ann = Some(ty.clone());
                }
                _ => continue,
            }
            amended.push((index, prop));
        }
        if amended.is_empty() {
            return None;
        }
        let mut body = (*module.body).clone();
        for (index, prop) in amended {
            body[index] = Entry::Property(Arc::new(prop));
        }
        Some(Module {
            body: Arc::new(body),
            ..module.clone()
        })
    }

    /// Whether the modules `path` amends or extends declare the property
    /// `name`, one of `late_inherited`, with a type that has no default and
    /// never give it a value.
    fn inherited_property_is_undefined(
        &mut self,
        path: &Path,
        name: &str,
        late_inherited: &[Arc<Property>],
    ) -> bool {
        let declared = || late_inherited.iter().filter(|prop| &*prop.name == name);
        if declared().any(|prop| prop.value.is_some() || prop.body.is_some()) {
            return false;
        }
        let Some(ty) = declared().rev().find_map(|prop| prop.type_ann.as_ref()) else {
            return false;
        };
        // The type names what the module declaring it has under that name.
        let mut seen: Vec<PathBuf> = Vec::new();
        let mut current = self.inherited_bases.get(path).cloned();
        while let Some(base) = current.filter(|base| !seen.contains(base)) {
            let declares = self
                .module_scopes
                .get(&base)
                .is_some_and(|saved| saved.late_properties.iter().any(|prop| &*prop.name == name));
            if declares && type_lacks_default(ty, &self.layered_module_scope(&base)) {
                return true;
            }
            current = self.inherited_bases.get(&base).cloned();
            seen.push(base);
        }
        false
    }

    /// The member view a derived module exposes through `super`.
    ///
    /// A module's rendered value omits hidden properties and methods, but Pkl
    /// makes hidden properties available through `super`. Use the completed
    /// module scope and its declared properties instead of its rendered object
    /// so classes, locals, and output declarations remain absent. A module
    /// being amended cannot invoke base supermethods, unlike one extending it.
    pub(super) fn module_super_members(
        &self,
        path: &Path,
        fallback: &ObjectMap,
        include_methods: bool,
    ) -> ObjectMap {
        let Some(snapshot) = self.module_scopes.get(path) else {
            return fallback.clone();
        };

        let mut members = ObjectMap::default();
        for prop in &snapshot.late_properties {
            if prop.is_method && !include_methods {
                continue;
            }
            if let Some(value) = snapshot.values.get(prop.name.as_ref()) {
                members.insert(prop.name.clone(), value.clone());
            }
        }
        members
    }

    pub(super) fn eval_module_with_scope(
        &mut self,
        module: &Module,
        path: &Path,
        depth: usize,
        inherited_scope: Option<Scope>,
        requested_fields: Option<HashSet<Name>>,
    ) -> Result<Value> {
        if depth > self.max_depth || crate::stack::exhausted() {
            crate::stack::limit_hit();
            return Err(Error::eval(format!(
                "max import depth {} exceeded",
                self.max_depth
            )));
        }
        let requested_fields = requested_fields.map(|mut fields| {
            // A request for `name` includes the method `name`, which is stored
            // under its own name.
            // An override of a base's method is only moved under its key once
            // the base has been evaluated, so ask for both of its names.
            for entry in module.body.iter() {
                if let Entry::Property(prop) = entry
                    && prop.is_method
                {
                    let name = crate::parser::method_name(&prop.name);
                    if fields.contains(name) {
                        fields.insert(crate::parser::method_key(name).into());
                        fields.insert(prop.name.clone());
                    }
                }
            }
            fields
        });
        self.open_bodies.push(Arc::clone(&module.body));
        // A module evaluated while another is being reflected reflects itself
        // on its own: its members appear one by one, so a default that failed
        // for want of one must not be kept for a later reflection.
        let reflection = std::mem::take(&mut self.reflection);
        let result = self.eval_open_module(module, path, depth, inherited_scope, requested_fields);
        self.reflection = reflection;
        self.open_bodies.pop();
        result
    }

    fn eval_open_module(
        &mut self,
        module: &Module,
        path: &Path,
        depth: usize,
        inherited_scope: Option<Scope>,
        requested_fields: Option<HashSet<Name>>,
    ) -> Result<Value> {
        self.check_cancelled()?;
        let wants_output = self.take_wants_output();
        self.check_module_path_allowed(path)?;
        self.prefetch_remote_imports(module, path);
        if let Some(name) = &module.name {
            let identity = self.module_type_namespace(path);
            self.module_names.insert(identity, name.clone());
        }
        if module
            .body
            .iter()
            .any(|entry| matches!(entry, Entry::Elem(_)))
        {
            return Err(Error::Eval("Invalid property definition".into()));
        }
        let type_namespace = self.module_type_namespace(path);
        let key = Arc::as_ptr(&module.body) as usize;
        if let Some((body, declarations)) = self.parsed_declarations.get(&key)
            && body
                .upgrade()
                .is_some_and(|b| Arc::ptr_eq(&b, &module.body))
        {
            self.module_declarations
                .insert(type_namespace.clone(), Arc::clone(declarations));
        }
        let mut scope = Scope {
            type_namespace: Some(type_namespace),
            ..Scope::default()
        };
        seed_builtins(&mut scope);
        // Evaluated as the base of an amending or extending module, whose
        // reads of this module's bindings are not analyzed here.
        let evaluated_as_base = inherited_scope.is_some();
        if let Some(inherited_scope) = inherited_scope {
            for (key, value) in inherited_scope.flatten() {
                scope.set_name(key, value);
            }
            for (key, ty) in inherited_scope.flatten_type_aliases() {
                scope.set_type_alias(key, ty);
            }
            for (key, identity) in inherited_scope.flatten_module_identities() {
                scope.set_module_identity(key, identity);
            }
        }
        self.bind_surroundings(path, &mut scope);
        let mut inherited_type_names = HashSet::default();
        let inherited_references =
            self.inherited_reference_roots(module, path, depth + 1, &mut inherited_type_names)?;
        // Checks here also resolve the type aliases of the modules this one
        // amends or extends, which may redefine a built-in.
        let inherited_builtins: Vec<&str> = BINDING_BUILTIN_TYPES
            .iter()
            .copied()
            .filter(|name| inherited_type_names.contains(*name))
            .collect();
        let requested_output_fields = requested_fields
            .as_ref()
            .map(|fields| expand_requested_fields(&module.body, fields, &inherited_builtins));
        let mut analysis_entries =
            analysis_entries_for_requested_fields(&module.body, requested_output_fields.as_ref());
        // What the annotations of a class or type alias read counts as used.
        analysis_entries.extend(self.declaration_annotation_entries(module));
        // A renderer applies the annotations of the module's own properties,
        // whether or not the requested fields reach those properties, so
        // what they name and read counts as used.
        for entry in module.body.iter() {
            if let Entry::Property(prop) = entry {
                for annotation in &prop.annotations {
                    analysis_entries.push(Entry::Elem(annotation_instance(annotation)));
                }
            }
        }
        let mut referenced_imports = referenced_roots(&analysis_entries);
        referenced_imports.extend(inherited_references);
        let import_field_uses = import_field_uses(&analysis_entries);

        let mut inherited_local_paths: Vec<PathBuf> = Vec::new();
        for uri in module.amends.iter().chain(module.extends.iter()) {
            // A relative reference from a module path module is a `modulepath:`
            // URI, which names nothing when no module path directory has it.
            let resolved = self.resolve_relative(path, uri);
            if let Some(uri) = resolved.as_deref().filter(|u| self.is_path_scheme(u)) {
                match self.local_file_path(path, uri) {
                    Ok(found) => inherited_local_paths.push(found),
                    Err(Error::ImportNotFound(_)) => {}
                    Err(error) => return Err(error),
                }
            } else if local_module_path(path, uri).is_some() {
                inherited_local_paths.push(self.local_file_path(path, uri)?);
            }
        }
        let deferred_inherited_imports = self.bind_imports(
            module,
            path,
            depth,
            evaluated_as_base,
            &mut scope,
            &referenced_imports,
            &import_field_uses,
            &inherited_local_paths,
        )?;

        let mut base = ModuleBase::default();
        self.amend_base_module(
            module,
            path,
            depth,
            &mut scope,
            &deferred_inherited_imports,
            &mut base,
        )
        .located(module.amends.as_ref().and_then(SourceStr::location))?;

        self.bind_amended_base_classes(module, path, depth, &mut scope, &mut base)?;

        self.extend_base_module(
            module,
            path,
            depth,
            &mut scope,
            &deferred_inherited_imports,
            &mut base,
        )
        .located(module.extends.as_ref().and_then(SourceStr::location))?;
        let ModuleBase {
            members: base_obj,
            late_properties: mut late_inherited_properties,
            mut super_members,
            super_name,
        } = base;
        self.shadow_inherited_locals(module, path, &mut late_inherited_properties);
        let resolved = (module.amends.is_some() || module.extends.is_some())
            .then(|| super::lexical::resolve_inherited_names(module, &late_inherited_properties))
            .flatten();
        let module = resolved.as_ref().unwrap_or(module);
        let from_super = amend_super_nulls(
            module,
            &late_inherited_properties,
            super_members.as_ref().unwrap_or(&base_obj),
        );
        let module = from_super.as_ref().unwrap_or(module);
        let from_nulls = self.amend_explicit_nulls(
            module,
            path,
            &late_inherited_properties,
            super_members.as_ref().unwrap_or(&base_obj),
        );
        let written_body = &module.body;
        let module = from_nulls.as_ref().unwrap_or(module);

        if (module.amends.is_some() || module.extends.is_some()) && super_members.is_none() {
            super_members = Some(base_obj.clone());
        }
        let super_bound = super_members.is_some();
        if let Some(members) = super_members {
            scope.set("super", Value::Object(Arc::new(members), None));
            if let Some(name) = super_name {
                scope.set(SUPER_MODULE_NAME, Value::String(name.into()));
            }
        }
        // Properties of an amending module are object members. Their modifier
        // applicability is a declaration error, so it must not depend on
        // whether a narrowed import evaluates that property successfully.
        if module.amends.is_some() {
            for entry in module.body.iter() {
                let Entry::Property(prop) = entry else {
                    continue;
                };
                if has_modifier(&prop.modifiers, Modifier::Local) {
                    continue;
                }
                // The amended module is a class: its properties are the only
                // ones an amending module can assign.
                self.check_declared_in_base(
                    module,
                    path,
                    prop,
                    &late_inherited_properties,
                    &base_obj,
                )?;
                if has_modifier(&prop.modifiers, Modifier::Fixed) {
                    return Err(Error::Eval(
                        "Modifier `fixed` is not applicable to object members.".into(),
                    ));
                }
                if has_modifier(&prop.modifiers, Modifier::Const) {
                    return Err(Error::Eval(
                        "Modifier `const` can only be applied to object members that are also `local`."
                            .into(),
                    ));
                }
            }
        }
        // An amending module cannot repeat a non-local property's type
        // annotation. Keep the inherited declaration on its replacement so
        // an untyped `new` continues to amend the base property's default
        // rather than constructing a Dynamic object. This is the module
        // counterpart of `inherit_property_types` for classes.
        let typed_body = module.amends.as_ref().and_then(|_| {
            self.inherit_module_property_types(&module.body, &late_inherited_properties, &mut scope)
        });
        let body = typed_body.as_ref().unwrap_or(&module.body);
        // These annotations were reconstructed from the amended module, not
        // written in this body. They guide `new` and body evaluation above.
        // A failed check remains attached to its member rather than eagerly
        // rejecting an import that reads a different property, matching Pkl's
        // lazy evaluation of inherited property values. A constraint that
        // cannot yet be evaluated stays lazy too.
        let synthesized_inherited_types: HashSet<&str> = typed_body
            .as_ref()
            .or(from_nulls.as_ref().map(|module| &module.body))
            .map(|typed| {
                written_body
                    .iter()
                    .zip(typed.iter())
                    .filter_map(|(original, typed)| match (original, typed) {
                        (Entry::Property(original), Entry::Property(typed))
                            if original.type_ann.is_none() && typed.type_ann.is_some() =>
                        {
                            Some(typed.name.as_ref())
                        }
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();

        let requested_eval_fields = requested_output_fields.as_ref().map(|fields| {
            let mut dependency_entries = late_inherited_properties
                .iter()
                .cloned()
                .map(Entry::Property)
                .collect::<Vec<_>>();
            dependency_entries.extend(body.iter().cloned());
            expand_requested_fields(&dependency_entries, fields, &inherited_builtins)
        });

        // Inherited members are visible by name and through `this`/`module`
        // from the start; this module's members join them as they evaluate.
        let mut all_props = Arc::new(base_obj.clone());
        for (k, v) in &base_obj {
            scope.set(k, v.clone());
        }
        let hidden_members = hidden_member_names(body, &late_inherited_properties);
        let snapshot = Value::Object(
            Arc::clone(&all_props),
            module_binding_hiding(&hidden_members),
        );
        scope.set("this", snapshot.clone());
        scope.set("module", snapshot);
        self.keep_module_copy(depth, &all_props);
        if depth == 0 {
            self.output_namespace = scope.type_namespace.clone();
            scope.track_inner_bindings();
        }

        let ModuleMembers {
            class_names,
            mut evaluated,
            failed,
        } = self.eval_module_members(
            module,
            path,
            body,
            depth,
            &mut scope,
            &mut all_props,
            &base_obj,
            &late_inherited_properties,
            &requested_eval_fields,
            &synthesized_inherited_types,
        )?;

        // The planner may evaluate an annotation class or alias after the
        // annotated property. Validate once the final module scope is ready.
        check_module_annotations(module, &scope)?;

        // Assemble the module object in declaration order: inherited members,
        // then classes (exported so they're accessible via dotted paths, e.g.
        // `import "helpers.pkl"` → `helpers.ClassName`), then properties. A
        // failed property that would be rendered fails the module.
        let mut out = base_obj;
        let mut poisoned_members = IndexMap::new();
        let mut late_failures: IndexMap<Name, PoisonedMember> = IndexMap::new();
        // The failed members that the output reads for certain, and those that
        // `out` would hold, each with its position there.
        let mut read_failures: Vec<(Name, EvalError)> = Vec::new();
        let mut missing: Vec<(Name, usize)> = Vec::new();
        for entry in body.iter() {
            // A typealias to a class is a module member too, so an importer
            // can write `new Alias.Name {}`.
            let exported = match entry {
                // A `local` class is no member of the module.
                Entry::ClassDef(name, modifiers, ..) if !modifiers.contains(&Modifier::Local) => {
                    Some(name)
                }
                Entry::TypeAlias(name, ..) if class_names.contains(name.as_str()) => Some(name),
                _ => None,
            };
            // A type alias named like an inherited property replaces that
            // member, so rendering the module renders the alias, which Pkl
            // rejects. A `local` alias replaces no member, and an inherited
            // class or alias is not rendered.
            if let Entry::TypeAlias(name, ..) = entry
                && !module.local_type_aliases.contains(name.as_str())
                && let Some(replaced) = out.get(name.as_str())
            {
                let is_class = |value: &Value| {
                    matches!(
                        value,
                        Value::Object(_, Some(source)) if source.kind == ObjectKind::Class
                    )
                };
                if is_class(replaced) {
                    match scope.get(name).filter(|value| is_class(value)) {
                        Some(value) => {
                            let value = value.clone().declared_as_member(name);
                            out.insert(name.as_str().into(), value);
                        }
                        None => {
                            out.shift_remove(name.as_str());
                        }
                    }
                    continue;
                }
                let module_name = path.file_stem().and_then(|stem| stem.to_str());
                let message = format!(
                    "Cannot render value of type `TypeAlias` as JSON.\nValue: {}#{name}",
                    module_name.unwrap_or_default()
                );
                self.rendered_member_failed = true;
                poisoned_members.insert(
                    nm(name),
                    PoisonedMember {
                        message: message.into(),
                        rendered: true,
                    },
                );
            }
            if let Some(name) = exported {
                if let Some(value) = scope.get(name) {
                    out.insert(name.as_str().into(), value.clone().declared_as_member(name));
                } else if let Some(message) = failed.get(name.as_str()) {
                    poisoned_members.insert(
                        nm(name),
                        PoisonedMember {
                            message: message.clone(),
                            rendered: false,
                        },
                    );
                }
            }
        }
        for entry in body.iter() {
            let Entry::Property(prop) = entry else {
                continue;
            };
            // Locals participate in failure convergence but are never module
            // members or rendered output.
            if has_modifier(&prop.modifiers, Modifier::Local) {
                continue;
            }
            let rendered = !hidden_members.contains(&prop.name)
                && requested_output_fields
                    .as_ref()
                    .is_none_or(|fields| fields.contains(&prop.name));
            if let Some(message) = failed.get(prop.name.as_ref()) {
                if rendered
                    && depth == 0
                    && matches!(
                        self.output_use(module, path)?,
                        OutputUse::RendersModule | OutputUse::HoldsModule
                    )
                {
                    read_failures.push((prop.name.clone(), message.clone()));
                }
                if rendered && !out.contains_key(prop.name.as_ref()) {
                    missing.push((prop.name.clone(), out.len() + missing.len()));
                }
                self.rendered_member_failed |= rendered;
                // `module` can still hold the value this one replaced.
                scope.set_member_poison(&prop.name, Some(message.clone()));
                let member = PoisonedMember {
                    message: message.clone(),
                    rendered,
                };
                late_failures.insert(prop.name.clone(), member.clone());
                poisoned_members.insert(prop.name.clone(), member);
                continue;
            }
            if let Some(value) = evaluated.remove(prop.name.as_ref())
                && (rendered || (depth > 0 && hidden_members.contains(&prop.name)))
                && (depth > 0 || should_render_property_value(prop, &value))
            {
                out.insert(prop.name.as_ref().into(), value);
            } else if rendered
                && prop.value.is_none()
                && prop.body.is_none()
                && !has_modifier(&prop.modifiers, Modifier::Abstract)
                && !out.contains_key(prop.name.as_ref())
                && scope.get(&prop.name).is_none()
                && prop
                    .type_ann
                    .as_ref()
                    .is_some_and(|ty| type_lacks_default(ty, &scope))
            {
                let message = undefined_property(prop);
                self.rendered_member_failed = true;
                self.failed_seen = true;
                poisoned_members.insert(
                    prop.name.clone(),
                    PoisonedMember {
                        message,
                        rendered: true,
                    },
                );
            }
        }

        // Pkl properties are late-bound. Re-evaluate inherited expressions after
        // child overrides have populated the scope (for example `uses` derived
        // from an action module's overridden `action` and `version`).
        let child_property_names: HashSet<&str> = body
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(prop) => Some(prop.name.as_ref()),
                _ => None,
            })
            .collect();
        if depth == 0
            && !module_is_abstract(module)
            && let Some(prop) = late_inherited_properties.iter().find(|prop| {
                has_modifier(&prop.modifiers, Modifier::Abstract)
                    && prop.value.is_none()
                    && prop.body.is_none()
                    && !child_property_names.contains(prop.name.as_ref())
            })
        {
            return Err(Error::eval(format!(
                "abstract property '{}' must be assigned a value in {}",
                prop.name,
                path.display()
            )))
            .located(prop.at.location());
        }
        let child_candidates = body
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(prop)
                    if &*prop.name != "output" && (prop.value.is_some() || prop.body.is_some()) =>
                {
                    Some(prop)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut late_bound_names = late_inherited_properties
            .iter()
            .map(|prop| prop.name.clone())
            .collect::<HashSet<_>>();
        let partial_bodies =
            self.partial_inherited_bodies(module, path, &late_inherited_properties, &scope)?;
        let shadowed_classes = self.shadowed_base_classes(module, path);
        if !shadowed_classes.is_empty() {
            for prop in &mut late_inherited_properties {
                let whole = !partial_bodies.contains_key(&prop.name) && !reads_itself(prop);
                bind_base_classes(prop, &shadowed_classes, whole);
            }
        }
        let super_values = match scope.get("super") {
            Some(Value::Object(members, _)) => Some(Arc::clone(members)),
            _ => None,
        };
        // What a body amends, when that is an object the inherited expression
        // still makes here. One that reads its own module's `super` does not.
        let foreign_types =
            self.foreign_typed_members(module, path, &late_inherited_properties, &scope)?;
        let amended_base = |inherited: &Property| {
            let value = super_values
                .as_ref()?
                .get(inherited.name.as_ref())
                .filter(|value| is_amendable(value))?;
            let foreign = foreign_types.contains(&inherited.name);
            (!property_reads_module_super(inherited) || binds_own_super(inherited))
                .then_some(AmendedBase { value, foreign })
        };
        // A body amending an inherited object is late-bound like the inherited
        // expression it amends: the object is rebuilt once overrides settle.
        let composed_amendments: Vec<Arc<Property>> = child_candidates
            .iter()
            .filter_map(|prop| match super_amendment(prop) {
                Some(amendment) => super_values
                    .as_ref()
                    .and_then(|members| members.get(prop.name.as_ref()))
                    .is_some_and(is_amendable)
                    .then(|| Arc::new(amendment)),
                None => (prop.body.is_some() && prop.value.is_none()).then(|| Arc::clone(prop)),
            })
            .filter_map(|prop| {
                let inherited = late_inherited_properties.iter().rfind(|inherited| {
                    inherited.name == prop.name
                        && match partial_bodies.get(&inherited.name) {
                            // A value amends nothing made further up, or the
                            // member is more than what it makes.
                            Some(amends_a_value) => inherited.value.is_some() && !amends_a_value,
                            None => {
                                inherited.value.is_some()
                                    || inherited.body.is_some() && !reads_itself(inherited)
                            }
                        }
                })?;
                let composed = compose_amended_object(
                    inherited,
                    &prop,
                    None,
                    &[],
                    amended_base(inherited),
                    &scope,
                );
                composed.value.is_some().then_some(composed)
            })
            .collect();
        let mut late_child_properties: Vec<&Property> = Vec::new();
        for composed in &composed_amendments {
            late_bound_names.insert(composed.name.clone());
            late_child_properties.push(composed);
        }
        loop {
            let mut added = false;
            for prop in &child_candidates {
                if late_child_properties
                    .iter()
                    .any(|selected: &&Property| selected.name == prop.name)
                {
                    continue;
                }
                let refs = property_reference_names(prop);
                if refs.iter().any(|name| late_bound_names.contains(name))
                    || (refs.contains(DYNAMIC_SIBLING_REF) && !late_bound_names.is_empty())
                    // A member read through `super` may be late bound too.
                    || (super_bound
                        && !late_bound_names.is_empty()
                        && property_reads_module_super(prop))
                {
                    late_bound_names.insert(prop.name.clone());
                    late_child_properties.push(*prop);
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        // A member that is late bound can still get a value.
        let is_late = |name: &Name| late_child_properties.iter().any(|prop| prop.name == *name);
        if let Some((_, message)) = read_failures.iter().find(|(name, _)| !is_late(name)) {
            return Err(Error::eval(message.clone()));
        }
        // What the amendments that failed amended, before the passes replace it.
        let failed_bases: Vec<(Name, Option<Value>)> = late_failures
            .keys()
            .filter(|name| composed_amendments.iter().any(|prop| prop.name == **name))
            .map(|name| (name.clone(), all_props.get(name.as_ref()).cloned()))
            .collect();
        let passes = self.run_late_binding_passes(
            module,
            path,
            depth,
            evaluated_as_base,
            &mut scope,
            &mut all_props,
            &mut out,
            &late_inherited_properties,
            &late_child_properties,
            &partial_bodies,
            &child_property_names,
            super_bound,
            &requested_eval_fields,
            &requested_output_fields,
            &synthesized_inherited_types,
        );
        // What failed only until the members it reads were bound has a value.
        // An amendment made anew from all the bodies of the member was not
        // checked as the one written here is, which must not fail either.
        let mut amendment_failures: Vec<Name> = Vec::new();
        for (name, base) in failed_bases {
            let Some(prop) = child_candidates.iter().find(|prop| prop.name == name) else {
                continue;
            };
            // A type that means something else here would not check the value
            // as the module declaring it does.
            let mut rebuilt = !partial_bodies.contains_key(&name);
            if rebuilt
                && let Some((declared, ty)) = late_inherited_properties
                    .iter()
                    .rfind(|base| base.name == name)
                    .and_then(|base| Some((base, base.type_ann.as_ref()?)))
            {
                let bases = self.base_modules(module, path)?;
                rebuilt = !self.is_foreign_type(declared, ty, module, &bases, &scope);
            }
            let Some(error) = self.amendment_failure(
                prop,
                base,
                rebuilt,
                &late_inherited_properties,
                &scope,
                depth,
            )?
            else {
                continue;
            };
            for members in [&mut late_failures, &mut poisoned_members] {
                if let Some(member) = members.get_mut(&name)
                    // The first error names the types as their module does.
                    && !member.message.starts_with("Expected value of type")
                {
                    member.message = error.clone();
                }
            }
            let error = late_failures
                .get(&name)
                .map_or(error, |member| member.message.clone());
            if matches!(passes, Err(Error::Eval(_))) {
                return Err(Error::Eval(error));
            }
            for (_, message) in read_failures.iter_mut().filter(|(read, _)| *read == name) {
                *message = error.clone();
            }
            amendment_failures.push(name);
        }
        let deferred_failures = passes?;
        let is_bound = |name: &Name, scope: &Scope| {
            is_late(name) && scope.poison_of(name).is_none() && !amendment_failures.contains(name)
        };
        if let Some((_, message)) = read_failures
            .iter()
            .find(|(name, _)| !is_bound(name, &scope))
        {
            return Err(Error::eval(message.clone()));
        }
        late_failures.retain(|name, _| {
            let failed = !is_bound(name, &scope);
            if !failed {
                scope.set_member_poison(name, None);
                poisoned_members.shift_remove(name);
            }
            failed
        });
        let mut absent = 0;
        for (name, position) in missing {
            // It was added last, not where the module declares it.
            match out.get_index_of(name.as_ref()) {
                Some(index) => out.move_index(index, position - absent),
                None => absent += 1,
            }
        }

        if depth == 0 {
            for prop in &late_inherited_properties {
                if let Some(value) = all_props.get(prop.name.as_ref())
                    && !should_render_property_value(prop, value)
                    && !child_property_names.contains(prop.name.as_ref())
                {
                    out.shift_remove(prop.name.as_ref());
                }
            }
        }

        // A declared type names a type, which a glob import's alias or a plain
        // property is not, even when the property has no value. A module that
        // is only amended is checked here too, in the scope it declared the
        // type in.
        for entry in body.iter() {
            if let Entry::Property(prop) = entry
                && !prop.is_method
                // An annotation copied from the parent names what the parent
                // declared, not what this module's scope has under that name.
                && !synthesized_inherited_types.contains(prop.name.as_ref())
                && let Some(ty) = &prop.type_ann
                && let Some(message) = self.unresolved_type(ty, &scope)
                && (message.ends_with("to be a type, but it is not.")
                    // Only a prefix that resolves to a value that is no module: an
                    // import still being loaded (a cycle) is not bound yet.
                    || message
                        .strip_prefix("Cannot find module import `")
                        .and_then(|rest| rest.strip_suffix("`."))
                        .is_some_and(|prefix| {
                            resolve_dotted(&scope, prefix).is_some()
                                // A property declared without a value names no import.
                                || body.iter().any(|e| {
                                    matches!(e, Entry::Property(p) if !p.is_method && &*p.name == prefix)
                                })
                        }))
            {
                return Err(Error::eval(message)).located(prop.at.location());
            }
        }

        // Check declarations only after this module's final scope is complete:
        // constraints and aliases may refer to members declared later.
        if !evaluated_as_base {
            // These are the effective non-local properties after an amendment:
            // an override in this body replaces its inherited declaration.
            // Dependents may themselves be inherited, so error propagation must
            // consider both sets rather than only the child body below.
            let effective_properties = late_inherited_properties
                .iter()
                .map(|prop| prop.as_ref())
                .filter(|prop| !child_property_names.contains(prop.name.as_ref()))
                .chain(body.iter().filter_map(|entry| match entry {
                    Entry::Property(prop) => Some(prop.as_ref()),
                    _ => None,
                }))
                .collect::<Vec<_>>();
            // A declared type names a type, which a glob import's alias or a
            // plain property is not, even when the property has no value.
            // An inherited type may name a base's `local` alias or read one
            // of its `local` members.
            let inherited_type_scope = self.inherited_type_scope(path, &scope);
            let type_scope = inherited_type_scope.as_ref().unwrap_or(&scope);
            let mut inherited_type_failures = self.inherited_type_failures(
                body,
                &scope,
                type_scope,
                &synthesized_inherited_types,
                depth,
            )?;
            for (name, message) in deferred_failures {
                inherited_type_failures.entry(name).or_insert(message);
            }
            if !late_inherited_properties.is_empty() {
                self.plain_override_type_failures(
                    body,
                    &late_inherited_properties,
                    &scope,
                    type_scope,
                    depth,
                    &mut inherited_type_failures,
                );
                self.inherited_value_type_failures(
                    module,
                    &late_inherited_properties,
                    path,
                    &all_props,
                    type_scope,
                    depth,
                    &mut inherited_type_failures,
                )?;
            }

            // Values are evaluated before these late inherited checks. Carry a
            // constrained member's failure through direct and transitive reads
            // so a dependent output cannot retain a stale value. Probe the
            // expression with failed members hidden rather than relying on a
            // syntactic reference list: an unselected `if` branch, or a
            // caught failed read, must remain usable.
            if !inherited_type_failures.is_empty() {
                self.propagate_inherited_type_failures(
                    &mut inherited_type_failures,
                    body,
                    &scope,
                    &all_props,
                    &late_inherited_properties,
                    &effective_properties,
                    &requested_eval_fields,
                    depth,
                )?;
            }
            for prop in effective_properties {
                if let Some(message) = inherited_type_failures.get(prop.name.as_ref()) {
                    let rendered = !hidden_members.contains(&prop.name)
                        && requested_output_fields
                            .as_ref()
                            .is_none_or(|fields| fields.contains(&prop.name));
                    // Only rendering the module reads the member: an `output`
                    // that renders something else does not fail with it.
                    out.shift_remove(prop.name.as_ref());
                    scope.set_member_poison(&prop.name, Some(message.clone()));
                    if rendered
                        && depth == 0
                        && self.output_use(module, path)? == OutputUse::HoldsModule
                    {
                        return Err(Error::eval(message.clone()));
                    }
                    self.rendered_member_failed |= rendered;
                    let member = PoisonedMember {
                        message: message.clone(),
                        rendered,
                    };
                    late_failures.insert(prop.name.clone(), member.clone());
                    poisoned_members.insert(prop.name.clone(), member);
                }
            }

            // A property the base leaves undefined fails this module when it is
            // rendered, unless this module gives it a value. A `local` of the
            // same name does not.
            for prop in &late_inherited_properties {
                if prop.value.is_some()
                    || prop.body.is_some()
                    || has_modifier(&prop.modifiers, Modifier::Hidden)
                    || has_modifier(&prop.modifiers, Modifier::Abstract)
                    || out.contains_key(prop.name.as_ref())
                    || all_props.contains_key(prop.name.as_ref())
                    || poisoned_members.contains_key(&prop.name)
                    || requested_output_fields
                        .as_ref()
                        .is_some_and(|fields| !fields.contains(&prop.name))
                    || body.iter().any(|entry| {
                        matches!(entry, Entry::Property(own) if own.name == prop.name
                            && !has_modifier(&own.modifiers, Modifier::Local))
                    })
                    || !self.inherited_property_is_undefined(
                        path,
                        &prop.name,
                        &late_inherited_properties,
                    )
                {
                    continue;
                }
                self.rendered_member_failed = true;
                self.failed_seen = true;
                poisoned_members.insert(
                    prop.name.clone(),
                    PoisonedMember {
                        message: undefined_property(prop),
                        rendered: true,
                    },
                );
            }
        }

        if depth == 0 && !late_failures.is_empty() {
            self.record_late_failures(late_failures, module, &mut scope, &mut all_props)?;
        }

        // A top-level amending or extending module renders data, not the
        // classes it inherited. An imported module keeps those classes so
        // dotted access (for example `child.Person`) remains available, but a
        // property named like an inherited type alias is not a member Pkl
        // renders at any depth.
        // Pkl replaces the property of that name with the alias, and rejects
        // rendering it.
        {
            let own_names: HashSet<&str> = body
                .iter()
                .filter_map(|entry| match entry {
                    Entry::Property(prop) => Some(prop.name.as_ref()),
                    Entry::TypeAlias(name, ..) | Entry::ClassDef(name, ..) => Some(name.as_str()),
                    _ => None,
                })
                .collect();
            let shadowed: Vec<Arc<str>> = out
                .iter()
                .filter(|(name, value)| {
                    inherited_type_names.contains(&***name)
                        && !own_names.contains(&***name)
                        && !value.is_class_member(name, None)
                        && !matches!(value, Value::Lambda(..))
                })
                .map(|(name, _)| Arc::clone(name))
                .collect();
            for name in shadowed {
                let message = format!(
                    "Cannot render value of type `TypeAlias` as JSON.\nValue: {}#{name}",
                    path.file_stem()
                        .and_then(|stem| stem.to_str())
                        .unwrap_or_default()
                );
                self.rendered_member_failed = true;
                poisoned_members.insert(
                    name,
                    PoisonedMember {
                        message: message.into(),
                        rendered: true,
                    },
                );
            }
        }
        out.retain(|name, value| {
            !inherited_type_names.contains(&**name)
                || (depth > 0 && value.is_class_member(name, None))
        });

        // At the top level (depth 0), strip class definitions and lambdas from
        // the serialized output — they're schema/functions, not data.
        // Imported modules (depth > 0) keep them so dotted access works
        // (e.g., `helpers.ClassName`).
        if depth == 0 {
            for name in &class_names {
                out.shift_remove(name.as_ref());
            }
            out.retain(|name, v| !matches!(v, Value::Lambda(..)) && !hidden_members.contains(name));
        }
        if let Some(fields) = &requested_output_fields {
            out.retain(|name, _| fields.contains(crate::parser::method_name(name)));
        }
        // If the module declares any `@Deprecated` properties, attach a
        // minimal ObjectSource carrying just the deprecation map so field
        // access can warn lazily. Modules without @Deprecated keep `None`
        // source to avoid changing amend behavior in the common case.
        // An abstract module also keeps a source, so `new` can reject it.
        let deprecated = collect_deprecated(body);
        let is_abstract = module_is_abstract(module);
        // Properties annotated with a user annotation, which a renderer's
        // `convertPropertyTransformers` may convert.
        let annotated: Vec<(Arc<str>, Vec<crate::parser::Annotation>)> = body
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(prop) if !has_modifier(&prop.modifiers, Modifier::Local) => {
                    let annotations: Vec<_> = prop
                        .annotations
                        .iter()
                        .filter(|annotation| {
                            !is_stdlib_annotation(&annotation.name, scope.get(&annotation.name))
                        })
                        .cloned()
                        .collect();
                    (!annotations.is_empty()).then(|| (prop.name.clone(), annotations))
                }
                _ => None,
            })
            .collect();
        // The annotations of the module this one amends or extends apply
        // first, evaluated in that module's own scope.
        let inherited_annotations = self
            .parent_module_key(module, path)
            .and_then(|parent| self.module_scopes.get(&parent))
            .and_then(|base| base.annotations.clone());
        let module_annotations = if annotated.is_empty() {
            inherited_annotations
        } else {
            // The annotations read these names and nothing else of the
            // module's scope.
            let instances: Vec<Entry> = annotated
                .iter()
                .flat_map(|(_, list)| list)
                .map(|annotation| Entry::Elem(annotation_instance(annotation)))
                .collect();
            let names = referenced_roots(&instances);
            let captured = if names
                .iter()
                .any(|name| matches!(&**name, "this" | "module" | "super" | "outer"))
            {
                super::scope::capture_scope(&scope)
            } else {
                super::scope::capture_scope_names(&scope, names.iter().map(|n| &**n))
            };
            Some(Arc::new(crate::value::ModuleAnnotations {
                properties: annotated,
                scope: captured,
                parent: inherited_annotations,
            }))
        };
        let hides_member = depth > 0 && hidden_members.iter().any(|name| out.contains_key(name));
        let source = if deprecated.is_empty()
            && poisoned_members.is_empty()
            && !is_abstract
            && module_annotations.is_none()
            && !hides_member
        {
            None
        } else {
            Some(Arc::new(ObjectSource {
                entries: Vec::new().into(),
                captured: SourceScope::default(),
                body_members: HashSet::default(),
                is_open: true,
                is_abstract,
                type_name: None,
                // An abstract module records its name for the `new` error.
                type_identity: is_abstract.then(|| module_display_name(module, path)),
                parent_type_names: Vec::new(),
                parent_type_identities: Vec::new(),
                entry_scopes: Vec::new(),
                evaluated_properties: Vec::new(),
                entry_names: None,
                elements: Vec::new(),
                mapping_value_types: Vec::new(),
                deprecated,
                declared_as: None,
                poisoned_members: (!poisoned_members.is_empty())
                    .then(|| Arc::new(poisoned_members)),
                module_annotations: module_annotations.clone(),
                kind: ObjectKind::Object,
                is_parsed_json: false,
                is_module: true,
                hidden_members: hides_member.then(|| {
                    Arc::new(HiddenMembers {
                        names: hidden_members,
                        is_binding: false,
                    })
                }),
                prototype: None,
            }))
        };
        let mut effective_late_properties: IndexMap<Name, Arc<Property>> = IndexMap::new();
        let (template_locals, late_locals, dynamic_local_names) =
            partition_module_locals(body, &late_inherited_properties, &scope, super_bound);
        for (prop, inherited) in late_inherited_properties
            .iter()
            .map(|prop| (prop, true))
            .chain(body.iter().filter_map(|entry| match entry {
                Entry::Property(prop)
                    if !has_modifier(&prop.modifiers, Modifier::Local)
                        && &*prop.name != "output" =>
                {
                    Some((prop, false))
                }
                _ => None,
            }))
        {
            let locals = (!inherited).then_some(template_locals.as_ref()).flatten();
            let dynamic: &[Arc<Property>] = if inherited { &[] } else { &late_locals };
            let amendment = super_amendment(prop)
                .filter(|_| {
                    !inherited
                        && effective_late_properties.contains_key(&prop.name)
                        && super_values
                            .as_ref()
                            .and_then(|members| members.get(prop.name.as_ref()))
                            .is_some_and(is_amendable)
                })
                .map(Arc::new);
            let prop = amendment.as_ref().unwrap_or(prop);
            let prop = match effective_late_properties.get(&prop.name) {
                // The base's body can't be made again here, so the member is
                // left as it was made in place. One whose elements would be
                // lost is composed all the same.
                Some(base)
                    if !inherited
                        && (partial_bodies.contains_key(&prop.name) || reads_itself(base))
                        && base.value.is_none()
                        && prop.value.is_none()
                        && ![&base.body, &prop.body]
                            .into_iter()
                            .flatten()
                            .any(|body| entries_add_elements(body)) =>
                {
                    let refs = property_reference_names(prop);
                    match &prop.body {
                        // It still reads the `local`s that a module further
                        // down can change.
                        Some(body) if dynamic.iter().any(|local| refs.contains(&local.name)) => {
                            Arc::new(Property {
                                value: Some(with_template_locals(
                                    locals,
                                    dynamic,
                                    prop,
                                    Expr::ObjectBody(body.clone()),
                                )),
                                body: None,
                                ..(**prop).clone()
                            })
                        }
                        _ => prop.clone(),
                    }
                }
                Some(base) => {
                    compose_amended_object(base, prop, locals, dynamic, amended_base(base), &scope)
                }
                None => match (&prop.value, &prop.body) {
                    (Some(value), _) if locals.is_some() || !dynamic.is_empty() => {
                        Arc::new(Property {
                            value: Some(with_template_locals(locals, dynamic, prop, value.clone())),
                            ..(**prop).clone()
                        })
                    }
                    (None, Some(prop_body)) if !dynamic.is_empty() => {
                        let refs = property_reference_names(prop);
                        if dynamic.iter().any(|l| refs.contains(&l.name)) {
                            match &prop.type_ann {
                                None => Arc::new(Property {
                                    value: Some(with_template_locals(
                                        locals,
                                        dynamic,
                                        prop,
                                        Expr::New(None, prop_body.clone(), Vec::new()),
                                    )),
                                    body: None,
                                    ..(**prop).clone()
                                }),
                                Some(ty)
                                    if super::types::inferred_new_type(ty, &scope, 0).is_ok() =>
                                {
                                    Arc::new(Property {
                                        value: Some(with_template_locals(
                                            locals,
                                            dynamic,
                                            prop,
                                            Expr::InferredNew(ty.clone(), prop_body.clone()),
                                        )),
                                        body: None,
                                        ..(**prop).clone()
                                    })
                                }
                                Some(_) => Arc::new(Property {
                                    value: Some(with_template_locals(
                                        locals,
                                        dynamic,
                                        prop,
                                        Expr::ObjectBody(prop_body.clone()),
                                    )),
                                    body: None,
                                    ..(**prop).clone()
                                }),
                            }
                        } else {
                            prop.clone()
                        }
                    }
                    _ => prop.clone(),
                },
            };
            let prop = match (&prop.type_ann, !inherited && !dynamic.is_empty()) {
                (Some(ty), true) => match wrap_type_late_locals(ty, locals, dynamic) {
                    Some(wrapped_ty) => Arc::new(Property {
                        type_ann: Some(wrapped_ty),
                        ..(*prop).clone()
                    }),
                    None => prop,
                },
                _ => prop,
            };
            // `super` in this module's own member is its base, whichever
            // module re-evaluates the member later.
            let prop = match (&prop.value, scope.get("super")) {
                (Some(value), Some(base))
                    if !inherited
                        && super_bound
                        && matches!(base, Value::Object(..))
                        && !effective_late_properties.contains_key(&prop.name)
                        && property_reads_module_super(&prop) =>
                {
                    let bindings = LocalBindings(Arc::new(vec![(nm("super"), base.clone())]));
                    Arc::new(Property {
                        value: Some(Expr::TemplateLocals(bindings, ExprBox::new(value.clone()))),
                        ..(*prop).clone()
                    })
                }
                _ => prop,
            };
            let prop = match effective_late_properties.get(&prop.name) {
                Some(base) => keep_declaration(base, prop),
                None => prop,
            };
            effective_late_properties.insert(prop.name.clone(), prop);
        }
        let type_aliases = scope.flatten_type_aliases();
        let alias_definers = self.inherited_alias_definers(module, path, &type_aliases);
        let exported_types = self.exported_types(module, path);
        let local_names = module_local_names(module);
        self.layered_scopes.remove(path);
        // A module's namespace is its canonical path, which need not be the
        // path it was loaded with: record which key it is saved under.
        if let Some(namespace) = &scope.type_namespace
            && Path::new(namespace) != path
        {
            self.scope_keys
                .insert(namespace.clone(), path.to_path_buf());
        }
        self.module_scopes.insert(
            path.to_path_buf(),
            ModuleScopeSnapshot {
                values: Arc::new(scope.flatten()),
                type_aliases: Arc::new(type_aliases),
                alias_definers,
                exported_types,
                local_names,
                dynamic_local_names,
                module_identities: scope.flatten_module_identities(),
                late_properties: effective_late_properties.into_values().collect(),
                annotations: module_annotations.clone(),
            },
        );
        // An imported module whose failed property this output renders fails
        // the output, as rendering that property directly would.
        let module_map = Arc::new(out);
        if !evaluated_as_base {
            let origin = Arc::new(module.clone());
            self.record_module_value(&module_map, &origin, path);
            self.record_module_value(&all_props, &origin, path);
            if let Some(namespace) = &scope.type_namespace {
                self.record_finished_module(namespace, &all_props);
            }
        }
        if wants_output {
            self.output_props = module
                .body
                .iter()
                .filter_map(|entry| match entry {
                    Entry::Property(prop) if &*prop.name == "output" => Some(Arc::clone(prop)),
                    _ => None,
                })
                .collect();
            // The classes an importer reads by name are not members to render.
            let is_class = |name: &Arc<str>, value: &Value| value.is_class_member(name, None);
            let rendered = if module_map.iter().any(|(name, value)| is_class(name, value)) {
                let mut members = (*module_map).clone();
                members.retain(|name, value| !is_class(name, value));
                Arc::new(members)
            } else {
                Arc::clone(&module_map)
            };
            self.eval_module_output(module, &rendered, &scope, path, depth)?;
        }
        if depth == 0 {
            self.eval_module_output(module, &module_map, &scope, path, depth)?;
            // A member of a `Listing` or `Mapping` that failed is read by
            // rendering it, which only the value the module renders does.
            if self.failed_seen {
                let module_value = Value::Object(Arc::clone(&module_map), source.clone());
                let (rendered, _) = self.output_value(module_value);
                let renderer = match &self.module_output {
                    Some(Value::Object(output, _)) => output.get("renderer").cloned(),
                    _ => None,
                };
                self.raise_rendered_failure(&rendered, &renderer.unwrap_or_default())?;
            }
            if self.rendered_member_failed
                && let Some(message) = self.unconverted_module_failure(&module_map)
            {
                return Err(Error::eval(message));
            }
        }
        Ok(Value::Object(module_map, source))
    }

    /// Check the declared types of `body`'s evaluated non-local properties.
    /// Returns the constraint failures of types inherited from the amended
    /// module, which stay attached to their members; any other failure is an
    /// error.
    fn inherited_type_failures(
        &mut self,
        body: &Body,
        scope: &Scope,
        inherited_type_scope: &Scope,
        synthesized_inherited_types: &HashSet<&str>,
        depth: usize,
    ) -> Result<IndexMap<Name, EvalError>> {
        let mut inherited_type_failures = IndexMap::new();
        for entry in body.iter() {
            if let Entry::Property(prop) = entry
                && !has_modifier(&prop.modifiers, Modifier::Local)
                && (prop.value.is_some() || prop.body.is_some())
                && prop.type_ann.is_some()
                && scope.is_declared(&prop.name)
                && let Some(value) = scope.get(&prop.name)
            {
                if synthesized_inherited_types.contains(prop.name.as_ref()) {
                    let ty = prop.type_ann.as_ref().expect("checked above");
                    let scope = inherited_type_scope;
                    if !type_has_constraint(ty, scope) {
                        continue;
                    }
                    let failure = if type_is_runtime_checkable(ty, scope) {
                        match self.eval_type_check(value, ty, scope, depth + 1) {
                            Ok(true) => None,
                            Ok(false) => {
                                let mut mismatch =
                                    self.type_mismatch_message(ty, value, Some(&prop.name), scope);
                                mismatch.locate(prop.at.location());
                                Some(mismatch)
                            }
                            // An explicit Pkl `throw` is observable after the
                            // member is materialized. Keep other evaluator
                            // limitations deferred, as before.
                            Err(Error::Eval(message))
                                if type_constraint_has_explicit_throw(ty, scope)
                                    && !is_deferred_constraint_evaluator_error(&message) =>
                            {
                                Some(message)
                            }
                            Err(Error::Eval(_)) => None,
                            Err(error) => return Err(error),
                        }
                    } else {
                        None
                    };
                    if let Some(message) = failure {
                        inherited_type_failures.insert(prop.name.clone(), message);
                    }
                } else {
                    self.check_declared_property_type(prop, value, scope, depth)?;
                }
            }
        }
        Ok(inherited_type_failures)
    }

    /// Reject a property an amending module assigns but its base never declared.
    /// Kept out of line: the module evaluator is deeply recursive.
    #[inline(never)]
    fn check_declared_in_base(
        &mut self,
        module: &Module,
        path: &Path,
        prop: &Property,
        late_inherited_properties: &[Arc<Property>],
        base_obj: &ObjectMap,
    ) -> Result<()> {
        if !prop.is_method
            && &*prop.name != "output"
            // An unresolved base also yields no members; only judge a base
            // that declared some.
            && (!late_inherited_properties.is_empty() || !base_obj.is_empty())
            && !base_obj.contains_key(prop.name.as_ref())
            && !late_inherited_properties
                .iter()
                .any(|inherited| inherited.name == prop.name)
            && !self.inherits_stdlib_module(module, path)
        {
            let module_name = self.amended_module_name(module, path);
            return Err(Error::eval(format!(
                "Cannot find property `{}` in module `{module_name}`.",
                prop.name
            )))
            .located(prop.at.location());
        }
        Ok(())
    }

    /// An amending or extending module assigns plain values to properties the
    /// base module declared with a type. Check each such value against the
    /// inherited type; the failure stays attached to the member.
    #[inline(never)]
    fn plain_override_type_failures(
        &mut self,
        body: &Body,
        inherited: &[Arc<Property>],
        scope: &Scope,
        type_scope: &Scope,
        depth: usize,
        failures: &mut IndexMap<Name, EvalError>,
    ) {
        // The inherited type is resolved here, where a child alias of the same
        // name could shadow the base's; leave such a child unchecked.
        if body
            .iter()
            .any(|entry| matches!(entry, Entry::TypeAlias(..)))
        {
            return;
        }
        for entry in body.iter() {
            let Entry::Property(prop) = entry else {
                continue;
            };
            if prop.type_ann.is_some()
                || prop.is_method
                || prop.value.is_none()
                || has_modifier(&prop.modifiers, Modifier::Local)
                || !scope.is_declared(&prop.name)
            {
                continue;
            }
            let Some(ty) = inherited.iter().rev().find_map(|parent| {
                (parent.name == prop.name && !has_modifier(&parent.modifiers, Modifier::Local))
                    .then_some(parent.type_ann.as_ref())
                    .flatten()
            }) else {
                continue;
            };
            if type_has_constraint(ty, type_scope) || !type_is_runtime_checkable(ty, type_scope) {
                continue;
            }
            let Some(value) = scope.get(&prop.name) else {
                continue;
            };
            if matches!(
                self.eval_type_check(value, ty, type_scope, depth + 1),
                Ok(false)
            ) {
                let mut message =
                    self.type_mismatch_message(ty, value, Some(&prop.name), type_scope);
                message.locate(prop.at.location());
                failures.insert(prop.name.clone(), message);
            }
        }
    }

    /// Check each value this module inherits as it is against its declared type.
    /// A module evaluated as a base leaves its own values unchecked, since the
    /// module amending or extending it may replace them. A failure stays
    /// attached to the member.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn inherited_value_type_failures(
        &mut self,
        module: &Module,
        inherited: &[Arc<Property>],
        path: &Path,
        members: &Arc<ObjectMap>,
        type_scope: &Scope,
        depth: usize,
        failures: &mut IndexMap<Name, EvalError>,
    ) -> Result<()> {
        let body = &module.body;
        let overridden: HashSet<&str> = body
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(prop) if !has_modifier(&prop.modifiers, Modifier::Local) => {
                    Some(&*prop.name)
                }
                _ => None,
            })
            .collect();
        let bases = self.base_modules(module, path)?;
        let mut declaring_scopes: HashMap<usize, Scope> = HashMap::default();
        for prop in inherited {
            if prop.is_method
                || has_modifier(&prop.modifiers, Modifier::Local)
                || overridden.contains(&*prop.name)
                || failures.contains_key(&*prop.name)
            {
                continue;
            }
            // A `local` of this module can have the name of the member.
            let (Some(ty), Some(value)) = (&prop.type_ann, members.get(&*prop.name)) else {
                continue;
            };
            // A type names what the module declaring the property does, not a
            // class or alias of the same name in a module nearer to this one.
            let declaring = bases.iter().position(|(base, _)| {
                base.body.iter().any(|entry| {
                    matches!(entry, Entry::Property(own)
                        if own.name == prop.name
                            && own.type_ann.is_some()
                            && !has_modifier(&own.modifiers, Modifier::Local))
                })
            });
            let type_scope = match declaring {
                Some(level) if redeclares_a_type(ty, body, &bases[..level]) => {
                    &*declaring_scopes.entry(level).or_insert_with(|| {
                        let mut types = self.layered_module_scope(&bases[level].1).child();
                        // A constraint reads the members as they are here.
                        // Its `local`s are its own.
                        let locals = module_local_names(&bases[level].0);
                        for (name, value) in members.iter() {
                            if !locals.contains(name) {
                                types.set(name, value.clone());
                            }
                        }
                        let binding = Value::Object(Arc::clone(members), None);
                        types.set("this", binding.clone());
                        types.set("module", binding);
                        types
                    })
                }
                _ => type_scope,
            };
            match self.check_declared_property_type(prop, value, type_scope, depth) {
                Ok(()) => {}
                Err(Error::Eval(message)) if !is_deferred_constraint_evaluator_error(&message) => {
                    failures.insert(prop.name.clone(), message);
                }
                Err(Error::Eval(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Add to `inherited_type_failures` every effective property whose
    /// evaluation fails with one of those failures once the failed members are
    /// hidden, until no more fail.
    #[allow(clippy::too_many_arguments)]
    fn propagate_inherited_type_failures(
        &mut self,
        inherited_type_failures: &mut IndexMap<Name, EvalError>,
        body: &Body,
        scope: &Scope,
        all_props: &ObjectMap,
        late_inherited_properties: &[Arc<Property>],
        effective_properties: &[&Property],
        requested_eval_fields: &Option<HashSet<Name>>,
        depth: usize,
    ) -> Result<()> {
        let mut dependency_entries = late_inherited_properties
            .iter()
            .cloned()
            .map(Entry::Property)
            .collect::<Vec<_>>();
        dependency_entries.extend(body.iter().cloned());
        let dependency_plan = module_evaluation_plan(&dependency_entries);
        while !inherited_type_failures.is_empty() {
            // Find every member that can reach a failed member. This
            // follows local helpers transitively. Restricting probes
            // to that closure preserves narrowed evaluation's
            // laziness without leaving a value computed before its
            // inherited type check stale.
            let mut failure_dependents = inherited_type_failures
                .keys()
                .cloned()
                .collect::<HashSet<_>>();
            loop {
                let mut expanded = false;
                for entry in &dependency_entries {
                    let Entry::Property(prop) = entry else {
                        continue;
                    };
                    let refs = property_reference_names(prop);
                    if refs.iter().any(|name| failure_dependents.contains(name))
                        && failure_dependents.insert(prop.name.clone())
                    {
                        expanded = true;
                    }
                }
                if !expanded {
                    break;
                }
            }

            let mut added = false;
            let mut probe_scope = scope.child();
            let mut probe_properties = (*all_props).clone();
            for (name, message) in inherited_type_failures.iter() {
                probe_scope.poison(name.clone(), message.clone());
                probe_scope.set_member_poison(name, Some(message.clone()));
                probe_properties.shift_remove(name.as_ref());
            }
            let probe_snapshot = Value::Object(Arc::new(probe_properties), None);
            probe_scope.set("this", probe_snapshot.clone());
            probe_scope.set("module", probe_snapshot);
            // A local helper can retain an already-computed value,
            // and a method captures its scope when it is built.
            // Rebuild affected locals and lambdas in the probe scope,
            // so they observe the poisoned member rather than the
            // prior successful value.
            for &index in &dependency_plan.order {
                let Entry::Property(prop) = &dependency_entries[index] else {
                    continue;
                };
                if !has_modifier(&prop.modifiers, Modifier::Local)
                    && !matches!(prop.value.as_ref(), Some(Expr::Lambda(..)))
                    || !failure_dependents.contains(&prop.name)
                {
                    continue;
                }
                let Some(value) = &prop.value else {
                    continue;
                };
                match self.eval_expr(value, &probe_scope, depth + 1) {
                    Ok(value) => probe_scope.declare(&prop.name, value),
                    Err(Error::Eval(message)) => {
                        probe_scope.declare_poisoned(prop.name.clone(), message)
                    }
                    Err(error) => return Err(error),
                }
            }
            for prop in effective_properties {
                if has_modifier(&prop.modifiers, Modifier::Local)
                    || inherited_type_failures.contains_key(prop.name.as_ref())
                    || requested_eval_fields
                        .as_ref()
                        .is_some_and(|fields| !fields.contains(&prop.name))
                    || !failure_dependents.contains(&prop.name)
                {
                    continue;
                }
                if let Err(Error::Eval(message)) = self.eval_property(prop, &probe_scope, depth + 1)
                    && inherited_type_failures
                        .values()
                        .any(|failure| failure == &message)
                {
                    inherited_type_failures.insert(prop.name.clone(), message.clone());
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        Ok(())
    }

    /// The classes of the module's bases that a type alias of its own hides:
    /// what the bases declare still names them.
    fn shadowed_base_classes(&mut self, module: &Module, path: &Path) -> Vec<(String, Value)> {
        let aliases: Vec<&str> = module
            .body
            .iter()
            .filter_map(|entry| match entry {
                Entry::TypeAlias(name, ..) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        if aliases.is_empty() {
            return Vec::new();
        }
        let Some(base) = self.inherited_bases.get(path).cloned() else {
            return Vec::new();
        };
        let declared = self.layered_module_scope(&base);
        aliases
            .into_iter()
            .filter_map(|name| {
                // An alias of the base can name a class as well.
                let mut target = name;
                for _ in 0..16 {
                    match declared.get_type_alias(target) {
                        Some(crate::parser::TypeExpr::Named(named)) => target = named,
                        Some(_) => return None,
                        None => break,
                    }
                }
                Some((name, resolve_dotted(&declared, target)?.clone()))
            })
            .filter_map(|(name, class)| match class {
                Value::Object(_, Some(ref source)) if source.kind == ObjectKind::Class => {
                    Some((name.to_string(), class))
                }
                _ => None,
            })
            .collect()
    }

    /// The inherited members whose body alone does not say how to make them
    /// here: it amends what a module further up gave the member, or the
    /// member's declared type names something else, or nothing, in this module.
    /// So does one with a declared type that reads the member itself.
    /// Only the value the base module made has all of it. Each comes with
    /// whether it amends a value made further up.
    #[inline(never)]
    fn partial_inherited_bodies(
        &mut self,
        module: &Module,
        path: &Path,
        inherited: &[Arc<Property>],
        scope: &Scope,
    ) -> Result<HashMap<Name, bool>> {
        let mut partial = HashMap::default();
        let is_amended = |name: &Name| amends_member(&module.body, name);
        let mut bases = None;
        for prop in inherited {
            let bodies = match &prop.value {
                None => prop.body.as_ref().map(|body| vec![body]),
                Some(value) => super::entries::overlay_bodies(value),
            };
            let Some(bodies) = bodies.filter(|bodies| {
                bodies.len() > 1
                    || bodies.iter().any(|body| entries_vary(body))
                    || is_amended(&prop.name)
            }) else {
                continue;
            };
            if bases.is_none() {
                bases = Some(self.base_modules(module, path)?);
            }
            let bases = bases.as_deref().unwrap_or_default();
            let declares = |base: &Module, declares: &dyn Fn(&Property) -> bool| {
                base.body.iter().any(|entry| {
                    matches!(entry, Entry::Property(own)
                        if own.name == prop.name
                            && !has_modifier(&own.modifiers, Modifier::Local)
                            && declares(own))
                })
            };
            let made_by = bases
                .iter()
                .filter(|(base, _)| {
                    declares(base, &|own| own.value.is_some() || own.body.is_some())
                })
                .count();
            let foreign_type = prop
                .type_ann
                .as_ref()
                .is_some_and(|ty| self.is_foreign_type(prop, ty, module, bases, scope));
            // Only an untyped body can read what it made before while it is
            // made anew.
            let amends_a_value = made_by > bodies.len();
            if amends_a_value || foreign_type || prop.type_ann.is_some() && reads_itself(prop) {
                partial.insert(prop.name.clone(), amends_a_value);
            }
        }
        Ok(partial)
    }

    /// The members that this module amends and that the modules further up
    /// declare with only a type, which does not mean here what it means there.
    /// The class it names can't be built here.
    #[inline(never)]
    fn foreign_typed_members(
        &mut self,
        module: &Module,
        path: &Path,
        inherited: &[Arc<Property>],
        scope: &Scope,
    ) -> Result<HashSet<Name>> {
        let mut foreign = HashSet::default();
        let mut bases = None;
        for prop in inherited {
            let Some(ty) = &prop.type_ann else { continue };
            let amended = prop.value.is_none()
                && prop.body.is_none()
                && amends_member(&module.body, &prop.name);
            if !amended {
                continue;
            }
            if bases.is_none() {
                bases = Some(self.base_modules(module, path)?);
            }
            if self.is_foreign_type(
                prop,
                ty,
                module,
                bases.as_deref().unwrap_or_default(),
                scope,
            ) {
                foreign.insert(prop.name.clone());
            }
        }
        Ok(foreign)
    }

    /// Whether the declared type `ty` of the inherited `prop` names something
    /// else in `scope`, or nothing, than in the module of `bases` declaring it.
    fn is_foreign_type(
        &mut self,
        prop: &Property,
        ty: &crate::parser::TypeExpr,
        module: &Module,
        bases: &[(Arc<Module>, PathBuf)],
        scope: &Scope,
    ) -> bool {
        let level = bases
            .iter()
            .position(|(base, _)| {
                base.body.iter().any(|entry| {
                    matches!(entry, Entry::Property(own)
                        if own.name == prop.name
                            && !has_modifier(&own.modifiers, Modifier::Local)
                            && own.type_ann.is_some())
                })
            })
            .unwrap_or(bases.len());
        redeclares_a_reached_type(ty, module, &bases[..level], &bases[level..])
            || self.unresolved_type(ty, scope).is_some()
    }

    /// The error of the amendment `prop`, as this module writes it, once the
    /// members it reads are bound. It amends what the inherited member makes
    /// of them when that can be `rebuilt` here, and otherwise `base`, the value
    /// the base module made.
    #[cold]
    #[inline(never)]
    fn amendment_failure(
        &mut self,
        prop: &Property,
        mut base: Option<Value>,
        rebuilt: bool,
        inherited: &[Arc<Property>],
        scope: &Scope,
        depth: usize,
    ) -> Result<Option<EvalError>> {
        let mut fresh = scope.clone();
        Arc::make_mut(&mut fresh.vars).shift_remove(prop.name.as_ref());
        if rebuilt
            && let Some(member) = inherited.iter().rfind(|base| base.name == prop.name)
            && (!property_reads_module_super(member) || binds_own_super(member))
            && let Ok(Some(late)) = self.eval_property_with(member, &fresh, depth, true)
        {
            base = Some(late);
        }
        if let Some(base) = base {
            if let Some(Value::Object(members, source)) = scope.get("super") {
                let mut members = (**members).clone();
                members.insert(prop.name.as_ref().into(), base.clone());
                fresh.set("super", Value::Object(Arc::new(members), source.clone()));
            }
            fresh.set(&prop.name, base);
        }
        match self.eval_property_with(prop, &fresh, depth, true) {
            Ok(_) => Ok(None),
            Err(Error::Eval(message)) => Ok(Some(message)),
            Err(error) => Err(error),
        }
    }

    /// Evaluate the late-bound properties again until their values settle:
    /// the inherited properties this module does not override, and the
    /// child properties that read a late-bound one. Each pass updates
    /// `scope`, the module's members and its rendered `out`.
    #[allow(clippy::too_many_arguments)]
    fn run_late_binding_passes(
        &mut self,
        module: &Module,
        path: &Path,
        depth: usize,
        evaluated_as_base: bool,
        scope: &mut Scope,
        all_props: &mut Arc<ObjectMap>,
        out: &mut ObjectMap,
        late_inherited_properties: &[Arc<Property>],
        late_child_properties: &[&Property],
        partial_bodies: &HashMap<Name, bool>,
        child_property_names: &HashSet<&str>,
        super_bound: bool,
        requested_eval_fields: &Option<HashSet<Name>>,
        requested_output_fields: &Option<HashSet<Name>>,
        synthesized_inherited_types: &HashSet<&str>,
    ) -> Result<IndexMap<Name, EvalError>> {
        // A union property with no selected default fails only when read, so
        // it is handed back to poison the member rather than fail the module.
        let mut deferred = IndexMap::new();
        let late_passes = late_inherited_properties.len() + late_child_properties.len();
        // `super` in a base module's property is that module's own base, not
        // this module's: those keep the value the base computed.
        let reads_super = |prop: &Property| {
            super_bound && property_reads_module_super(prop) && !binds_own_super(prop)
        };
        // A pass that reproduces every value, as `settled_eq` compares them,
        // is the last: the next would start from the same state and repeat it.
        //
        // A value that holds an object or a lambda is never reproduced in that
        // sense, since each evaluation makes a new one that captures the
        // scope as it then stands. Such a value can still be the same data,
        // and a pass whose values all are is quiet: it changes nothing a
        // reader can see. It is not necessarily the last. An object or
        // lambda keeps the scope it was made in, so a change reaches a
        // property that reads it through such a capture one pass later for
        // every forward reference on the way, and no value changes while it
        // travels. A property listed before a reader is read as this pass
        // has just evaluated it, one listed after it as the previous pass
        // left it.
        //
        // `forward_reference_chain` finds the longest chain of such forward
        // references. As many quiet passes in a row as that are enough if
        // the model holds, and `QUIET_PASS_MARGIN` more run as slack. The
        // values are what end the loop, and they are the safety net for reads
        // the model misses: a pass that changes the data keeps it running.
        // The loop never runs past `late_passes`.
        //
        // Pass 0 never counts as quiet: it starts from the values the base
        // module computed.
        let chain_memo = std::cell::Cell::new(None);
        let settled_after = || -> usize {
            if let Some(settled_after) = chain_memo.get() {
                return settled_after;
            }
            let late_order: Vec<&Property> = late_inherited_properties
                .iter()
                .map(|prop| &**prop)
                .filter(|prop| {
                    !child_property_names.contains(prop.name.as_ref()) && !reads_super(prop)
                })
                .chain(late_child_properties.iter().copied())
                .collect();
            let settled_after = forward_reference_chain(&late_order) + QUIET_PASS_MARGIN;
            chain_memo.set(Some(settled_after));
            settled_after
        };
        // Quiet passes are counted after pass 0 and the loop breaks before
        // counting at `late_passes`, so at most `late_passes - 1` can be
        // counted. If `settled_after` is not below `late_passes`, no run of
        // quiet passes can end the loop, and telling a quiet pass from a
        // changed one decides nothing: only `settled_eq` can end it. Then
        // `same_data` is not called, which matters for values that capture a
        // large scope.
        let can_stop = || settled_after() < late_passes;
        // The names a changed member of this module reaches: its own members,
        // and the inherited ones that read them, directly or through others.
        // Worked out only when a listing amendment needs it.
        let reaches_child_cell: std::cell::OnceCell<HashSet<Name>> = std::cell::OnceCell::new();
        let reaches_child = || {
            reaches_child_cell.get_or_init(|| {
                let mut reaches: HashSet<Name> = child_property_names
                    .iter()
                    .map(|name| Name::from(&**name))
                    .collect();
                loop {
                    let before = reaches.len();
                    for prop in late_inherited_properties {
                        if !reaches.contains(prop.name.as_ref())
                            && property_reference_names(prop).iter().any(|name| {
                                // A computed read, or an object handed to a
                                // call, may reach any member of this module.
                                &**name == DYNAMIC_SIBLING_REF || reaches.contains(name)
                            })
                        {
                            reaches.insert(prop.name.clone());
                        }
                    }
                    if reaches.len() == before {
                        break reaches;
                    }
                }
            })
        };
        let shadowed_classes = self.shadowed_base_classes(module, path);
        let mut pass = 0;
        let mut quiet_passes = 0;
        loop {
            #[cfg(test)]
            {
                self.late_passes_run += 1;
            }
            let mut change = Change::None;
            let mut errored = false;
            for prop in late_inherited_properties {
                if child_property_names.contains(prop.name.as_ref()) || reads_super(prop) {
                    continue;
                }
                // An amendment's elements add to the member it amends, which
                // already holds them: evaluating the body again would append
                // them a second time, and would keep the members a generator
                // no longer makes. Only a read of a member this module
                // defines, directly or through an inherited one, can change
                // what the body makes.
                let mut fresh_scope = None;
                // Composed of all the bodies that make the member, which is
                // then made anew. They still read what the last pass made.
                if !partial_bodies.contains_key(&prop.name)
                    && prop
                        .value
                        .as_ref()
                        .and_then(super::entries::overlay_bodies)
                        .is_some_and(|bodies| bodies.len() > 1)
                {
                    fresh_scope = Some(scope.child());
                }
                let amendment_body = if prop.value.is_none() {
                    prop.body.as_ref()
                } else {
                    prop.value
                        .as_ref()
                        .and_then(peel_overlay_body)
                        .map(|(body, _)| body)
                };
                if let Some(body) = amendment_body
                    && (entries_add_elements(body)
                        || (entries_vary(body) || reads_parent(prop))
                            && !partial_bodies.contains_key(&prop.name))
                    && scope.vars.contains_key(prop.name.as_ref())
                {
                    let reads = property_reference_names(prop);
                    if !reads.iter().any(|name| {
                        reaches_child().contains(name)
                            || matches!(name.as_ref(), "this" | "module" | "super" | "outer")
                    }) {
                        continue;
                    }
                    // The first declaration of the member makes it anew; the
                    // value in scope is what it made before.
                    let first = late_inherited_properties
                        .iter()
                        .find(|other| other.name == prop.name)
                        .is_some_and(|other| std::ptr::eq(&**other, &**prop));
                    if first {
                        fresh_scope = Some(self.declared_amendment_scope(prop, scope, depth));
                    }
                }
                if !shadowed_classes.is_empty() {
                    fresh_scope = Some(with_base_classes(
                        fresh_scope.as_ref().unwrap_or(scope),
                        &shadowed_classes,
                    ));
                }
                match self.eval_property_with(
                    prop,
                    fresh_scope.as_ref().unwrap_or(scope),
                    depth,
                    true,
                ) {
                    Ok(Some(value)) => {
                        change = change.then(scope.get(&prop.name), &value, can_stop).then(
                            all_props.get(prop.name.as_ref()),
                            &value,
                            can_stop,
                        );
                        scope.set(&prop.name, value.clone());
                        self.set_module_member(scope, all_props, prop.name.clone(), value.clone());
                        if (depth > 0 || !has_modifier(&prop.modifiers, Modifier::Hidden))
                            && (depth > 0 || should_render_property_value(prop, &value))
                            && requested_output_fields
                                .as_ref()
                                .is_none_or(|fields| fields.contains(&prop.name))
                        {
                            out.insert(prop.name.as_ref().into(), value);
                        }
                        let snapshot = module_snapshot(scope, all_props);
                        scope.set("this", snapshot.clone());
                        scope.set("module", snapshot);
                        self.keep_module_copy(depth, all_props);
                    }
                    Ok(None) => {}
                    Err(Error::Eval(message))
                        if pass < late_passes
                            || ((module_is_abstract(module) || evaluated_as_base)
                                && is_unresolved_template_error(&message)) =>
                    {
                        errored = true;
                    }
                    // A module that is a value fails where the member is read.
                    Err(Error::Eval(message))
                        if depth > 0 || message.ends_with(NO_SELECTED_DEFAULT) =>
                    {
                        deferred.insert(prop.name.clone(), message);
                    }
                    Err(error) => return Err(error),
                }
            }
            for prop in late_child_properties {
                if requested_eval_fields
                    .as_ref()
                    .is_some_and(|fields| !fields.contains(&prop.name))
                {
                    continue;
                }
                // A body amends the base's member, or its declared type's
                // default when there is none, not what an earlier pass made of
                // it, which already holds what that pass added.
                let base_scope = match &prop.value {
                    None => self.base_amendment_scope(prop, scope, depth),
                    // Composed of all the bodies that make the member.
                    Some(value)
                        if super::entries::overlay_bodies(value).is_some()
                            && scope.vars.contains_key(prop.name.as_ref()) =>
                    {
                        // They still read what the last pass made of it.
                        Some(scope.child())
                    }
                    Some(_) => None,
                };
                let eval_scope = base_scope.as_ref().unwrap_or(scope);
                // What it reads through `super` is the base's member as this
                // module's members late bind it.
                let super_scope = super_bound
                    .then(|| property_reads_module_super(prop))
                    .filter(|reads| *reads)
                    .and_then(|_| match scope.get("super") {
                        Some(Value::Object(members, source)) => {
                            let mut members = (**members).clone();
                            for (name, value) in members.iter_mut() {
                                if !child_property_names.contains(name.as_ref())
                                    && !matches!(value, Value::Lambda(..))
                                    && let Some(current) = all_props.get(name.as_ref())
                                {
                                    *value = current.clone();
                                }
                            }
                            let mut overlay = eval_scope.clone();
                            overlay.set("super", Value::Object(Arc::new(members), source.clone()));
                            Some(overlay)
                        }
                        _ => None,
                    });
                let eval_scope = super_scope.as_ref().unwrap_or(eval_scope);
                match self
                    .eval_property_with(prop, eval_scope, depth, true)
                    .and_then(|value| {
                        if synthesized_inherited_types.contains(prop.name.as_ref())
                            && let (Some(value), Some(ty)) = (&value, &prop.type_ann)
                        {
                            self.check_inherited_mapping_value_types(value, ty, scope, depth)?;
                        }
                        Ok(value)
                    }) {
                    Ok(Some(value)) => {
                        change = change.then(scope.get(&prop.name), &value, can_stop);
                        scope.set(&prop.name, value.clone());
                        if has_modifier(&prop.modifiers, Modifier::Local) {
                            let namespace = scope.type_namespace.as_deref();
                            self.keep_reflected_local(namespace, &prop.name, &value);
                            continue;
                        }
                        change = change.then(all_props.get(prop.name.as_ref()), &value, can_stop);
                        self.set_module_member(scope, all_props, prop.name.clone(), value.clone());
                        if (depth > 0 || !has_modifier(&prop.modifiers, Modifier::Hidden))
                            && (depth > 0 || should_render_property_value(prop, &value))
                            && requested_output_fields
                                .as_ref()
                                .is_none_or(|fields| fields.contains(&prop.name))
                        {
                            out.insert(prop.name.as_ref().into(), value);
                        }
                        let snapshot = module_snapshot(scope, all_props);
                        scope.set("this", snapshot.clone());
                        scope.set("module", snapshot);
                        self.keep_module_copy(depth, all_props);
                    }
                    Ok(None) => {}
                    Err(Error::Eval(message))
                        if pass < late_passes
                            || ((module_is_abstract(module) || evaluated_as_base)
                                && is_unresolved_template_error(&message)) =>
                    {
                        errored = true;
                    }
                    // A module that is a value fails where the member is read.
                    Err(Error::Eval(message))
                        if depth > 0 || message.ends_with(NO_SELECTED_DEFAULT) =>
                    {
                        deferred.insert(prop.name.clone(), message);
                    }
                    Err(error) => return Err(error),
                }
            }
            if pass >= late_passes {
                break;
            }
            let settled = match change {
                Change::None => true,
                Change::Data => {
                    quiet_passes = 0;
                    false
                }
                Change::Capture => {
                    if pass > 0 {
                        quiet_passes += 1;
                    }
                    quiet_passes >= settled_after()
                }
            };
            if !settled {
                pass += 1;
            } else if errored {
                // Errors are only reported on the last pass, so a settled
                // pass that still failed goes straight there.
                pass = late_passes;
            } else {
                break;
            }
        }
        Ok(deferred)
    }

    /// The scope this module's own body `prop` is evaluated in again: with the
    /// base module's member in place of what an earlier pass made of it, or as
    /// if it were evaluated for the first time when the base has none. `None`
    /// when the body replaces all it made before, so `scope` will do.
    #[inline(never)]
    fn base_amendment_scope(
        &mut self,
        prop: &Property,
        scope: &Scope,
        depth: usize,
    ) -> Option<Scope> {
        let body = prop.body.as_ref()?;
        if !entries_vary(body) && !reads_parent(prop) {
            return None;
        }
        let base = match scope.get("super") {
            Some(Value::Object(members, _)) => members.get(prop.name.as_ref()),
            _ => None,
        };
        // What it reads of itself is what an earlier pass made, which this
        // scope can't hold next to what the body amends.
        if (base.is_some() || prop.type_ann.is_some())
            && !entries_add_elements(body)
            && reads_itself(prop)
        {
            return None;
        }
        if let Some(base) = base {
            let mut fresh = scope.clone();
            fresh.set(&prop.name, base.clone());
            return Some(fresh);
        }
        Some(self.declared_amendment_scope(prop, scope, depth))
    }

    /// The scope a body that amends no inherited member is evaluated in anew:
    /// `scope` without the member, which the body would otherwise amend a
    /// second time, or with its declared type's default in its place.
    #[inline(never)]
    fn declared_amendment_scope(&mut self, prop: &Property, scope: &Scope, depth: usize) -> Scope {
        if prop.type_ann.is_none() && reads_itself(prop) {
            // A body amends only what its own scope holds under its name, and
            // reads what an enclosing one does: what an earlier pass made.
            return scope.child();
        }
        let mut fresh = scope.clone();
        Arc::make_mut(&mut fresh.vars).shift_remove(prop.name.as_ref());
        if prop.type_ann.is_some() {
            let declared = Property {
                body: None,
                ..prop.clone()
            };
            if let Ok(Some(default)) = self.eval_property_with(&declared, &fresh, depth, false) {
                fresh.set(&prop.name, default);
            }
        }
        fresh
    }

    /// Evaluate locals, classes, type aliases and properties in dependency
    /// order, so a member can read one declared after it. A member that
    /// fails is poisoned rather than failing the module: as in Pkl, the
    /// error surfaces only where the member is used (or rendered).
    #[allow(clippy::too_many_arguments)]
    fn eval_module_members<'b>(
        &mut self,
        module: &Module,
        path: &Path,
        body: &'b Body,
        depth: usize,
        scope: &mut Scope,
        all_props: &mut Arc<ObjectMap>,
        base_obj: &ObjectMap,
        late_inherited_properties: &[Arc<Property>],
        requested_eval_fields: &Option<HashSet<Name>>,
        synthesized_inherited_types: &HashSet<&str>,
    ) -> Result<ModuleMembers<'b>> {
        // Evaluate locals, classes, type aliases and properties in dependency
        // order, so a member can read one declared after it. A member that
        // fails is poisoned rather than failing the module: as in Pkl, the
        // error surfaces only where the member is used (or rendered, below).
        let mut class_names: std::collections::HashSet<Name> = std::collections::HashSet::default();
        let mut evaluated: HashMap<&str, Value> = HashMap::default();
        let mut failed: HashMap<&str, EvalError> = HashMap::default();
        let mut failed_indices: HashSet<usize> = HashSet::default();
        let plan = Arc::clone(
            &self
                .plan_cache
                .entry(Arc::as_ptr(body) as usize)
                .or_insert_with(|| (Arc::clone(body), Arc::new(module_evaluation_plan(body))))
                .1,
        );
        // The lambda bodies are keyed by address. `plan_cache` holds the
        // module body for the evaluator's lifetime, so the addresses stay
        // valid and cannot be reused by another allocation.
        for (body, message) in &module.deferred_const_violations {
            self.deferred_const.insert(
                Arc::as_ptr(body) as usize,
                (Arc::clone(body), Arc::from(message.as_str())),
            );
        }
        let mut todo = plan.order.clone();
        // A member can fail because it read another before that one could be
        // evaluated: through a dynamic `module[key]`, which the order can't
        // account for. Members that failed are evaluated again, along with
        // the members that read them, until a pass changes nothing.
        let mut previous_failures: Option<HashMap<&str, EvalError>> = None;
        let methods = module_methods(body);
        let reflecting = scope
            .type_namespace
            .clone()
            .filter(|_| reflect::is_imported_by(module));
        if let Some(namespace) = &reflecting {
            self.reflected_modules.insert(
                namespace.clone(),
                reflect::ModuleScope::new(scope, all_props),
            );
        }
        let mut awaited: HashMap<&str, String> = HashMap::default();
        for _ in 0..=plan.order.len() {
            for index in todo {
                let entry = &body[index];
                if let Some(name) = module_member_name(entry) {
                    failed.remove(name);
                    failed_indices.remove(&index);
                }
                bind_later_methods(&methods, entry, scope, &mut awaited);
                match entry {
                    Entry::Property(prop)
                        if has_modifier(&prop.modifiers, Modifier::Local)
                            && prop.value.is_some() =>
                    {
                        let value_expr = prop.value.as_ref().unwrap();
                        let mixin = prop
                            .type_ann
                            .as_ref()
                            .and_then(|ty| crate::parser::mixin_typed_new(value_expr, ty));
                        let evaluated = self
                            .eval_expr(mixin.as_ref().unwrap_or(value_expr), scope, depth)
                            .and_then(|value| {
                                // A declared type is checked when the local is
                                // read, so a mismatch poisons it.
                                match &prop.type_ann {
                                    Some(ty) => self.check_local_value(
                                        value,
                                        ty,
                                        scope,
                                        depth,
                                        prop.at.location(),
                                    ),
                                    None => Ok(value),
                                }
                            })
                            .located(prop.at.location());
                        match evaluated {
                            Ok(val) => {
                                if let Some(name) = awaited.get(prop.name.as_ref()) {
                                    self.module_methods.insert(name.clone(), val.clone());
                                }
                                self.keep_reflected_local(reflecting.as_deref(), &prop.name, &val);
                                scope.declare(&prop.name, val);
                            }
                            Err(Error::Eval(message)) => {
                                scope.declare_poisoned(prop.name.clone(), message.clone());
                                failed.insert(&prop.name, message);
                                failed_indices.insert(index);
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    Entry::ClassDef(name, class_mods, parent, body) => {
                        class_names.insert(nm(name));
                        // Reject invalid inheritance eagerly using the same
                        // structural validation as `eval_class_def`. Other
                        // evaluation errors can depend on members declared
                        // later in the module and remain retryable.
                        if let Some(parent_name) = parent.as_deref() {
                            let (parent_name, from) = supertype_through_aliases(scope, parent_name);
                            let parent_val = resolve_dotted(from, parent_name);
                            check_supertype(scope, name, parent_name, parent_val.as_ref())
                                .located(name.location())?;
                        }
                        match self.eval_class_def(
                            name,
                            class_mods,
                            parent.as_deref(),
                            body,
                            scope,
                            depth,
                        ) {
                            Ok(defaults) => {
                                scope.set_member_poison(name, None);
                                scope.declare(name, defaults.clone());
                                self.register_reference_class(&defaults);
                                if class_mods.contains(&Modifier::Local) {
                                    self.keep_reflected_local(
                                        reflecting.as_deref(),
                                        name,
                                        &defaults,
                                    );
                                }
                                // The live `this`/`module` hold the class as a
                                // declared member too, so rendering them skips it.
                                // A `local` class is no member of the module.
                                if !class_mods.contains(&Modifier::Local) {
                                    self.set_module_member(
                                        scope,
                                        all_props,
                                        name.clone(),
                                        defaults.declared_as_member(name),
                                    );
                                    let snapshot = module_snapshot(scope, all_props);
                                    scope.set("this", snapshot.clone());
                                    scope.set("module", snapshot);
                                    self.keep_module_copy(depth, all_props);
                                }
                            }
                            Err(Error::Eval(message)) => {
                                scope.set_member_poison(name, Some(message.clone()));
                                scope.declare_poisoned(name.clone(), message.clone());
                                if !class_mods.contains(&Modifier::Local) {
                                    scope.record_this_failure(name, &message);
                                }
                                failed.insert(name, message);
                                failed_indices.insert(index);
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    Entry::TypeAlias(name, ty, generic) => {
                        self.eval_type_alias(name, ty, generic.as_ref(), scope);
                        if reflecting.is_some()
                            && scope.bound_by_alias(name)
                            && let Some(value) = scope.get(name)
                        {
                            self.keep_reflected_local(reflecting.as_deref(), name, value);
                        }
                        // A non-local alias to a class is a module member, like
                        // the class, and its value is schema, not data. An
                        // inherited property of the same name stays data.
                        if !module.local_type_aliases.contains(name.as_str())
                            && !base_obj.contains_key(name.as_str())
                            && matches!(
                                scope.get(name),
                                Some(Value::Object(_, Some(source)))
                                    if source.kind == ObjectKind::Class
                            )
                        {
                            class_names.insert(nm(name));
                        }
                    }
                    Entry::Property(prop) => {
                        let mods = &prop.modifiers;
                        if has_modifier(mods, Modifier::Local) {
                            continue;
                        }
                        // Extract renderer converters from the `output` block AST,
                        // then skip it (it's not included in the output).
                        // Clear any base-inherited converters so child overrides take precedence.
                        if &*prop.name == "output" {
                            if depth == 0 {
                                self.output_props.push(Arc::clone(prop));
                                self.extract_converters_from_ast(prop, scope, depth);
                            }
                            continue;
                        }
                        if let Some(fields) = &requested_eval_fields
                            && !fields.contains(&prop.name)
                        {
                            continue;
                        }
                        // abstract/external properties must have a value (or be overridden)
                        if (has_modifier(mods, Modifier::Abstract)
                            || has_modifier(mods, Modifier::External))
                            && prop.value.is_none()
                            && prop.body.is_none()
                        {
                            if let Some(v) = base_obj.get(prop.name.as_ref()) {
                                // Satisfied by base — add to scope so other properties can reference it
                                scope.set(&prop.name, v.clone());
                            } else if has_modifier(mods, Modifier::External) {
                                return Err(Error::eval(format!(
                                    "external property '{}' must be assigned a value in {}",
                                    prop.name,
                                    path.display()
                                )))
                                .located(prop.at.location());
                            } else if depth == 0 && !module_is_abstract(module) {
                                return Err(Error::eval(format!(
                                    "abstract property '{}' must be assigned a value in {}",
                                    prop.name,
                                    path.display()
                                )))
                                .located(prop.at.location());
                            }
                            continue;
                        }
                        self.module_arg_used = false;
                        let mut property_result = self
                            .eval_property_with(prop, scope, depth, true)
                            .and_then(|value| {
                                if synthesized_inherited_types.contains(prop.name.as_ref())
                                    && let (Some(value), Some(ty)) = (&value, &prop.type_ann)
                                {
                                    self.check_inherited_mapping_value_types(
                                        value, ty, scope, depth,
                                    )?;
                                }
                                Ok(value)
                            });
                        if std::mem::take(&mut self.module_arg_used)
                            && let Some(namespace) = &scope.type_namespace
                        {
                            let hidden = has_modifier(&prop.modifiers, Modifier::Hidden);
                            let members = self
                                .module_arg_members
                                .entry(namespace.clone())
                                .or_default();
                            if !members.iter().any(|(name, _)| *name == prop.name) {
                                members.push((prop.name.clone(), !hidden));
                            }
                        }
                        // A member that reads its own members through the
                        // module (`foo.b`, `module.foo.b`) needs `foo` to exist
                        // while it is built: give it the members that do not
                        // read it, then build it in full.
                        if matches!(&property_result, Err(Error::Eval(message))
                            if is_missing_name_error(message))
                            && let Some(partial) =
                                self.partial_self_reading_member(prop, scope, depth)
                        {
                            scope.declare(&prop.name, partial.clone());
                            self.set_module_member(scope, all_props, prop.name.clone(), partial);
                            let snapshot = module_snapshot(scope, all_props);
                            scope.set("this", snapshot.clone());
                            scope.set("module", snapshot);
                            self.keep_module_copy(depth, all_props);
                            property_result = self.eval_property_with(prop, scope, depth, true);
                        }
                        let val = match property_result {
                            Ok(value) => value,
                            // Module properties are late-bound. Keep an unresolved
                            // template expression deferred until a consumer actually
                            // requires it; poisoned locals still surface that error.
                            Err(Error::Eval(message))
                                if is_unresolved_template_error(&message)
                                    && (module_is_abstract(module)
                                        || property_reference_names(prop).iter().any(|name| {
                                            late_inherited_properties
                                                .iter()
                                                .any(|inherited| inherited.name == *name)
                                        })) =>
                            {
                                None
                            }
                            Err(Error::Eval(message)) => {
                                // A late-binding pass can still give it a value,
                                // which a `fixed` member must not get.
                                if let Some(message) = late_inherited_properties
                                    .iter()
                                    .filter(|inherited| inherited.name == prop.name)
                                    .find_map(|inherited| immutable_member_error(prop, inherited))
                                {
                                    return Err(Error::eval(message));
                                }
                                scope.declare_poisoned(prop.name.clone(), message.clone());
                                if !has_modifier(&prop.modifiers, Modifier::Local) {
                                    scope.record_this_failure(&prop.name, &message);
                                }
                                failed.insert(&prop.name, message);
                                failed_indices.insert(index);
                                continue;
                            }
                            Err(error) => return Err(error),
                        };
                        if let Some(v) = val {
                            if let Some(message) = late_inherited_properties
                                .iter()
                                .filter(|inherited| inherited.name == prop.name)
                                .find_map(|inherited| immutable_member_error(prop, inherited))
                            {
                                return Err(Error::eval(message));
                            }
                            if let Some(name) = awaited.get(prop.name.as_ref()) {
                                self.module_methods.insert(name.clone(), v.clone());
                            }
                            // Always add to scope so other properties can reference it
                            scope.declare(&prop.name, v.clone());
                            // Track in all_props (including hidden) for `this`/`module`
                            self.set_module_member(scope, all_props, prop.name.clone(), v.clone());
                            // Update `this` and `module` with all properties (including hidden)
                            let snapshot = module_snapshot(scope, all_props);
                            scope.set("this", snapshot.clone());
                            scope.set("module", snapshot);
                            self.keep_module_copy(depth, all_props);
                            evaluated.insert(&prop.name, v);
                        } else if prop.value.is_none()
                            && prop.body.is_none()
                            && scope.get(&prop.name).is_none()
                            && prop
                                .type_ann
                                .as_ref()
                                .is_some_and(|ty| type_lacks_default(ty, scope))
                        {
                            let message = undefined_property(prop);
                            scope.declare_poisoned(prop.name.clone(), message);
                        }
                    }
                    _ => {}
                }
            }
            if failed_indices.is_empty() || previous_failures.as_ref() == Some(&failed) {
                break;
            }
            previous_failures = Some(failed.clone());
            todo = plan.affected_by(&failed_indices);
        }
        Ok(ModuleMembers {
            class_names,
            evaluated,
            failed,
        })
    }

    /// Set a member of the module `scope` belongs to, and keep it if that may
    /// be reflected.
    fn set_module_member(
        &mut self,
        scope: &mut Scope,
        all_props: &mut Arc<ObjectMap>,
        name: impl Into<Arc<str>>,
        value: Value,
    ) {
        let name = name.into();
        if let Some(namespace) = scope.type_namespace.as_deref()
            && let Some(module) = self.reflected_modules.get_mut(namespace)
        {
            Arc::make_mut(&mut module.members).insert(name.clone(), value.clone());
        }
        module_props_insert(scope, all_props, name, value);
    }

    /// Keep the value of a `local` member or type alias of the module
    /// `namespace`, if that may be reflected.
    fn keep_reflected_local(&mut self, namespace: Option<&str>, name: &str, value: &Value) {
        if let Some(namespace) = namespace
            && let Some(module) = self.reflected_modules.get_mut(namespace)
        {
            module.locals.insert(nm(name), value.clone());
        }
    }

    /// Load the module `module` amends, whose members are this module's
    /// starting values.
    fn amend_base_module(
        &mut self,
        module: &Module,
        path: &Path,
        depth: usize,
        scope: &mut Scope,
        deferred_inherited_imports: &[(String, PathBuf)],
        base: &mut ModuleBase,
    ) -> Result<()> {
        let ModuleBase {
            members: base_obj,
            late_properties: late_inherited_properties,
            super_members,
            super_name: _,
        } = base;
        if let Some(amends_uri) = &module.amends {
            // A relative amends inside a remote module resolves against that URL.
            let resolved_amends = self.resolve_relative(path, amends_uri);
            let uri: &str = resolved_amends.as_deref().unwrap_or(amends_uri);
            if let Some((base_module, base_path)) = self.module_value_base(amends_uri) {
                let base_val = self.eval_module_with_scope(
                    &base_module,
                    &base_path,
                    depth + 1,
                    Some(scope.clone()),
                    None,
                )?;
                self.layer_inherited_scope(module, path, &base_path, scope);
                late_inherited_properties.extend(self.inherited_late_properties(&base_path));
                if let Value::Object(m, _) = base_val {
                    *base_obj = (*m).clone();
                }
                *super_members = Some(self.module_super_members(&base_path, base_obj, false));
            } else if uri.starts_with("https://") || uri.starts_with("http://") {
                // HTTP amends
                self.check_not_self(module, path, Path::new(uri), "amend")?;
                let source = self.fetch_source(uri)?;
                let tokens = lexer::lex_named(&source, uri)?;
                let base_module = self.parse_registered(&tokens, &source, uri)?;
                let base_val = self.eval_module_with_scope(
                    &base_module,
                    Path::new(uri),
                    depth + 1,
                    Some(scope.clone()),
                    None,
                )?;
                self.layer_inherited_scope(module, path, Path::new(uri), scope);
                late_inherited_properties.extend(self.inherited_late_properties(Path::new(uri)));
                if let Value::Object(m, _) = base_val {
                    *base_obj = (*m).clone();
                }
                *super_members = Some(self.module_super_members(Path::new(uri), base_obj, false));
            } else if uri.starts_with("package://") {
                self.check_module_allowed(uri)?;
                let pkg = self.resolve_package(uri)?;
                self.note_package_base(uri, &pkg);
                if let PackageSource::Zip(zip_url, entry) = &pkg {
                    #[cfg(feature = "package-zip")]
                    {
                        let pkg_dir = self.extract_package_zip(zip_url)?;
                        let local_path = pkg_dir.join(entry);
                        self.check_not_self(module, path, &local_path, "amend")?;
                        let source = self.read_to_string_io(&local_path)?;
                        let name = local_path.display().to_string();
                        let tokens = lexer::lex_named(&source, &name)?;
                        let base_module = self.parse_registered(&tokens, &source, &name)?;
                        let base_val = self.eval_module_with_scope(
                            &base_module,
                            &local_path,
                            depth + 1,
                            Some(scope.clone()),
                            None,
                        )?;
                        self.layer_inherited_scope(module, path, &local_path, scope);
                        late_inherited_properties
                            .extend(self.inherited_late_properties(&local_path));
                        if let Value::Object(m, _) = base_val {
                            *base_obj = (*m).clone();
                        }
                        *super_members =
                            Some(self.module_super_members(&local_path, base_obj, false));
                    }
                    #[cfg(not(feature = "package-zip"))]
                    {
                        let _ = entry;
                        return Err(Error::Unsupported(format!(
                            "package zip imports require pklr's 'package-zip' feature: {zip_url}"
                        )));
                    }
                } else if let PackageSource::Direct { url, root } = &pkg {
                    self.check_not_self(module, path, Path::new(url.as_str()), "amend")?;
                    let source = self.fetch_direct_package_source(url, root)?;
                    let tokens = lexer::lex_named(&source, url)?;
                    let base_module = self.parse_registered(&tokens, &source, url)?;
                    let base_val = self.eval_module_with_scope(
                        &base_module,
                        Path::new(url.as_str()),
                        depth + 1,
                        Some(scope.clone()),
                        None,
                    )?;
                    self.layer_inherited_scope(module, path, Path::new(url.as_str()), scope);
                    late_inherited_properties
                        .extend(self.inherited_late_properties(Path::new(url.as_str())));
                    if let Value::Object(m, _) = base_val {
                        *base_obj = (*m).clone();
                    }
                    *super_members =
                        Some(self.module_super_members(Path::new(url.as_str()), base_obj, false));
                }
            } else if uri == "pkl:test" {
                inherit_stdlib_module("test", base_obj, scope);
            } else if !uri.starts_with("pkl:")
                && (!uri.contains("://") || uri.starts_with("file://"))
            {
                let amends_path = self.local_file_path(path, uri)?;
                if self.path_exists_io(&amends_path)? {
                    self.check_not_self(module, path, &amends_path, "amend")?;
                    let base_val =
                        self.eval_file_with_scope(&amends_path, depth + 1, Some(scope.clone()))?;
                    self.layer_inherited_scope(module, path, &amends_path, scope);
                    late_inherited_properties.extend(self.inherited_late_properties(&amends_path));
                    if let Value::Object(m, _) = &base_val {
                        self.bind_deferred_inherited_imports(
                            deferred_inherited_imports,
                            &amends_path,
                            &base_val,
                            scope,
                        )?;
                        *base_obj = (**m).clone();
                    }
                    *super_members = Some(self.module_super_members(&amends_path, base_obj, false));
                } else {
                    self.check_import_allowed(uri, &amends_path)?;
                    return Err(Error::ImportNotFound(amends_path.display().to_string()));
                }
            }
        }
        Ok(())
    }

    /// Bind the classes of the module `module` amends, which its evaluated
    /// value omits, and collect its non-local properties as late-bound.
    fn bind_amended_base_classes(
        &mut self,
        module: &Module,
        path: &Path,
        depth: usize,
        scope: &mut Scope,
        base: &mut ModuleBase,
    ) -> Result<()> {
        let ModuleBase {
            members: base_obj,
            late_properties: late_inherited_properties,
            super_members: _,
            super_name: _,
        } = base;
        // Inject class definitions from amends base into scope so the amending
        // module can reference them (e.g., `new Step { ... }`).
        // We re-parse the base module to find ClassDef entries, then evaluate
        // them directly (similar to extends handling), because eval_module strips
        // class definitions from its return value.
        // Also remove inherited class definitions from base_obj so they don't
        // appear in the amending module's data output.
        if let Some(amends_uri) = &module.amends {
            let resolved_amends = self.resolve_relative(path, amends_uri);
            let uri: &str = resolved_amends.as_deref().unwrap_or(amends_uri);
            if let Some((base_module, source_path)) = self.load_parsed_module(uri, path)? {
                let mut base_scope = scope.clone();
                base_scope.type_namespace =
                    Some(self.module_type_namespace(Path::new(&source_path)));
                self.bind_module_locals(Path::new(&source_path), &mut base_scope);
                for entry in base_module.body.iter() {
                    // A `local` class stays in the module that declares it.
                    if let Entry::ClassDef(name, class_mods, parent, body) = entry
                        && !class_mods.contains(&Modifier::Local)
                    {
                        let defaults = match self.eval_class_def(
                            name,
                            class_mods,
                            parent.as_deref(),
                            body,
                            &base_scope,
                            depth,
                        ) {
                            Ok(defaults) => defaults,
                            // Only a module that uses the class fails.
                            Err(Error::Eval(message)) => {
                                base_obj.shift_remove(name.as_str());
                                scope.poison(nm(name), message);
                                continue;
                            }
                            Err(error) => return Err(error),
                        };
                        scope.set(name, defaults.clone());
                        if depth == 0 {
                            base_obj.shift_remove(name.as_str());
                        } else {
                            base_obj.insert(
                                name.as_str().into(),
                                defaults.clone().declared_as_member(name),
                            );
                        }
                    }
                    // Extract converters from the base module's output block
                    // (the amending module inherits them; child overrides if present).
                    if let Entry::Property(prop) = entry
                        && &*prop.name == "output"
                        && depth == 0
                    {
                        self.extract_converters_from_ast(prop, scope, depth);
                    }
                    if let Entry::Property(prop) = entry
                        && !has_modifier(&prop.modifiers, Modifier::Local)
                        && &*prop.name != "output"
                        && !self
                            .inherited_late_properties(Path::new(&source_path))
                            .iter()
                            .any(|known| known.name == prop.name)
                    {
                        push_base_property(late_inherited_properties, prop);
                    }
                }
            }
            // Functions inherited from the base stay members, so `module.f`
            // and `this.f` reach them. They are dropped when the module is
            // rendered (see the end of this function).
        }
        Ok(())
    }

    /// Inherit the members, scope and late-bound properties of the module
    /// `module` extends.
    fn extend_base_module(
        &mut self,
        module: &Module,
        path: &Path,
        depth: usize,
        scope: &mut Scope,
        deferred_inherited_imports: &[(String, PathBuf)],
        base: &mut ModuleBase,
    ) -> Result<()> {
        let ModuleBase {
            members: base_obj,
            late_properties: late_inherited_properties,
            super_members,
            super_name,
        } = base;
        // Process extends: load base module, inherit all members and scope
        if let Some(extends_uri) = &module.extends {
            // A relative extends inside a remote module resolves against that URL.
            let resolved_extends = self.resolve_relative(path, extends_uri);
            let uri: &str = resolved_extends.as_deref().unwrap_or(extends_uri);
            if uri == "pkl:test" {
                inherit_stdlib_module("test", base_obj, scope);
                *super_members = Some(base_obj.clone());
            }
            if !uri.contains("://") || uri.starts_with("file://") {
                let extends_path = self.local_file_path(path, uri)?;
                if self.path_exists_io(&extends_path)? {
                    self.check_not_self(module, path, &extends_path, "extend")?;
                    let base_module = self.parse_file(&extends_path)?;
                    if base_module.amends.is_some() {
                        return Err(Error::eval(format!(
                            "Module `{}` cannot be extended or used as type because it amends another module.",
                            self.amended_module_name(&base_module, &extends_path)
                        )));
                    }
                    let ext_val =
                        self.eval_file_with_scope(&extends_path, depth + 1, Some(scope.clone()))?;
                    self.layer_inherited_scope(module, path, &extends_path, scope);
                    late_inherited_properties.extend(self.inherited_late_properties(&extends_path));
                    let name = extends_path.display().to_string();
                    let source = self.read_to_string_io(&extends_path)?;
                    let tokens = lexer::lex_named(&source, &name)?;
                    let ext_module = self.parse_registered(&tokens, &source, &name)?;
                    if !ext_module.annotations.iter().any(|annotation| {
                        matches!(
                            annotation.name.as_str(),
                            "pklr:module:Open" | "pklr:module:Abstract"
                        )
                    }) {
                        return Err(Error::eval(format!(
                            "Cannot extend non-open module `{}`.",
                            extends_path
                                .file_stem()
                                .unwrap_or_default()
                                .to_string_lossy()
                        )));
                    }
                    if let Value::Object(m, _) = &ext_val {
                        self.bind_deferred_inherited_imports(
                            deferred_inherited_imports,
                            &extends_path,
                            &ext_val,
                            scope,
                        )?;
                        *base_obj = (**m).clone();
                    }
                    let mut base_scope = scope.clone();
                    base_scope.type_namespace = Some(self.module_type_namespace(&extends_path));
                    self.bind_module_locals(&extends_path, &mut base_scope);
                    // Also evaluate the base module's scope (classes, locals) into our scope
                    // by re-processing its body entries
                    for entry in ext_module.body.iter() {
                        match entry {
                            // A `local` class stays in the module that declares it.
                            Entry::ClassDef(_, cls_mods, ..)
                                if cls_mods.contains(&Modifier::Local) => {}
                            Entry::ClassDef(cls_name, cls_mods, parent, body) => {
                                let defaults = self.eval_class_def(
                                    cls_name,
                                    cls_mods,
                                    parent.as_deref(),
                                    body,
                                    &base_scope,
                                    depth,
                                )?;
                                scope.set(cls_name, defaults.clone());
                                if depth == 0 {
                                    base_obj.shift_remove(cls_name.as_str());
                                } else {
                                    base_obj.insert(
                                        cls_name.as_str().into(),
                                        defaults.clone().declared_as_member(cls_name),
                                    );
                                }
                            }
                            // A `local` type alias stays in the module that declares it.
                            Entry::TypeAlias(name, ty, generic)
                                if !ext_module.local_type_aliases.contains(name.as_str()) =>
                            {
                                self.eval_type_alias(name, ty, generic.as_ref(), scope);
                            }
                            Entry::Property(prop) if &*prop.name == "output" && depth == 0 => {
                                self.extract_converters_from_ast(prop, scope, depth);
                            }
                            Entry::Property(prop)
                                if !has_modifier(&prop.modifiers, Modifier::Local)
                                    && &*prop.name != "output" =>
                            {
                                if !late_inherited_properties
                                    .iter()
                                    .any(|known| known.name == prop.name)
                                {
                                    push_base_property(late_inherited_properties, prop);
                                }
                                if let Ok(Some(value)) = self.eval_property(prop, scope, depth) {
                                    scope.set(&prop.name, value);
                                }
                            }
                            _ => {}
                        }
                    }
                    *super_members = Some(self.module_super_members(&extends_path, base_obj, true));
                    *super_name = Some(module_display_name(&base_module, &extends_path));
                } else if !uri.starts_with("pkl:") {
                    self.check_import_allowed(uri, &extends_path)?;
                    return Err(Error::ImportNotFound(extends_path.display().to_string()));
                }
            } else if uri.starts_with("https://") || uri.starts_with("http://") {
                self.check_not_self(module, path, Path::new(uri), "extend")?;
                let source = self.fetch_source(uri)?;
                let tokens = lexer::lex_named(&source, uri)?;
                let ext_module = self.parse_registered(&tokens, &source, uri)?;
                if ext_module.amends.is_some() {
                    return Err(Error::eval(format!(
                        "Module `{}` cannot be extended or used as type because it amends another module.",
                        self.amended_module_name(&ext_module, Path::new(uri))
                    )));
                }
                if !ext_module.annotations.iter().any(|annotation| {
                    matches!(
                        annotation.name.as_str(),
                        "pklr:module:Open" | "pklr:module:Abstract"
                    )
                }) {
                    return Err(Error::eval(format!(
                        "Cannot extend non-open module `{}`.",
                        Path::new(uri)
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                    )));
                }
                let ext_val = self.eval_module_with_scope(
                    &ext_module,
                    Path::new(uri),
                    depth + 1,
                    Some(scope.clone()),
                    None,
                )?;
                self.layer_inherited_scope(module, path, Path::new(uri), scope);
                late_inherited_properties.extend(self.inherited_late_properties(Path::new(uri)));
                if let Value::Object(m, _) = ext_val {
                    *base_obj = (*m).clone();
                }
                let mut base_scope = scope.clone();
                base_scope.type_namespace = Some(self.module_type_namespace(Path::new(uri)));
                self.bind_module_locals(Path::new(uri), &mut base_scope);
                // Inject class definitions from HTTP base into scope
                for entry in ext_module.body.iter() {
                    // A `local` class stays in the module that declares it.
                    if let Entry::ClassDef(cls_name, cls_mods, parent, body) = entry
                        && !cls_mods.contains(&Modifier::Local)
                    {
                        let defaults = self.eval_class_def(
                            cls_name,
                            cls_mods,
                            parent.as_deref(),
                            body,
                            &base_scope,
                            depth,
                        )?;
                        scope.set(cls_name, defaults.clone());
                        if depth == 0 {
                            base_obj.shift_remove(cls_name.as_str());
                        } else {
                            base_obj.insert(
                                cls_name.as_str().into(),
                                defaults.clone().declared_as_member(cls_name),
                            );
                        }
                    }
                    if let Entry::Property(prop) = entry
                        && !has_modifier(&prop.modifiers, Modifier::Local)
                        && &*prop.name != "output"
                    {
                        push_base_property(late_inherited_properties, prop);
                        if let Ok(Some(value)) = self.eval_property(prop, scope, depth) {
                            scope.set(&prop.name, value);
                        }
                    }
                }
                *super_members = Some(self.module_super_members(Path::new(uri), base_obj, true));
                *super_name = Some(module_display_name(&ext_module, Path::new(uri)));
            }
        }
        Ok(())
    }

    /// Bind the imports `module` reads in `scope`. Returns the imports of a
    /// module this one amends or extends, by alias and path: those bind once
    /// that base is evaluated.
    #[allow(clippy::too_many_arguments)]
    fn bind_imports(
        &mut self,
        module: &Module,
        path: &Path,
        depth: usize,
        evaluated_as_base: bool,
        scope: &mut Scope,
        referenced_imports: &HashSet<Name>,
        import_field_uses: &HashMap<String, ImportUse>,
        inherited_local_paths: &[PathBuf],
    ) -> Result<Vec<(String, PathBuf)>> {
        let mut deferred_inherited_imports = Vec::new();

        for import in &module.imports {
            self.bind_import(
                module,
                import,
                path,
                depth,
                evaluated_as_base,
                scope,
                referenced_imports,
                import_field_uses,
                inherited_local_paths,
                &mut deferred_inherited_imports,
            )
            .located(import.at.location())?;
        }
        Ok(deferred_inherited_imports)
    }

    #[allow(clippy::too_many_arguments)]
    fn bind_import(
        &mut self,
        module: &Module,
        import: &Import,
        path: &Path,
        depth: usize,
        evaluated_as_base: bool,
        scope: &mut Scope,
        referenced_imports: &HashSet<Name>,
        import_field_uses: &HashMap<String, ImportUse>,
        inherited_local_paths: &[PathBuf],
        deferred_inherited_imports: &mut Vec<(String, PathBuf)>,
    ) -> Result<()> {
        // A relative import inside a remote module resolves against that URL.
        let resolved_uri = self.resolve_relative(path, &import.uri);
        let uri: &str = resolved_uri.as_deref().unwrap_or(&import.uri);

        // Handle glob imports: import* "dir/*.pkl" as Alias
        if import.is_glob {
            let alias = import
                .alias
                .clone()
                .ok_or_else(|| Error::Eval("import* requires an alias".into()))?;
            if !referenced_imports.contains(alias.as_str()) {
                return Ok(());
            }

            // Code in other modules can read the alias without being analyzed
            // here: an amended or extended base reads it from this module's
            // scope, and a module amending or extending this one inherits it.
            let requested =
                if module.amends.is_none() && module.extends.is_none() && !evaluated_as_base {
                    glob_index_keys(import_field_uses, &alias)
                } else {
                    None
                };
            let mapping = self.eval_glob_import(uri, path, depth, requested.as_ref())?;
            scope.declare(alias, mapping);
            return Ok(());
        }

        if uri.starts_with("https://") || uri.starts_with("http://") {
            // HTTP import
            let alias = import
                .alias
                .clone()
                .or_else(|| remote_import_alias(uri))
                .unwrap_or_default();
            if !referenced_imports.contains(alias.as_str()) {
                return Ok(());
            }
            let requested = requested_fields_for_import(import_field_uses, &alias);
            let source = self.fetch_source(uri)?;
            let imported_val = {
                let tokens = lexer::lex_named(&source, uri)?;
                let imp_module = self.parse_registered(&tokens, &source, uri)?;
                self.eval_module_with_scope(
                    &imp_module,
                    Path::new(uri),
                    depth + 1,
                    None,
                    requested,
                )?
            };
            self.bind_import_type_aliases(
                scope,
                &alias,
                Path::new(uri),
                &imported_val,
                alias_use(module, evaluated_as_base, import_field_uses, &alias),
            );
            scope.declare(&alias, imported_val);
            scope.set_module_identity(alias, canonical_remote_module_identity(uri));
            return Ok(());
        }

        if uri.starts_with("package://") {
            self.check_module_allowed(uri)?;
            let pkg = self.resolve_package(uri)?;
            self.note_package_base(uri, &pkg);
            let alias = import
                .alias
                .clone()
                .or_else(|| remote_import_alias(uri))
                .unwrap_or_default();
            if !referenced_imports.contains(alias.as_str()) {
                return Ok(());
            }
            let requested = requested_fields_for_import(import_field_uses, &alias);
            // For zip packages, extract to temp dir and eval as local file
            if let PackageSource::Zip(zip_url, _) = &pkg {
                #[cfg(feature = "package-zip")]
                {
                    let pkg_dir = self.extract_package_zip(zip_url)?;
                    let fragment = uri.split_once('#').map(|(_, f)| f).unwrap_or("");
                    let file_path = fragment.strip_prefix('/').unwrap_or(fragment);
                    let local_path = pkg_dir.join(file_path);
                    let imported_val =
                        self.eval_file_with_requested_fields(&local_path, depth + 1, requested)?;
                    let identity = self.module_type_namespace(&local_path);
                    self.bind_import_type_aliases(
                        scope,
                        &alias,
                        &local_path,
                        &imported_val,
                        alias_use(module, evaluated_as_base, import_field_uses, &alias),
                    );
                    scope.declare(&alias, imported_val);
                    scope.set_module_identity(alias, identity);
                    return Ok(());
                }
                #[cfg(not(feature = "package-zip"))]
                {
                    return Err(Error::Unsupported(format!(
                        "package zip imports require pklr's 'package-zip' feature: {zip_url}"
                    )));
                }
            }
            let url = match &pkg {
                PackageSource::Direct { url, .. } => url.clone(),
                PackageSource::Zip(..) => unreachable!(),
            };
            let root = match &pkg {
                PackageSource::Direct { root, .. } => root,
                PackageSource::Zip(..) => unreachable!(),
            };
            let source = self.fetch_direct_package_source(&url, root)?;
            let imported_val = {
                let tokens = lexer::lex_named(&source, &url)?;
                let imp_module = self.parse_registered(&tokens, &source, &url)?;
                self.eval_module_with_scope(
                    &imp_module,
                    Path::new(&url),
                    depth + 1,
                    None,
                    requested,
                )?
            };
            self.bind_import_type_aliases(
                scope,
                &alias,
                Path::new(&url),
                &imported_val,
                alias_use(module, evaluated_as_base, import_field_uses, &alias),
            );
            scope.declare(&alias, imported_val);
            scope.set_module_identity(alias, url);
            return Ok(());
        }

        // Handle pkl: standard library imports
        if let Some(module_name) = uri.strip_prefix("pkl:") {
            let stdlib_val = self.stdlib_module(module_name, depth)?;
            let alias = import
                .alias
                .clone()
                .unwrap_or_else(|| module_name.to_string());
            if !referenced_imports.contains(alias.as_str()) {
                return Ok(());
            }
            scope.declare(alias.clone(), stdlib_val);
            // The binding records which standard library module it is, so
            // a type qualified through it (`base.Regex`) can be told from a
            // member of another value.
            scope.set_module_identity(alias, format!("pkl:{module_name}"));
            return Ok(());
        }

        // Skip other non-local imports
        if uri.contains("://") && !uri.starts_with("file://") {
            return Ok(());
        }

        // A `modulepath:` or reader import that is used is checked by its
        // URI before the module path or the reader is asked for it; one
        // that is not used is never looked up. A malformed URI is reported
        // either way.
        let path_alias = if self.is_path_scheme(uri) {
            let alias = path_scheme_import_alias(import.alias.as_deref(), uri)?;
            if !referenced_imports.contains(alias.as_str()) {
                return Ok(());
            }
            self.check_module_path_uri(uri)?;
            Some(alias)
        } else {
            None
        };
        let import_path = self.local_file_path(path, uri)?;
        let alias = path_alias
            .or_else(|| import.alias.clone())
            .unwrap_or_else(|| default_import_alias(&import_path));
        if !referenced_imports.contains(alias.as_str()) {
            // Unused imports are intentionally lazy: missing local paths are
            // reported only if the imported binding is actually referenced.
            return Ok(());
        }
        self.check_import_allowed(uri, &import_path)?;
        if !self.path_exists_io(&import_path)? {
            return Err(Error::ImportNotFound(import_path.display().to_string()));
        }
        let mut inherited_path = None;
        for candidate in inherited_local_paths {
            if self.same_local_path(candidate, &import_path)? {
                inherited_path = Some(candidate);
                break;
            }
        }
        if let Some(inherited_path) = inherited_path {
            deferred_inherited_imports.push((alias, inherited_path.clone()));
            return Ok(());
        }
        {
            let requested = requested_fields_for_import(import_field_uses, &alias);
            let imported_val =
                self.eval_file_with_requested_fields(&import_path, depth + 1, requested)?;
            let identity = self.module_type_namespace(&import_path);
            self.bind_import_type_aliases(
                scope,
                &alias,
                &import_path,
                &imported_val,
                alias_use(module, evaluated_as_base, import_field_uses, &alias),
            );
            scope.declare(&alias, imported_val);
            scope.set_module_identity(alias, identity);
        }
        Ok(())
    }
}

/// The name a local import binds when it has no `as` alias: the stem of the
/// file it resolves to.
fn default_import_alias(import_path: &Path) -> String {
    import_path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}

/// The name an import of the `modulepath:` or reader URI `uri` binds: its
/// `as` alias, or else the stem of the URI's decoded, normalized last path
/// segment, which is the file a resolved import is named by. A malformed URI
/// is an error whether or not the import has an alias; one that climbs out of
/// its root is named by its decoded last segment, and found to name nothing
/// only if it is used.
fn path_scheme_import_alias(alias: Option<&str>, uri: &str) -> Result<String> {
    let last = match super::loading::module_path_segments(uri) {
        Ok(mut segments) => segments.pop(),
        Err(Error::ImportNotFound(_)) => None,
        Err(error) => return Err(error),
    };
    if let Some(alias) = alias {
        return Ok(alias.to_string());
    }
    let last = last.unwrap_or_else(|| {
        let path = uri.split(['?', '#']).next().unwrap_or_default();
        let decoded = super::resource::percent_decode(path);
        decoded
            .rsplit('/')
            .find(|part| !part.is_empty())
            .unwrap_or_default()
            .to_string()
    });
    Ok(default_import_alias(Path::new(&last)))
}

/// The name an import without an `as` alias binds, for the URIs that are not
/// local files: an http(s) or package module is named by the last segment of
/// its path (of the fragment, for a package), a `pkl:` module by its name.
fn remote_import_alias(uri: &str) -> Option<String> {
    let last_segment = |path: &str| {
        let name = path.rsplit('/').next().unwrap_or(path);
        name.strip_suffix(".pkl").unwrap_or(path).to_string()
    };
    if uri.starts_with("https://") || uri.starts_with("http://") {
        Some(last_segment(uri))
    } else if uri.starts_with("package://") {
        let fragment = uri.split_once('#').map(|(_, f)| f).unwrap_or("");
        Some(last_segment(fragment.strip_prefix('/').unwrap_or(fragment)))
    } else {
        uri.strip_prefix("pkl:").map(str::to_string)
    }
}

/// Standard library types that are not annotation classes.
pub(super) const STDLIB_NON_ANNOTATION_TYPES: &[&str] = &[
    "Any",
    "Null",
    "Boolean",
    "Number",
    "Int",
    "Float",
    "String",
    "Duration",
    "DataSize",
    "Regex",
    "Object",
    "Dynamic",
    "Typed",
    "Listing",
    "Mapping",
    "List",
    "Set",
    "Map",
    "Pair",
    "IntSeq",
    "Function",
    "Function0",
    "Function1",
    "Function2",
    "Function3",
    "Function4",
    "Function5",
    "VarArgs",
    "Bytes",
    "Collection",
    "Module",
    "Class",
    "TypeAlias",
];

/// Check that each annotation on a module property names an annotation
/// class: a subclass of `Annotation`, not another class or a value.
/// The fields of the import `alias` that `module` reads, when that is all that
/// reads it. A module that amends, extends or is a base is read by code this
/// analysis does not see, so it gets every alias.
fn alias_use<'a>(
    module: &Module,
    evaluated_as_base: bool,
    uses: &'a HashMap<String, ImportUse>,
    alias: &str,
) -> Option<&'a HashSet<Name>> {
    if module.amends.is_some() || module.extends.is_some() || evaluated_as_base {
        return None;
    }
    match uses.get(alias) {
        Some(ImportUse::Fields(fields)) => Some(fields),
        _ => None,
    }
}

/// A member `name` of a module's scope, which may be dotted (`dep.Item`: a
/// member of an import).
#[inline(never)]
fn dotted_snapshot_value<'a>(values: &'a ScopeMap, name: &str) -> Option<&'a Value> {
    let (root, rest) = name.split_once('.')?;
    let mut value = values.get(root)?;
    for part in rest.split('.') {
        let Value::Object(members, _) = value else {
            return None;
        };
        value = members.get(part)?;
    }
    Some(value)
}

pub(super) fn check_module_annotations(module: &Module, scope: &Scope) -> Result<()> {
    let annotated = module
        .body
        .iter()
        .any(|entry| matches!(entry, Entry::Property(prop) if !prop.annotations.is_empty()));
    if !annotated {
        return Ok(());
    }
    let classes: HashMap<&str, Option<&str>> = module
        .body
        .iter()
        .filter_map(|entry| match entry {
            Entry::ClassDef(name, _, parent, _) => Some((name.as_str(), parent.as_deref())),
            _ => None,
        })
        .collect();
    let properties: HashSet<&str> = module
        .body
        .iter()
        .filter_map(|entry| match entry {
            Entry::Property(prop) => Some(prop.name.as_ref()),
            _ => None,
        })
        .collect();
    let resolve_alias = |name: &str| -> Option<String> {
        let mut current = name.to_string();
        let mut seen = HashSet::default();
        while let Some(ty) = scope.get_type_alias(&current) {
            match ty {
                crate::parser::TypeExpr::Named(target)
                    if !target.starts_with('*') && seen.insert(current.clone()) =>
                {
                    current = target.clone();
                }
                _ => return None,
            }
        }
        Some(current)
    };
    let is_annotation_class = |name: &str| {
        let mut current = name.to_string();
        for _ in 0..=classes.len() {
            match classes.get(current.as_str()) {
                Some(Some(parent)) => match resolve_alias(parent) {
                    Some(parent) => current = parent,
                    None => return false,
                },
                Some(None) => return false,
                None => return !STDLIB_NON_ANNOTATION_TYPES.contains(&current.as_str()),
            }
        }
        false
    };
    for entry in module.body.iter() {
        let Entry::Property(prop) = entry else {
            continue;
        };
        for annotation in &prop.annotations {
            if annotation.name.contains('.') {
                continue;
            }
            let Some(resolved) = resolve_alias(&annotation.name) else {
                return Err(Error::Eval("Expected an annotation class.".into()))
                    .located(annotation.name.location());
            };
            let name = resolved.as_str();
            if classes.contains_key(name) {
                if !is_annotation_class(name) {
                    return Err(Error::Eval("Expected an annotation class.".into()))
                        .located(annotation.name.location());
                }
                continue;
            }
            if scope.get_type_alias(name).is_some() {
                continue;
            }
            if annotation.name == name && properties.contains(name) {
                return Err(Error::eval(format!(
                    "Expected `{name}` to be a type, but it is not."
                )))
                .located(annotation.name.location());
            }
            match scope.get(name) {
                Some(Value::String(marker)) if &**marker == name => {
                    if name != "Annotation" && STDLIB_NON_ANNOTATION_TYPES.contains(&name) {
                        return Err(Error::Eval("Expected an annotation class.".into()))
                            .located(annotation.name.location());
                    }
                }
                Some(Value::Object(_, Some(source)))
                    if source.type_name.as_deref() == Some(name) => {}
                Some(_) => {
                    return Err(Error::eval(format!(
                        "Expected `{name}` to be a type, but it is not."
                    )))
                    .located(annotation.name.location());
                }
                None if STDLIB_NON_ANNOTATION_TYPES.contains(&name) => {
                    return Err(Error::Eval("Expected an annotation class.".into()))
                        .located(annotation.name.location());
                }
                None => {}
            }
        }
    }
    Ok(())
}

/// Make standard-library module members available through both the module
/// object and bare names in a module that amends or extends it.
pub(super) fn inherit_stdlib_module(name: &str, base_obj: &mut ObjectMap, scope: &mut Scope) {
    if let Value::Object(members, _) = stdlib_module(name) {
        for (member, value) in members.iter() {
            base_obj.insert(member.clone(), value.clone());
            scope.set(member, value.clone());
        }
    }
}

/// Whether re-evaluating a late-bound property reproduced `old`.
///
/// Cheap and conservative: a lambda or an object that carries its definition
/// scope only counts as unchanged when it is the very same allocation, since
/// comparing the scopes they capture is as costly as the evaluation itself.
/// A false "changed" only costs another pass.
pub(super) fn settled_eq(old: Option<&Value>, new: Option<&Value>) -> bool {
    match (old, new) {
        (None, None) => true,
        (Some(old), Some(new)) => match (old, new) {
            (Value::Object(left, left_source), Value::Object(right, right_source)) => {
                let same_source = match (left_source, right_source) {
                    (None, None) => true,
                    (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                    _ => false,
                };
                same_source
                    && (Arc::ptr_eq(left, right)
                        || (left.len() == right.len()
                            && left.iter().zip(right.iter()).all(
                                |((left_key, left_value), (right_key, right_value))| {
                                    left_key == right_key
                                        && settled_eq(Some(left_value), Some(right_value))
                                },
                            )))
            }
            (Value::List(left), Value::List(right)) => {
                left.kind() == right.kind()
                    && left.len() == right.len()
                    && left
                        .iter()
                        .zip(right.iter())
                        .all(|(left, right)| settled_eq(Some(left), Some(right)))
            }
            (Value::Float(left), Value::Float(right)) => left.to_bits() == right.to_bits(),
            (Value::Lambda(..), _) | (_, Value::Lambda(..)) => false,
            _ => old == new,
        },
        _ => false,
    }
}

/// The source that names a module's class, so `module.getClass()` can tell
/// which module the value is.
pub(super) fn module_binding_source(name: &str, namespace: &str) -> Arc<ObjectSource> {
    module_source(Some(stdlib::module_class_identity(name, namespace)))
}

/// The names of the module's `hidden` properties: its own, and those of the
/// modules it amends or extends, which stay hidden when it replaces them.
fn hidden_member_names(body: &Body, inherited: &[Arc<Property>]) -> HashSet<Name> {
    let own = body.iter().filter_map(|entry| match entry {
        Entry::Property(prop) if !has_modifier(&prop.modifiers, Modifier::Local) => Some(prop),
        _ => None,
    });
    own.chain(inherited)
        .filter(|prop| has_modifier(&prop.modifiers, Modifier::Hidden))
        .map(|prop| prop.name.clone())
        .collect()
}

/// The source of what `module` names inside a module with these `hidden`
/// members: none when it has none.
fn module_binding_hiding(names: &HashSet<Name>) -> Option<Arc<ObjectSource>> {
    if names.is_empty() {
        return None;
    }
    let mut source = Arc::unwrap_or_clone(module_source(None));
    source.hidden_members = Some(Arc::new(HiddenMembers {
        names: names.clone(),
        is_binding: true,
    }));
    Some(Arc::new(source))
}

/// What `module` names once the module of `scope` holds `members`.
fn module_snapshot(scope: &Scope, members: &Arc<ObjectMap>) -> Value {
    let source = match scope.get("module") {
        Some(Value::Object(_, source)) => source.clone(),
        _ => None,
    };
    Value::Object(Arc::clone(members), source)
}

pub(super) fn module_source(type_identity: Option<String>) -> Arc<ObjectSource> {
    Arc::new(ObjectSource {
        entries: Vec::new().into(),
        captured: SourceScope::default(),
        body_members: HashSet::default(),
        is_open: true,
        is_abstract: false,
        type_name: None,
        type_identity,
        parent_type_names: Vec::new(),
        parent_type_identities: Vec::new(),
        entry_scopes: Vec::new(),
        evaluated_properties: Vec::new(),
        entry_names: None,
        elements: Vec::new(),
        mapping_value_types: Vec::new(),
        deprecated: IndexMap::new(),
        declared_as: None,
        poisoned_members: None,
        module_annotations: None,
        kind: ObjectKind::Object,
        is_parsed_json: false,
        is_module: true,
        hidden_members: None,
        prototype: None,
    })
}

#[cfg(test)]
thread_local! {
    /// How many times the late-binding passes called `same_data`, on this thread.
    static SAME_DATA_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn same_data_counted(old: &Value, new: &Value) -> bool {
    #[cfg(test)]
    SAME_DATA_CHECKS.with(|checks| checks.set(checks.get() + 1));
    old.same_data(new)
}

/// How the values a late-binding pass produced compare with the ones they
/// replace, the largest over all of them.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Change {
    /// Each value is one `settled_eq` accepts.
    None,
    /// Each value is the same data, but one holds an object or lambda made
    /// anew, which captured the scope as it now stands.
    Capture,
    /// A value is different data.
    Data,
}

impl Change {
    /// The larger of `self` and how `new` compares with `old`. Only a value
    /// that holds an object, list or lambda can be the same data without being
    /// one `settled_eq` accepts, so a scalar that differs is different data
    /// at once. `same_data` is only called if `can_stop` says a quiet pass
    /// could end the loop.
    fn then(self, old: Option<&Value>, new: &Value, can_stop: impl Fn() -> bool) -> Self {
        if self == Self::Data {
            return self;
        }
        let this = if settled_eq(old, Some(new)) {
            Self::None
        } else if matches!(new, Value::Object(..) | Value::List(_) | Value::Lambda(..))
            && old.is_some_and(|old| can_stop() && same_data_counted(old, new))
        {
            Self::Capture
        } else {
            Self::Data
        };
        self.max(this)
    }
}

pub(super) fn stdlib_module(name: &str) -> Value {
    if let Some(module) = stdlib::module(name) {
        return module;
    }
    let mut map = ObjectMap::default();
    if name == "base" {
        map.insert("Regex".into(), Value::String("Regex".into()));
    }
    if name == "test" {
        for (method, builtin) in [("catch", TEST_CATCH), ("catchOrNull", TEST_CATCH_OR_NULL)] {
            map.insert(
                crate::parser::method_key(method).into(),
                builtin_function(builtin, &["fun"]),
            );
        }
    }
    // The classes of `pkl:base` are not members of its object, which says what
    // it is for a read of one.
    let source = (name == "base").then(|| module_binding_source("pkl.base", "pkl:base"));
    Value::Object(Arc::new(map), source)
}

/// Late-binding passes re-evaluate every inherited property. They must stop
/// once the values settle, not run once per inherited property.
#[cfg(all(test, feature = "native-io"))]
mod late_binding_pass_tests {
    use super::{Entry, Evaluator, Property, forward_reference_chain};

    /// How many properties the template declares.
    const PROPERTIES: usize = 60;

    /// A pass per property over `PROPERTIES` properties takes more than
    /// `PROPERTIES` passes; settling takes a few.
    const MAX_PASSES: usize = PROPERTIES / 4;

    /// A directory of modules, removed when dropped.
    struct Modules(std::path::PathBuf);

    impl Drop for Modules {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Evaluate `Child.pkl` from the modules in `files`, and return the result
    /// with the number of late-binding passes it ran.
    fn try_evaluate_modules(
        files: &[(&str, &str)],
    ) -> (Result<serde_json::Value, crate::Error>, usize) {
        let dir = Modules(std::env::temp_dir().join(format!(
            "pklr-late-passes-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        )));
        std::fs::create_dir_all(&dir.0).unwrap();
        for (name, source) in files {
            std::fs::write(dir.0.join(name), source).unwrap();
        }
        let mut evaluator = Evaluator::default();
        let value = evaluator.eval_file(&dir.0.join("Child.pkl"));
        (
            value.map(|value| value.to_json()),
            evaluator.late_passes_run,
        )
    }

    /// [`try_evaluate_modules`] for modules that evaluate.
    fn evaluate_modules(files: &[(&str, &str)]) -> (serde_json::Value, usize) {
        let (value, passes) = try_evaluate_modules(files);
        (value.unwrap(), passes)
    }

    /// Evaluate `Child.pkl`, which amends `Template.pkl`.
    fn evaluate_amendment(template: &str, child: &str) -> (serde_json::Value, usize) {
        evaluate_modules(&[("Template.pkl", template), ("Child.pkl", child)])
    }

    #[test]
    fn amending_module_does_not_run_a_pass_per_inherited_property() {
        // `base`, then `p1 = base + 1`, `p2 = p1 + 1`, and so on.
        let mut template = String::from("base = 1\n");
        for n in 1..=PROPERTIES {
            let previous = if n == 1 {
                "base".to_string()
            } else {
                format!("p{}", n - 1)
            };
            template.push_str(&format!("p{n} = {previous} + 1\n"));
        }
        let (json, passes) = evaluate_amendment(&template, "amends \"Template.pkl\"\nbase = 10\n");

        assert_eq!(json[format!("p{PROPERTIES}")], 10 + PROPERTIES);
        assert!(
            passes <= MAX_PASSES,
            "{passes} late-binding passes for {PROPERTIES} properties (at most {MAX_PASSES} expected)"
        );
    }

    /// A template of objects and a lambda, which keep the scope they were made
    /// in and so are never the same allocation twice, settles in a few passes
    /// as one of plain values does.
    #[test]
    fn amending_a_template_of_objects_does_not_run_a_pass_per_property() {
        let mut template = String::from("base = 1\nadd = (x) -> x + base\n");
        for n in 1..=PROPERTIES {
            template.push_str(&format!(
                "o{n} = new {{ v = base; w = add.apply({n}); items = new Listing {{ base }} }}\n"
            ));
        }
        let (json, passes) = evaluate_amendment(&template, "amends \"Template.pkl\"\nbase = 10\n");

        assert_eq!(json[format!("o{PROPERTIES}")]["v"], 10);
        assert_eq!(json[format!("o{PROPERTIES}")]["w"], 10 + PROPERTIES);
        assert_eq!(json["o1"]["items"][0], 10);
        assert!(
            passes <= MAX_PASSES,
            "{passes} late-binding passes for {PROPERTIES} objects (at most {MAX_PASSES} expected)"
        );
    }

    /// The same, where a module between them amends each object, so that the
    /// amendments are late-bound too, and the last module overrides what the
    /// objects read.
    #[test]
    fn amending_amended_objects_does_not_run_a_pass_per_property() {
        let mut template = String::from("base = 1\n");
        let mut middle = String::from("amends \"Template.pkl\"\n");
        for n in 1..=PROPERTIES {
            template.push_str(&format!("o{n} = new {{ a = {n}; b = base }}\n"));
            middle.push_str(&format!("o{n} {{ a = {} }}\n", n + 1));
        }
        let (json, passes) = evaluate_modules(&[
            ("Template.pkl", &template),
            ("Middle.pkl", &middle),
            ("Child.pkl", "amends \"Middle.pkl\"\nbase = 10\n"),
        ]);

        assert_eq!(json[format!("o{PROPERTIES}")]["a"], PROPERTIES + 1);
        assert_eq!(json[format!("o{PROPERTIES}")]["b"], 10);
        assert_eq!(json["o1"]["b"], 10);
        assert!(
            passes <= 2 * MAX_PASSES,
            "{passes} late-binding passes for {PROPERTIES} amended objects"
        );
    }

    /// `x0 = x1`, `x1 = x2`, and so on to `x{reads} = 1`, with an unrelated
    /// `w` for the amending module to override, so no value ever changes.
    fn chain_of_reads(reads: usize) -> String {
        let mut template = String::new();
        for n in 0..reads {
            template.push_str(&format!("x{n} = x{}\n", n + 1));
        }
        template.push_str(&format!("x{reads} = 1\nw = 0\n"));
        template
    }

    /// The same chain, of objects: each is made anew by every pass, capturing
    /// the scope as it then stands.
    fn chain_of_objects(reads: usize) -> String {
        let mut template = String::new();
        for n in 0..reads {
            template.push_str(&format!("x{n} = new {{ v = x{}.v }}\n", n + 1));
        }
        template.push_str(&format!("x{reads} = new {{ v = 1 }}\nw = 0\n"));
        template
    }

    /// A chain of lambdas that each read the whole module, `f1` to `f{n}`.
    fn chain_of_lambdas_reading_the_module(n: usize) -> String {
        let mut template = String::from("res = f1.apply(1)\n");
        for k in 1..n {
            template.push_str(&format!(
                "hidden f{k} = (x) -> module.f{}.apply(x)\n",
                k + 1
            ));
        }
        template.push_str(&format!("hidden f{n} = (x) -> x + 1\n"));
        template
    }

    /// Where the chain of forward references plus the margin is as long as
    /// the passes can run, no run of quiet passes can end them, so only
    /// `settled_eq` can. The lambdas here capture the module and are never
    /// reproduced, so every pass runs, as on a build without the quiet-pass
    /// rule, and `same_data` is not called, which would walk everything
    /// each captured scope holds on every pass.
    #[test]
    fn a_chain_no_quiet_pass_can_end_never_compares_by_data() {
        // The 30 nested lambda calls need more than a default test thread's
        // stack in a debug build, so run on a roomier one.
        std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(|| {
                let child = "amends \"Template.pkl\"\n";
                let (json, passes) =
                    evaluate_amendment(&chain_of_lambdas_reading_the_module(26), child);
                assert_eq!(json["res"], 2);
                // The template's own pass and pass 0 of the amending module, then
                // a pass for each of the inherited properties, and one more.
                assert_eq!(passes, 2 + 27, "every pass runs");
                assert_eq!(super::SAME_DATA_CHECKS.with(std::cell::Cell::get), 0);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// The chain and the margin as long as the passes, to the pass: the last
    /// quiet pass would be the last pass, so nothing is compared either. Six
    /// properties, a chain of four reads and two passes of margin.
    #[test]
    fn a_chain_exactly_as_long_as_the_passes_is_never_compared_by_data() {
        let child = "amends \"Template.pkl\"\nw = 5\n";
        let (_, passes) = evaluate_amendment(&chain_of_objects(4), child);
        assert_eq!(passes, 1 + 1 + 6, "every pass runs");
        assert_eq!(super::SAME_DATA_CHECKS.with(std::cell::Cell::get), 0);
    }

    /// The guard above must not turn the comparison off where it can end the
    /// passes: a chain of four reads and the margin are fewer passes than
    /// the template has properties.
    #[test]
    fn a_chain_a_quiet_pass_can_end_is_compared_by_data() {
        let child = "amends \"Template.pkl\"\nw = 5\n";
        let mut template = chain_of_objects(4);
        for n in 0..8 {
            template.push_str(&format!("y{n} = {n}\n"));
        }
        let (_, passes) = evaluate_amendment(&template, child);
        assert!(passes < 2 * 6, "{passes} passes");
        assert!(super::SAME_DATA_CHECKS.with(std::cell::Cell::get) > 0);
    }

    /// The same chain, of objects that differ from one pass to the next only
    /// in their bare elements, which are not in the member map: each holds
    /// the elements of the next, and the last holds `base`.
    fn chain_of_elements(reads: usize) -> String {
        let mut template = String::from("base = 1\n");
        for n in 0..reads {
            template.push_str(&format!(
                "x{n} = new Dynamic {{ w{n} = 0; ...x{} }}\n",
                n + 1
            ));
        }
        template.push_str(&format!(
            "x{reads} = new Dynamic {{ w{reads} = 0; base }}\n"
        ));
        template
    }

    /// A change that shows only in the elements of an object is a change, and
    /// keeps the passes running as one in a member does.
    #[test]
    fn a_change_only_in_elements_restarts_the_quiet_count() {
        let child = "amends \"Template.pkl\"\nbase = 10\n";
        let (_, short) = evaluate_amendment(&chain_of_elements(3), child);
        let (_, long) = evaluate_amendment(&chain_of_elements(9), child);
        // The template's own pass and pass 0, then the passes the last change
        // takes to arrive (one per link, as the elements travel the chain)
        // and the quiet ones that follow it: the chain and the margin.
        assert_eq!((short, long), (7, 13));
    }

    /// Values that every pass reproduces end the passes at the first that
    /// changes nothing, however long the chain: that pass would be repeated.
    /// Counted: the template's own pass and pass 0 of the amending module.
    #[test]
    fn reproduced_values_end_the_passes_at_the_first_that_changes_nothing() {
        let child = "amends \"Template.pkl\"\nw = 5\n";
        let (_, short) = evaluate_amendment(&chain_of_reads(0), child);
        let (_, long) = evaluate_amendment(&chain_of_reads(40), child);
        assert_eq!((short, long), (2, 2));
    }

    /// Readers of the whole module read every property, and two of them read
    /// each other. That must not keep the passes of a template of plain values
    /// running: nothing in it captures a scope.
    #[test]
    fn readers_of_the_module_do_not_keep_plain_values_from_settling() {
        let mut template = String::from("base = 1\n");
        for n in 0..PROPERTIES {
            template.push_str(&format!("p{n} = base + {n}\n"));
        }
        template.push_str("hidden m0 = module.base\nhidden m1 = this.base\n");
        let (json, passes) = evaluate_amendment(&template, "amends \"Template.pkl\"\nbase = 10\n");
        assert_eq!(json["p0"], 10);
        assert!(passes <= 3, "{passes} late-binding passes");
    }

    /// Passes that change nothing the data shows still run until more of them
    /// than the longest chain of forward references have passed, and that is
    /// what carries a change through a capture that lags behind. Counted: the
    /// template's own pass, pass 0 of the amending module, a pass for each
    /// of the four reads in the chain, and two quiet passes beyond it.
    #[test]
    fn quiet_passes_run_past_the_longest_forward_chain() {
        let child = "amends \"Template.pkl\"\nw = 5\n";
        // Properties enough that the passes are not capped by their number.
        let with_filler = |mut template: String| {
            for n in 0..12 {
                template.push_str(&format!("y{n} = {n}\n"));
            }
            template
        };
        let (_, without_reads) = evaluate_amendment(&with_filler(chain_of_objects(0)), child);
        let (_, with_reads) = evaluate_amendment(&with_filler(chain_of_objects(4)), child);
        assert_eq!((without_reads, with_reads), (1 + 1 + 2, 1 + 1 + 4 + 2));
    }

    /// A pass that fails and changes nothing is not repeated: errors are only
    /// reported on the last pass, so the passes go straight to it. Counted: the
    /// template's pass, pass 0 and the quiet passes of the amending module
    /// (two beyond a chain of none), and the last.
    #[test]
    fn a_settled_pass_that_still_fails_goes_straight_to_the_last() {
        let mut template = String::from("base = 1\nbad = base + throw(\"boom\")\n");
        for n in 0..PROPERTIES {
            template.push_str(&format!("o{n} = new {{ v = {n} }}\n"));
        }
        let (result, passes) = try_evaluate_modules(&[
            ("Template.pkl", &template),
            ("Child.pkl", "amends \"Template.pkl\"\nbase = 2\n"),
        ]);
        let message = result.unwrap_err().to_string();
        assert!(message.contains("boom"), "{message}");
        assert!(passes <= MAX_PASSES, "{passes} late-binding passes");
    }

    /// An override in the amending module ends a chain of reads: what it reads
    /// is not the template's property any more.
    #[test]
    fn an_overridden_property_ends_the_chain_of_reads() {
        let template = chain_of_objects(4);
        let (_, kept) = evaluate_amendment(&template, "amends \"Template.pkl\"\nw = 5\n");
        let (_, cut) = evaluate_amendment(
            &template,
            "amends \"Template.pkl\"\nw = 5\nx2 = new { v = 7 }\n",
        );
        assert!(
            cut < kept,
            "{cut} passes with the chain cut, {kept} without"
        );
    }

    /// A change can arrive after quiet passes. Each `o{n}` reads the next
    /// through an object it amends, which keeps the scope it was made in, so
    /// an override of `base` reaches `res` one capture per link without any
    /// value showing it on the way. Pass 3 changes `res` after passes 1 and 2
    /// found nothing different; the quiet passes are counted again from it,
    /// and six follow it: the chain of four forward references, and the
    /// margin of two. Dropping the reset ends the passes before `res` is right.
    #[test]
    fn a_change_after_quiet_passes_restarts_the_count() {
        let mut template = String::from("res = (o1) { go = true }.v\n");
        for n in 1..6 {
            template.push_str(&format!(
                "o{n} = new {{ go = false; v = if (go) (o{}) {{ go = true }}.v else 0 }}\n",
                n + 1
            ));
        }
        template
            .push_str("o6 = new { go = false; v = if (go) r else 0 }\nbase = 1\nr = base + 1\n");
        let (json, passes) = evaluate_amendment(&template, "amends \"Template.pkl\"\nbase = 10\n");
        assert_eq!(json["res"], 11);
        // The template's pass, and passes 0 to 9 of the amending module.
        assert_eq!(passes, 1 + 10);
    }

    /// The longest chain among the properties of `source`, listed `times`
    /// times in a row as an amending module lists those it inherits.
    fn longest_chain_listed(source: &str, times: usize) -> usize {
        let tokens = crate::lexer::lex(source).unwrap();
        let module = crate::parser::parse(&tokens).unwrap();
        let once: Vec<&Property> = module
            .body
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(prop) => Some(&**prop),
                _ => None,
            })
            .collect();
        let late: Vec<&Property> = (0..times).flat_map(|_| once.iter().copied()).collect();
        forward_reference_chain(&late)
    }

    fn longest_chain(source: &str) -> usize {
        longest_chain_listed(source, 1)
    }

    fn references(source: &str) -> Vec<String> {
        let tokens = crate::lexer::lex(source).unwrap();
        let module = crate::parser::parse(&tokens).unwrap();
        let Some(Entry::Property(prop)) = module.body.first() else {
            panic!("expected a property");
        };
        let mut names: Vec<String> = super::property_reference_names(prop)
            .iter()
            .map(|name| name.to_string())
            .collect();
        names.sort();
        names
    }

    /// A read by computed key names the module it indexes, so the chain does
    /// not need to treat `DYNAMIC_SIBLING_REF` itself as a read of everything.
    #[test]
    fn a_read_by_computed_key_names_the_module_it_reads_through() {
        for source in [
            "m = module[\"B\".toLowerCase()]\n",
            "m = this[\"B\".toLowerCase()]\n",
            "local m = module\n",
            "local m = this\n",
        ] {
            let names = references(source);
            assert!(
                names.iter().any(|name| name == "module" || name == "this"),
                "{source:?} references only {names:?}"
            );
        }
    }

    /// Which earlier copy of a property a later one reads changes how many
    /// forward references stand in its way: `b` reads the copy of `d` just
    /// before it, whose own read of `a` is not forward, and not the first.
    #[test]
    fn a_property_reads_the_latest_earlier_copy_of_what_it_reads() {
        let source = "d = a\nc = b + d\nb = d\na = 1\n";
        assert_eq!(longest_chain_listed(source, 2), 1);
    }

    #[test]
    fn properties_declared_after_what_they_read_have_no_forward_chain() {
        assert_eq!(longest_chain("a = 1\nb = a\nc = b + a\n"), 0);
    }

    #[test]
    fn each_read_of_a_later_property_adds_one_to_the_chain() {
        assert_eq!(longest_chain("c = b\nb = a\na = 1\n"), 2);
        assert_eq!(longest_chain("c = b\nb = 1\na = 1\n"), 1);
        assert_eq!(longest_chain("c = a\nb = a\na = 1\n"), 1);
    }

    #[test]
    fn a_property_that_reads_the_module_reads_every_other_property() {
        assert_eq!(longest_chain("m = module\nb = 1\n"), 1);
        assert_eq!(longest_chain("m = module\nb = a\na = 1\n"), 2);
        assert_eq!(longest_chain("b = 1\nm = module\n"), 0);
        assert_eq!(longest_chain("m = this\nb = 1\n"), 1);
    }

    #[test]
    fn a_property_that_reads_a_computed_key_reads_every_other_property() {
        assert_eq!(longest_chain("m = module[\"B\".toLowerCase()]\nb = 1\n"), 1);
    }

    #[test]
    fn properties_that_read_each_other_have_the_longest_possible_chain() {
        assert_eq!(longest_chain("a = b\nb = a\nc = 1\n"), 3);
    }

    #[test]
    fn a_property_that_reads_itself_has_the_longest_possible_chain() {
        assert_eq!(longest_chain("f = (x) -> f.apply(x)\nb = 1\n"), 2);
    }

    #[test]
    fn a_property_that_reads_through_outer_reads_every_other_property() {
        assert_eq!(longest_chain("o = new { v = outer.x }\nx = 1\n"), 1);
        assert_eq!(longest_chain("o = new { v = 1 }\nx = 1\n"), 0);
    }
}

/// Whether `body`, or a module of `nearer`, declares a class or alias with a
/// name `ty` uses.
fn redeclares_a_type(
    ty: &crate::parser::TypeExpr,
    body: &Body,
    nearer: &[(Arc<Module>, PathBuf)],
) -> bool {
    let mut names = None;
    std::iter::once(body)
        .chain(nearer.iter().map(|(module, _)| &module.body))
        .flat_map(|body| body.iter())
        .any(|entry| match entry {
            Entry::ClassDef(name, ..) | Entry::TypeAlias(name, ..) => names
                .get_or_insert_with(|| super::analysis::type_reference_names(ty))
                .contains(name.as_str()),
            _ => false,
        })
}

/// Whether `prop` reads what it amends (`super.a + 1`), which is not what it
/// made before.
fn reads_parent(prop: &Property) -> bool {
    property_reference_names(prop).contains("super")
}

/// Whether the body of `prop` reads the member it makes by its bare name. A
/// member of the body with that name is what the body reads instead.
fn reads_itself(prop: &Property) -> bool {
    property_reference_names(prop).contains(&prop.name)
        && !prop.body.as_ref().is_some_and(|body| {
            body.iter()
                .any(|entry| matches!(entry, Entry::Property(own) if own.name == prop.name))
        })
}

/// Whether `module`, or a module of `nearer`, declares or imports something
/// under a name that `ty` reaches in the modules of `declaring`, directly or
/// through their type aliases.
fn redeclares_a_reached_type(
    ty: &crate::parser::TypeExpr,
    module: &Module,
    nearer: &[(Arc<Module>, PathBuf)],
    declaring: &[(Arc<Module>, PathBuf)],
) -> bool {
    let mut names = super::analysis::type_reference_names(&without_default_marks(ty));
    loop {
        let before = names.len();
        for (base, _) in declaring {
            for entry in base.body.iter() {
                if let Entry::TypeAlias(name, target, ..) = entry
                    && names.contains(name.as_str())
                {
                    names.extend(super::analysis::type_reference_names(
                        &without_default_marks(target),
                    ));
                }
            }
        }
        if names.len() == before {
            break;
        }
    }
    std::iter::once(module)
        .chain(nearer.iter().map(|(module, _)| &**module))
        .any(|module| {
            module.body.iter().any(|entry| {
                matches!(entry, Entry::ClassDef(name, ..) | Entry::TypeAlias(name, ..)
                    if names.contains(name.as_str()))
            }) || module.imports.iter().any(|import| {
                let name = import.alias.as_deref().unwrap_or_else(|| {
                    let file = import.uri.rsplit(['/', ':']).next().unwrap_or(&import.uri);
                    file.strip_suffix(".pkl").unwrap_or(file)
                });
                names.contains(name)
            })
        })
}

/// `scope` with each name of `classes` standing for that class.
#[cold]
fn with_base_classes(scope: &Scope, classes: &[(String, Value)]) -> Scope {
    let mut scope = scope.child();
    for (name, class) in classes {
        // `new` looks the class up as a value, a type as an alias first.
        scope.set(name, class.clone());
        let unshadowed = alias_class_key(name);
        scope.set(&unshadowed, class.clone());
        scope.set_type_alias(name.as_str(), crate::parser::TypeExpr::Named(unshadowed));
    }
    scope
}

/// Keep `classes`, which the inherited `prop` names, with its expression: this
/// module and those further down can evaluate it where the names stand for
/// something else. A body becomes a value if it is the `whole` member.
#[cold]
fn bind_base_classes(prop: &mut Arc<Property>, classes: &[(String, Value)], whole: bool) {
    fn bind(expr: &Expr, bindings: &LocalBindings) -> Expr {
        match expr {
            // Each body that makes the member stays a layer of its own.
            Expr::Binop(BinOp::Add, left, right)
                if super::entries::overlay_bodies(expr).is_some() =>
            {
                Expr::Binop(
                    BinOp::Add,
                    ExprBox::new(bind(left, bindings)),
                    ExprBox::new(bind(right, bindings)),
                )
            }
            _ => Expr::TemplateLocals(bindings.clone(), ExprBox::new(expr.clone())),
        }
    }
    let bindings: Vec<(Name, Value)> = classes
        .iter()
        .flat_map(|(name, class)| {
            [
                (nm(name), class.clone()),
                (nm(alias_class_key(name)), class.clone()),
            ]
        })
        .collect();
    let bindings = LocalBindings(Arc::new(bindings));
    let value = match (&prop.value, &prop.body, &prop.type_ann) {
        (Some(value), ..) => bind(value, &bindings),
        (None, Some(body), None) if whole => {
            bind(&Expr::New(None, body.clone(), Vec::new()), &bindings)
        }
        (None, Some(body), _) => {
            let body = super::amend::bind_classes_in_body(body, &bindings.0);
            *prop = Arc::new(Property {
                body: Some(body),
                ..(**prop).clone()
            });
            return;
        }
        _ => return,
    };
    *prop = Arc::new(Property {
        value: Some(value),
        body: None,
        ..(**prop).clone()
    });
}

/// Whether the inherited property `name` reads, directly or through other
/// inherited ones, a member `body` assigns, so its value here can differ from
/// the one it had in its own module.
fn reads_overridden_member(name: &str, inherited: &[Arc<Property>], body: &Body) -> bool {
    let mut reached: Vec<Name> = vec![name.into()];
    let mut next = 0;
    while let Some(member) = reached.get(next).cloned() {
        next += 1;
        for prop in inherited.iter().filter(|prop| prop.name == member) {
            for read in property_reference_names(prop) {
                if &*read == DYNAMIC_SIBLING_REF
                    || body.iter().any(|entry| {
                        matches!(entry, Entry::Property(own) if own.name == read
                            && !has_modifier(&own.modifiers, Modifier::Local))
                    })
                {
                    return true;
                }
                if !reached.contains(&read) {
                    reached.push(read);
                }
            }
        }
    }
    false
}

/// `prop`, which replaces the inherited `base`, with what it keeps of that
/// declaration for the modules that inherit it in turn: its type and being
/// `hidden`.
fn keep_declaration(base: &Property, prop: Arc<Property>) -> Arc<Property> {
    let type_ann = base.type_ann.as_ref().filter(|_| prop.type_ann.is_none());
    let hidden = has_modifier(&base.modifiers, Modifier::Hidden)
        && !has_modifier(&prop.modifiers, Modifier::Hidden);
    if prop.is_method || (type_ann.is_none() && !hidden) {
        return prop;
    }
    let mut kept = Arc::unwrap_or_clone(prop);
    if let Some(ty) = type_ann {
        kept.type_ann = Some(ty.clone());
    }
    if hidden {
        kept.modifiers.push(Modifier::Hidden);
    }
    Arc::new(kept)
}

/// Whether a body can amend `value` as an object: not a function, whose result
/// it amends, nor a value of an external class.
fn is_amendable(value: &Value) -> bool {
    match value {
        Value::Object(..) => true,
        Value::List(items) => matches!(items.kind(), ListKind::Listing | ListKind::Dynamic),
        _ => false,
    }
}

/// `foo = (super.foo) { ... }` as `foo { ... }`, or `None` when `prop` is
/// something else. Both amend the member of the module this one inherits from,
/// and only the second says so to the late-binding passes.
fn super_amendment(prop: &Property) -> Option<Property> {
    let Some(Expr::Binop(BinOp::Add, base, overlay)) = &prop.value else {
        return None;
    };
    // One with a type of its own amends that type's default without the value.
    if prop.is_method
        || prop.type_ann.is_some()
        || prop.body.is_some()
        || has_modifier(&prop.modifiers, Modifier::Local)
    {
        return None;
    }
    match (&**base, &**overlay) {
        (Expr::Field(receiver, name), Expr::ObjectBody(body))
            if **name == *prop.name
                && matches!(&**receiver, Expr::Ident(name) if name == "super") =>
        {
            Some(Property {
                value: None,
                body: Some(body.clone()),
                ..prop.clone()
            })
        }
        _ => None,
    }
}

/// Whether `body` amends the inherited member `name`.
fn amends_member(body: &Body, name: &Name) -> bool {
    body.iter().any(|entry| {
        matches!(entry, Entry::Property(own)
            if own.name == *name
                && (own.value.is_none() && own.body.is_some() || super_amendment(own).is_some()))
    })
}

/// `module` with each amendment of an inherited `null` through `super` written
/// as a body, which makes a `Dynamic` of it, or `None` when it has none.
fn amend_super_nulls(
    module: &Module,
    inherited: &[Arc<Property>],
    base_members: &ObjectMap,
) -> Option<Module> {
    let mut body: Option<Vec<Entry>> = None;
    for (index, entry) in module.body.iter().enumerate() {
        if let Entry::Property(prop) = entry
            && matches!(base_members.get(&*prop.name), Some(Value::Null))
            && let Some(amended) = super_amendment(prop)
            // Without a value the body amends the default of the declared
            // type, which only an amending module's body takes on.
            && inherited.iter().any(|base| {
                base.name == prop.name && (module.amends.is_some() || base.value.is_some())
            })
        {
            body.get_or_insert_with(|| (*module.body).clone())[index] =
                Entry::Property(Arc::new(amended));
        }
    }
    Some(Module {
        body: Arc::new(body?),
        ..module.clone()
    })
}

/// Whether `prop` carries the `super` of the module that declared it.
fn binds_own_super(prop: &Property) -> bool {
    matches!(&prop.value, Some(Expr::TemplateLocals(bindings, _))
        if bindings.0.iter().any(|(name, _)| &**name == "super"))
}

/// The scope binding that names the module `super` stands for.
pub(super) const SUPER_MODULE_NAME: &str = "\0pklr:super-module";

/// Annotations `pkl:base` declares, which never convert a property.
pub(super) const STDLIB_ANNOTATIONS: &[&str] = &[
    "Deprecated",
    "Since",
    "AlsoKnownAs",
    "Unlisted",
    "DocExample",
    "SourceCode",
    "ModuleInfo",
];

/// Whether the annotation `name` is one of `pkl:base`'s annotation classes,
/// rather than a class the user declared under the same name. `bound` is what
/// the declaring scope binds `name` to.
pub(super) fn is_stdlib_annotation(name: &str, bound: Option<&Value>) -> bool {
    STDLIB_ANNOTATIONS.contains(&name)
        && !matches!(
            bound,
            Some(Value::Object(_, Some(source))) if source.kind == ObjectKind::Class
        )
}

/// `ty` without the `*` that marks a union's default arm, which names no
/// import of its own.
fn without_default_marks(ty: &crate::parser::TypeExpr) -> crate::parser::TypeExpr {
    use crate::parser::TypeExpr;
    let bare = |name: &str| name.strip_prefix('*').unwrap_or(name).to_string();
    match ty {
        TypeExpr::Named(name) => TypeExpr::Named(bare(name)),
        TypeExpr::Nullable(inner) => TypeExpr::Nullable(Box::new(without_default_marks(inner))),
        TypeExpr::Union(items) => {
            TypeExpr::Union(items.iter().map(without_default_marks).collect())
        }
        TypeExpr::Generic(name, arguments) => TypeExpr::Generic(
            bare(name),
            arguments.iter().map(without_default_marks).collect(),
        ),
        TypeExpr::Constrained(base, constraint, form) => {
            TypeExpr::Constrained(bare(base), constraint.clone(), *form)
        }
    }
}

/// The `local` properties, methods, classes and type aliases `module`
/// declares at its top level.
pub(super) fn module_local_names(module: &Module) -> HashSet<Arc<str>> {
    module
        .body
        .iter()
        .filter_map(|entry| match entry {
            Entry::Property(prop) if has_modifier(&prop.modifiers, Modifier::Local) => {
                Some(Arc::from(&*prop.name))
            }
            Entry::ClassDef(name, modifiers, ..) if modifiers.contains(&Modifier::Local) => {
                Some(Arc::from(name.as_str()))
            }
            Entry::TypeAlias(name, ..) if module.local_type_aliases.contains(name.as_str()) => {
                Some(Arc::from(name.as_str()))
            }
            _ => None,
        })
        .collect()
}

/// The names and parameters of the methods a module body declares.
fn module_methods(body: &[Entry]) -> Vec<(&str, &[String])> {
    body.iter()
        .filter_map(|entry| match entry {
            Entry::Property(prop) if prop.is_method => match &prop.value {
                Some(Expr::Lambda(params, ..)) => Some((prop.name.as_ref(), &params[..])),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Gives a class or method that calls one of the module's `methods` before
/// that is evaluated, because each depends on the other, a reference to it.
/// Without one, a caller outside the module would not find it. `awaited`
/// collects the methods referred to, with the name to register each under.
fn bind_later_methods<'b>(
    methods: &[(&'b str, &'b [String])],
    entry: &Entry,
    scope: &mut Scope,
    awaited: &mut HashMap<&'b str, String>,
) {
    if !matches!(entry, Entry::ClassDef(..))
        && !matches!(entry, Entry::Property(prop) if prop.is_method)
    {
        return;
    }
    for (key, params) in methods {
        if scope.get(key).is_some()
            || scope.poison_of(key).is_some()
            || !entries_mention(std::slice::from_ref(entry), *key)
        {
            continue;
        }
        let Some(namespace) = scope.type_namespace.as_deref() else {
            return;
        };
        let name = module_method_name(namespace, key);
        scope.set(key, module_method_reference(&name, params));
        awaited.insert(key, name);
    }
}
