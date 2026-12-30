//! A module's `output` (`value`, `renderer`, `text`) and the `pkl:base`
//! classes behind it: the renderers, `RenderDirective` and `ModuleOutput`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustc_hash::FxHashMap as HashMap;

use super::render::{self, Converters, Invoke, Kind, RendererKind, Settings};
use super::types::resolve_dotted;
use super::{
    Evaluator, MODULE_OUTPUT_TEXT_CONTEXT, Scope, SourceScope, entries_mention,
    property_reference_names, seed_builtins, type_reference_names,
};
use crate::error::{Error, LocateError, Result};
use crate::lexer;
use crate::parser::{Entry, Expr, Modifier, Module, Property, TypeExpr};
use crate::value::{ListKind, ListValue, ObjectMap, ObjectSource, Value};

/// The `pkl:base` classes pklr provides, as Pkl source, one entry per class
/// so that evaluating one parses only it. Their methods (`renderDocument`,
/// `renderValue`) are implemented natively.
const BASE_CLASSES: &[(&str, &str)] = &[
    (
        "ModuleOutput",
        r#"
open class ModuleOutput {}
"#,
    ),
    (
        "RenderDirective",
        r#"
class RenderDirective {
  text: String
}
"#,
    ),
    (
        "Resource",
        r#"
class Resource {
  uri: String
  text: String
  base64: String
}
"#,
    ),
    (
        "ConvertProperty",
        r#"
// The `render` function is left undeclared: a subclass overriding an inherited
// property does not yet see its own sibling members from the override.
open class ConvertProperty {}
"#,
    ),
    (
        "PcfRenderer",
        r#"
class PcfRenderer {
  extension = "pcf"
  indent: String = "  "
  omitNullProperties: Boolean = false
  useCustomStringDelimiters: Boolean = false
  converters = new Mapping {}
  convertPropertyTransformers: Mapping<Class, Mixin<ConvertProperty>> = new Mapping {}
}
"#,
    ),
    (
        "JsonRenderer",
        r#"
class JsonRenderer {
  extension = "json"
  indent: String = "  "
  omitNullProperties: Boolean = true
  converters = new Mapping {}
  convertPropertyTransformers: Mapping<Class, Mixin<ConvertProperty>> = new Mapping {}
}
"#,
    ),
    (
        "YamlRenderer",
        r#"
class YamlRenderer {
  extension = "yaml"
  mode = "compat"
  indentWidth: Int = 2
  omitNullProperties: Boolean = true
  isStream: Boolean = false
  converters = new Mapping {}
  convertPropertyTransformers: Mapping<Class, Mixin<ConvertProperty>> = new Mapping {}
}
"#,
    ),
    (
        "PListRenderer",
        r#"
class PListRenderer {
  extension = "plist"
  indent: String = "  "
  converters = new Mapping {}
  convertPropertyTransformers: Mapping<Class, Mixin<ConvertProperty>> = new Mapping {}
}
"#,
    ),
    (
        "PropertiesRenderer",
        r#"
class PropertiesRenderer {
  extension = "properties"
  omitNullProperties: Boolean = true
  restrictCharset: Boolean = false
  converters = new Mapping {}
  convertPropertyTransformers: Mapping<Class, Mixin<ConvertProperty>> = new Mapping {}
}
"#,
    ),
];

/// Names of the classes defined by [`BASE_CLASSES`].
pub(super) const BUILTIN_CLASS_NAMES: &[&str] = &[
    "ModuleOutput",
    "RenderDirective",
    "Resource",
    "ConvertProperty",
    "PcfRenderer",
    "JsonRenderer",
    "YamlRenderer",
    "PropertiesRenderer",
    "PListRenderer",
];

/// How an `output` uses the module it belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OutputUse {
    /// It sets no value, so the module itself is rendered.
    RendersModule,
    /// It takes members of the module by name.
    ReadsMembers,
    /// Its own members use `module` as a value, which carries the failed
    /// members of the module, so using one of those reports it.
    UsesModule,
    /// It uses the module as a value in a way that can lose a failure.
    HoldsModule,
}

/// `expr` with each `module.name` in it replaced with the bare `name`, except
/// for the names in `own`, which mean something else there.
fn by_name(expr: &Expr, own: &[&str]) -> Expr {
    use crate::parser::{ExprBox, StringInterpPart};
    let boxed = |expr: &ExprBox| expr.with(by_name(expr, own));
    match expr {
        Expr::Field(object, name)
            if matches!(&**object, Expr::Ident(object) if object == "module")
                && !own.contains(&name.as_str()) =>
        {
            Expr::Ident(name.as_str().into())
        }
        Expr::Field(object, name) => Expr::Field(boxed(object), name.clone()),
        Expr::Index(object, key) => Expr::Index(boxed(object), boxed(key)),
        Expr::Binop(op, a, b) => Expr::Binop(*op, boxed(a), boxed(b)),
        Expr::Call(callee, args) => Expr::Call(
            match &**callee {
                // A method, such as `toMap`, can read every member.
                Expr::Field(object, _) if matches!(&**object, Expr::Ident(object) if object == "module") => {
                    callee.clone()
                }
                _ => boxed(callee),
            },
            args.iter().map(|arg| by_name(arg, own)).collect(),
        ),
        Expr::If(condition, yes, no) => Expr::If(boxed(condition), boxed(yes), boxed(no)),
        Expr::Unop(op, value) => Expr::Unop(*op, boxed(value)),
        Expr::Is(value, ty) => Expr::Is(boxed(value), ty.clone()),
        Expr::As(value, ty) => Expr::As(boxed(value), ty.clone()),
        Expr::StringInterpolation(parts) => Expr::StringInterpolation(
            parts
                .iter()
                .map(|part| match part {
                    StringInterpPart::Expr(expr) => StringInterpPart::Expr(by_name(expr, own)),
                    part => part.clone(),
                })
                .collect(),
        ),
        // A function, such as a method of the module.
        Expr::Lambda(params, body) => {
            let mut own = own.to_vec();
            own.extend(params.iter().map(String::as_str));
            Expr::Lambda(params.clone(), Arc::new(by_name(body, &own)))
        }
        expr => expr.clone(),
    }
}

/// `output` with each `module.name` that one of its members reads replaced with
/// the bare `name`, for finding what it reads. Any other use of `module` stays.
fn module_reads_by_name(output: &Property) -> Property {
    let Some(body) = &output.body else {
        return output.clone();
    };
    let own: Vec<&str> = body
        .iter()
        .filter_map(|entry| match entry {
            Entry::Property(prop) => Some(&*prop.name),
            _ => None,
        })
        .collect();
    let entries: Vec<Entry> = body
        .iter()
        .map(|entry| match entry {
            Entry::Property(prop) => Entry::Property(Arc::new(Property {
                value: prop.value.as_ref().map(|value| by_name(value, &own)),
                ..(**prop).clone()
            })),
            entry => entry.clone(),
        })
        .collect();
    Property {
        body: Some(entries.into()),
        ..output.clone()
    }
}

/// A module that the top-level module amends or extends, for evaluating its
/// `output`.
#[derive(Clone)]
pub(super) struct BaseModule {
    path: PathBuf,
    /// Names the module binds lexically: locals, imports, classes and type
    /// aliases.
    lexical: Vec<String>,
}

/// The names `module` binds lexically: its locals, imports, classes and
/// type aliases.
pub(super) fn lexical_names(module: &Module) -> Vec<String> {
    let imports = module.imports.iter().map(|import| {
        import.alias.clone().unwrap_or_else(|| {
            let last = import.uri.rsplit(['/', ':']).next().unwrap_or(&import.uri);
            last.strip_suffix(".pkl").unwrap_or(last).to_string()
        })
    });
    let members = module.body.iter().filter_map(|entry| match entry {
        Entry::Property(prop) if prop.modifiers.contains(&Modifier::Local) => {
            Some(prop.name.to_string())
        }
        Entry::ClassDef(name, ..) | Entry::TypeAlias(name, ..) => Some(name.to_string()),
        _ => None,
    });
    imports.chain(members).collect()
}

/// `pkl:jsonnet`, as Pkl source. pklr keeps functions and classes in one
/// namespace, so the classes its functions build are named `...Class`.
const JSONNET_MODULE: &str = r#"
class Property extends ConvertProperty {
  name: String
  render = (prop, renderer) -> if (renderer is Renderer) Pair(name, prop.value) else prop
}
function ImportStr(_path: String) = new ImportStrClass { path = _path }

function ExtVar(_name: String) = new ExtVarClass { name = _name }

class Renderer {
  extension = "jsonnet"
  indent: String? = "  "
  omitNullProperties: Boolean = true
  converters = new Mapping {}
  convertPropertyTransformers: Mapping<Class, Mixin<ConvertProperty>> = new Mapping {}
}

class ImportStrClass { path: String }
class ExtVarClass { name: String }
"#;

/// `pkl:shell`, as Pkl source.
const SHELL_MODULE: &str = r##"
function escapeWithSingleQuotes(str: String): String =
  str.replaceAllMapped(Regex("[^']+|'"), (m) -> if (m.value == "'") #"\'"# else "'\(m.value)'")
"##;

/// Apple's own `pkl:semver`, unchanged, at the version in `mise.toml`.
const SEMVER_MODULE: &str = include_str!("stdlib/semver.pkl");

/// `pkl:platform`'s classes. Its `current` describes pklr and the host, so
/// the source is completed by [`platform_module_source`].
const PLATFORM_MODULE: &str = r#"
class Platform {
  language: Language
  runtime: Runtime
  virtualMachine: VirtualMachine
  operatingSystem: OperatingSystem
  processor: Processor
}

class Language { version: String }

class Runtime {
  name: String
  version: String
}

class VirtualMachine {
  name: String
  version: String
}

class OperatingSystem {
  name: "macOS" | "Linux" | "Windows" | String
  version: String
}

class Processor { architecture: String }
"#;

/// `pkl:platform` with `current` filled in for the running host. pklr is not
/// a JVM, so the virtual machine is reported as `pklr` as well.
fn platform_module_source() -> String {
    let os = match std::env::consts::OS {
        "macos" => "macOS",
        "linux" => "Linux",
        "windows" => "Windows",
        other => other,
    };
    let version = env!("CARGO_PKG_VERSION");
    format!(
        r#"{PLATFORM_MODULE}
current: Platform = new Platform {{
  language {{ version = "0.32.2" }}
  runtime {{ name = "pklr"; version = "{version}" }}
  virtualMachine {{ name = "pklr"; version = "{version}" }}
  operatingSystem {{ name = "{os}"; version = "unknown" }}
  processor {{ architecture = "{arch}" }}
}}
"#,
        arch = std::env::consts::ARCH,
    )
}

/// `pkl:ref`, as Pkl source. Reference values are built and read natively
/// (see `eval/reference.rs`); the class here names their type.
const REF_MODULE: &str = r#"
abstract class Domain {
  abstract function renderReference(reference: Reference<Domain, Any>): String
}

class Access {
  fixed isProperty: Boolean = property != null
  fixed isSubscript: Boolean = property == null
  property: String(key == null)?
  key: Any
}

class Reference {}
"#;

/// `pkl:json`, as Pkl source.
const JSON_MODULE: &str = r#"
class Property extends ConvertProperty {
  name: String
  render = (prop, renderer) -> if (renderer is JsonRenderer) Pair(name, prop.value) else prop
}
class Parser {
  useMapping: Boolean = false
  converters = new Mapping {}
}
"#;

/// `pkl:yaml`, as Pkl source.
const YAML_MODULE: &str = r#"
class Property extends ConvertProperty {
  name: String
  render = (prop, renderer) -> if (renderer is YamlRenderer) Pair(name, prop.value) else prop
}
class Parser {
  mode: "compat" | "1.1" | "1.2" = "compat"
  useMapping: Boolean = false
  converters = new Mapping {}
  maxCollectionAliases: Int32 = 50
}
"#;

/// `pkl:xml`, as Pkl source.
const XML_MODULE: &str = r#"
class Property extends ConvertProperty {
  name: String
  render = (prop, renderer) -> if (renderer is Renderer) Pair(name, prop.value) else prop
}
class Renderer {
  extension = "xml"
  indent: String = "  "
  xmlVersion: String = "1.0"
  rootElementName: String = "root"
  rootElementAttributes = new Mapping {}
  converters = new Mapping {}
  convertPropertyTransformers: Mapping<Class, Mixin<ConvertProperty>> = new Mapping {}
}

function Element(_name: String): Dynamic = new Dynamic {
  _isXmlElement = true
  name = _name
  attributes = new Mapping {}
  isBlockFormat = true
}
function Inline(_value) = new InlineClass { value = _value }
class InlineClass { value: Any }
function Comment(_text: String) = new CommentClass { text = _text }
class CommentClass { text: String; isBlockFormat: Boolean = true }
function CData(_text: String) = new CDataClass { text = _text }
class CDataClass { text: String }
"#;

/// Calls converter functions through the evaluator, at the call depth of
/// the rendering that runs them.
struct Invoker<'e>(&'e mut Evaluator, usize);

impl Invoke for Invoker<'_> {
    fn invoke(&mut self, function: &Value, arg: Value) -> Result<Value> {
        self.0.invoke_lambda(function, &[arg], self.1)
    }

    fn invoke_all(&mut self, function: &Value, args: &[Value]) -> Result<Value> {
        self.0.invoke_lambda(function, args, self.1)
    }

    fn property_annotations(
        &mut self,
        source: &crate::value::ObjectSource,
        name: &str,
    ) -> Result<Vec<Value>> {
        self.0.property_annotation_values(source, name, self.1)
    }
}

impl Evaluator {
    /// The template of the builtin class `name`, which `new name { ... }`
    /// amends when no binding of that name is in scope.
    pub(super) fn builtin_class(&mut self, name: &str) -> Result<Option<Value>> {
        let Some(&name) = BUILTIN_CLASS_NAMES.iter().find(|n| **n == name) else {
            return Ok(None);
        };
        if let Some(template) = self.builtin_classes.get(name) {
            return Ok(Some(template.clone()));
        }
        let Some(&(_, source)) = BASE_CLASSES.iter().find(|(class, _)| *class == name) else {
            return Ok(None);
        };
        let tokens = lexer::lex_named(source, "pkl:base")?;
        let module = self.parse_registered(&tokens, source, "pkl:base")?;
        let Some((class_name, class_mods, body)) =
            module.body.iter().find_map(|entry| match entry {
                Entry::ClassDef(class_name, mods, _, body) if class_name == name => {
                    Some((class_name, mods, body))
                }
                _ => None,
            })
        else {
            return Ok(None);
        };
        let mut scope = Scope {
            type_namespace: Some("pkl:base".into()),
            ..Scope::default()
        };
        seed_builtins(&mut scope);
        let template = self.eval_class_def(class_name, class_mods, None, body, &scope, 0)?;
        self.builtin_classes.insert(name, template.clone());
        Ok(Some(template))
    }

    /// The value of the standard library module `pkl:name`.
    pub(super) fn stdlib_module(&mut self, name: &str, depth: usize) -> Result<Value> {
        self.refs.active |= name == "ref";
        if name == "reflect" {
            self.register_mirror_aliases();
        }
        let (key, source) = match name {
            "json" => ("pkl:json", JSON_MODULE),
            "jsonnet" => ("pkl:jsonnet", JSONNET_MODULE),
            "xml" => ("pkl:xml", XML_MODULE),
            "ref" => ("pkl:ref", REF_MODULE),
            "yaml" => ("pkl:yaml", YAML_MODULE),
            "semver" => ("pkl:semver", SEMVER_MODULE),
            "shell" => ("pkl:shell", SHELL_MODULE),
            "platform" => ("pkl:platform", PLATFORM_MODULE),
            _ => return Ok(super::stdlib_module(name)),
        };
        if let Some(module) = self.builtin_classes.get(key) {
            return Ok(module.clone());
        }
        let platform_source;
        let source = if name == "platform" {
            platform_source = platform_module_source();
            platform_source.as_str()
        } else {
            source
        };
        let tokens = lexer::lex_named(source, key)?;
        let parsed = crate::parser::parse_embedded(&tokens, source, key)?;
        let module = self.register_declarations(parsed);
        let value = self.eval_module_with_scope(&module, Path::new(key), depth + 1, None, None)?;
        self.builtin_classes.insert(key, value.clone());
        Ok(value)
    }

    /// The class a mapping key expression such as `[String]` or
    /// `[mod.Person]` names, if it names one.
    pub(super) fn class_key_of(&self, expr: &Expr, scope: &Scope) -> Option<Arc<str>> {
        let dotted = dotted_name(expr)?;
        let last = dotted.rsplit('.').next().unwrap_or(&dotted);
        match resolve_dotted(scope, &dotted) {
            None if !dotted.contains('.')
                && (render::BASE_CLASS_NAMES.contains(&last)
                    || BUILTIN_CLASS_NAMES.contains(&last)) =>
            {
                Some(render::class_key(last))
            }
            // Builtins bound to a marker of their own name (see `seed_builtins`).
            Some(Value::String(marker))
                if &*marker == last && render::BASE_CLASS_NAMES.contains(&last) =>
            {
                Some(render::class_key(last))
            }
            // A function may share a builtin's spelling while the name in a
            // converter key remains a type.  `hk.Config`, for example,
            // re-exports `base.Regex` through a function named `Regex` and
            // still declares a `[Regex]` converter.  In that type position
            // Pkl resolves the builtin class, rather than treating the
            // function value as a mapping key.
            Some(Value::Lambda(..))
                if !dotted.contains('.') && render::BASE_CLASS_NAMES.contains(&last) =>
            {
                Some(render::class_key(last))
            }
            // A class: its template carries the class name.
            Some(Value::Object(_, Some(source)))
                if source
                    .type_name
                    .as_deref()
                    .is_some_and(|name| name.rsplit('.').next() == Some(last)) =>
            {
                source.type_name.as_deref().map(|name| {
                    render::class_key_with_identity(name, source.type_identity.as_deref())
                })
            }
            _ => None,
        }
    }

    /// Evaluate `renderer.renderDocument(value)` or
    /// `renderer.renderValue(value)` for a builtin renderer.
    pub(super) fn eval_renderer_method(
        &mut self,
        renderer: &Value,
        method: &str,
        args: &[Value],
        depth: usize,
    ) -> Result<Option<Value>> {
        if method == "parse" && render::typed_class_is(renderer, "pkl:json", "Parser") {
            return self.eval_json_parse(renderer, args, depth).map(Some);
        }
        if matches!(method, "parse" | "parseAll")
            && render::typed_class_is(renderer, "pkl:yaml", "Parser")
        {
            return self
                .eval_yaml_parse(renderer, method == "parseAll", args, depth)
                .map(Some);
        }
        let document = match method {
            "renderDocument" => true,
            "renderValue" => false,
            _ => return Ok(None),
        };
        let Some(kind) = render::renderer_kind(renderer) else {
            return Ok(None);
        };
        let [value] = args else {
            return Err(Error::eval(format!(
                "{method}() expects 1 argument, got {}",
                args.len()
            )));
        };
        self.raise_rendered_failure(value, renderer)?;
        let settings = Settings::read(kind, renderer)?;
        let text = settings.render(value, document, None, &mut Invoker(self, depth))?;
        Ok(Some(Value::String(text.into())))
    }

    /// The text of a parser's `source` argument: a string or a resource.
    fn parser_source(args: &[Value]) -> Result<Arc<str>> {
        match args {
            [Value::String(text)] => Ok(text.clone()),
            [Value::Object(resource, _)] => match resource.get("text") {
                Some(Value::String(text)) => Ok(text.clone()),
                _ => Err(Error::Eval(
                    "Expected a `String` or `Resource` to parse.".into(),
                )),
            },
            _ => Err(Error::eval(format!(
                "parse() expects 1 argument of type `String` or `Resource`, got {}",
                args.len()
            ))),
        }
    }

    /// `yaml.Parser.parse(source)` or `parseAll(source)`.
    fn eval_yaml_parse(
        &mut self,
        parser: &Value,
        all: bool,
        args: &[Value],
        depth: usize,
    ) -> Result<Value> {
        let Value::Object(settings, _) = parser else {
            return Err(Error::Eval("expected a yaml.Parser".into()));
        };
        let text = Self::parser_source(args)?;
        super::members::raise_failed_members(
            parser,
            &["mode", "useMapping", "maxCollectionAliases", "converters"],
        )?;
        let mode = match settings.get("mode") {
            Some(Value::String(mode)) => super::yaml_parser::Mode::parse(mode),
            _ => Some(super::yaml_parser::Mode::Compat),
        }
        .ok_or_else(|| Error::Eval("Invalid YAML parser mode.".into()))?;
        let use_mapping = matches!(settings.get("useMapping"), Some(Value::Bool(true)));
        let max_aliases = match settings.get("maxCollectionAliases") {
            Some(Value::Int(limit)) => *limit,
            _ => 50,
        };
        let converters = Converters::from_mapping(settings.get("converters"))?;
        let mut docs = super::yaml_parser::parse_yaml(
            &text,
            mode,
            use_mapping,
            max_aliases,
            &converters,
            &mut Invoker(self, depth),
        )?;
        if all {
            return Ok(Value::List(ListValue::new(ListKind::Listing, docs)));
        }
        match docs.len() {
            0 => Ok(Value::Null),
            1 => Ok(docs.remove(0)),
            _ => Err(Error::Eval("Error parsing YAML document.".into())),
        }
    }

    /// `json.Parser.parse(source)`, where `source` is a string or a resource.
    fn eval_json_parse(&mut self, parser: &Value, args: &[Value], depth: usize) -> Result<Value> {
        let Value::Object(settings, _) = parser else {
            return Err(Error::Eval("expected a json.Parser".into()));
        };
        let text = Self::parser_source(args)?;
        super::members::raise_failed_members(parser, &["useMapping", "converters"])?;
        let use_mapping = matches!(settings.get("useMapping"), Some(Value::Bool(true)));
        let converters = Converters::from_mapping(settings.get("converters"))?;
        super::parsers::parse_json(&text, use_mapping, &converters, &mut Invoker(self, depth))
    }

    /// Evaluate the top-level module's `output`: the `output` properties of
    /// the modules it amends or extends (furthest base first), then its own,
    /// each amending the one before. Like `ModuleOutput`'s defaults, `value`
    /// starts as the module itself and `renderer` as the renderer for the
    /// requested format.
    pub(super) fn eval_module_output(
        &mut self,
        module: &Module,
        module_map: &Arc<ObjectMap>,
        scope: &Scope,
        path: &Path,
        depth: usize,
    ) -> Result<()> {
        let own = std::mem::take(&mut self.output_props);
        let mut props = self.inherited_output_props(module, path)?;
        props.extend(own.into_iter().map(|prop| (prop, None)));
        self.output_sets_value = false;
        // Only a module that is a value is asked for the output it leaves alone.
        if props.is_empty() && depth == 0 {
            self.module_output = None;
            return Ok(());
        }
        let mut output = self
            .builtin_class("ModuleOutput")?
            .expect("ModuleOutput is a builtin class");
        let renderer = self
            .builtin_class(self.output_format.class_name())?
            .unwrap_or_default();
        // The module's own annotations convert the properties of the value
        // `output.text` renders, as they do for the module itself.
        let annotations = self
            .module_scopes
            .get(path)
            .and_then(|snapshot| snapshot.annotations.clone());
        let default_value = module_object(module_map, path, annotations, scope);
        let default_renderer = renderer.clone();
        let mut output_value_is_explicit = false;
        if let Value::Object(map, _) = &mut output {
            Arc::make_mut(map).insert("renderer".into(), renderer);
        }
        // `value = new { ... }` makes a `Dynamic`, as the class has no `value`
        // for it to amend: the module is the value of this output only.
        let prototype = output.clone();
        if let Value::Object(map, source) = &mut output {
            Arc::make_mut(map).insert("value".into(), default_value.clone());
            if let Some(source) = source {
                Arc::make_mut(source).prototype = Some(prototype);
            }
        }
        if props.is_empty() {
            output = self.eval_value_amendment(output, &Default::default(), scope, depth)?;
            if let Value::Object(map, _) = &mut output {
                let map = Arc::make_mut(map);
                map.insert("value".into(), default_value.clone());
                map.insert("renderer".into(), default_renderer.clone());
            }
        }
        for (prop, base) in &props {
            let base_scope;
            let scope = match base {
                Some(base) => {
                    base_scope = self.base_module_scope(module, scope, base, prop)?;
                    &base_scope
                }
                None => scope,
            };
            if let Some(expr) = &prop.value {
                let value = self.eval_expr(expr, scope, depth)?;
                let declared = match &prop.type_ann {
                    Some(TypeExpr::Named(name)) => Some(name.as_str()),
                    Some(_) => Some(""),
                    None => None,
                };
                let actual = match &value {
                    Value::Null => {
                        return Err(Error::Eval(
                            "Expected value of type `ModuleOutput`, but got `null`.".into(),
                        ))
                        .located(expr.location())
                        .located(prop.at.location());
                    }
                    Value::Object(_, Some(source)) => source.type_name.as_deref(),
                    Value::Object(_, None) => None,
                    other => Some(super::value_type_name(other)),
                };
                // `ModuleOutput` is not open, so no subclass can stand in.
                let is_output = |name: Option<&str>| name.is_none_or(|n| n == "ModuleOutput");
                if !is_output(declared) || !is_output(actual) {
                    let got = actual.or(declared).unwrap_or("Dynamic");
                    return Err(Error::eval(format!(
                        "Expected `output` of module `file://{}` to be of type `ModuleOutput`, but got type `{got}`.",
                        path.display()
                    )))
                    .located(expr.location())
                    .located(prop.at.location());
                }
                output = value;
                output_value_is_explicit = output_has_explicit_value(&output);
            }
            if let Some(body) = &prop.body {
                // The body reads the members it amends (`renderer`,
                // `value`) by name.
                let mut body_scope = scope.child();
                // `ModuleOutput.text` is available only through a `super`
                // expression.  Do not put its context in ordinary output
                // bodies: a renderer converter may capture its defining
                // scope for type resolution, and that otherwise retains the
                // implicit module object (and all of its amended state) even
                // when no code can read `super.text`.
                //
                // Search nested bodies as well as direct expressions.  This
                // is deliberately conservative: a nested object's `super`
                // does not need the module-output context, but retaining it
                // there preserves the existing behavior without letting a
                // real module-super read lose its lazy renderer context.
                if entries_mention(body, "super") {
                    body_scope.set(
                        MODULE_OUTPUT_TEXT_CONTEXT,
                        module_output_text_context(
                            &output,
                            output_value_is_explicit,
                            &default_value,
                            &default_renderer,
                        ),
                    );
                }
                if let Value::Object(map, _) = &output {
                    for (name, value) in map.iter() {
                        body_scope.set_name(name.clone(), value.clone());
                    }
                }
                output = self.eval_value_amendment(output, body, &body_scope, depth)?;
                // An output body can produce `value` through `when`, `for`,
                // or a spread. Its evaluated result, not its surface syntax,
                // determines whether the implicit module value is replaced.
                output_value_is_explicit = output_has_explicit_value(&output);
            }
        }
        self.output_sets_value = output_value_is_explicit;
        self.module_output = Some(output);
        Ok(())
    }

    /// Raise the error of the first of these members of the module's `output`
    /// that failed, for a render that reads them: the object lacks it.
    #[cfg(feature = "native-io")]
    fn raise_failed_output(&self, names: &[&str]) -> Result<()> {
        match &self.module_output {
            Some(output) => super::members::raise_failed_members(output, names),
            None => Ok(()),
        }
    }

    /// Render `ModuleOutput.text` only when `super.text` is evaluated.
    /// `output` amendments can update `value` and `renderer`, so read both
    /// from the particular inherited output being accessed.
    pub(super) fn module_output_text(&mut self, context: &Value, depth: usize) -> Result<Value> {
        let Value::Object(context, _) = context else {
            return Err(Error::Eval("invalid ModuleOutput text context".into()));
        };
        let output = context
            .get("output")
            .ok_or_else(|| Error::Eval("missing ModuleOutput text output".into()))?;
        super::members::raise_failed_members(output, &["value", "renderer"])?;
        let Value::Object(output, _) = output else {
            return Err(Error::Eval("invalid ModuleOutput text output".into()));
        };
        let implicit_value = context
            .get("implicitValue")
            .ok_or_else(|| Error::Eval("missing ModuleOutput default value".into()))?;
        let value_is_explicit = matches!(context.get("valueIsExplicit"), Some(Value::Bool(true)));
        let (value, top_kind) =
            selected_output_value(Some(output), value_is_explicit, implicit_value);
        let implicit_renderer = context
            .get("implicitRenderer")
            .ok_or_else(|| Error::Eval("missing ModuleOutput default renderer".into()))?;
        let (kind, renderer) =
            selected_output_renderer(Some(output), implicit_renderer, self.output_format);
        let text = Settings::read(kind, renderer)?.render(
            value,
            true,
            top_kind,
            &mut Invoker(self, depth),
        )?;
        Ok(Value::String(text.into()))
    }

    /// The modules `module` amends or extends, nearest first, each with the
    /// path it was loaded from.
    pub(super) fn base_modules(
        &mut self,
        module: &Module,
        path: &Path,
    ) -> Result<Vec<(Arc<Module>, PathBuf)>> {
        let mut bases = Vec::new();
        let mut parent = module.amends.clone().or_else(|| module.extends.clone());
        let mut from = path.to_path_buf();
        while let Some(uri) = parent {
            if bases.len() > self.max_depth {
                crate::stack::limit_hit();
                break;
            }
            let resolved = self.resolve_relative(&from, &uri);
            let uri = resolved.as_deref().unwrap_or(&uri);
            let Some((base, source_path)) = self.load_parsed_module(uri, &from)? else {
                break;
            };
            let base_path = PathBuf::from(&source_path);
            parent = base.amends.clone().or_else(|| base.extends.clone());
            from = base_path.clone();
            bases.push((base, base_path));
        }
        Ok(bases)
    }

    /// How the `output` of `module`, its own or an inherited one, uses the
    /// module. One that takes members by name only meets a failed member if it
    /// reads it, directly or through another member. One that uses `module` as
    /// a value can hold one that is not known as a copy of it.
    #[cold]
    pub(super) fn output_use(&mut self, module: &Module, path: &Path) -> Result<OutputUse> {
        let bases = self.base_modules(module, path)?;
        // Each with the module it is in, counted from the nearest.
        let entries: Vec<(usize, &Entry)> = std::iter::once(module)
            .chain(bases.iter().map(|(base, _)| &**base))
            .enumerate()
            .flat_map(|(level, module)| module.body.iter().map(move |entry| (level, entry)))
            .collect();
        // What `name` can mean in the module `from`, nearest first. A member
        // that is given a value replaces the farther ones, but not a `local`,
        // which only its own module reads, where it hides the other members.
        let members = |name: &str, from: usize| -> Vec<(usize, &Arc<Property>)> {
            let is_local = |prop: &Property| super::has_modifier(&prop.modifiers, Modifier::Local);
            let mut found: Vec<(usize, &Arc<Property>)> = entries
                .iter()
                .filter_map(|entry| match entry {
                    (level, Entry::Property(prop)) if &*prop.name == name => Some((*level, prop)),
                    _ => None,
                })
                .filter(|(level, prop)| !is_local(prop) || *level == from)
                .collect();
            if found.iter().any(|(_, prop)| is_local(prop)) {
                found.retain(|(_, prop)| is_local(prop));
                return found;
            }
            let mut replaced = false;
            found.retain(|(_, prop)| {
                let kept = !replaced;
                replaced |= prop.value.is_some();
                kept
            });
            found
        };
        let sets_value = |prop: &Property| {
            // Generators can set it too.
            let names = prop
                .body
                .as_ref()
                .map(|body| super::body_property_names(body));
            prop.value.is_some()
                || names.is_some_and(|names| names.contains("value") || names.contains("text"))
        };
        let output = members("output", 0);
        if !output.iter().any(|(_, prop)| sets_value(prop)) {
            return Ok(OutputUse::RendersModule);
        }
        // Each with the module that reads it.
        let mut reached: Vec<(usize, super::Name)> = Vec::new();
        let mut reads: Vec<(usize, super::Name)> = Vec::new();
        let mut uses_module = false;
        // So does a member of `output` replace the one of a farther `output`.
        let mut replaced: Vec<super::Name> = Vec::new();
        for (level, prop) in output {
            // Its `local` members, which count only when it reads them, and
            // hide the members of the module that have their names.
            let mut locals: Vec<Arc<Property>> = Vec::new();
            let mut prop = module_reads_by_name(prop);
            if let Some(body) = &prop.body {
                let is_given = |entry: &Entry| match entry {
                    Entry::Property(member)
                        if member.value.is_some()
                            && !super::has_modifier(&member.modifiers, Modifier::Local) =>
                    {
                        Some(member.name.clone())
                    }
                    _ => None,
                };
                let local = |entry: &Entry| match entry {
                    Entry::Property(member)
                        if !member.is_method
                            && super::has_modifier(&member.modifiers, Modifier::Local) =>
                    {
                        Some(Arc::clone(member))
                    }
                    _ => None,
                };
                locals.extend(body.iter().filter_map(local));
                let kept = body.iter().filter(|entry| {
                    local(entry).is_none()
                        && !matches!(is_given(entry), Some(name) if replaced.contains(&name))
                });
                let given: Vec<_> = body.iter().filter_map(is_given).collect();
                let kept: Vec<Entry> = kept.cloned().collect();
                prop.body = Some(kept.into());
                replaced.extend(given);
            }
            let mut own_reads: Vec<super::Name> = super::property_and_type_reference_names(&prop)
                .into_iter()
                .collect();
            let mut followed: Vec<super::Name> = Vec::new();
            while let Some(read) = own_reads.pop() {
                if &*read == "module" {
                    uses_module = true;
                    continue;
                }
                let Some(local) = locals.iter().find(|local| local.name == read) else {
                    reads.push((level, read));
                    continue;
                };
                if !followed.contains(&read) {
                    own_reads.extend(super::property_and_type_reference_names(local));
                    followed.push(read);
                }
            }
        }
        while let Some((level, read)) = reads.pop() {
            if matches!(&*read, "module" | "this" | "outer" | "super" | "output")
                || *read == *super::DYNAMIC_SIBLING_REF
                // What a class reads is not looked up here.
                || entries.iter().any(
                    |(_, entry)| matches!(entry, Entry::ClassDef(class, ..) if class.as_str() == &*read),
                )
            {
                return Ok(OutputUse::HoldsModule);
            }
            let read = (level, read);
            if !reached.contains(&read) {
                for (level, prop) in members(&read.1, level) {
                    let is_function =
                        prop.is_method || matches!(prop.value, Some(Expr::Lambda(..)));
                    // The `local` of a farther module holds what that module
                    // was, which is not a copy that can be told.
                    let is_far_local =
                        level > 0 && super::has_modifier(&prop.modifiers, Modifier::Local);
                    if !is_function && !is_far_local {
                        continue;
                    }
                    let by_name = Property {
                        value: prop.value.as_ref().map(|value| by_name(value, &[])),
                        ..(**prop).clone()
                    };
                    let names = super::property_and_type_reference_names(&by_name).into_iter();
                    let names =
                        names.filter(|name| !(is_function && matches!(&**name, "module" | "this")));
                    reads.extend(names.map(|name| (level, name)));
                }
                reached.push(read);
            }
        }
        Ok(if uses_module {
            OutputUse::UsesModule
        } else {
            OutputUse::ReadsMembers
        })
    }

    /// The `output` properties of the modules `module` amends or extends,
    /// furthest base first, each with the path of the module declaring it.
    fn inherited_output_props(
        &mut self,
        module: &Module,
        path: &Path,
    ) -> Result<Vec<(Arc<Property>, Option<BaseModule>)>> {
        let mut props = Vec::new();
        for (base, path) in self.base_modules(module, path)?.into_iter().rev() {
            let base_module = BaseModule {
                path,
                lexical: lexical_names(&base),
            };
            props.extend(base.body.iter().filter_map(|entry| match entry {
                Entry::Property(prop) if &*prop.name == "output" => {
                    Some((Arc::clone(prop), Some(base_module.clone())))
                }
                _ => None,
            }));
        }
        Ok(props)
    }

    /// The scope a base module's `output` is evaluated in. Base-module
    /// lexicals (locals, imports, classes, and aliases) shadow the amending
    /// module, while names the output actually reads see the final amended
    /// values. Keep that scope detached: renderer lambdas that construct a
    /// value capture a whole scope for type resolution, and retaining every
    /// final module binding for each converted value is unbounded in practice.
    fn base_module_scope(
        &mut self,
        module: &Module,
        scope: &Scope,
        base: &BaseModule,
        output: &Property,
    ) -> Result<Scope> {
        let mut base_scope = Scope {
            type_namespace: scope.type_namespace.clone(),
            ..Scope::default()
        };
        seed_builtins(&mut base_scope);
        // A name directly read by `output` follows the usual rule: a base
        // lexical wins, otherwise use the final amended module. Names read
        // through a captured type alias instead resolve where that alias was
        // defined, so an amending module cannot change its meaning.
        let mut output_refs: HashMap<_, _> = property_reference_names(output)
            .into_iter()
            .map(|name| {
                let from_base = base.lexical.iter().any(|lexical| **lexical == *name);
                (name, from_base)
            })
            .collect();
        let mut pending_refs: Vec<_> = output_refs.keys().cloned().collect();
        let key = self
            .canonicalize_io(&base.path)
            .ok()
            .filter(|key| self.module_scopes.contains_key(key))
            .unwrap_or_else(|| base.path.clone());
        let snapshot = self.module_scopes.get(&key);
        let child_locals: rustc_hash::FxHashSet<super::Name> = module
            .body
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(prop) if super::has_modifier(&prop.modifiers, Modifier::Local) => {
                    Some(prop.name.clone())
                }
                _ => None,
            })
            .collect();
        while let Some(name) = pending_refs.pop() {
            let from_base = output_refs[&name];
            let alias = if from_base {
                snapshot
                    .and_then(|snapshot| snapshot.type_aliases.get(name.as_ref()))
                    .cloned()
            } else {
                scope
                    .get_type_alias(&name)
                    .map(|alias| Arc::new(alias.clone()))
            };
            if let Some(alias) = alias {
                for dependency in type_reference_names(&alias) {
                    let needs_capture = match output_refs.get_mut(&dependency) {
                        Some(existing) if from_base && !*existing => {
                            *existing = true;
                            true
                        }
                        Some(_) => false,
                        None => {
                            output_refs.insert(dependency.clone(), from_base);
                            true
                        }
                    };
                    if needs_capture {
                        pending_refs.push(dependency);
                    }
                }
            }
        }
        for (name, from_base) in output_refs {
            let value = if from_base {
                snapshot.and_then(|snapshot| snapshot.values.get(name.as_ref()))
            } else {
                // The member of the module, not a `local` that the amending
                // module declares under the same name.
                match scope.get("module") {
                    Some(Value::Object(members, _)) => members.get(&*name),
                    _ => None,
                }
                .or_else(|| scope.get(&name).filter(|_| !child_locals.contains(&name)))
            };
            // A `local` of the base can hold a copy of the module.
            let replaced = match (&self.late_failures, value) {
                (Some(failures), Some(value)) if from_base => failures.replace_copies(value)?,
                _ => None,
            };
            let value = replaced.as_ref().or(value);
            let failed = scope
                .poison_of(&Scope::member_poison_key(&name))
                .filter(|_| !from_base);
            if let Some(message) = failed {
                base_scope.poison(name.clone(), message.clone());
            } else if let ("module", Some(Value::Object(members, source))) = (&*name, value) {
                // It can still hold what a failed member replaced.
                let mut members = Arc::clone(members);
                for (key, message) in scope.poisoned_bindings() {
                    let Some(member) = key.strip_prefix("module.") else {
                        continue;
                    };
                    if members.contains_key(member) {
                        Arc::make_mut(&mut members).shift_remove(member);
                    }
                    base_scope.set_member_poison(member, Some(message.clone()));
                }
                base_scope.set(name.clone(), Value::Object(members, source.clone()));
            } else if let Some(value) = value {
                base_scope.set(name.clone(), value.clone());
            }
            let alias = if from_base {
                snapshot
                    .and_then(|snapshot| snapshot.type_aliases.get(name.as_ref()))
                    .cloned()
            } else {
                scope
                    .get_type_alias(&name)
                    .map(|alias| Arc::new(alias.clone()))
            };
            if let Some(alias) = alias {
                base_scope.set_type_alias(name.clone(), alias);
            }
            let identity = if from_base {
                snapshot.and_then(|snapshot| snapshot.module_identities.get(&*name))
            } else {
                scope.module_identity(&name)
            };
            if let Some(identity) = identity {
                base_scope.set_module_identity(name, identity.clone());
            }
        }
        Ok(base_scope)
    }

    /// A member of the module's evaluated `output`.
    #[cfg(feature = "native-io")]
    fn output_member(&self, name: &str) -> Option<&Value> {
        match &self.module_output {
            Some(Value::Object(map, _)) => map.get(name),
            _ => None,
        }
    }

    /// The module's renderer: `output.renderer`, or `default` (amended by
    /// an untyped `renderer { ... }`).
    fn output_renderer(&self, default: RendererKind) -> (RendererKind, Value) {
        let fallback = Value::default();
        let output = match &self.module_output {
            Some(Value::Object(map, _)) => Some(&**map),
            _ => None,
        };
        let (kind, renderer) = selected_output_renderer(output, &fallback, default);
        (kind, renderer.clone())
    }

    /// The first rendered failed member of the module's values that no output
    /// converter replaces. A converter may replace a value whose member failed,
    /// so only the failures it leaves are reported. A path converter cannot be
    /// matched here and leaves the check to the render.
    #[cfg(feature = "native-io")]
    pub(super) fn unconverted_module_failure(
        &self,
        members: &ObjectMap,
    ) -> Option<crate::error::EvalError> {
        let (_, renderer) = self.output_renderer(RendererKind::Json);
        let converters = renderer_converters(&renderer).ok()?;
        if converters.has_paths() {
            return None;
        }
        members
            .values()
            .find_map(|value| unconverted_member_failure(value, None, &converters))
            .cloned()
    }

    #[cfg(not(feature = "native-io"))]
    pub(super) fn unconverted_module_failure(
        &self,
        members: &ObjectMap,
    ) -> Option<crate::error::EvalError> {
        members
            .values()
            .find_map(super::members::rendered_member_failure)
            .cloned()
    }

    /// Apply the module output renderer's converters to a value tree.
    pub(super) fn apply_output_converters(&mut self, value: Value) -> Result<Value> {
        let (_, renderer) = self.output_renderer(RendererKind::Json);
        let converters = renderer_converters(&renderer)?;
        if converters.is_empty() {
            return Ok(value);
        }
        let top_kind = matches!(value, Value::Object(..)).then_some(Kind::Typed);
        render::convert_value(&value, top_kind, &converters, &mut Invoker(self, 0))
    }

    /// Whether the output renderer has a converter for a scalar value. The
    /// legacy converter cache only handles typed objects, so scalars use the
    /// renderer walker directly.
    pub(super) fn output_has_scalar_converter(&self) -> Result<bool> {
        let (_, renderer) = self.output_renderer(RendererKind::Json);
        let converters = renderer_converters(&renderer)?;
        Ok(["Int", "Float", "Boolean", "String", "Number", "Any"]
            .iter()
            .any(|name| converters.class(name).is_some()))
    }

    /// The failed member of `module` when the module itself is rendered. The
    /// output built for it does not carry the module's failed members.
    #[cfg(feature = "native-io")]
    fn implicit_module_failure(&self, module: &Value) -> Option<crate::error::EvalError> {
        if self.output_sets_value {
            return None;
        }
        match module {
            Value::Object(_, Some(source)) => source
                .poisoned_members
                .as_ref()
                .and_then(|members| members.values().find(|member| member.rendered))
                .map(|member| member.message.clone()),
            _ => None,
        }
    }

    /// The error of a failed `Listing` or `Mapping` member inside `value`, which
    /// rendering reads. A renderer with converters may replace the collection
    /// without reading its members, so it is left to the render.
    pub(super) fn raise_rendered_failure(&self, value: &Value, renderer: &Value) -> Result<()> {
        if !self.failed_seen || !renderer_converters(renderer)?.is_empty() {
            return Ok(());
        }
        match super::failed::rendered_failure(value) {
            Some(message) => Err(Error::eval(message.clone())),
            None => Ok(()),
        }
    }

    /// The value the module renders: `output.value`, or the module itself.
    pub(super) fn output_value(&self, module: Value) -> (Value, Option<Kind>) {
        let output = match &self.module_output {
            Some(Value::Object(map, _)) => Some(&**map),
            _ => None,
        };
        let (value, top_kind) = selected_output_value(output, self.output_sets_value, &module);
        (value.clone(), top_kind)
    }

    /// Evaluate a local pkl file and convert its output value to JSON, as
    /// `pkl eval -f json` renders it: null properties and mapping entries are
    /// omitted unless the renderer sets `omitNullProperties = false`.
    #[cfg(feature = "native-io")]
    pub(crate) fn eval_file_json_blocking(&mut self, path: &Path) -> Result<serde_json::Value> {
        self.on_grown_stack(|this| {
            let module = this.eval_file(path)?;
            let json = this.module_json(module);
            // The converters have run; free the class declarations here, on
            // the large stack.
            this.refs.release();
            let json = json?;
            // Only a run on the large stack can build a result too deep for
            // the caller's stack to free; failing here frees it on this one.
            if crate::stack::on_large_stack() && json_depth(&json) > crate::stack::MAX_RESULT_DEPTH
            {
                return Err(Error::eval(format!(
                    "the result is nested more than {} levels deep",
                    crate::stack::MAX_RESULT_DEPTH
                )));
            }
            Ok(json)
        })
    }

    #[cfg(feature = "native-io")]
    fn module_json(&mut self, module: Value) -> Result<serde_json::Value> {
        // pkl evaluates `output.text` for any format, and the JSON is built
        // from `value` and `renderer`.
        self.raise_failed_output(&["text", "bytes", "value", "renderer"])?;
        let module_failure = self.implicit_module_failure(&module);
        let (value, top_kind) = self.output_value(module);
        let (kind, renderer) = self.output_renderer(RendererKind::Json);
        let converters = renderer_converters(&renderer)?;
        check_failed_members(&value, top_kind, &converters, module_failure.as_ref())?;
        // As `pkl eval -f json`: null properties and mapping entries are
        // omitted unless the evaluated renderer sets `omitNullProperties`
        // to false.
        let settings = render::Settings::read(kind, &renderer)?;
        render::to_json(
            &value,
            top_kind,
            &converters,
            settings.omit_null_properties,
            Some((&settings.renderer, &settings.property_transformers)),
            &mut Invoker(self, 0),
        )
    }

    /// Evaluate a local pkl file and render its `output.text`, as `pkl eval`
    /// prints it.
    #[cfg(feature = "native-io")]
    pub(crate) fn eval_file_text_blocking(&mut self, path: &Path) -> Result<String> {
        self.on_grown_stack(|this| {
            let text = this.eval_file_text_on_stack(path);
            this.refs.release();
            text
        })
    }

    #[cfg(feature = "native-io")]
    fn eval_file_text_on_stack(&mut self, path: &Path) -> Result<String> {
        self.output_format = RendererKind::Pcf;
        let module = self.eval_file(path);
        self.output_format = RendererKind::Json;
        let module = module?;
        // An `output.text` that is set reads neither `value` nor `renderer`.
        self.raise_failed_output(&["text", "bytes"])?;
        match self.output_member("text") {
            Some(Value::String(text)) => return Ok(text.to_string()),
            Some(other) => {
                return Err(Error::eval(format!(
                    "Expected value of type `String` for `output.text`, but got type `{}`.",
                    super::value_type_name(other)
                )));
            }
            None => {}
        }
        self.raise_failed_output(&["value", "renderer"])?;
        let module_failure = self.implicit_module_failure(&module);
        let (value, top_kind) = self.output_value(module);
        let (kind, renderer) = self.output_renderer(RendererKind::Pcf);
        check_failed_members(
            &value,
            top_kind,
            &renderer_converters(&renderer)?,
            module_failure.as_ref(),
        )?;
        let settings = Settings::read(kind, &renderer)?;
        settings.render(&value, true, top_kind, &mut Invoker(self, 0))
    }
}

/// Fail rendering `value` when it holds a member that failed (an undefined
/// property, say). The renderer never reads such a member from an object a
/// converter replaces, so those objects (matched as the renderer matches them)
/// are not checked. A path converter cannot be matched here and leaves the
/// check to the read. `module_failure` is the failed member of the module
/// itself, which counts when the module is what gets rendered.
#[cfg(feature = "native-io")]
fn check_failed_members(
    value: &Value,
    top_kind: Option<Kind>,
    converters: &render::Converters,
    module_failure: Option<&crate::error::EvalError>,
) -> Result<()> {
    if converters.has_paths() {
        return Ok(());
    }
    let kind = top_kind.unwrap_or_else(|| render::kind_of(value));
    if converters.find(value, kind, &[]).is_some() {
        return Ok(());
    }
    let failure =
        module_failure.or_else(|| unconverted_member_failure(value, Some(kind), converters));
    match failure {
        Some(message) => Err(Error::Eval(message.clone())),
        None => Ok(()),
    }
}

/// The first failed member of `value`'s children (and of itself, when it has
/// no converter), skipping every value a converter replaces. A module's value
/// holds amended copies of itself, so its members share sub-objects: each
/// shared object is searched once, or the walk is exponential.
#[cfg(feature = "native-io")]
fn unconverted_member_failure<'a>(
    value: &'a Value,
    kind: Option<Kind>,
    converters: &render::Converters,
) -> Option<&'a crate::error::EvalError> {
    unconverted_member_failure_in(value, kind, converters, &mut Default::default())
}

#[cfg(feature = "native-io")]
fn unconverted_member_failure_in<'a>(
    value: &'a Value,
    kind: Option<Kind>,
    converters: &render::Converters,
    seen: &mut std::collections::HashSet<usize>,
) -> Option<&'a crate::error::EvalError> {
    let kind = kind.unwrap_or_else(|| render::kind_of(value));
    if converters.find(value, kind, &[]).is_some() {
        return None;
    }
    match value {
        Value::Object(map, source) => {
            if !seen.insert(Arc::as_ptr(map) as *const () as usize) {
                return None;
            }
            if let Some(member) = source
                .as_ref()
                .and_then(|source| source.poisoned_members.as_ref())
                .and_then(|members| members.values().find(|member| member.rendered))
            {
                return Some(&member.message);
            }
            // A `Dynamic` renders its elements beside its members.
            let elements = source
                .iter()
                .filter(|source| source.kind == crate::value::ObjectKind::Dynamic)
                .flat_map(|source| source.elements.iter());
            map.iter()
                .filter(|(name, _)| !source.as_ref().is_some_and(|source| source.hides(name)))
                .map(|(_, value)| value)
                .chain(elements)
                .find_map(|value| unconverted_member_failure_in(value, None, converters, seen))
        }
        Value::List(items) => {
            if !seen.insert(items.items_ptr() as *const () as usize) {
                return None;
            }
            items
                .iter()
                .find_map(|value| unconverted_member_failure_in(value, None, converters, seen))
        }
        Value::Failed(message) => Some(message),
        _ => None,
    }
}

/// Resolve `output.value` exactly as `pkl eval`: the implicit module is used
/// unless a value member is both present and explicitly assigned.
fn selected_output_value<'a>(
    output: Option<&'a ObjectMap>,
    value_is_explicit: bool,
    implicit_value: &'a Value,
) -> (&'a Value, Option<Kind>) {
    match output.and_then(|output| output.get("value")) {
        Some(value) if value_is_explicit => (value, None),
        _ => (implicit_value, Some(Kind::Typed)),
    }
}

fn output_has_explicit_value(output: &Value) -> bool {
    matches!(output, Value::Object(map, _) if map.contains_key("value"))
}

/// Resolve `output.renderer` with the caller's renderer as its fallback.
fn selected_output_renderer<'a>(
    output: Option<&'a ObjectMap>,
    fallback: &'a Value,
    default: RendererKind,
) -> (RendererKind, &'a Value) {
    let renderer = output
        .and_then(|output| output.get("renderer"))
        .unwrap_or(fallback);
    (render::renderer_kind(renderer).unwrap_or(default), renderer)
}

fn module_output_text_context(
    output: &Value,
    value_is_explicit: bool,
    implicit_value: &Value,
    implicit_renderer: &Value,
) -> Value {
    let mut context = ObjectMap::default();
    context.insert("output".into(), output.clone());
    context.insert("valueIsExplicit".into(), Value::Bool(value_is_explicit));
    context.insert("implicitValue".into(), implicit_value.clone());
    context.insert("implicitRenderer".into(), implicit_renderer.clone());
    Value::Object(Arc::new(context), None)
}

fn renderer_converters(renderer: &Value) -> Result<Converters> {
    match renderer {
        Value::Object(map, _) => Converters::from_mapping(map.get("converters")),
        _ => Ok(Converters::default()),
    }
}

/// `a.b.C` for an identifier or a chain of field accesses.
fn dotted_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Ident(name) => Some(name.to_string()),
        Expr::Field(base, name) => Some(format!("{}.{name}", dotted_name(base)?)),
        _ => None,
    }
}

/// The module itself as a value: typed, with the module's name as its class
/// (as in Pkl), so renderers treat its members as properties.
fn module_object(
    map: &Arc<ObjectMap>,
    path: &Path,
    annotations: Option<Arc<crate::value::ModuleAnnotations>>,
    scope: &Scope,
) -> Value {
    // An imported module keeps its `hidden` members, which `module` names.
    let hidden_members = match scope.get("module") {
        Some(Value::Object(_, Some(binding))) => binding
            .hidden_members
            .as_ref()
            .filter(|hidden| hidden.names.iter().any(|name| map.contains_key(name)))
            .map(|hidden| {
                Arc::new(crate::value::HiddenMembers {
                    names: hidden.names.clone(),
                    is_binding: false,
                })
            }),
        _ => None,
    };
    let name = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Module".into());
    let source = ObjectSource {
        entries: Vec::new().into(),
        captured: SourceScope::default(),
        body_members: Default::default(),
        is_open: true,
        is_abstract: false,
        type_name: Some(name),
        type_identity: None,
        parent_type_names: vec!["Module".into()],
        parent_type_identities: Vec::new(),
        entry_scopes: Vec::new(),
        evaluated_properties: Vec::new(),
        entry_names: None,
        elements: Vec::new(),
        mapping_value_types: Vec::new(),
        deprecated: Default::default(),
        poisoned_members: None,
        module_annotations: annotations,
        declared_as: None,
        kind: crate::value::ObjectKind::Object,
        is_parsed_json: false,
        is_module: false,
        hidden_members,
        prototype: None,
    };
    Value::Object(Arc::clone(map), Some(Arc::new(source)))
}

/// How deeply `value` nests, counted without recursion.
#[cfg(feature = "native-io")]
fn json_depth(value: &serde_json::Value) -> usize {
    let mut deepest = 0;
    let mut pending = vec![(value, 1usize)];
    while let Some((value, depth)) = pending.pop() {
        deepest = deepest.max(depth);
        match value {
            serde_json::Value::Array(items) => {
                pending.extend(items.iter().map(|item| (item, depth + 1)));
            }
            serde_json::Value::Object(map) => {
                pending.extend(map.values().map(|item| (item, depth + 1)));
            }
            _ => {}
        }
    }
    deepest
}
