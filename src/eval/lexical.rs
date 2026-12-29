//! Names a module only inherits. Pkl resolves a bare name in the lexically
//! enclosing bodies and then on `this`. A property or method that the amended
//! or extended module declares is in neither place once `this` is no longer
//! the module: inside an object body or a class of the inheriting module.

use super::output::lexical_names;
use super::*;
use crate::parser::{TypeExpr, method_name};

/// The text of an `Expr::Constraint` around a read of `this` that a bare name
/// became, which fails as the name would.
pub(super) const BARE_NAME: &str = "\0pklr:bare-name";

impl Evaluator {
    /// Evaluate `read`, the read or call through `this` that a bare name of an
    /// inherited member became. An error that `this` has no such member is
    /// reported as the bare name's.
    #[inline(never)]
    pub(super) fn eval_bare_name(
        &mut self,
        read: &Expr,
        scope: &Scope,
        depth: usize,
    ) -> Result<Value> {
        let result = self.eval_expr(read, scope, depth);
        let (kind, member, suffix) = match read {
            Expr::Call(callee, _) => ("method", &**callee, "(...)"),
            read => ("property", read, ""),
        };
        let (Expr::Field(_, name), Err(Error::Eval(message))) = (member, &result) else {
            return result;
        };
        // A collection's own members are still pending here, but none of them
        // has a name.
        if *message == super::listing::PENDING_ELEMENT
            || message.starts_with(&format!("Cannot find {kind} `{name}` in "))
        {
            return Err(Error::eval(format!(
                "Cannot find {kind} `{name}`.\n`{name}` is inherited from the amended or \
                 extended module: use `module.{name}{suffix}` here."
            )));
        }
        result
    }
}

/// `module` with each bare name of an `inherited` member that is read where
/// `this` is not the module read through `this` instead, or `None` when there
/// is no such name.
#[inline(never)]
pub(super) fn resolve_inherited_names(
    module: &Module,
    inherited: &[Arc<Property>],
) -> Option<Module> {
    let own = lexical_names(module);
    let is_own = |name: &str, is_method: bool| {
        // A call looks for methods only, whatever else has the name.
        (!is_method && own.iter().any(|own| own == name))
            || module.body.iter().any(|entry| {
                matches!(entry, Entry::Property(prop)
                    if prop.is_method == is_method && method_name(&prop.name) == name)
            })
    };
    let names = |is_method: bool| {
        inherited
            .iter()
            .filter(|prop| prop.is_method == is_method)
            .map(|prop| method_name(&prop.name))
            .filter(|name| !is_own(name, is_method))
            .collect::<HashSet<&str>>()
    };
    let resolver = Resolver {
        properties: names(false),
        methods: names(true),
        module: &module.body,
        lambdas: Default::default(),
    };
    if resolver.properties.is_empty() && resolver.methods.is_empty() {
        return None;
    }
    let at_module = Position {
        this_is_module: true,
        bound: Vec::new(),
        inherits: Inherits::Nothing,
    };
    let body = resolver.entries(&module.body, &at_module, &at_module)?;
    // The violations are known by the address of the lambda's body.
    let lambdas = resolver.lambdas.into_inner();
    let violations = module.deferred_const_violations.iter().cloned();
    Some(Module {
        body,
        deferred_const_violations: violations
            .map(|(body, message)| {
                let resolved = lambdas.iter().find(|(old, _)| Arc::ptr_eq(old, &body));
                (resolved.map_or(body, |(_, new)| Arc::clone(new)), message)
            })
            .collect(),
        ..module.clone()
    })
}

/// Whether `pkl:base`, which a bare name is looked up in ahead of `this`,
/// declares `name`.
fn is_base_name(name: &str) -> bool {
    matches!(name, "NaN" | "Infinity" | "TODO" | "Undefined")
        || super::reflect_base::find(&super::reflect_base::BASE, name).is_some()
}

/// Where an expression is written.
#[derive(Clone)]
struct Position {
    /// Whether `this` is the module there.
    this_is_module: bool,
    /// What the enclosing bodies, functions, `let`s and generators bind.
    bound: Vec<Name>,
    /// Where `this` is the instance of a class with a parent, what it inherits.
    inherits: Inherits,
}

/// The members a class inherits. A bare name reads them in the class, but not
/// in an object written in it.
#[derive(Clone, Default)]
enum Inherits {
    #[default]
    Nothing,
    These(Vec<Name>),
    /// A parent is declared in another module.
    Unknown,
}

impl Position {
    fn binding<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> Position {
        let mut position = self.clone();
        position.bound.extend(names.into_iter().map(name_of));
        position
    }

    /// The position of the members of the object body `entries` written here.
    fn inside(&self, entries: &[Entry]) -> Position {
        let mut position = self.clone();
        position.this_is_module = false;
        position.inherits = Inherits::Nothing;
        bind_members(entries, &mut position.bound);
        position
    }

    fn binds(&self, name: &str) -> bool {
        self.bound.iter().any(|bound| **bound == *name)
            || match &self.inherits {
                Inherits::Nothing => false,
                Inherits::These(names) => names.iter().any(|inherited| **inherited == *name),
                Inherits::Unknown => true,
            }
    }
}

/// Adds the names of the members `entries` declares, those of its generators
/// included.
fn bind_members<'a>(entries: impl IntoIterator<Item = &'a Entry>, names: &mut Vec<Name>) {
    for entry in entries {
        match entry {
            Entry::Property(prop) => names.push(prop.name.clone()),
            Entry::ForGenerator(generator) => bind_members(generator.body.iter(), names),
            Entry::WhenGenerator(generator) => {
                bind_members(generator.body.iter(), names);
                if let Some(body) = &generator.else_body {
                    bind_members(body.iter(), names);
                }
            }
            _ => {}
        }
    }
}

/// Each method returns `None` when what it was given stays as it is, so an
/// unchanged body keeps its identity.
struct Resolver<'a> {
    properties: HashSet<&'a str>,
    methods: HashSet<&'a str>,
    module: &'a Body,
    /// The lambda bodies that changed, before and after.
    lambdas: std::cell::RefCell<Vec<(Arc<Expr>, Arc<Expr>)>>,
}

impl Resolver<'_> {
    /// The entries of a body whose members are at `inside`. Its entry keys,
    /// spreads, conditions and collections are at `around`.
    fn entries(&self, entries: &Body, around: &Position, inside: &Position) -> Option<Body> {
        let resolved: Vec<Option<Entry>> = entries
            .iter()
            .map(|entry| self.entry(entry, around, inside))
            .collect();
        if resolved.iter().all(Option::is_none) {
            return None;
        }
        let entries = entries.iter().zip(resolved);
        Some(Arc::new(
            entries
                .map(|(entry, resolved)| resolved.unwrap_or_else(|| entry.clone()))
                .collect(),
        ))
    }

    fn entry(&self, entry: &Entry, around: &Position, inside: &Position) -> Option<Entry> {
        match entry {
            Entry::Property(prop) => {
                let value = prop.value.as_ref().map(|value| self.expr(value, inside));
                let body = prop.body.as_ref().map(|body| self.object(body, inside));
                let (value, body) = (value.flatten(), body.flatten());
                (value.is_some() || body.is_some()).then(|| {
                    Entry::Property(Arc::new(Property {
                        value: value.or_else(|| prop.value.clone()),
                        body: body.or_else(|| prop.body.clone()),
                        ..(**prop).clone()
                    }))
                })
            }
            Entry::DynProperty(key, value) => self
                .exprs((key, around), (value, inside))
                .map(|(key, value)| Entry::DynProperty(key, value)),
            Entry::Predicate(test, value) => {
                // `this` is the member the predicate is asked about.
                let member = inside.inside(&[]);
                self.exprs((test, &member), (value, inside))
                    .map(|(test, value)| Entry::Predicate(test, value))
            }
            Entry::Spread(value) => self.expr(value, around).map(Entry::Spread),
            Entry::Elem(value) => self.expr(value, inside).map(Entry::Elem),
            Entry::ForGenerator(generator) => {
                let variables = || {
                    let key = generator.key_var.as_deref();
                    key.into_iter().chain([generator.val_var.as_str()])
                };
                let collection = self.expr(&generator.collection, around);
                let body = self.entries(
                    &generator.body,
                    &around.binding(variables()),
                    &inside.binding(variables()),
                );
                (collection.is_some() || body.is_some()).then(|| {
                    let mut generator = generator.clone();
                    generator.collection = collection.unwrap_or(generator.collection);
                    generator.body = body.unwrap_or(generator.body);
                    Entry::ForGenerator(generator)
                })
            }
            Entry::WhenGenerator(generator) => {
                let condition = self.expr(&generator.condition, around);
                let body = self.entries(&generator.body, around, inside);
                let else_body = generator
                    .else_body
                    .as_ref()
                    .and_then(|body| self.entries(body, around, inside));
                (condition.is_some() || body.is_some() || else_body.is_some()).then(|| {
                    let mut generator = generator.clone();
                    generator.condition = condition.unwrap_or(generator.condition);
                    generator.body = body.unwrap_or(generator.body);
                    generator.else_body = else_body.or(generator.else_body);
                    Entry::WhenGenerator(generator)
                })
            }
            Entry::ClassDef(name, modifiers, parent, body) => self
                .entries(body, inside, &{
                    let mut position = inside.inside(body);
                    position.inherits = self.class_inherits(parent.as_deref());
                    position
                })
                .map(|body| Entry::ClassDef(name.clone(), modifiers.clone(), parent.clone(), body)),
            Entry::TypeAlias(..) => None,
        }
    }

    /// What a class that extends `parent` inherits.
    fn class_inherits(&self, parent: Option<&str>) -> Inherits {
        let mut names = Vec::new();
        let mut seen = Vec::new();
        let mut next = parent;
        while let Some(parent) = next {
            let declared = self.module.iter().find_map(|entry| match entry {
                Entry::ClassDef(name, _, parent_of, body) if name == parent => {
                    Some((parent_of, body))
                }
                _ => None,
            });
            if seen.contains(&parent) {
                return Inherits::Unknown;
            }
            seen.push(parent);
            let Some((parent_of, body)) = declared else {
                // The parent can be named by an alias of its own.
                next = self.module.iter().find_map(|entry| match entry {
                    Entry::TypeAlias(name, TypeExpr::Named(target), _)
                        if name.as_str() == parent =>
                    {
                        Some(target.as_str())
                    }
                    _ => None,
                });
                if next.is_none() {
                    return Inherits::Unknown;
                }
                continue;
            };
            let members = body.iter().filter(|entry| {
                !matches!(entry, Entry::Property(prop)
                    if super::has_modifier(&prop.modifiers, Modifier::Local))
            });
            bind_members(members, &mut names);
            next = parent_of.as_deref();
        }
        Inherits::These(names)
    }

    /// An object body written at `position`.
    fn object(&self, body: &Body, position: &Position) -> Option<Body> {
        self.entries(body, position, &position.inside(body))
    }

    fn pair(
        &self,
        (left, left_at): (&ExprBox, &Position),
        (right, right_at): (&ExprBox, &Position),
    ) -> Option<(ExprBox, ExprBox)> {
        let (new_left, new_right) = self.exprs((&**left, left_at), (&**right, right_at))?;
        Some((left.with(new_left), right.with(new_right)))
    }

    /// Two expressions, when either changes.
    fn exprs(
        &self,
        (left, left_at): (&Expr, &Position),
        (right, right_at): (&Expr, &Position),
    ) -> Option<(Expr, Expr)> {
        let resolved = (self.expr(left, left_at), self.expr(right, right_at));
        if resolved.0.is_none() && resolved.1.is_none() {
            return None;
        }
        Some((
            resolved.0.unwrap_or_else(|| left.clone()),
            resolved.1.unwrap_or_else(|| right.clone()),
        ))
    }

    fn boxed(&self, expr: &ExprBox, at: &Position) -> Option<ExprBox> {
        self.expr(expr, at).map(|resolved| expr.with(resolved))
    }

    fn expr(&self, expr: &Expr, at: &Position) -> Option<Expr> {
        if crate::stack::exhausted() {
            // Evaluating the expression reports the limit.
            crate::stack::limit_hit();
            return None;
        }
        // An error of the read is one at the name.
        let on_this = |name: &SourceStr| {
            let this = ExprBox::at(Expr::Ident("this".into()), name.location().into());
            Expr::Field(this, name.to_string())
        };
        match expr {
            Expr::Ident(name) => {
                (!at.this_is_module && self.properties.contains(name.as_str()) && !at.binds(name))
                    .then(|| Expr::Constraint(ExprBox::new(on_this(name)), BARE_NAME.into()))
            }
            Expr::Call(callee, args) => {
                let resolved_callee = match &**callee {
                    Expr::Ident(name) => (!at.this_is_module
                        && self.methods.contains(name.as_str())
                        // A call finds a method only, not a property or a
                        // variable that holds a function.
                        && !at.binds(&crate::parser::method_key(name))
                        && !is_base_name(name))
                    .then(|| callee.with(on_this(name))),
                    _ => self.boxed(callee, at),
                };
                let resolved: Vec<Option<Expr>> =
                    args.iter().map(|arg| self.expr(arg, at)).collect();
                if resolved_callee.is_none() && resolved.iter().all(Option::is_none) {
                    return None;
                }
                let args = args
                    .iter()
                    .zip(resolved)
                    .map(|(arg, resolved)| resolved.unwrap_or_else(|| arg.clone()))
                    .collect();
                let bare = resolved_callee.is_some() && matches!(**callee, Expr::Ident(_));
                let call = Expr::Call(resolved_callee.unwrap_or_else(|| callee.clone()), args);
                Some(match bare {
                    true => Expr::Constraint(ExprBox::new(call), BARE_NAME.into()),
                    false => call,
                })
            }
            Expr::New(name, body, params) => self
                .object(body, at)
                .map(|body| Expr::New(name.clone(), body, params.clone())),
            Expr::InferredNew(ty, body) => self
                .object(body, at)
                .map(|body| Expr::InferredNew(ty.clone(), body)),
            Expr::ObjectBody(body) => self.object(body, at).map(Expr::ObjectBody),
            Expr::Field(base, name) => self
                .boxed(base, at)
                .map(|base| Expr::Field(base, name.clone())),
            Expr::NullSafeField(base, name) => self
                .boxed(base, at)
                .map(|base| Expr::NullSafeField(base, name.clone())),
            Expr::Index(base, key) => self
                .pair((base, at), (key, at))
                .map(|(base, key)| Expr::Index(base, key)),
            Expr::Binop(op, left, right) => self
                .pair((left, at), (right, at))
                .map(|(left, right)| Expr::Binop(*op, left, right)),
            Expr::If(cond, then, otherwise) => {
                let resolved_cond = self.boxed(cond, at);
                let branches = self.pair((then, at), (otherwise, at));
                if resolved_cond.is_none() && branches.is_none() {
                    return None;
                }
                let (then, otherwise) =
                    branches.unwrap_or_else(|| (then.clone(), otherwise.clone()));
                let cond = resolved_cond.unwrap_or_else(|| cond.clone());
                Some(Expr::If(cond, then, otherwise))
            }
            Expr::Let(name, value, body) => self
                .pair((value, at), (body, &at.binding([name.as_str()])))
                .map(|(value, body)| Expr::Let(name.clone(), value, body)),
            Expr::Lambda(params, body) => self
                .expr(body, &at.binding(params.iter().map(String::as_str)))
                .map(|resolved| {
                    let resolved = Arc::new(resolved);
                    let changed = (Arc::clone(body), Arc::clone(&resolved));
                    self.lambdas.borrow_mut().push(changed);
                    Expr::Lambda(params.clone(), resolved)
                }),
            Expr::Is(value, ty) => self.boxed(value, at).map(|v| Expr::Is(v, ty.clone())),
            Expr::As(value, ty) => self.boxed(value, at).map(|v| Expr::As(v, ty.clone())),
            Expr::Checked(value, ty) => self.boxed(value, at).map(|v| Expr::Checked(v, ty.clone())),
            Expr::Unop(op, value) => self.boxed(value, at).map(|v| Expr::Unop(*op, v)),
            Expr::Throw(value) => self.boxed(value, at).map(Expr::Throw),
            Expr::Trace(value, site) => self.boxed(value, at).map(|v| Expr::Trace(v, site.clone())),
            Expr::Read(uri, from) => self.boxed(uri, at).map(|v| Expr::Read(v, from.clone())),
            Expr::ReadOrNull(uri, from) => self
                .boxed(uri, at)
                .map(|v| Expr::ReadOrNull(v, from.clone())),
            Expr::ReadGlob(uri, from) => {
                self.boxed(uri, at).map(|v| Expr::ReadGlob(v, from.clone()))
            }
            Expr::StringInterpolation(parts) => {
                let resolved: Vec<Option<Expr>> = parts
                    .iter()
                    .map(|part| match part {
                        StringInterpPart::Expr(expr) => self.expr(expr, at),
                        StringInterpPart::Literal(_) => None,
                    })
                    .collect();
                if resolved.iter().all(Option::is_none) {
                    return None;
                }
                let parts = parts.iter().zip(resolved);
                Some(Expr::StringInterpolation(
                    parts
                        .map(|(part, resolved)| {
                            resolved.map_or_else(|| part.clone(), StringInterpPart::Expr)
                        })
                        .collect(),
                ))
            }
            // The rest hold no expression a module's author wrote outside a
            // type, whose constraints are not resolved here.
            Expr::Null
            | Expr::Bool(_)
            | Expr::Int(_)
            | Expr::Float(_)
            | Expr::String(_)
            | Expr::Constraint(..)
            | Expr::Import(..)
            | Expr::ImportGlob(..)
            | Expr::TemplateLocals(..)
            | Expr::LateLocals(..) => None,
        }
    }
}
