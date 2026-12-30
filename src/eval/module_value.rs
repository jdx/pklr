//! Modules as values. `(lib) { name = "x" }` is still the module `lib`: its
//! other properties read the new `name`, and it has a class and an `output`.
//! It is evaluated as an unnamed module that amends `lib`, whose body is the
//! amendment with the names it reads around it bound to private ones.

use super::lexical;
use super::*;
use crate::parser::TypeExpr;

/// What `amends` names in an unnamed module, before the index of its base.
const VALUE_URI: &str = "\0pklr:module-value:";

/// What a name an amendment reads around it is renamed to starts with.
const PRIVATE_NAME: &str = "\0pklr:around";

/// Whether `name` stands for one an amendment reads around it.
pub(super) fn is_private_name(name: &str) -> bool {
    name.starts_with(PRIVATE_NAME)
}

/// The module an evaluated module object came from.
#[derive(Clone)]
pub(super) struct ModuleOrigin {
    /// Keeps the object alive, as its address identifies it.
    members: Arc<ObjectMap>,
    module: Arc<Module>,
    path: PathBuf,
}

/// What the evaluator knows of the modules it has as values.
#[derive(Default)]
pub(super) struct ModuleValues {
    origins: HashMap<usize, ModuleOrigin>,
    /// The members of each module evaluated on its own, by its namespace.
    finished: HashMap<String, usize>,
    /// The bases of the unnamed modules, which name them by index.
    bases: Vec<(Arc<Module>, PathBuf)>,
    /// The bindings around each unnamed module's amendment.
    surroundings: HashMap<PathBuf, Arc<Surroundings>>,
    /// The bases being amended now.
    in_flight: HashSet<PathBuf>,
    /// Whether the next module evaluated is one whose `output` is read.
    wants_output: bool,
}

/// The bindings an amendment reads from the scope it is written in.
#[derive(Default)]
struct Surroundings {
    values: Vec<(Name, Value)>,
    failed: Vec<(Name, EvalError)>,
    type_aliases: Vec<(Name, TypeExpr)>,
    identities: Vec<(Name, String)>,
}

impl Evaluator {
    /// Record that `members` are those of the module at `path`.
    pub(super) fn record_module_value(
        &mut self,
        members: &Arc<ObjectMap>,
        module: &Arc<Module>,
        path: &Path,
    ) {
        self.module_values.origins.insert(
            Arc::as_ptr(members) as usize,
            ModuleOrigin {
                members: Arc::clone(members),
                module: Arc::clone(module),
                path: path.to_path_buf(),
            },
        );
    }

    /// Record that the module of `namespace` ended up with `members`.
    pub(super) fn record_finished_module(&mut self, namespace: &str, members: &Arc<ObjectMap>) {
        self.module_values
            .finished
            .insert(namespace.to_string(), Arc::as_ptr(members) as usize);
    }

    fn module_origin(&self, value: &Value) -> Option<ModuleOrigin> {
        let Value::Object(members, _) = value else {
            return None;
        };
        self.module_values
            .origins
            .get(&(Arc::as_ptr(members) as usize))
            .cloned()
    }

    /// Where `value` came from when it is what `module` names in a function of
    /// a module that has since been evaluated. The function captured the
    /// module as it was when it was declared.
    fn enclosing_module_origin(&self, value: &Value, scope: &Scope) -> Option<ModuleOrigin> {
        let (Value::Object(captured, _), Some(Value::Object(module, _))) =
            (value, scope.get("module"))
        else {
            return None;
        };
        if !value.has_no_source() || !Arc::ptr_eq(captured, module) {
            return None;
        }
        let address = self
            .module_values
            .finished
            .get(scope.type_namespace.as_deref()?)?;
        let origin = self.module_values.origins.get(address)?;
        // Another module may have inherited the function: then the module
        // captured is that one, which this one's members are not those of.
        captured
            .iter()
            .filter(|(_, member)| !matches!(member, Value::Lambda(..)))
            .all(|(name, member)| {
                origin
                    .members
                    .get(name)
                    .is_some_and(|final_member| member.same_data(final_member))
            })
            .then(|| origin.clone())
    }

    /// The module and path `uri` names when it is the base of an unnamed
    /// module.
    pub(super) fn module_value_base(&self, uri: &str) -> Option<(Arc<Module>, PathBuf)> {
        let index: usize = uri.strip_prefix(VALUE_URI)?.parse().ok()?;
        self.module_values.bases.get(index).cloned()
    }

    /// Whether `path` is that of an unnamed module, or of one it amends:
    /// modules that were already loaded.
    pub(super) fn is_module_value_path(&self, path: &Path) -> bool {
        self.module_values.surroundings.contains_key(path)
            || self.module_values.in_flight.contains(path)
    }

    /// Bind in `scope` what the amendment of the unnamed module at `path`
    /// reads around it.
    pub(super) fn bind_surroundings(&self, path: &Path, scope: &mut Scope) {
        let Some(around) = self.module_values.surroundings.get(path) else {
            return;
        };
        for (name, value) in &around.values {
            scope.declare(name, value.clone());
        }
        for (name, message) in &around.failed {
            scope.declare_poisoned(name.clone(), message.clone());
        }
        for (name, ty) in &around.type_aliases {
            scope.set_type_alias(name.clone(), ty.clone());
        }
        for (name, identity) in &around.identities {
            scope.set_module_identity(name.clone(), identity.clone());
        }
    }

    /// `base` amended with `overlay` when it is a module, or `None` when it is
    /// not, or when the amendment has members a module body cannot.
    #[inline(never)]
    pub(super) fn amend_module_value(
        &mut self,
        base: &Value,
        overlay: &Body,
        scope: &Scope,
        depth: usize,
    ) -> Option<Result<Value>> {
        let origin = self
            .module_origin(base)
            .or_else(|| self.enclosing_module_origin(base, scope))?;
        // A module whose own property amends it would be amended forever.
        if self.module_values.in_flight.contains(&origin.path) {
            return None;
        }
        if overlay
            .iter()
            .any(|entry| !matches!(entry, Entry::Property(_)))
        {
            let (class, _) = self.class_of_origin(&origin);
            if let Err(error) = entries::check_member_kinds(&class, &class, overlay, true) {
                return Some(Err(error));
            }
        }
        let entries = match self.module_body(overlay, scope, depth) {
            Ok(entries) => entries?,
            Err(error) => return Some(Err(error)),
        };
        let index = self.module_values.bases.len();
        let (body, around) = close_over(&entries, scope, index);
        let mut name = origin.path.clone().into_os_string();
        name.push(format!("#amended{index}"));
        let path = PathBuf::from(name);
        let module = Arc::new(Module {
            name: None,
            amends: Some(format!("{VALUE_URI}{index}").into()),
            extends: None,
            imports: Vec::new(),
            import_exprs: Vec::new(),
            annotations: Vec::new(),
            body,
            local_type_aliases: Default::default(),
            deferred_const_violations: Vec::new(),
        });
        self.module_values
            .bases
            .push((Arc::clone(&origin.module), origin.path.clone()));
        self.module_values
            .surroundings
            .insert(path.clone(), Arc::new(around));
        Some(self.eval_module_value(&module, &path, &origin.path, depth, false))
    }

    /// Evaluate a module that is a value, leaving what is known of the
    /// modules it inherits as it was: they are evaluated again, with its
    /// members in place of theirs.
    fn eval_module_value(
        &mut self,
        module: &Module,
        path: &Path,
        base: &Path,
        depth: usize,
        wants_output: bool,
    ) -> Result<Value> {
        let mut saved = Vec::new();
        let mut inherited = Some(base.to_path_buf());
        while let Some(key) = inherited {
            if saved.iter().any(|(known, _)| *known == key) {
                break;
            }
            inherited = self.inherited_bases.get(&key).cloned();
            let snapshot = self.module_scopes.get(&key).cloned();
            saved.push((key, snapshot));
        }
        let entered = self.module_values.in_flight.insert(base.to_path_buf());
        self.module_values.wants_output = wants_output;
        let result = self.eval_module_with_scope(module, path, depth + 1, None, None);
        self.module_values.wants_output = false;
        if entered {
            self.module_values.in_flight.remove(base);
        }
        for (key, snapshot) in saved {
            self.layered_scopes.remove(&key);
            match snapshot {
                Some(snapshot) => self.module_scopes.insert(key, snapshot),
                None => self.module_scopes.remove(&key),
            };
        }
        result
    }

    /// Whether the module about to be evaluated is one whose `output` is read.
    pub(super) fn take_wants_output(&mut self) -> bool {
        std::mem::take(&mut self.module_values.wants_output)
    }

    /// The `output` of the module `value`, or `None` when it is no module.
    #[inline(never)]
    pub(super) fn module_value_output(
        &mut self,
        value: &Value,
        depth: usize,
    ) -> Option<Result<Value>> {
        let origin = self.module_origin(value)?;
        let props = std::mem::take(&mut self.output_props);
        let output = self.module_output.take();
        let sets_value = self.output_sets_value;
        let converters = self.converters.clone();
        let base = origin.path.clone();
        let result = self.eval_module_value(&origin.module, &origin.path, &base, depth, true);
        self.output_props = props;
        let evaluated = std::mem::replace(&mut self.module_output, output);
        self.output_sets_value = sets_value;
        self.converters = converters;
        Some(
            result.and_then(|_| {
                evaluated.ok_or_else(|| Error::eval("Cannot find property `output`."))
            }),
        )
    }

    /// `value` as an object that names its class, when it is a module.
    pub(super) fn module_value_with_class(&mut self, value: &Value) -> Option<Value> {
        let origin = self.module_origin(value)?;
        let Value::Object(members, _) = value else {
            return None;
        };
        let (name, namespace) = self.class_of_origin(&origin);
        Some(Value::Object(
            Arc::clone(members),
            Some(module::module_binding_source(&name, &namespace)),
        ))
    }

    /// The name and namespace of the class of a module: those of the module at
    /// the root of its amends chain.
    fn class_of_origin(&mut self, origin: &ModuleOrigin) -> (String, String) {
        let (mut module, mut path) = (Arc::clone(&origin.module), origin.path.clone());
        while let Some(uri) = &module.amends {
            let Ok(Some((base, base_path))) = self.load_parsed_module(uri, &path) else {
                break;
            };
            (module, path) = (base, PathBuf::from(base_path));
        }
        let name = loading::module_display_name(&module, &path);
        (name, self.module_type_namespace(&path))
    }

    /// The entries of an amendment as those of a module body, or `None` when
    /// it has one that a module body cannot. Conditions and spreads are
    /// evaluated here, in the scope around the amendment.
    fn module_body(
        &mut self,
        entries: &[Entry],
        scope: &Scope,
        depth: usize,
    ) -> Result<Option<Vec<Entry>>> {
        let mut body = Vec::with_capacity(entries.len());
        for entry in entries {
            match entry {
                Entry::Property(_) => body.push(entry.clone()),
                Entry::WhenGenerator(generator) => {
                    let chosen = match self.eval_expr(&generator.condition, scope, depth + 1)? {
                        Value::Bool(true) => Some(&generator.body),
                        Value::Bool(false) => generator.else_body.as_ref(),
                        _ => return Ok(None),
                    };
                    if let Some(chosen) = chosen {
                        match self.module_body(chosen, scope, depth)? {
                            Some(entries) => body.extend(entries),
                            None => return Ok(None),
                        }
                    }
                }
                Entry::Spread(value) => {
                    let Value::Object(members, source) = self.eval_expr(value, scope, depth + 1)?
                    else {
                        return Ok(None);
                    };
                    match source {
                        Some(source) if source.kind == ObjectKind::Mapping => return Ok(None),
                        Some(source) if !source.is_module && !source.is_module_binding() => {}
                        // A module that hides nothing has no source either.
                        _ => {
                            return Err(Error::eval(
                                "Cannot spread a module or a `Map` into a module.",
                            ));
                        }
                    }
                    body.extend(members.iter().map(|(name, value)| {
                        let bindings = LocalBindings(Arc::new(vec![(name.clone(), value.clone())]));
                        let read = ExprBox::new(Expr::Ident(name.to_string().into()));
                        Entry::Property(Arc::new(Property {
                            annotations: Vec::new(),
                            doc: None,
                            modifiers: Vec::new(),
                            name: name.clone(),
                            type_ann: None,
                            value: Some(Expr::TemplateLocals(bindings, read)),
                            body: None,
                            is_method: false,
                            at: Default::default(),
                        }))
                    }));
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(body))
    }
}

/// `entries` with every name they read from `scope` renamed to one no module
/// uses, and those bindings. Names that `scope` does not have stay, and are
/// members of the amended module.
fn close_over(entries: &[Entry], scope: &Scope, index: usize) -> (Body, Surroundings) {
    let mut around = Surroundings::default();
    let mut aliases = Vec::new();
    // A type is named by its own name, which a class or an import binds.
    let mut pending: Vec<Name> = referenced_roots(entries).into_iter().collect();
    let mut seen: HashSet<Name> = HashSet::default();
    while let Some(name) = pending.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let is_type = match scope.get(&name) {
            Some(Value::Object(_, Some(source))) if source.kind == ObjectKind::Class => true,
            _ => scope.get_type_alias(&name).is_some() || scope.module_identity(&name).is_some(),
        };
        if !is_type || (lexical::is_base_name(&name) && !scope.is_declared(&name)) {
            continue;
        }
        if let Some(value) = scope.get(&name) {
            around.values.push((name.clone(), value.clone()));
        }
        if let Some(ty) = scope.get_type_alias(&name) {
            aliases.push((name.clone(), ty.clone()));
            // What the alias names has to be there as well.
            pending.extend(type_reference_names(ty));
        }
        if let Some(identity) = scope.module_identity(&name) {
            around.identities.push((name.clone(), identity.clone()));
        }
    }
    let renamed = std::cell::RefCell::new(HashMap::<Name, Name>::default());
    let bound = std::cell::RefCell::new(&mut around);
    let rename = |name: &str, is_call: bool| -> Option<String> {
        if lexical::is_base_name(name) && !scope.is_declared(name) {
            return None;
        }
        let key = if is_call {
            Some(crate::parser::method_key(name)).filter(|key| scope.get(key).is_some())
        } else {
            None
        };
        let key = key.as_deref().unwrap_or(name);
        // The object around the amendment is what `outer` names in it.
        let read = if name == "outer" { "this" } else { key };
        if let Some(private) = renamed.borrow().get(key) {
            return Some(private.to_string());
        }
        let private: Name = format!("{PRIVATE_NAME}{index}:{key}").into();
        let mut bound = bound.borrow_mut();
        if let Some(value) = scope.get(read) {
            bound.values.push((private.clone(), value.clone()));
        } else {
            let message = scope.poison_of(read)?;
            bound.failed.push((private.clone(), message.clone()));
        }
        renamed.borrow_mut().insert(key.into(), private.clone());
        Some(private.to_string())
    };
    let body: Body = Arc::new(entries.to_vec());
    let body = lexical::rename_surrounding_names(&body, &rename).unwrap_or(body);
    // The constraints of an alias read the names around the alias.
    let aliases = aliases.into_iter().map(|(name, ty)| {
        let ty = lexical::rename_names_in_type(&ty, &rename).unwrap_or(ty);
        (name, ty)
    });
    let aliases = aliases.collect();
    around.type_aliases = aliases;
    (body, around)
}
