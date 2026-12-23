#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum StringInterpPart {
    Literal(String),
    Expr(Expr),
}

/// The entries of an object, class or generator body. Shared so the
/// evaluator can hand a body to every object built from it without copying.
pub type Body = std::sync::Arc<Vec<Entry>>;

/// An annotation: `@Name { body }` or `@Name`
#[derive(Debug, Clone, PartialEq)]
pub struct Annotation {
    pub name: String,
    pub body: std::sync::Arc<Vec<Entry>>,
}

/// A pkl module (top-level file).
#[derive(Debug, Clone, PartialEq)]
pub struct Module {
    /// The name from the `module` declaration, if any.
    pub name: Option<String>,
    pub amends: Option<String>,
    pub extends: Option<String>,
    pub imports: Vec<Import>,
    /// URIs of the module's `import("...")` expressions, in source order.
    /// Glob `import*(...)` expressions are not included.
    pub import_exprs: Vec<String>,
    pub annotations: Vec<Annotation>,
    pub body: Body,
    /// Names of the module's `local` type aliases, which importers cannot see.
    pub local_type_aliases: std::collections::HashSet<String>,
    /// Const-scope violations inside lambdas passed to `catch`, which only
    /// fail when the lambda runs: the address of the lambda body and the message.
    pub deferred_const_violations: Vec<(std::sync::Arc<Expr>, String)>,
}

/// A class or type alias declaration as `pkl:reflect` describes it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Declaration {
    pub(crate) is_class: bool,
    pub(crate) name: std::sync::Arc<str>,
    /// Where the declaration starts, after its doc comment and annotations.
    pub(crate) at: SourcePos,
    pub(crate) doc: Option<std::sync::Arc<str>>,
    pub(crate) annotations: Vec<Annotation>,
    pub(crate) modifiers: Vec<Modifier>,
    /// For a class, the parent it extends, as written.
    pub(crate) parent: Option<String>,
    /// For a class, the start of each member in its body.
    pub(crate) members: Vec<(std::sync::Arc<str>, SourcePos)>,
    /// For a generic type alias, its type parameters.
    pub(crate) type_parameters: Vec<String>,
    /// For a type alias, the type it stands for, as written.
    pub(crate) target: Option<TypeExpr>,
    /// For a class, the methods of its body that have no body of their own
    /// (abstract or external), which the parsed entries leave out.
    pub(crate) bodyless_methods: Vec<BodylessMethod>,
    /// The parameter and return types of the methods its body declares.
    pub(crate) signatures: Vec<MethodSignature>,
    /// Whether it is declared inside a class or an object body rather than at
    /// the top level of its module.
    pub(crate) nested: bool,
}

/// The types a method declares, which its lambda does not keep.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MethodSignature {
    pub(crate) name: std::sync::Arc<str>,
    pub(crate) parameters: Vec<(String, Option<TypeExpr>)>,
    pub(crate) return_type: Option<TypeExpr>,
}

/// A method declared without a body, such as `abstract function f(): Int`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BodylessMethod {
    pub(crate) name: std::sync::Arc<str>,
    pub(crate) at: SourcePos,
    pub(crate) doc: Option<std::sync::Arc<str>>,
    pub(crate) annotations: Vec<Annotation>,
    pub(crate) modifiers: Vec<Modifier>,
    pub(crate) parameters: Vec<String>,
}

/// A line and column in a source file, both starting at 1.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct SourcePos {
    pub(crate) line: u32,
    pub(crate) col: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Import {
    pub uri: String,
    pub alias: Option<String>,
    /// `import*` glob import — result is a Mapping<String, Module>
    pub is_glob: bool,
}

/// Where a `trace(...)` expression appears: the traced expression's source
/// text, and the module path and line pkl reports with the traced value.
#[derive(Debug, Clone, PartialEq)]
pub struct TraceSite {
    pub source: String,
    pub module: String,
    pub line: usize,
}

/// A top-level or object entry.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Entry {
    /// `key = expr` or `key: Type = expr`
    Property(std::sync::Arc<Property>),
    /// `["key"] = expr` (dynamic key)
    DynProperty(Expr, Expr),
    /// `for (k, v in collection) { ... }`
    ForGenerator(ForGenerator),
    /// `when (cond) { ... }`
    WhenGenerator(WhenGenerator),
    /// `...spread`
    Spread(Expr),
    /// Bare element expression (used in Listing bodies)
    Elem(Expr),
    /// Member predicate: `[[predicate]] = expr` or `[[predicate]] { body }`
    /// (the body form is an `Expr::ObjectBody`). Applies to every element or
    /// entry of the amended object for which `predicate` holds, with `this`
    /// bound to the element or entry value.
    Predicate(Expr, Expr),
    /// Class definition: `[modifiers] class Name [extends Parent] { properties... }`
    /// Fields: (name, modifiers, optional_parent, body)
    ClassDef(String, Vec<Modifier>, Option<String>, Body),
    /// Type alias: `typealias Name = Type`. A generic alias also carries its
    /// parameters and the target as written, the type stored in the first
    /// field having them erased.
    TypeAlias(String, TypeExpr, Option<GenericAlias>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Property {
    pub annotations: Vec<Annotation>,
    /// The doc comment in front of the member, without the `///` markers.
    pub doc: Option<std::sync::Arc<str>>,
    pub modifiers: Vec<Modifier>,
    pub name: std::sync::Arc<str>,
    pub type_ann: Option<TypeExpr>,
    pub value: Option<Expr>,
    /// Object body amendment: `foo { ... }` (no `=`)
    pub body: Option<Body>,
    /// Declared with `function`: a method, whose `value` is the lambda it
    /// evaluates to. Methods are not members, so they take no part in an
    /// object's equality.
    pub is_method: bool,
}

impl Property {
    /// The name the member was declared with. Prefer this to
    /// [`name`](Property::name), which for a method also carries a marker that
    /// keeps it apart from properties and types.
    pub fn declared_name(&self) -> &str {
        crate::parser::method_name(&self.name)
    }
}

#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Modifier {
    Local,
    Const,
    Fixed,
    Hidden,
    Abstract,
    Open,
    External,
}

#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum TypeExpr {
    Named(String),
    Nullable(Box<TypeExpr>),
    Union(Vec<TypeExpr>),
    Generic(String, Vec<TypeExpr>),
    /// Constrained type: `Type(predicate)` e.g. `Int(this >= 0)`.
    /// Multiple source constraints are represented by a conjunctive expression.
    /// The third field says how to read the text of the type before the
    /// constraint (see [`BaseForm`]). The last field holds the source text of
    /// each constraint, in order, for the error of one that is violated.
    Constrained(String, Box<Expr>, BaseForm),
}

/// How the text of the base of a constrained type is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseForm {
    /// The text of a type, such as `List<Int>` or `C?` (the nullable `C`).
    Text,
    /// One name written in backticks, such as `C?`, whatever it holds.
    Quoted,
    /// The same quoted name, and null matches it too (the use `L?(c)` of an
    /// alias whose target is a quoted name).
    NullableQuoted,
}

impl TypeExpr {
    /// Whether the type can hold a `Listing` or `Mapping`, whose members are
    /// checked as they are read.
    pub fn holds_lazy_collection(&self) -> bool {
        match self {
            TypeExpr::Nullable(inner) => inner.holds_lazy_collection(),
            TypeExpr::Union(alternatives) => alternatives.iter().any(Self::holds_lazy_collection),
            TypeExpr::Generic(name, args) => {
                matches!(name.trim_start_matches('*'), "Listing" | "Mapping")
                    || args.iter().any(Self::holds_lazy_collection)
            }
            _ => false,
        }
    }

    /// Whether this is a `Listing<...>` type, possibly nullable.
    pub(crate) fn is_listing_type(&self) -> bool {
        match self {
            TypeExpr::Nullable(inner) => inner.is_listing_type(),
            TypeExpr::Generic(name, _) => name == "Listing",
            // A constrained listing, `Listing<T>(length > 0)`, stores its
            // base type as a name.
            TypeExpr::Constrained(base, _, _) => {
                let base = base.trim_start_matches('*').trim_end_matches('?');
                base == "Listing" || base.starts_with("Listing<")
            }
            _ => false,
        }
    }
}

/// The name of `ty` as written, with the constraints of its type arguments:
/// `List<String(!isEmpty)>`. A constrained type's own constraint is the one
/// that `Constrained` carries beside this name, so a type argument is the only
/// place a constraint is kept in the text.
pub(super) fn type_expr_constrained_name(ty: &TypeExpr) -> String {
    fn sources(constraint: &Expr, out: &mut Vec<String>) {
        match constraint {
            Expr::Binop(BinOp::And, left, right) => {
                sources(left, out);
                sources(right, out);
            }
            Expr::Constraint(_, text) => out.push(text.to_string()),
            _ => {}
        }
    }
    match ty {
        TypeExpr::Generic(name, args) => format!(
            "{}<{}>",
            name,
            args.iter()
                .map(type_expr_constrained_name)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        TypeExpr::Nullable(inner) => format!("{}?", type_expr_constrained_name(inner)),
        TypeExpr::Union(variants) => variants
            .iter()
            .map(type_expr_constrained_name)
            .collect::<Vec<_>>()
            .join("|"),
        TypeExpr::Constrained(base, constraint, _) => {
            let mut texts = Vec::new();
            sources(constraint, &mut texts);
            format!("{base}({})", texts.join(", "))
        }
        other => type_expr_runtime_name(other),
    }
}

pub(super) fn type_expr_runtime_name(ty: &TypeExpr) -> String {
    match ty {
        TypeExpr::Named(name) => name.clone(),
        TypeExpr::Nullable(inner) => format!("{}?", type_expr_runtime_name(inner)),
        TypeExpr::Union(_) => "Any".to_string(),
        TypeExpr::Generic(name, args) => format!(
            "{}<{}>",
            name,
            args.iter()
                .map(type_expr_runtime_name)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        TypeExpr::Constrained(name, _, _) => name.clone(),
    }
}

/// Whether `new { ... }` assigned to a property declared `ty` should build
/// `ty`: a Mapping or Listing (with or without type arguments), possibly
/// nullable or constrained, or a class or alias name resolved at evaluation.
pub(super) fn infers_new(ty: &TypeExpr) -> bool {
    match ty {
        TypeExpr::Generic(name, _) => matches!(name.as_str(), "Mapping" | "Listing"),
        TypeExpr::Nullable(inner) => infers_new(inner),
        TypeExpr::Constrained(base, _, _) => {
            let base = base.trim_end_matches('?');
            matches!(base.split('<').next(), Some("Mapping" | "Listing"))
        }
        TypeExpr::Named(name) => {
            // A type of an imported module is qualified: `lib.Names`.
            let simple = name.rsplit('.').next().unwrap_or(name);
            simple.starts_with(|c: char| c.is_ascii_uppercase())
                && !matches!(
                    name.as_str(),
                    "Dynamic" | "Any" | "Map" | "List" | "Set" | "Object"
                )
        }
        TypeExpr::Union(_) => false,
    }
}

/// Wrap a function body so that its typed parameters and its result type are
/// checked. Untyped parameters and `Any` need no check.
pub(crate) fn check_signature(
    params: &[(String, Option<TypeExpr>)],
    return_type: Option<&TypeExpr>,
    body: Expr,
) -> Expr {
    fn unchecked(ty: &TypeExpr) -> bool {
        match ty {
            TypeExpr::Named(name) => matches!(name.as_str(), "Any" | "unknown"),
            TypeExpr::Nullable(inner) => unchecked(inner),
            _ => false,
        }
    }
    let mut body = match return_type {
        Some(ty) if !unchecked(ty) => Expr::Checked(Box::new(body), ty.clone()),
        _ => body,
    };
    for (name, ty) in params.iter().rev() {
        if let Some(ty) = ty
            && !unchecked(ty)
        {
            // A parameter that holds a `Listing` or `Mapping` is rebound to
            // the value as checked, whose members are checked when read.
            let bound = if ty.holds_lazy_collection() {
                name.as_str()
            } else {
                "_"
            };
            body = Expr::Let(
                bound.to_string(),
                Box::new(Expr::Checked(
                    Box::new(Expr::Ident(name.clone())),
                    ty.clone(),
                )),
                Box::new(body),
            );
        }
    }
    body
}

/// Whether `expr` has an untyped `new { ... }` in a result position.
pub(crate) fn has_untyped_result_new(expr: &Expr) -> bool {
    match expr {
        Expr::New(None, _, _) => true,
        Expr::If(_, then_expr, else_expr) => {
            has_untyped_result_new(then_expr) || has_untyped_result_new(else_expr)
        }
        Expr::Let(_, _, body)
        | Expr::Trace(body, _)
        | Expr::Constraint(body, _)
        | Expr::TemplateLocals(_, body)
        | Expr::LateLocals(_, body) => has_untyped_result_new(body),
        _ => false,
    }
}

/// For a declared `Mixin` or `Mixin<T>` type, `expr` with each untyped
/// `new { ... }` in a result position made a `new Mixin { ... }`.
pub(crate) fn mixin_typed_new(expr: &Expr, ty: &TypeExpr) -> Option<Expr> {
    if !matches!(ty, TypeExpr::Named(n) | TypeExpr::Generic(n, _) if n == "Mixin")
        || !has_untyped_result_new(expr)
    {
        return None;
    }
    let mut rewritten = expr.clone();
    rewrite_untyped_result_new(&mut rewritten, &mut |entries| {
        Expr::New(Some("Mixin".to_string()), entries, Vec::new())
    });
    Some(rewritten)
}

/// Propagate the method's expected result type through result expressions only.
/// Nested members and call arguments have their own inference contexts.
pub(crate) fn infer_method_return_new(expr: &mut Expr, return_type: &TypeExpr) {
    rewrite_untyped_result_new(expr, &mut |entries| {
        Expr::InferredNew(return_type.clone(), entries)
    });
}

/// Replace each untyped `new { ... }` in a result position of `expr`.
pub(crate) fn rewrite_untyped_result_new(expr: &mut Expr, rewrite: &mut impl FnMut(Body) -> Expr) {
    match expr {
        Expr::New(None, entries, _) => *expr = rewrite(std::mem::take(entries)),
        Expr::If(_, then_expr, else_expr) => {
            rewrite_untyped_result_new(then_expr, rewrite);
            rewrite_untyped_result_new(else_expr, rewrite);
        }
        Expr::Let(_, _, body)
        | Expr::Trace(body, _)
        | Expr::Constraint(body, _)
        | Expr::TemplateLocals(_, body)
        | Expr::LateLocals(_, body) => rewrite_untyped_result_new(body, rewrite),
        _ => {}
    }
}

/// An expression.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Expr {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(std::sync::Arc<str>),
    Ident(String),
    /// `new TypeName? { entries... }`
    /// The third field holds optional generic type parameter names (e.g., `<String, Step>`).
    New(Option<String>, Body, Vec<String>),
    /// An implicit `new` whose parent is inferred from a method return type.
    InferredNew(TypeExpr, Body),
    /// `expr.field`
    Field(Box<Expr>, String),
    /// `expr[key]`
    Index(Box<Expr>, Box<Expr>),
    /// `expr(args...)`
    Call(Box<Expr>, Vec<Expr>),
    /// `if (cond) then else`
    If(Box<Expr>, Box<Expr>, Box<Expr>),
    /// `let (name = val) body`
    Let(String, Box<Expr>, Box<Expr>),
    /// `expr is Type`
    Is(Box<Expr>, TypeExpr),
    /// `expr as Type`
    As(Box<Expr>, TypeExpr),
    /// A value that must match a declared type: a function's argument or
    /// result. Unlike `as`, a type pklr cannot model accepts the value, as
    /// it does for a declared property.
    Checked(Box<Expr>, TypeExpr),
    /// Binary operation
    Binop(BinOp, Box<Expr>, Box<Expr>),
    /// Unary operation
    Unop(UnOp, Box<Expr>),
    /// Object/listing literal — anonymous `{ ... }`
    ObjectBody(Body),
    /// String interpolation: alternating literal strings and expressions
    StringInterpolation(Vec<StringInterpPart>),
    /// Null-safe field access: `expr?.field`
    NullSafeField(Box<Expr>, String),
    /// Lambda: `(params) -> body`
    Lambda(std::sync::Arc<[String]>, std::sync::Arc<Expr>),
    /// `throw("msg")`
    Throw(Box<Expr>),
    /// `trace(expr)`, with where it appears for the trace message.
    Trace(Box<Expr>, std::sync::Arc<TraceSite>),
    /// A type constraint with its source text, for error messages. Evaluates as
    /// the inner expression.
    Constraint(Box<Expr>, String),
    /// `read("uri")`. Fields: the URI, and the path of the module the
    /// expression was written in, which relative URIs resolve against.
    Read(Box<Expr>, String),
    /// `read?("uri")` — returns null on failure
    ReadOrNull(Box<Expr>, String),
    /// `read*("glob")`
    ReadGlob(Box<Expr>, String),
    /// `import("uri")` — evaluates the imported module as a value.
    /// Fields: the URI, and the path of the module the expression was written in,
    /// which relative URIs resolve against.
    Import(String, String),
    /// `import*("glob")` — Mapping of matched module paths to their values.
    /// Fields: the glob pattern, and the path of the module the expression was
    /// written in, which relative patterns resolve against.
    ImportGlob(String, String),
    /// An expression written in a module that amended objects inherit from:
    /// the module's `local` bindings shadow whatever an amending module
    /// declared under the same names while the expression is evaluated.
    TemplateLocals(LocalBindings, Box<Expr>),
    /// An expression written in a module whose `local` properties or methods
    /// depend on members that an amending or extending module may override.
    /// Those `local` declarations are evaluated against the amended module's
    /// scope before evaluating the inner expression.
    LateLocals(LateLocalBindings, Box<Expr>),
}

/// The values of a module's `local` members, captured when the module's
/// scope was complete.
#[derive(Debug, Clone)]
pub struct LocalBindings(pub std::sync::Arc<Vec<(std::sync::Arc<str>, crate::value::Value)>>);

impl PartialEq for LocalBindings {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

/// A module's `local` property and method declarations that must be evaluated
/// late against the amending or extending module's scope.
#[derive(Debug, Clone)]
pub struct LateLocalBindings(pub std::sync::Arc<Vec<std::sync::Arc<Property>>>);

impl PartialEq for LateLocalBindings {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    IntDiv,
    Pow,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    NullCoalesce,
    Pipe,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum UnOp {
    Neg,
    Not,
    NonNull,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ForGenerator {
    pub key_var: Option<String>,
    pub val_var: String,
    pub collection: Expr,
    pub body: Body,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WhenGenerator {
    pub condition: Expr,
    pub body: Body,
    pub else_body: Option<Body>,
}

/// The parameters of a generic type alias and its target as written.
pub type GenericAlias = std::sync::Arc<(Vec<String>, TypeExpr)>;

/// Replace the type parameters of a generic type alias in its target by
/// `unknown`, which accepts every value. Evaluation does not know an alias's
/// parameters, and a parameter named like a real alias (`typealias Pair<Foo> =
/// List<Foo>`) must not be resolved as that alias.
pub(crate) fn erase_type_parameters(ty: TypeExpr, parameters: &[String]) -> TypeExpr {
    if parameters.is_empty() {
        return ty;
    }
    fn erase_word(text: &str, parameters: &[String]) -> String {
        let mut out = String::with_capacity(text.len());
        let mut word = String::new();
        let flush = |word: &mut String, out: &mut String| {
            if parameters.iter().any(|p| p == word) {
                out.push_str("unknown");
            } else {
                out.push_str(word);
            }
            word.clear();
        };
        // Words inside a string literal type (`Listing<"T">`) are text, not
        // type names.
        let mut in_string = false;
        let mut escaped = false;
        for c in text.chars() {
            if in_string {
                out.push(c);
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    in_string = false;
                }
            } else if c.is_alphanumeric() || c == '_' || c == '.' {
                word.push(c);
            } else if c == '"' {
                flush(&mut word, &mut out);
                out.push(c);
                in_string = true;
            } else {
                flush(&mut word, &mut out);
                out.push(c);
            }
        }
        flush(&mut word, &mut out);
        out
    }
    match ty {
        TypeExpr::Named(name) => {
            let (star, bare) = match name.strip_prefix('*') {
                Some(bare) => ("*", bare),
                None => ("", name.as_str()),
            };
            if parameters.iter().any(|p| p == bare) {
                TypeExpr::Named(format!("{star}unknown"))
            } else {
                TypeExpr::Named(name)
            }
        }
        TypeExpr::Nullable(inner) => {
            TypeExpr::Nullable(Box::new(erase_type_parameters(*inner, parameters)))
        }
        TypeExpr::Union(variants) => TypeExpr::Union(
            variants
                .into_iter()
                .map(|variant| erase_type_parameters(variant, parameters))
                .collect(),
        ),
        TypeExpr::Generic(name, args) => TypeExpr::Generic(
            name,
            args.into_iter()
                .map(|arg| erase_type_parameters(arg, parameters))
                .collect(),
        ),
        TypeExpr::Constrained(base, constraint, quoted) => {
            TypeExpr::Constrained(erase_word(&base, parameters), constraint, quoted)
        }
    }
}
