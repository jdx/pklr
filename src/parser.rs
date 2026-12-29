use crate::error::{Error, Result, SourceLocation, SourceText};
use crate::lexer::{StringPart, Token, TokenKind};

mod ast;
mod checks;
mod cursor;
mod decls;
mod expr;
mod imports;
mod objects;
mod types;
mod validate;

pub use ast::BaseForm;
pub use ast::{
    Annotation, At, BinOp, Body, Entry, Expr, ExprBox, ForGenerator, GenericAlias, Import,
    LateLocalBindings, LocalBindings, Modifier, Module, Property, SourceStr, StringInterpPart,
    TraceSite, TypeExpr, UnOp, WhenGenerator,
};
pub(crate) use ast::{BodylessMethod, Declaration, MethodSignature, SourcePos};
use ast::{
    check_signature, erase_type_parameters, infers_new, type_expr_constrained_name,
    type_expr_runtime_name,
};
pub(crate) use ast::{
    has_untyped_result_new, infer_method_return_new, mixin_typed_new, rewrite_untyped_result_new,
};
use checks::*;
use cursor::*;
use decls::*;
use expr::MethodScopes;
pub use imports::collect_imports;
pub(crate) use imports::collect_imports_with_kind;
use objects::*;

pub fn parse(tokens: &[Token]) -> Result<Module> {
    parse_named(tokens, "", "<input>")
}

pub fn parse_named(tokens: &[Token], source: &str, name: &str) -> Result<Module> {
    let mut p = Parser::new(tokens, source, name);
    p.parse_module()
}

/// Parse a module together with the declarations `pkl:reflect` describes,
/// which the public `Module` does not carry.
pub(crate) fn parse_named_declarations(
    tokens: &[Token],
    source: &str,
    name: &str,
) -> Result<(Module, std::sync::Arc<Vec<Declaration>>)> {
    let mut p = Parser::new(tokens, source, name);
    let module = p.parse_module()?;
    Ok((module, std::mem::take(&mut p.declarations).into()))
}

/// [`parse_named_declarations`] for one of Apple's modules embedded here,
/// whose `minPklVersion` names the release it is copied from.
pub(crate) fn parse_embedded(
    tokens: &[Token],
    source: &str,
    name: &str,
) -> Result<(Module, std::sync::Arc<Vec<Declaration>>)> {
    let mut p = Parser::new(tokens, source, name);
    p.embedded = true;
    let module = p.parse_module()?;
    Ok((module, std::mem::take(&mut p.declarations).into()))
}

pub fn parse_expr_tokens(tokens: &[Token], source: &str, name: &str) -> Result<Expr> {
    let mut p = Parser::new(tokens, source, name);
    let expr = p.parse_expr()?;
    if !p.at_eof() {
        return Err(p.unexpected_token("end of file"));
    }
    Ok(expr)
}

#[cfg(feature = "eval-core")]
pub(crate) fn parse_type_name(name: &str) -> Result<TypeExpr> {
    if name.contains(ALIAS_CLASS_PREFIX) {
        return parse_type_name_with_alias_classes(name);
    }
    let tokens = crate::lexer::lex(name)?;
    Parser::for_text(&tokens, name, "<type>", None).parse_type()
}

/// What [`alias_class_key`] starts with. Source cannot spell it: the lexer
/// refuses a NUL.
#[cfg(feature = "eval-core")]
const ALIAS_CLASS_PREFIX: &str = "\0pklr:alias_class:";

/// The name an imported alias binds the class `name` under, when the class is
/// no member of the module imported (`Pkg.Base.Step`, or a `local` class), so
/// that only the alias names it. After the prefix it is one plain identifier,
/// whatever characters a quoted `name` holds.
#[cfg(feature = "eval-core")]
pub(crate) fn alias_class_key(name: &str) -> String {
    use std::fmt::Write;
    let mut key = format!("{ALIAS_CLASS_PREFIX}x");
    for byte in name.bytes() {
        let _ = write!(key, "{byte:02x}");
    }
    key
}

/// The class name that `key` was made from by [`alias_class_key`].
#[cfg(feature = "eval-core")]
pub(crate) fn alias_class_name(key: &str) -> Option<String> {
    let hex = key.strip_prefix(ALIAS_CLASS_PREFIX)?.strip_prefix('x')?;
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

/// [`parse_type_name`] for a type whose text holds an [`alias_class_key`],
/// which the lexer refuses: it reads a stand-in, and the parser the key.
#[cfg(feature = "eval-core")]
#[cold]
fn parse_type_name_with_alias_classes(name: &str) -> Result<TypeExpr> {
    // No name in the text can start with the stand-in, so each token that
    // does was a key.
    let mut stand_in = "alias_class_".to_string();
    while name.contains(&stand_in) {
        stand_in.push('_');
    }
    let text = name.replace(ALIAS_CLASS_PREFIX, &stand_in);
    let mut tokens = crate::lexer::lex(&text)?;
    for token in &mut tokens {
        if let TokenKind::Ident(ident) = &mut token.kind
            && let Some(rest) = ident.strip_prefix(&stand_in)
        {
            *ident = format!("{ALIAS_CLASS_PREFIX}{rest}");
        }
    }
    Parser::for_text(&tokens, &text, "<type>", None).parse_type()
}

/// The nesting limit of the parser and lexer on a stack of unknown size, such
/// as a direct call to [`parse`]. Evaluation runs on a large stack of its own,
/// where the parser allows far deeper nesting.
pub const MAX_NESTING_DEPTH: usize = crate::stack::SMALL_STACK_PARSER_DEPTH;

/// The nesting limit that applies on the current thread's stack.
fn nesting_limit() -> usize {
    if crate::stack::on_large_stack() {
        crate::stack::PARSER_DEPTH
    } else {
        MAX_NESTING_DEPTH
    }
}

/// Whether any module parsed so far calls `getClass()` on its enclosing object
/// without a receiver. Only then does the evaluator track the class of each
/// object body for it.
pub(crate) static BARE_GET_CLASS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// What [`method_key`] adds to a name. Source cannot spell it: the lexer refuses
/// a NUL in an identifier.
pub(crate) const METHOD_KEY_SUFFIX: &str = "\0()";

/// The member name of the method `name`. Pkl looks methods up separately from
/// properties and types, which members and bindings here do not.
pub(crate) fn method_key(name: &str) -> String {
    format!("{name}{METHOD_KEY_SUFFIX}")
}

/// A bloom filter of the method names declared by any module parsed so far.
static DECLARED_METHODS: [std::sync::atomic::AtomicU64; 64] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 64];

/// The word and bit of [`DECLARED_METHODS`] that stand for `name`.
fn method_bit(name: &str) -> (usize, u64) {
    let hash = std::hash::BuildHasher::hash_one(&rustc_hash::FxBuildHasher, name);
    // The high bits are the best mixed.
    ((hash >> 58) as usize, 1 << ((hash >> 52) & 63))
}

/// [`method_key`], for a method declaration.
fn declare_method(name: &str) -> String {
    let (word, bit) = method_bit(name);
    DECLARED_METHODS[word].fetch_or(bit, std::sync::atomic::Ordering::Relaxed);
    method_key(name)
}

/// [`method_key`] if a method of this name may exist. Dependency analysis asks
/// for every identifier, and few of them name a method.
pub(crate) fn declared_method_key(name: &str) -> Option<String> {
    let (word, bit) = method_bit(name);
    (DECLARED_METHODS[word].load(std::sync::atomic::Ordering::Relaxed) & bit != 0)
        .then(|| method_key(name))
}

/// The name a method was declared with, given its member name.
pub(crate) fn method_name(key: &str) -> &str {
    key.strip_suffix(METHOD_KEY_SUFFIX).unwrap_or(key)
}

/// The doc comment, annotations and modifiers in front of a member.
#[derive(Default, Clone)]
struct MemberHeader {
    /// Offset of the first doc comment line
    doc_comment: Option<usize>,
    /// The text of the doc comment, without the `///` markers
    doc: Option<std::sync::Arc<str>>,
    annotations: Vec<Annotation>,
    /// Offset of the first annotation
    annotations_start: Option<usize>,
    /// Where the declaration proper starts: its first modifier or keyword.
    at: SourcePos,
    /// Modifiers and their offsets
    modifiers: Vec<(Modifier, usize)>,
}

impl MemberHeader {
    fn is_empty(&self) -> bool {
        self.doc_comment.is_none() && self.annotations.is_empty() && self.modifiers.is_empty()
    }

    fn start(&self) -> Option<usize> {
        self.doc_comment
            .or(self.annotations_start)
            .or(self.modifiers.first().map(|(_, offset)| *offset))
    }

    fn modifiers(&self) -> Vec<Modifier> {
        self.modifiers.iter().map(|(m, _)| m.clone()).collect()
    }

    fn has(&self, modifier: Modifier) -> bool {
        self.modifiers.iter().any(|(m, _)| *m == modifier)
    }
}

/// The kind of declaration a set of modifiers is attached to.
#[derive(Clone, Copy)]
enum MemberKind {
    Module,
    AmendingModule,
    Class,
    TypeAlias,
    Method,
    Property,
    ObjectMember,
}

impl MemberKind {
    fn allows(self, modifier: &Modifier) -> bool {
        use Modifier::*;
        match self {
            MemberKind::Module => matches!(modifier, Abstract | Open),
            MemberKind::AmendingModule => false,
            MemberKind::Class => matches!(modifier, Abstract | Open | Local | External),
            MemberKind::TypeAlias => matches!(modifier, Local | External),
            MemberKind::Method => matches!(modifier, Abstract | Local | External | Const),
            MemberKind::Property => {
                matches!(
                    modifier,
                    Abstract | Local | Hidden | External | Fixed | Const
                )
            }
            MemberKind::ObjectMember => matches!(modifier, Local | Const),
        }
    }

    fn description(self) -> &'static str {
        match self {
            MemberKind::Module => "modules",
            MemberKind::AmendingModule => "modules that amend another module",
            MemberKind::Class => "classes",
            MemberKind::TypeAlias => "type aliases",
            MemberKind::Method => "methods",
            MemberKind::Property => "properties",
            MemberKind::ObjectMember => "object members",
        }
    }
}

struct Parser<'a> {
    tokens: &'a [Token],
    /// Where `tokens` declare methods, found when first asked for.
    method_scopes: std::rc::Rc<std::cell::OnceCell<MethodScopes>>,
    /// The tokens of the module, and of the interpolations in it, that hold the
    /// interpolation being parsed, with their `method_scopes`.
    enclosing: Vec<(&'a [Token], std::rc::Rc<std::cell::OnceCell<MethodScopes>>)>,
    source: &'a str,
    name: &'a str,
    /// `source` and `name`, for the positions of the nodes parsed. `None` when
    /// the text is a type name that evaluation made.
    text: Option<std::sync::Arc<SourceText>>,
    /// See [`parse_embedded`].
    embedded: bool,
    pos: usize,
    /// URIs of `import(...)` expressions parsed in this module.
    import_exprs: Vec<String>,
    /// End offset of the last consumed token.
    prev_end: usize,
    /// Line of the last consumed token, used when no source is available.
    prev_line: usize,
    /// Whether the module amends another module.
    amending: bool,
    /// Simple class names of `new` expressions and their offsets, checked
    /// against the module's declarations once it is parsed.
    new_types: Vec<(String, usize)>,
    /// Qualifiers of `new q.Type` expressions and their offsets, which must be imports.
    new_qualifiers: Vec<(String, usize)>,
    /// Type parameter names for aliases currently being parsed.
    type_alias_parameters: std::collections::HashMap<String, Vec<String>>,
    /// Local aliases are resolved only if a value requires them, so their
    /// definitions are intentionally excluded from the module-level cycle
    /// check.
    local_type_aliases: std::collections::HashSet<String>,
    /// The module-level subset of `local_type_aliases`, which importers cannot see.
    module_local_type_aliases: std::collections::HashSet<String>,
    /// Simple type names written in annotations, `is`/`as`, type arguments,
    /// constraints and `new` outside a type alias's own definition.
    type_uses: std::collections::HashSet<String>,
    /// Whether the type being parsed is a type alias's definition.
    in_alias_definition: Option<String>,
    /// The type names each alias's definition uses, constraint predicates
    /// (`is`, `as`) included.
    alias_definition_uses: std::collections::HashMap<String, std::collections::HashSet<String>>,
    /// Expressions and type constraints currently nested around the cursor.
    depth: usize,
    /// The classes and type aliases declared so far, for `pkl:reflect`.
    declarations: Vec<Declaration>,
    /// How many class or object bodies enclose what is being parsed.
    declaration_nesting: u32,
    /// The methods without a body in the class being parsed.
    bodyless_methods: Vec<BodylessMethod>,
    /// The signatures of the methods in the class (or module) being parsed.
    method_signatures: Vec<MethodSignature>,
}
