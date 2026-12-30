use super::*;
use std::borrow::Cow;
use std::cell::RefCell;

use rustc_hash::{FxBuildHasher, FxHashSet};

pub(super) type FxIndexMap<K, V> = IndexMap<K, V, FxBuildHasher>;

/// A binding name in a [`Scope`]. Reference-counted so copying bindings
/// between scopes, which happens for every evaluated entry, does not
/// allocate.
pub(super) type Name = Arc<str>;

/// Hidden binding beside a `this`: an object of the messages that reading its
/// members raises (see `Scope::this_failure`).
pub(super) const THIS_FAILURES: &str = "\0pklr:this-failures";
/// The binding a lambda keeps with the aliases of `this` it captures: for each,
/// the failed members of the object it names.
pub(super) const ALIAS_FAILURES: &str = "\0pklr:alias-failures";

/// Bound in the scope of a type constraint to the value being checked, which
/// is its `this` and is complete.
pub(super) const CONSTRAINED_VALUE: &str = "\0pklr:constrained-value";

/// Bound with a function that is a listing element: a number naming the
/// listing, then the positions of the elements that are such functions (see
/// `refreshed_listing_this`).
pub(super) const LISTING_FUNCTIONS: &str = "\0pklr:listing-functions";

/// Bound with such a function: the names besides `this` that it captured the
/// listing under, which are given the same value.
pub(super) const LISTING_ALIASES: &str = "\0pklr:listing-aliases";

/// The names `captured` binds its listing under besides `this`.
fn listing_aliases(captured: &ScopeMap) -> impl Iterator<Item = &str> {
    let names = match captured.get(LISTING_ALIASES) {
        Some(Value::List(names)) => Some(names.iter()),
        _ => None,
    };
    names.into_iter().flatten().filter_map(|name| match name {
        Value::String(name) => Some(&**name),
        _ => None,
    })
}

/// Gives the listing a function element captured, under every name it did.
pub(super) fn set_listing_this(captured: &mut ScopeMap, this: &Value) {
    let aliases = listing_aliases(captured).map(name_of).collect::<Vec<_>>();
    for name in aliases.into_iter().chain([name_of("this")]) {
        captured.insert(name, this.clone());
    }
}

/// The `this` a call of a function element sees. Each function element in it is
/// made to see that `this` too, so that calling one from another reaches the
/// whole listing again, however deep.
fn refreshed_listing_this(captured: &ScopeMap) -> Option<Value> {
    let marker = captured.get(LISTING_FUNCTIONS)?;
    let (Value::List(positions), Some(this @ Value::List(list))) = (marker, captured.get("this"))
    else {
        return None;
    };
    let mut refreshed = None;
    for position in positions.iter().skip(1) {
        let Value::Int(position) = position else {
            continue;
        };
        let position = *position as usize;
        // A function may see another `this` than its listing, say under a
        // constraint: only the listing's own elements are changed.
        let Some(Value::Lambda(params, body, env)) = list.get(position) else {
            continue;
        };
        if env.get(LISTING_FUNCTIONS) != Some(marker) {
            continue;
        }
        let mut env = Arc::clone(env);
        set_listing_this(Arc::make_mut(&mut env), this);
        let function = Value::Lambda(Arc::clone(params), Arc::clone(body), env);
        refreshed
            .get_or_insert_with(|| list.clone())
            .replace_function(position, function);
    }
    refreshed.map(Value::List)
}

/// Bound in the scope of a generator body, whose `this` is its receiver.
pub(super) const RECEIVER_THIS: &str = "\0pklr:receiver-this";

/// A name that stands for an object's `this` (see `Scope::this_alias`).
pub(super) enum ThisAlias<'a> {
    /// A `local`, bound at this level.
    Local(&'a Scope),
    /// A captured one, with the errors reading its failed members raises.
    Captured(&'a ObjectMap),
}

// --- Scope ---

#[derive(Clone)]
pub(super) struct ObjectTypeMetadata {
    pub(super) name: String,
    pub(super) identity: Option<String>,
    pub(super) parent_names: Vec<String>,
    pub(super) parent_identities: Vec<String>,
}

pub(super) fn object_type_metadata(source: &ObjectSource) -> Option<ObjectTypeMetadata> {
    Some(ObjectTypeMetadata {
        name: source.type_name.clone()?,
        identity: source.type_identity.clone(),
        parent_names: source.parent_type_names.clone(),
        parent_identities: source.parent_type_identities.clone(),
    })
}

/// The binding that records which module each import a function captured is.
pub(super) const CAPTURED_IDENTITIES: &str = "\0pklr:identities";

/// The key under `CAPTURED_IDENTITIES` that records the module a function was
/// defined in, which names the class of its `module`.
const CAPTURED_NAMESPACE: &str = "\0pklr:namespace";

/// The prefix of a key under `CAPTURED_IDENTITIES` that marks a captured name
/// as declared by a body, so an amendment inside the function keeps it ahead
/// of an inherited member of the same name.
pub(super) const CAPTURED_DECLARED: &str = "\0pklr:declared:";

#[derive(Debug, Clone)]
pub(crate) struct Scope {
    // The maps are shared copy-on-write so cloning a scope, which `child`
    // does for every nested body, does not copy its bindings.
    // They also use a fast non-cryptographic hasher: lookups and inserts on
    // these maps dominate evaluation, and the keys come from trusted source.
    // `vars` is an `Arc` so a lambda's captured bindings (a `ScopeMap`, the
    // same map type) can be used as a scope without copying them.
    pub(super) vars: Arc<FxIndexMap<Name, Value>>,
    pub(super) type_aliases: Arc<TypeAliasMap>,
    pub(super) module_identities: Arc<FxIndexMap<Name, String>>,
    pub(super) poisoned: Arc<FxIndexMap<Name, EvalError>>,
    /// Names in `vars` or `poisoned` declared by an entry written in the body
    /// that owns this scope, as opposed to members an object inherits from its
    /// class or parent. Pkl resolves a name in lexically enclosing bodies
    /// before falling back to the object's inherited members, so only these
    /// declared names may win over an inherited member of an inner object.
    pub(super) declared: Arc<FxHashSet<Name>>,
    /// Names in `vars` bound by a `local` that aliases the `this` of the
    /// object owning this scope (`local self = this`). Unlike a property such
    /// as `me = this`, such a local is not a member, so a nested object whose
    /// body never names it can leave it out of what it captures.
    pub(super) this_aliases: Arc<FxHashSet<Name>>,
    pub(super) type_namespace: Option<String>,
    /// Whether this level holds what a call binds: its arguments, which are
    /// declared, and the members of its receiver, which are not. Not set for a
    /// method that another one of its object calls by name.
    pub(super) is_call: bool,
    /// The module whose type aliases this scope holds, when it was built to
    /// walk one (see `alias_in_module`). An alias that module inherits is
    /// walked in the module that declares it.
    pub(super) alias_module: Option<Arc<PathBuf>>,
    pub(super) receiver_entries: Option<Arc<Vec<Entry>>>,
    pub(super) receiver_list_base: Option<usize>,
    /// What entry keys, spreads, `when` conditions and `for` collections of
    /// the body owning this scope see: the scope around the body.
    pub(super) header: Option<Arc<Scope>>,
    /// On a scope a generator evaluates its body in, the header of that body,
    /// which belongs to the same object.
    pub(super) generator_header: Option<Arc<Scope>>,
    /// Set on a body whose headers name something it declares too, so what
    /// captures its scope for an object keeps the header to replay with.
    pub(super) keeps_header: bool,
    pub(super) parent: Option<Arc<Scope>>,
}

/// The header of a body (see [`Scope::header`]) kept with its captured scope.
/// It takes no part in comparing what captured it.
#[derive(Clone, Default)]
pub(crate) struct HeaderScope(pub(super) Option<Arc<Scope>>);

impl PartialEq for HeaderScope {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl std::fmt::Debug for HeaderScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HeaderScope")
    }
}

/// Empty maps shared by new scopes. Most scopes never bind anything at some
/// of their levels (a lambda call binds no type aliases, for one), so a new
/// scope shares these and copies one only on its first write.
#[derive(Default)]
struct EmptyMaps {
    vars: Arc<ScopeMap>,
    type_aliases: Arc<TypeAliasMap>,
    strings: Arc<FxIndexMap<Name, String>>,
    failures: Arc<FxIndexMap<Name, EvalError>>,
    declared: Arc<FxHashSet<Name>>,
    this_aliases: Arc<FxHashSet<Name>>,
}

static EMPTY_MAPS: std::sync::LazyLock<EmptyMaps> = std::sync::LazyLock::new(EmptyMaps::default);

thread_local! {
    /// Binding names already allocated on this thread. The same few names
    /// (members of a class, lambda parameters, `this`) are bound for every
    /// object and call, so sharing them saves an allocation per binding.
    static NAMES: RefCell<FxHashSet<Name>> = RefCell::default();
}

/// Intern-free conversion of any string-like value into a [`Name`].
pub(super) fn nm(name: impl AsRef<str>) -> Name {
    Name::from(name.as_ref())
}

/// A shared binding name for `name`.
pub(super) fn name_of(name: &str) -> Name {
    NAMES.with(|names| {
        let mut names = names.borrow_mut();
        if let Some(name) = names.get(name) {
            return Name::clone(name);
        }
        let name = Name::from(name);
        names.insert(Name::clone(&name));
        name
    })
}

/// Forget the names `name_of` has shared, so a long-lived thread does not
/// keep every name it has ever seen. Names still bound stay valid.
pub(super) fn clear_names() {
    NAMES.with(|names| names.borrow_mut().clear());
}

impl Default for Scope {
    fn default() -> Self {
        let empty = &*EMPTY_MAPS;
        Self {
            vars: Arc::clone(&empty.vars),
            type_aliases: Arc::clone(&empty.type_aliases),
            module_identities: Arc::clone(&empty.strings),
            poisoned: Arc::clone(&empty.failures),
            declared: Arc::clone(&empty.declared),
            this_aliases: Arc::clone(&empty.this_aliases),
            type_namespace: None,
            is_call: false,
            alias_module: None,
            receiver_entries: None,
            receiver_list_base: None,
            header: None,
            generator_header: None,
            keeps_header: false,
            parent: None,
        }
    }
}

impl Scope {
    /// A scope for calling a lambda: its captured bindings, shared rather
    /// than copied, under a child layer for the call's own bindings
    /// (parameters, and anything the caller layers over the capture).
    pub(super) fn for_call(captured: &Arc<ScopeMap>) -> Self {
        let mut scope = Scope {
            vars: Arc::clone(captured),
            ..Scope::default()
        };
        // The modules the captured imports are (see `capture_identities`).
        if let Some(Value::Object(identities, _)) = captured.get(CAPTURED_IDENTITIES) {
            for (name, identity) in identities.iter() {
                if let Some(declared) = name.strip_prefix(CAPTURED_DECLARED) {
                    Arc::make_mut(&mut scope.declared).insert(name_of(declared));
                } else if let Value::String(identity) = identity {
                    if &**name == CAPTURED_NAMESPACE {
                        scope.type_namespace = Some(identity.to_string());
                    } else {
                        scope.set_module_identity(name.clone(), identity.to_string());
                    }
                }
            }
        }
        let mut call = scope.child();
        call.is_call = true;
        if let Some(this) = refreshed_listing_this(captured) {
            for name in listing_aliases(captured) {
                call.set(name, this.clone());
            }
            call.set("this", this);
        }
        call
    }

    /// Record in `captured`, the bindings a function captures from this scope,
    /// which module each captured import is, so a type check in the function
    /// body (`x is base.Int`) resolves the import as it does outside.
    pub(super) fn capture_identities(&self, captured: &mut ScopeMap) {
        let mut identities = ObjectMap::default();
        let mut level = Some(self);
        while let Some(scope) = level {
            for (name, identity) in scope.module_identities.iter() {
                // The innermost level that records a name wins.
                if captured.contains_key(&**name) && !identities.contains_key(&**name) {
                    identities.insert(
                        name.as_ref().into(),
                        Value::String(identity.as_str().into()),
                    );
                }
            }
            level = scope.parent.as_deref();
        }
        if let Some(namespace) = &self.type_namespace {
            identities.insert(
                CAPTURED_NAMESPACE.into(),
                Value::String(namespace.as_str().into()),
            );
        }
        if !identities.is_empty() {
            captured.insert(
                CAPTURED_IDENTITIES.into(),
                Value::Object(Arc::new(identities), None),
            );
        }
    }

    /// Record in `captured` which of its names a body declared, so one still
    /// wins over an inherited member of an object the function writes.
    pub(super) fn capture_declared(&self, captured: &mut ScopeMap) {
        let mut markers = match captured.get(CAPTURED_IDENTITIES) {
            Some(Value::Object(identities, _)) => (**identities).clone(),
            _ => ObjectMap::default(),
        };
        // A marker from an enclosing capture goes stale when a nested scope
        // rebinds the name as an inherited member; only the current ones stay.
        markers.retain(|key, _| !key.starts_with(CAPTURED_DECLARED));
        for name in captured.keys() {
            if self.is_declared(name) {
                markers.insert(format!("{CAPTURED_DECLARED}{name}").into(), Value::Null);
            }
        }
        if markers.is_empty() {
            // Nor do the stale ones stay when nothing replaces them.
            captured.shift_remove(CAPTURED_IDENTITIES);
        } else {
            captured.insert(
                CAPTURED_IDENTITIES.into(),
                Value::Object(Arc::new(markers), None),
            );
        }
    }

    /// The scope of a body opened at this one.
    pub(super) fn open_body(&self) -> Self {
        let mut body = self.child();
        body.header = Some(
            self.generator_header
                .clone()
                .unwrap_or_else(|| Arc::new(self.clone())),
        );
        body
    }

    /// The scope to walk again, at this one, a body that was opened before: it
    /// keeps the header that body had.
    pub(super) fn rewalk_body(&self) -> Self {
        let mut level = Some(self);
        while let Some(scope) = level {
            if scope.generator_header.is_some() {
                break;
            }
            if scope.header.is_some() {
                return self.child();
            }
            level = scope.parent.as_deref();
        }
        self.open_body()
    }

    /// The header to capture along with this scope.
    fn kept_header(&self) -> HeaderScope {
        let mut level = Some(self);
        while let Some(scope) = level {
            if let Some(header) = &scope.header {
                return HeaderScope(scope.keeps_header.then(|| Arc::clone(header)));
            }
            level = scope.parent.as_deref();
        }
        HeaderScope::default()
    }

    /// The scope the entry headers of the body evaluated here see.
    pub(super) fn header(&self) -> &Scope {
        let mut level = Some(self);
        while let Some(scope) = level {
            if let Some(header) = &scope.header {
                return header;
            }
            level = scope.parent.as_deref();
        }
        self
    }

    /// Where to evaluate an entry key, spread, condition or collection written
    /// in the body evaluated here: around the body, with the body's `super`.
    pub(super) fn header_for(&self, expr: &Expr) -> Cow<'_, Scope> {
        // An internal name is bound by the evaluator in the body's own scope.
        if matches!(expr, Expr::Ident(name) if name.starts_with('\0')) {
            return Cow::Borrowed(self);
        }
        let header = self.header();
        if !super::analysis::expr_mentions(expr, "super") {
            return Cow::Borrowed(header);
        }
        let mut scope = header.child();
        if let Some(parent) = self.get("super") {
            scope.set("super", parent.clone());
        }
        scope.receiver_entries = self.receiver_entries.clone();
        scope.receiver_list_base = self.receiver_list_base;
        Cow::Owned(scope)
    }

    /// A copy of this body's scope for a `when` to run its body in.
    pub(super) fn generator_scope(&self) -> Scope {
        let mut scope = self.clone();
        self.open_generator(&mut scope, []);
        scope
    }

    /// Mark `scope`, which a generator of the body evaluated here runs its
    /// body in, with the header that body has, binding the generator's
    /// variables.
    pub(super) fn open_generator<'a>(
        &self,
        scope: &mut Scope,
        variables: impl IntoIterator<Item = (&'a str, Value)>,
    ) {
        let mut header = self.header().child();
        for (name, value) in variables {
            header.set(name, value);
        }
        scope.generator_header = Some(Arc::new(header));
    }

    /// Takes the elements out of the listing each level holds as `this`, for a
    /// scope that is kept until it is given a `this` of its own.
    pub(super) fn forget_listing_this(&mut self) {
        if matches!(self.vars.get("this"), Some(Value::List(_))) {
            self.set("this", Value::Null);
        }
        if let Some(parent) = &mut self.parent
            && parent.holds_listing_this()
        {
            Arc::make_mut(parent).forget_listing_this();
        }
    }

    fn holds_listing_this(&self) -> bool {
        matches!(self.vars.get("this"), Some(Value::List(_)))
            || self
                .parent
                .as_ref()
                .is_some_and(|parent| parent.holds_listing_this())
    }

    pub(super) fn child(&self) -> Self {
        Self {
            type_namespace: self.type_namespace.clone(),
            is_call: false,
            alias_module: self.alias_module.clone(),
            receiver_entries: self.receiver_entries.clone(),
            receiver_list_base: self.receiver_list_base,
            parent: Some(Arc::new(self.clone())),
            ..Self::default()
        }
    }

    pub(super) fn runtime_type_identity(&self, name: &str) -> String {
        self.type_namespace
            .as_ref()
            .map(|namespace| format!("{namespace}.{name}"))
            .unwrap_or_else(|| name.to_string())
    }

    pub(super) fn set(&mut self, name: impl AsRef<str>, val: Value) {
        self.set_name(name_of(name.as_ref()), val);
    }

    pub(super) fn set_name(&mut self, name: Name, val: Value) {
        // These maps are almost always empty; checking that first skips
        // hashing the name for each of them.
        if !self.poisoned.is_empty() && self.poisoned.contains_key(&*name) {
            Arc::make_mut(&mut self.poisoned).shift_remove(&*name);
        }
        if !self.module_identities.is_empty() && self.module_identities.contains_key(&*name) {
            Arc::make_mut(&mut self.module_identities).shift_remove(&*name);
        }
        if !self.this_aliases.is_empty() && self.this_aliases.contains(&*name) {
            Arc::make_mut(&mut self.this_aliases).remove(&*name);
        }
        Arc::make_mut(&mut self.vars).insert(name, val);
    }

    /// Mark the binding of `name` in this scope as a local alias of `this`.
    pub(super) fn mark_this_alias(&mut self, name: &str) {
        if !self.this_aliases.contains(name) {
            Arc::make_mut(&mut self.this_aliases).insert(Name::from(name));
        }
    }

    /// Local `this` aliases visible from this scope: names whose innermost
    /// binding is marked by [`Scope::mark_this_alias`].
    pub(super) fn visible_this_aliases(&self) -> Vec<Name> {
        // Walk the chain once, innermost first. A marked name counts only if
        // no inner level binds it; marks are few, so checking the inner levels
        // per mark stays cheap however many bindings each level holds.
        let mut names = Vec::new();
        let mut seen = FxHashSet::default();
        let mut inner: Vec<&Scope> = Vec::new();
        let mut level = Some(self);
        while let Some(scope) = level {
            for name in scope.this_aliases.iter() {
                if scope.binds(name)
                    && seen.insert(name.as_ref())
                    && !inner.iter().any(|inner| inner.binds(name))
                {
                    names.push(name.clone());
                }
            }
            inner.push(scope);
            level = scope.parent.as_deref();
        }
        names
    }

    /// Whether any name in this scope may stand for an object's `this`.
    pub(super) fn has_this_aliases(&self) -> bool {
        !self.this_aliases.is_empty()
            || self.vars.contains_key(ALIAS_FAILURES)
            || self
                .parent
                .as_ref()
                .is_some_and(|parent| parent.has_this_aliases())
    }

    /// What `name` is known to be if it stands for an object's `this`: a
    /// `local` alias, or one a lambda captured with its failed members.
    pub(super) fn this_alias(&self, name: &str) -> Option<ThisAlias<'_>> {
        let mut level = Some(self);
        while let Some(scope) = level {
            if scope.binds(name) {
                if scope.this_aliases.contains(name) {
                    return Some(ThisAlias::Local(scope));
                }
                let Some(Value::Object(by_alias, _)) = scope.vars.get(ALIAS_FAILURES) else {
                    return None;
                };
                return match by_alias.get(name) {
                    Some(Value::Object(failures, _)) => Some(ThisAlias::Captured(failures)),
                    _ => None,
                };
            }
            level = scope.parent.as_deref();
        }
        None
    }

    /// Whether the `this` the local alias `name` stands for is the object
    /// `this` names here: no body between this scope and the alias has a
    /// `this` of its own. A generator body's is its receiver.
    pub(super) fn alias_is_this(&self, name: &str) -> bool {
        let mut level = Some(self);
        while let Some(scope) = level {
            if scope.binds(name) {
                return scope.this_aliases.contains(name);
            }
            if scope.vars.contains_key("this") && !scope.vars.contains_key(RECEIVER_THIS) {
                return false;
            }
            level = scope.parent.as_deref();
        }
        false
    }

    fn binds(&self, name: &str) -> bool {
        self.vars.contains_key(name) || self.poisoned.contains_key(name)
    }

    /// Bind a name declared in the body that owns this scope.
    pub(super) fn declare(&mut self, name: impl AsRef<str>, val: Value) {
        self.declare_name(name_of(name.as_ref()), val);
    }

    pub(super) fn declare_name(&mut self, name: Name, val: Value) {
        if !self.declared.contains(&*name) {
            Arc::make_mut(&mut self.declared).insert(name.clone());
        }
        self.set_name(name, val);
    }

    /// Poison a local declared in the body that owns this scope.
    pub(super) fn declare_poisoned(&mut self, name: impl Into<Name>, message: EvalError) {
        let name = name.into();
        if !self.declared.contains(&*name) {
            Arc::make_mut(&mut self.declared).insert(name.clone());
        }
        Arc::make_mut(&mut self.poisoned).insert(name, message);
    }

    /// Whether the innermost binding of `name` was declared in a body rather
    /// than inherited from a class or parent object.
    pub(super) fn is_declared(&self, name: &str) -> bool {
        if self.vars.contains_key(name) || self.poisoned.contains_key(name) {
            self.declared.contains(name)
        } else {
            self.parent
                .as_ref()
                .is_some_and(|parent| parent.is_declared(name))
        }
    }

    pub(super) fn flatten_declared(&self) -> NameSet {
        let mut declared = self
            .parent
            .as_ref()
            .map(|parent| parent.flatten_declared())
            .unwrap_or_default();
        for name in self.vars.keys().chain(self.poisoned.keys()) {
            if self.declared.contains(name) {
                declared.insert(name.clone());
            } else {
                declared.remove(name);
            }
        }
        declared
    }

    pub(super) fn set_module_identity(&mut self, name: impl Into<Name>, identity: String) {
        Arc::make_mut(&mut self.module_identities).insert(name.into(), identity);
    }

    pub(super) fn module_identity(&self, name: &str) -> Option<&String> {
        // Few scopes record any identity (only imports do), so look for one
        // before hashing the name at each level.
        let mut level = Some(self);
        while let Some(scope) = level {
            if !scope.module_identities.is_empty() {
                return self.module_identity_walk(name);
            }
            level = scope.parent.as_deref();
        }
        None
    }

    fn module_identity_walk(&self, name: &str) -> Option<&String> {
        // A type name resolves to the import, whatever value (a parameter, a
        // `let`, a `for` variable) shadows the import's name as a value.
        self.module_identities
            .get(name)
            .or_else(|| self.parent.as_ref()?.module_identity_walk(name))
    }

    pub(super) fn flatten_module_identities(&self) -> IndexMap<String, String> {
        let mut identities = self
            .parent
            .as_ref()
            .map(|parent| parent.flatten_module_identities())
            .unwrap_or_default();
        if !identities.is_empty() {
            for name in self.vars.keys() {
                identities.shift_remove(&**name);
            }
        }
        identities.extend(
            self.module_identities
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone())),
        );
        identities
    }

    /// Key recording the error of a module member (a class, type alias or
    /// module function, never a local) that failed to evaluate. It contains a
    /// dot, so it never collides with a binding.
    pub(super) fn member_poison_key(name: &str) -> String {
        format!("module.{name}")
    }

    /// Record (`Some`) or clear (`None`) the error of module member `name`.
    pub(super) fn set_member_poison(&mut self, name: &str, message: Option<EvalError>) {
        let key = Self::member_poison_key(name);
        match message {
            Some(message) => self.poison(key, message),
            None if self.poisoned.contains_key(key.as_str()) => {
                Arc::make_mut(&mut self.poisoned).shift_remove(key.as_str());
            }
            None => {}
        }
    }

    /// Poison `name`, dropping any value this level holds for it.
    pub(super) fn fail(&mut self, name: Name, message: EvalError) {
        if self.vars.contains_key(&*name) {
            Arc::make_mut(&mut self.vars).shift_remove(&*name);
        }
        self.poison(name, message);
    }

    pub(super) fn poison(&mut self, name: impl Into<Name>, message: EvalError) {
        Arc::make_mut(&mut self.poisoned).insert(name.into(), message);
    }

    /// The poisoned bindings of this scope and its enclosing ones: names
    /// declared by a body that have no value yet.
    pub(super) fn poisoned_bindings(&self) -> Vec<(&Name, &EvalError)> {
        let mut found = Vec::new();
        let mut level = Some(self);
        while let Some(scope) = level {
            found.extend(scope.poisoned.iter());
            level = scope.parent.as_deref();
        }
        found
    }

    pub(super) fn poison_of(&self, name: &str) -> Option<&EvalError> {
        self.poisoned.get(name).or_else(|| {
            self.parent
                .as_ref()
                .and_then(|parent| parent.poison_of(name))
        })
    }

    /// The failure this level records for `this.name`: of a member no body
    /// supplies, or of one that had failed when a lambda captured `this`.
    fn recorded_this_failure(&self, name: &str) -> Option<&EvalError> {
        match self.vars.get(THIS_FAILURES)? {
            Value::Object(failures, _) => match failures.get(name)? {
                Value::Failed(message) => Some(message),
                _ => None,
            },
            _ => None,
        }
    }

    /// Record the errors reading members of the object `this` names here
    /// raises, beyond those of the members this scope poisons.
    pub(super) fn set_this_failures(&mut self, failures: ObjectMap) {
        if !failures.is_empty() {
            self.set(THIS_FAILURES, Value::Object(Arc::new(failures), None));
        }
    }

    /// The error of member `name` of the object `this` names here: a failure
    /// recorded no further out than the body that binds `this`. A failed `local`
    /// is poisoned too, but is no member.
    pub(super) fn this_failure(&self, name: &str) -> Option<&EvalError> {
        self.recorded_this_failure(name).or_else(|| {
            if self.vars.contains_key("this") {
                None
            } else {
                self.parent.as_ref()?.this_failure(name)
            }
        })
    }

    /// Record that reading member `name` of `this` raises `message`.
    pub(super) fn record_this_failure(&mut self, name: &str, message: &EvalError) {
        let mut failures = match self.vars.get(THIS_FAILURES) {
            Some(Value::Object(failures, _)) => (**failures).clone(),
            _ => ObjectMap::default(),
        };
        failures.insert(name.into(), Value::Failed(message.clone()));
        self.set_this_failures(failures);
    }

    /// The errors of the failed members of the object `this` names here, for a
    /// lambda to keep with the `this` it captures. A failed `local` is no
    /// member.
    pub(super) fn this_failures(&self) -> ObjectMap {
        let mut failures = if self.vars.contains_key("this") {
            ObjectMap::default()
        } else {
            self.parent
                .as_ref()
                .map(|parent| parent.this_failures())
                .unwrap_or_default()
        };
        if let Some(Value::Object(recorded, _)) = self.vars.get(THIS_FAILURES) {
            failures.extend(recorded.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        failures
    }

    pub(super) fn set_type_alias(
        &mut self,
        name: impl Into<Name>,
        ty: impl Into<Arc<crate::parser::TypeExpr>>,
    ) {
        Arc::make_mut(&mut self.type_aliases).insert(name.into(), ty.into());
    }

    /// Whether a type alias visible from this scope mentions `name`. A type
    /// alias's constraint runs in the scope of the value being checked, so it
    /// can read bindings such as `outer` from wherever the check happens.
    pub(super) fn type_aliases_mention(&self, name: &str) -> bool {
        self.type_aliases.values().any(|ty| type_mentions(ty, name))
            || self
                .parent
                .as_ref()
                .is_some_and(|parent| parent.type_aliases_mention(name))
    }

    /// Whether any type alias is visible from this scope.
    pub(super) fn has_type_aliases(&self) -> bool {
        !self.type_aliases.is_empty()
            || self
                .parent
                .as_ref()
                .is_some_and(|parent| parent.has_type_aliases())
    }

    /// Whether the nearest declaration of the alias `name` is in the
    /// outermost scope, where a module's own and inherited aliases are held,
    /// and not in a nested scope that declares an alias of the same name.
    pub(super) fn alias_declared_at_root(&self, name: &str) -> bool {
        let mut level = self;
        loop {
            if level.type_aliases.contains_key(name) {
                return level.parent.is_none();
            }
            match level.parent.as_deref() {
                Some(parent) => level = parent,
                None => return false,
            }
        }
    }

    /// Whether the nearest binding of `name` was made by the alias declaration
    /// itself, which marks its own level, and not by a nearer binding that
    /// reuses the name.
    pub(super) fn bound_by_alias(&self, name: &str) -> bool {
        let mut level = self;
        loop {
            if level.vars.contains_key(name) {
                // A lambda holds the alias under a hidden name beside its
                // binding, in place of the marker. One buffer serves both
                // keys, since this runs for every name a lambda captures.
                let marker = super::classes::TYPE_ALIAS_MARKER_PREFIX;
                let hidden = super::expr::TYPE_ALIAS_VALUE_PREFIX;
                let mut key = String::with_capacity(marker.len().max(hidden.len()) + name.len());
                key.push_str(marker);
                key.push_str(name);
                if level.vars.contains_key(&key[..]) {
                    return true;
                }
                key.clear();
                key.push_str(hidden);
                key.push_str(name);
                return level.vars.contains_key(&key[..]);
            }
            match level.parent.as_deref() {
                Some(parent) => level = parent,
                None => return false,
            }
        }
    }

    /// The alias `name` and the scope that declares it.
    pub(super) fn type_alias_in(&self, name: &str) -> Option<(&crate::parser::TypeExpr, &Scope)> {
        match self.type_aliases.get(name) {
            Some(ty) => Some((&**ty, self)),
            None => self.parent.as_deref()?.type_alias_in(name),
        }
    }

    pub(super) fn get_type_alias(&self, name: &str) -> Option<&crate::parser::TypeExpr> {
        self.type_aliases
            .get(name)
            .map(|ty| &**ty)
            .or_else(|| self.parent.as_ref().and_then(|p| p.get_type_alias(name)))
    }

    pub(super) fn get(&self, name: &str) -> Option<&Value> {
        if self.poisoned.contains_key(name) {
            return None;
        }
        self.vars
            .get(name)
            .or_else(|| self.parent.as_ref().and_then(|p| p.get(name)))
    }

    /// The poisoned names of this scope and its parents that no nearer
    /// binding replaces.
    pub(super) fn flatten_poisoned(&self) -> Vec<(Name, EvalError)> {
        let mut poisoned = match &self.parent {
            Some(parent) => parent.flatten_poisoned(),
            None => Vec::new(),
        };
        if !poisoned.is_empty() {
            poisoned.retain(|(name, _)| !self.vars.contains_key(&**name));
        }
        for (name, message) in self.poisoned.iter() {
            poisoned.retain(|(other, _)| other != name);
            poisoned.push((name.clone(), message.clone()));
        }
        poisoned
    }

    pub(super) fn flatten(&self) -> ScopeMap {
        // The outermost levels (the module scope) usually hold most bindings:
        // cloning that map whole is much cheaper than reinserting each one.
        let mut result = match self.parent.as_ref().map(|p| p.flatten()) {
            Some(result) if !result.is_empty() => result,
            _ => return (*self.vars).clone(),
        };
        for name in self.poisoned.keys() {
            result.shift_remove(&**name);
        }
        result.extend(self.vars.iter().map(|(k, v)| (k.clone(), v.clone())));
        result
    }

    /// The subset of `flatten` for `names`, sorted by name.
    pub(super) fn flatten_names<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> ScopeMap {
        let mut names = names.into_iter().collect::<Vec<_>>();
        names.sort_unstable();
        names.dedup();
        names
            .into_iter()
            .filter_map(|name| {
                let (key, value) = self.flattened(name)?;
                Some((key.clone(), value.clone()))
            })
            .collect()
    }

    /// The binding `flatten` would hold for `name`, with the scope's stored
    /// key: an inner binding wins, and a name poisoned at a level hides outer
    /// bindings unless that same level also binds it.
    fn flattened(&self, name: &str) -> Option<(&Name, &Value)> {
        if let Some(binding) = self.vars.get_key_value(name) {
            return Some(binding);
        }
        if self.poisoned.contains_key(name) {
            return None;
        }
        self.parent.as_ref()?.flattened(name)
    }

    pub(super) fn flatten_type_aliases(&self) -> TypeAliasMap {
        let mut result = match self.parent.as_ref().map(|p| p.flatten_type_aliases()) {
            Some(result) if !result.is_empty() => result,
            _ => return (*self.type_aliases).clone(),
        };
        result.extend(
            self.type_aliases
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v))),
        );
        result
    }
}

/// The bindings an object's definition saw, flattened.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct SourceScopeParts {
    pub(crate) header: HeaderScope,
    pub(crate) values: ScopeMap,
    pub(crate) declared: NameSet,
    pub(crate) module_identities: IndexMap<String, String>,
    pub(crate) type_aliases: TypeAliasMap,
}

/// The scope an object was defined in, flattened only when something reads
/// it. Most objects are never amended, and flattening every enclosing binding
/// into each object's source dominated evaluation. Until then the scope chain
/// itself is kept: its maps are copy-on-write, so later changes to the live
/// scopes do not show through.
pub(crate) struct SourceScope {
    /// Shared between clones, which copy it on write (`parts_mut`).
    parts: std::sync::OnceLock<Arc<SourceScopeParts>>,
    pending: std::sync::Mutex<Option<PendingScope>>,
}

#[derive(Clone)]
struct PendingScope {
    scope: Scope,
    /// Bindings left out of the flattened values.
    hidden_values: Vec<Name>,
    /// Module identities left out of the flattened identities.
    hidden_identities: Vec<&'static str>,
}

impl PendingScope {
    fn flatten(self) -> SourceScopeParts {
        let mut values = self.scope.flatten();
        self.scope.record_inner_bindings(&mut values);
        for name in &self.hidden_values {
            values.shift_remove(&**name);
        }
        let mut module_identities = self.scope.flatten_module_identities();
        for name in self.hidden_identities {
            module_identities.shift_remove(name);
        }
        SourceScopeParts {
            header: self.scope.kept_header(),
            values,
            declared: self.scope.flatten_declared(),
            module_identities,
            type_aliases: self.scope.flatten_type_aliases(),
        }
    }
}

/// `scope` without bindings its flattened values never show: `hidden` names,
/// and `this` below the innermost level that binds it. Only the levels that
/// hold one are copied. A pending capture would otherwise keep an enclosing
/// object's `this` snapshot alive, so the enclosing object could no longer
/// grow its property map (or its scope) in place and would copy it for every
/// member after this one.
fn without_unreachable_bindings(scope: &Scope, hidden: &[Name]) -> Scope {
    let mut levels = Vec::new();
    let mut level = Some(scope);
    while let Some(scope) = level {
        levels.push(scope);
        level = scope.parent.as_deref();
    }
    let this_level = levels
        .iter()
        .position(|scope| scope.vars.contains_key("this") || scope.poisoned.contains_key("this"));
    // The root level (a module's scope, or a lambda's captured bindings) is
    // left alone: copying it would cost as much as flattening, and keeping it
    // costs little, since a module grows its members far less often than an
    // object body evaluates nested objects.
    let root = levels.len() - 1;
    let unreachable = |index: usize, name: &str| {
        index != root
            && (hidden.iter().any(|hidden| &**hidden == name)
                || (name == "this" && this_level.is_some_and(|this_level| index > this_level)))
    };
    let Some(outermost) = levels
        .iter()
        .enumerate()
        .rposition(|(index, scope)| scope.vars.keys().any(|name| unreachable(index, name)))
    else {
        return scope.clone();
    };
    // Rebuild the levels from the outermost one changed inward, so each
    // inner level points at its rebuilt parent.
    let mut parent = levels[outermost].parent.clone();
    for index in (0..=outermost).rev() {
        let mut level = levels[index].clone();
        level.parent = parent;
        if level.vars.keys().any(|name| unreachable(index, name)) {
            Arc::make_mut(&mut level.vars).retain(|name, _| !unreachable(index, name));
        }
        if index == 0 {
            return level;
        }
        parent = Some(Arc::new(level));
    }
    unreachable!("the loop returns at index 0")
}

impl SourceScope {
    /// Capture `scope`, leaving `hidden_values` out of its bindings and
    /// `hidden_identities` out of its module identities.
    pub(super) fn lazy(
        scope: &Scope,
        hidden_values: Vec<Name>,
        hidden_identities: Vec<&'static str>,
    ) -> Self {
        Self {
            parts: std::sync::OnceLock::new(),
            pending: std::sync::Mutex::new(Some(PendingScope {
                scope: without_unreachable_bindings(scope, &hidden_values),
                hidden_values,
                hidden_identities,
            })),
        }
    }

    pub(crate) fn from_parts(parts: SourceScopeParts) -> Self {
        Self {
            parts: std::sync::OnceLock::from(Arc::new(parts)),
            pending: std::sync::Mutex::new(None),
        }
    }

    fn take_pending(&self) -> Option<PendingScope> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    pub(crate) fn parts(&self) -> &SourceScopeParts {
        // Flattening drops the pending scope, so the source stops holding the
        // enclosing scopes' maps.
        self.shared_parts()
    }

    fn shared_parts(&self) -> &Arc<SourceScopeParts> {
        self.parts.get_or_init(|| {
            Arc::new(
                self.take_pending()
                    .map(PendingScope::flatten)
                    .unwrap_or_default(),
            )
        })
    }

    pub(crate) fn parts_mut(&mut self) -> &mut SourceScopeParts {
        self.parts();
        Arc::make_mut(self.parts.get_mut().expect("flattened above"))
    }
}

impl Default for SourceScope {
    fn default() -> Self {
        Self::from_parts(SourceScopeParts::default())
    }
}

impl Clone for SourceScope {
    fn clone(&self) -> Self {
        if let Some(parts) = self.parts.get() {
            return Self {
                parts: std::sync::OnceLock::from(Arc::clone(parts)),
                pending: std::sync::Mutex::new(None),
            };
        }
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match pending {
            Some(pending) => Self {
                parts: std::sync::OnceLock::new(),
                pending: std::sync::Mutex::new(Some(pending)),
            },
            // Another thread is flattening it.
            None => Self {
                parts: std::sync::OnceLock::from(Arc::clone(self.shared_parts())),
                pending: std::sync::Mutex::new(None),
            },
        }
    }
}

impl PartialEq for SourceScope {
    fn eq(&self, other: &Self) -> bool {
        self.parts() == other.parts()
    }
}

impl std::fmt::Debug for SourceScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.parts().fmt(f)
    }
}

/// The saved error for member `name` that object `obj_expr` (with `source`)
/// does not have: a failed class of an imported module object, or, inside
/// the defining module, one read through `module`/`this`. Used by every
/// by-name member read (`a.C`, `a?.C`, `a["C"]`) before reporting a missing
/// member.
pub(super) fn missing_member_error(
    source: &Option<Arc<ObjectSource>>,
    obj_expr: &Expr,
    name: &str,
    scope: &Scope,
) -> Option<EvalError> {
    if let Some(member) = source
        .as_ref()
        .and_then(|source| source.poisoned_members.as_ref()?.get(name))
    {
        return Some(member.message.clone());
    }
    match obj_expr {
        Expr::Ident(root) if root == "module" || root == "this" => {
            poisoned_member(scope, &format!("{root}.{name}"))
        }
        _ => None,
    }
}

/// The error of a poisoned member a dotted name refers to: either the root
/// binding itself, or a member of a module object that failed to evaluate
/// (`dep.C` where `dep`'s class `C` could not be built). `None` when the name
/// resolves or is simply absent.
pub(super) fn poisoned_member(scope: &Scope, name: &str) -> Option<EvalError> {
    let mut parts = name.split('.');
    let root = parts.next()?;
    let Some(mut value) = scope.get(root) else {
        return scope.poison_of(root).cloned();
    };
    // Inside the defining module, `module` (and `this` while it is the module
    // object) is a snapshot of the module's members. A member that failed to
    // evaluate is absent from it; its error is kept in the module scope under
    // `Scope::member_poison_key`. Locals are not members, so a failed local
    // is never reported here.
    let names_current_module = root == "module"
        || (root == "this"
            && matches!(
                (value, scope.get("module")),
                (Value::Object(this, _), Some(Value::Object(module, _))) if Arc::ptr_eq(this, module)
            ));
    for (index, part) in parts.enumerate() {
        let Value::Object(map, source) = value else {
            return None;
        };
        match map.get(part) {
            Some(member) => value = member,
            None => {
                if let Some(member) = source
                    .as_ref()
                    .and_then(|source| source.poisoned_members.as_ref()?.get(part))
                {
                    return Some(member.message.clone());
                }
                return (index == 0 && names_current_module)
                    .then(|| scope.poison_of(&Scope::member_poison_key(part)).cloned())
                    .flatten();
            }
        }
    }
    None
}

/// The scope as `capture_scope` sees it, limited to the bindings `names`
/// read. A holder that evaluates only expressions naming `names` sees no
/// difference, and the module's other bindings are not copied.
pub(super) fn capture_scope_names<'a>(
    scope: &Scope,
    names: impl IntoIterator<Item = &'a str> + Clone,
) -> CapturedScope {
    let mut declared = NameSet::default();
    for name in names.clone() {
        let mut level = Some(scope);
        while let Some(current) = level {
            if let Some((key, _)) = current.vars.get_key_value(name) {
                if current.declared.contains(name) {
                    declared.insert(key.clone());
                }
                break;
            }
            if current.poisoned.contains_key(name) {
                break;
            }
            level = current.parent.as_deref();
        }
    }
    CapturedScope {
        header: HeaderScope::default(),
        values: scope.flatten_names(names),
        declared,
        body_members: HashSet::default(),
        module_identities: scope.flatten_module_identities(),
        type_aliases: scope.flatten_type_aliases(),
        type_namespace: scope.type_namespace.clone(),
        poisoned: scope.flatten_poisoned(),
    }
}

pub(super) fn capture_scope(scope: &Scope) -> CapturedScope {
    let mut values = scope.flatten();
    scope.record_inner_bindings(&mut values);
    CapturedScope {
        header: HeaderScope::default(),
        values,
        declared: scope.flatten_declared(),
        body_members: HashSet::default(),
        module_identities: scope.flatten_module_identities(),
        type_aliases: scope.flatten_type_aliases(),
        type_namespace: scope.type_namespace.clone(),
        poisoned: scope.flatten_poisoned(),
    }
}

/// The namespace of the module that declared the object's class.
pub(super) fn object_source_type_namespace(source: &ObjectSource) -> Option<String> {
    source
        .type_name
        .as_deref()
        .zip(source.type_identity.as_deref())
        .and_then(|(name, identity)| identity.strip_suffix(&format!(".{name}")))
        .map(str::to_owned)
}

pub(super) fn capture_object_source_scope(source: &ObjectSource) -> CapturedScope {
    let type_namespace = object_source_type_namespace(source);
    CapturedScope {
        header: source.scope_header().clone(),
        values: source.scope().clone(),
        declared: source.scope_declared().clone(),
        body_members: source.body_members.clone(),
        module_identities: source.scope_module_identities().clone(),
        type_aliases: source.scope_type_aliases().clone(),
        type_namespace,
        poisoned: Vec::new(),
    }
}

pub(super) fn restore_scope(captured: &CapturedScope) -> Scope {
    // A fresh scope has no poisoned names, module identities or `this`
    // aliases for `set_name` to clear, so the captured maps can be copied
    // whole instead of rehashing every binding into a new map.
    let mut scope = Scope {
        type_namespace: captured.type_namespace.clone(),
        // A body replayed at this scope keeps the header it had.
        header: captured.header.0.clone(),
        generator_header: captured.header.0.clone(),
        keeps_header: captured.header.0.is_some(),
        ..Scope::default()
    };
    if !captured.values.is_empty() {
        scope.vars = Arc::new(captured.values.clone());
    }
    scope.declared = Arc::new(captured.declared.clone());
    for (name, identity) in &captured.module_identities {
        scope.set_module_identity(name.clone(), identity.clone());
    }
    if !captured.type_aliases.is_empty() {
        scope.type_aliases = Arc::new(captured.type_aliases.clone());
    }
    if !captured.poisoned.is_empty() {
        scope.poisoned = Arc::new(captured.poisoned.iter().cloned().collect());
    }
    scope
}

/// `own_body` is the scope the object was defined in and its own body's member
/// names, when some entries come from elsewhere (a parent class or an
/// amendment). Entries of the object's own body then also resolve names
/// declared around that definition before members the object got elsewhere.
pub(super) fn scope_for_object_entry(
    entry_index: usize,
    object: &Scope,
    entry_scopes: Option<&[Option<Arc<CapturedScope>>]>,
    entry_owners: &EntryOwners,
    own_body: Option<(&Scope, &HashSet<Name>)>,
) -> Scope {
    if let Some(captured) = entry_scopes
        .and_then(|scopes| scopes.get(entry_index))
        .and_then(Option::as_ref)
    {
        let lexical = entry_owners.restored(captured);
        let none = HashSet::default();
        let owned = entry_owners
            .owners
            .get(entry_index)
            .map_or(&none, Rc::as_ref);
        return entry_owners.bindings(Arc::as_ptr(captured) as usize, &lexical, object, owned);
    }
    match own_body {
        Some((definition, owned)) => entry_owners.bindings(
            definition as *const Scope as usize,
            definition,
            object,
            owned,
        ),
        None => object.clone(),
    }
}

/// Per-entry lexical context for evaluating an object's entries.
#[derive(Default)]
pub(super) struct EntryOwners {
    /// For each entry, the names declared by its body; see
    /// [`entry_scope_owners`].
    owners: Vec<Rc<HashSet<Name>>>,
    /// Captured scopes already restored, keyed by their address. Entries from
    /// one body share a captured scope, so each is restored once rather than
    /// once per entry.
    restored: RefCell<HashMap<*const CapturedScope, Scope>>,
    /// The last entry scope built for each lexical scope, keyed by the
    /// lexical scope's address.
    /// The object only gains or rebinds members between entries, so the next
    /// entry's scope is that one updated in place rather than rebuilt.
    bindings: RefCell<HashMap<usize, ObjectBindings>>,
}

/// An entry scope built over an object, kept for updating.
struct ObjectBindings {
    scope: Scope,
    /// Object members hidden because the lexical scope declares the name.
    hidden: FxHashSet<Name>,
    /// For each member of the object already seen, by its index in the
    /// object's bindings: its name, and where it is bound in `scope` (`None`
    /// when it is skipped). An object only gains members or rebinds them in
    /// place, so later updates compare by index instead of by name.
    seen: Vec<(Name, Option<usize>)>,
}

impl EntryOwners {
    /// The entry scope over `object` for the lexical scope identified by
    /// `key` (see [`update_object_bindings`]), updated from the previous
    /// call's result.
    fn bindings(
        &self,
        key: usize,
        lexical: &Scope,
        object: &Scope,
        owned: &HashSet<Name>,
    ) -> Scope {
        let mut cache = self.bindings.borrow_mut();
        let cached = cache.entry(key).or_insert_with(|| {
            let mut scope = lexical.child();
            // The lexical scope is the one around the entry's body, unless
            // it is a body's own, captured with the header around it.
            if lexical.header.is_none() {
                scope.header = lexical
                    .generator_header
                    .clone()
                    .or_else(|| scope.parent.clone());
            }
            ObjectBindings {
                scope,
                hidden: FxHashSet::default(),
                seen: Vec::new(),
            }
        });
        update_object_bindings(cached, lexical, object, owned);
        cached.scope.clone()
    }

    /// Drop the cached entry scopes' references to the object's current
    /// `this` snapshot, like `release_this_aliases` does for the object scope,
    /// so the property map can grow in place. The next entry rebinds them.
    ///
    /// A cached scope still shared with a live entry scope (as in a `for`
    /// generator, whose scope outlives each iteration) is left alone: the live
    /// scope holds the snapshot regardless, and releasing would only copy the
    /// cached bindings.
    pub(super) fn release_this(&self, aliases: &[Name]) {
        for cached in self.bindings.borrow_mut().values_mut() {
            if Arc::strong_count(&cached.scope.vars) == 1 {
                release_this_aliases(&mut cached.scope, aliases);
            }
        }
    }

    fn restored(&self, captured: &Arc<CapturedScope>) -> Scope {
        self.restored
            .borrow_mut()
            .entry(Arc::as_ptr(captured))
            .or_insert_with(|| restore_scope(captured))
            .clone()
    }
}

/// For each entry evaluated in a captured lexical scope, the names declared by
/// the entries written in the same body (those sharing that captured scope).
/// `inherited` is the object being amended: its entries count too, since a body
/// still declares a member that a later amendment replaces.
pub(super) fn entry_scope_owners(
    entries: &[Entry],
    entry_scopes: Option<&[Option<Arc<CapturedScope>>]>,
    inherited: Option<&ObjectSource>,
) -> EntryOwners {
    let Some(entry_scopes) = entry_scopes else {
        return EntryOwners::default();
    };
    let inherited_entries = inherited
        .map(|source| source.entries.iter().zip(&source.entry_scopes))
        .into_iter()
        .flatten();
    let mut groups: HashMap<*const CapturedScope, HashSet<Name>> = HashMap::default();
    for (entry, captured) in entries.iter().zip(entry_scopes).chain(inherited_entries) {
        let Some(captured) = captured else {
            continue;
        };
        let names = groups.entry(Arc::as_ptr(captured)).or_insert_with(|| {
            // Members of this body that a later amendment replaced.
            captured.body_members.clone()
        });
        if let Some(name) = entry_member_name(entry) {
            names.insert(name);
        }
    }
    let groups = groups
        .into_iter()
        .map(|(ptr, names)| (ptr, Rc::new(names)))
        .collect::<HashMap<_, _>>();
    let owners = entry_scopes
        .iter()
        .map(|captured| {
            captured
                .as_ref()
                .and_then(|captured| groups.get(&Arc::as_ptr(captured)))
                .cloned()
                .unwrap_or_default()
        })
        .collect();
    EntryOwners {
        owners,
        restored: RefCell::default(),
        bindings: RefCell::default(),
    }
}

/// The member name an entry declares in its body, if any.
pub(super) fn entry_member_name(entry: &Entry) -> Option<Name> {
    match entry {
        Entry::Property(prop) => Some(prop.name.clone()),
        Entry::ClassDef(name, ..) | Entry::TypeAlias(name, ..) => Some(Name::from(name.as_str())),
        _ => None,
    }
}

/// Names declared by the object's own definition body: the entries without a
/// captured scope, including ones a later amendment replaced. `None` when the
/// entries have no captured scopes at all, so every entry is the object's own.
pub(super) fn own_body_names(
    entries: &[Entry],
    entry_scopes: Option<&[Option<Arc<CapturedScope>>]>,
    inherited: Option<&ObjectSource>,
) -> Option<HashSet<Name>> {
    let entry_scopes = entry_scopes?;
    let own = |entries: &[Entry], scopes: &[Option<Arc<CapturedScope>>]| {
        entries
            .iter()
            .enumerate()
            .filter(|(index, _)| scopes.get(*index).is_none_or(Option::is_none))
            .filter_map(|(_, entry)| entry_member_name(entry))
            .collect::<Vec<_>>()
    };
    let mut names: HashSet<Name> = own(entries, entry_scopes).into_iter().collect();
    if let Some(source) = inherited {
        names.extend(own(&source.entries, &source.entry_scopes));
        // Members an earlier amendment replaced are no longer in `entries`.
        names.extend(source.body_members.iter().cloned());
    }
    Some(names)
}

/// Evaluate an object entry in its lexical module while keeping the locals and
/// sibling properties accumulated for the object instance itself.
///
/// `owned` names the members declared by the body the entry was written in.
/// The object's other members are inherited, and Pkl only resolves those
/// through implicit `this` after the lexically enclosing bodies, so a name
/// declared in an enclosing body (such as a `local` of an outer object) is not
/// shadowed by an inherited member of the same name.
///
/// The entry scope is a child of `lexical` holding the object's members, and
/// is brought up to date with `object` in place: an object only gains members
/// or rebinds them, so members already bound to the same value are left alone.
fn update_object_bindings(
    bindings: &mut ObjectBindings,
    lexical: &Scope,
    object: &Scope,
    owned: &HashSet<Name>,
) {
    let ObjectBindings {
        scope,
        hidden,
        seen,
    } = bindings;
    scope.receiver_entries = object.receiver_entries.clone();
    scope.receiver_list_base = object.receiver_list_base;
    // A member removed from the object (or moved) invalidates the positions.
    if seen.len() > object.vars.len()
        || seen
            .iter()
            .zip(object.vars.keys())
            .any(|((seen, _), name)| !Arc::ptr_eq(seen, name) && seen != name)
    {
        seen.clear();
    }
    // The scope's own bindings come only from the object, so they can be
    // written directly instead of going through `declare`/`set`, which also
    // clear stale poison and module identities for each name.
    for (index, (name, value)) in object.vars.iter().enumerate() {
        if let Some((_, position)) = seen.get(index) {
            // Already seen: skipped names stay skipped (see below), and a
            // bound one only needs rebinding if its value changed.
            let Some(position) = *position else {
                continue;
            };
            let (_, bound) = scope.vars.get_index(position).expect("bound when seen");
            if !same_value(bound, value) {
                if owned.contains(&**name) && !scope.declared.contains(&**name) {
                    Arc::make_mut(&mut scope.declared).insert(name.clone());
                }
                let (_, bound) = Arc::make_mut(&mut scope.vars)
                    .get_index_mut(position)
                    .expect("bound when seen");
                *bound = value.clone();
            }
            continue;
        }
        // `super` belongs to the body that declared the entry. A later
        // amendment must not replace an inherited entry's parent binding.
        if &**name == "super" || hidden.contains(&**name) {
            seen.push((name.clone(), None));
            continue;
        }
        if let Some((position, _, bound)) = scope.vars.get_full(&**name)
            && same_value(bound, value)
        {
            seen.push((name.clone(), Some(position)));
            continue;
        }
        if owned.contains(&**name) {
            if !scope.declared.contains(&**name) {
                Arc::make_mut(&mut scope.declared).insert(name.clone());
            }
        } else if !scope.vars.contains_key(&**name) && lexical.is_declared(name) {
            // `lexical` is fixed for this cache entry and `owned` for its key,
            // so a hidden name stays hidden for the life of the cache.
            hidden.insert(name.clone());
            seen.push((name.clone(), None));
            continue;
        }
        let (position, _) = Arc::make_mut(&mut scope.vars).insert_full(name.clone(), value.clone());
        seen.push((name.clone(), Some(position)));
    }
    // Rebuilt whenever either side has poisoned names, so names no longer
    // poisoned on the object are dropped from the scope.
    if !object.poisoned.is_empty() || !scope.poisoned.is_empty() {
        let mut poisoned = FxIndexMap::default();
        for (name, message) in object.poisoned.iter() {
            if owned.contains(&**name) {
                if !scope.declared.contains(&**name) {
                    Arc::make_mut(&mut scope.declared).insert(name.clone());
                }
                poisoned.insert(name.clone(), message.clone());
            } else if !lexical.is_declared(name) {
                poisoned.insert(name.clone(), message.clone());
            }
        }
        scope.poisoned = Arc::new(poisoned);
    }
    scope.this_aliases = object.this_aliases.clone();
    // The scope's own maps for these start empty, so it can share the object's.
    scope.type_aliases = object.type_aliases.clone();
    scope.module_identities = object.module_identities.clone();
}

/// Whether two values are the same binding, compared by identity where a
/// value is shared. A `false` only costs rebinding an equal value.
fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Int(a), Value::Int(b)) => a == b,
        (Value::Float(a), Value::Float(b)) => a.to_bits() == b.to_bits(),
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Object(a, a_src), Value::Object(b, b_src)) => {
            Arc::ptr_eq(a, b)
                && match (a_src, b_src) {
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    (None, None) => true,
                    _ => false,
                }
        }
        (Value::List(a), Value::List(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(a, b)| same_value(a, b))
        }
        (
            Value::Lambda(a_params, a_body, a_captured),
            Value::Lambda(b_params, b_body, b_captured),
        ) => {
            Arc::ptr_eq(a_params, b_params)
                && Arc::ptr_eq(a_body, b_body)
                && Arc::ptr_eq(a_captured, b_captured)
        }
        _ => false,
    }
}

/// Keep inherited entries bound to the imports they captured while letting an
/// amendment resolve names in the scope where the amendment was declared.
/// Both scopes keep which of their names were declared in a body, so an entry's
/// inherited members still resolve after those names.
pub(super) fn mapping_amendment_scopes(
    evaluator: &super::Evaluator,
    source: &ObjectSource,
    current: &Scope,
) -> (Scope, Scope) {
    let captured = source.scope();
    let captured_declared = source.scope_declared();
    let current_declared = current.flatten_declared();
    let mut current_values = current.flatten();
    current.record_inner_bindings(&mut current_values);
    let mut inherited = Scope::default();
    for (key, value) in captured {
        if captured_declared.contains(&**key) {
            inherited.declare_name(key.clone(), value.clone());
        } else {
            inherited.set_name(key.clone(), value.clone());
        }
    }
    for (key, value) in current_values.clone() {
        if inherited.get(&key).is_none() {
            if current_declared.contains(&*key) {
                inherited.declare_name(key, value);
            } else {
                inherited.set_name(key, value);
            }
        }
    }
    for (key, ty) in current.flatten_type_aliases() {
        inherited.set_type_alias(key, ty);
    }

    let mut amendment = inherited.clone();
    for (key, value) in current_values.clone() {
        if current_declared.contains(&*key) {
            amendment.declare_name(key, value);
        } else {
            Arc::make_mut(&mut amendment.declared).remove(&*key);
            amendment.set_name(key, value);
        }
    }
    for (key, ty) in current.flatten_type_aliases() {
        amendment.set_type_alias(key, ty);
    }
    inherited.merge_inner_bindings(captured, &current_values, |_| false);
    amendment.merge_inner_bindings(&current_values, captured, |_| false);
    evaluator.poison_lost_members(&mut inherited, captured);
    evaluator.poison_lost_members(&mut amendment, &current_values);
    // The inherited entries' headers read what they did where they were
    // written.
    inherited.generator_header = source.scope_header().0.clone();
    (inherited, amendment)
}

#[cfg(test)]
mod source_scope_tests {
    use super::*;

    fn int(scope: &SourceScope, name: &str) -> Option<i64> {
        match scope.parts().values.get(name) {
            Some(Value::Int(n)) => Some(*n),
            None => None,
            Some(other) => panic!("expected an int for {name}, got {other:?}"),
        }
    }

    #[test]
    fn keeps_bindings_from_capture_time() {
        let mut outer = Scope::default();
        outer.set("a", Value::Int(1));
        let mut inner = outer.child();
        inner.set("b", Value::Int(2));
        let captured = SourceScope::lazy(&inner, Vec::new(), Vec::new());
        // Writes after the capture, to the captured level and to the live
        // scope it shares maps with, must not show through.
        inner.set("b", Value::Int(20));
        inner.set("c", Value::Int(3));
        outer.set("a", Value::Int(10));
        assert_eq!(int(&captured, "a"), Some(1));
        assert_eq!(int(&captured, "b"), Some(2));
        assert_eq!(int(&captured, "c"), None);
    }

    #[test]
    fn flattens_like_the_scope() {
        let mut outer = Scope::default();
        outer.set("a", Value::Int(1));
        outer.declare("d", Value::Int(4));
        outer.set_module_identity("m", "mod.pkl".into());
        outer.set_type_alias("T", crate::parser::TypeExpr::Named("Int".into()));
        let mut inner = outer.child();
        inner.set("a", Value::Int(2));
        inner.declare_poisoned("p", "failed".into());
        let captured = SourceScope::lazy(&inner, Vec::new(), Vec::new());
        let parts = captured.parts();
        assert_eq!(parts.values, inner.flatten());
        assert_eq!(parts.declared, inner.flatten_declared());
        assert_eq!(parts.module_identities, inner.flatten_module_identities());
        assert_eq!(parts.type_aliases, inner.flatten_type_aliases());
        assert_eq!(int(&captured, "a"), Some(2));
    }

    #[test]
    fn leaves_out_hidden_bindings() {
        let mut scope = Scope::default();
        for name in ["this", "outer", "kept"] {
            scope.set(name, Value::Int(1));
            scope.set_module_identity(name, format!("{name}.pkl"));
        }
        let captured = SourceScope::lazy(
            &scope,
            vec![name_of("this"), name_of("outer")],
            vec!["outer"],
        );
        let parts = captured.parts();
        assert_eq!(
            parts.values.keys().map(|k| &**k).collect::<Vec<_>>(),
            ["kept"]
        );
        assert_eq!(
            parts.module_identities.keys().collect::<Vec<_>>(),
            ["this", "kept"]
        );
    }

    #[test]
    fn does_not_keep_shadowed_this_snapshots() {
        let root = Scope::default();
        let mut object = root.child();
        let props = Arc::default();
        object.set("this", Value::Object(Arc::clone(&props), None));
        object.set("member", Value::Int(1));
        let mut nested = object.child();
        nested.set("this", Value::Int(0));
        let captured = SourceScope::lazy(&nested, Vec::new(), Vec::new());
        let flattened = nested.flatten();
        drop(nested);
        // The object releases its `this` snapshot before growing its property
        // map, as `release_this_aliases` does. The capture must not keep it.
        object.set("this", Value::Null);
        assert_eq!(Arc::strong_count(&props), 1);
        assert_eq!(captured.parts().values, flattened);
    }

    #[test]
    fn clones_match_before_and_after_flattening() {
        let mut scope = Scope::default();
        scope.set("a", Value::Int(1));
        let captured = SourceScope::lazy(&scope, Vec::new(), Vec::new());
        // Cloned while still pending: it keeps its own copy of the chain.
        let pending_clone = captured.clone();
        scope.set("a", Value::Int(2));
        captured.parts();
        // Cloned after flattening: it copies the flattened bindings.
        let flattened_clone = captured.clone();
        assert_eq!(int(&pending_clone, "a"), Some(1));
        assert_eq!(int(&flattened_clone, "a"), Some(1));
        assert_eq!(pending_clone, captured);
        assert_eq!(flattened_clone, captured);
    }

    #[test]
    fn writes_go_to_the_flattened_bindings() {
        let mut scope = Scope::default();
        scope.set("a", Value::Int(1));
        let mut captured = SourceScope::lazy(&scope, Vec::new(), Vec::new());
        captured
            .parts_mut()
            .values
            .insert(name_of("b"), Value::Int(2));
        assert_eq!(int(&captured, "a"), Some(1));
        assert_eq!(int(&captured, "b"), Some(2));
    }
}
