//! The `pkl:reflect` module: mirrors of classes, modules, type aliases and
//! types, built from the declarations' source. A class or type alias of a
//! user's module carries the location, doc comment and annotations its
//! declaration has; a class of the standard library carries those `base.pkl`
//! gives it (see [`super::reflect_base`]).

use super::amend::definition_type_scope;
use super::reflect_base::{self, AnnotationValue, BASE, BaseClass, Library, MIRRORS, SYNTAX};
use super::scope::object_source_type_namespace;
use super::stdlib::{
    TYPE_ALIAS_IDENTITY_KEY, TYPE_ALIAS_NAME_KEY, module_class_name, module_class_namespace,
    typed_object,
};
use super::types::resolve_dotted;
use super::*;
use crate::parser::{Annotation, BaseForm, Declaration, MethodSignature, SourcePos, TypeExpr};

/// The identity of the `pkl:reflect` module object.
pub(super) const MODULE: &str = "pkl:reflect";

/// What a `Module` mirror keeps the class identity of its module under.
const REFLECTED_MODULE: &str = "\0module";

/// The module that declares `SourceLocation`, which `pkl:reflect` has an alias
/// of.
const SYNTAX_MODULE: &str = "pkl:syntax";

/// The `pkl:reflect` module object. Its functions are answered by
/// [`Evaluator::reflect_call`].
pub(super) fn module() -> Value {
    let Value::Object(_, Some(source)) = typed_object("reflect", ObjectMap::default()) else {
        unreachable!("typed_object builds an object with a source")
    };
    let mut source = Arc::unwrap_or_clone(source);
    let mut members = ObjectMap::default();
    for (name, modifiers) in MIRRORS.classes() {
        members.insert(name.into(), mirror_class_value(MODULE, name, modifiers));
    }
    source.type_identity = Some(MODULE.into());
    Value::Object(Arc::new(members), Some(Arc::new(source)))
}

/// The class `name` of the standard library module `module`.
fn mirror_class_value(module: &str, name: &str, modifiers: &str) -> Value {
    let Value::Object(members, Some(source)) =
        super::stdlib::class_value(name, format!("{module}#{name}"))
    else {
        unreachable!("class_value builds an object with a source")
    };
    let mut source = Arc::unwrap_or_clone(source);
    source.is_abstract = modifiers.contains("abstract");
    source.parent_type_identities = mirror_superclass_identities(name);
    Value::Object(members, Some(Arc::new(source)))
}

/// The identities of the superclasses in `pkl:reflect` of the class `name`.
fn mirror_superclass_identities(name: &str) -> Vec<String> {
    reflect_base::mirror_superclasses(name)
        .iter()
        .map(|parent| format!("{MODULE}#{parent}"))
        .collect()
}

/// The name of the class of a mirror, or of `SourceLocation`, that `identity`
/// belongs to, and the library that declares it.
fn mirror_class_name(identity: &str) -> Option<(&'static Library, &str)> {
    let (module, name) = identity.split_once('#')?;
    match module {
        MODULE => Some((&MIRRORS, name)),
        SYNTAX_MODULE => Some((&SYNTAX, name)),
        _ => None,
    }
}

/// The type alias `name` of `pkl:reflect`. Like those of any module, it is no
/// member of the module object.
pub(super) fn mirror_alias_value(name: &str) -> Option<Value> {
    is_mirror_alias(name).then(|| super::stdlib::type_alias_value(format!("{MODULE}.{name}"), name))
}

fn is_mirror_alias(name: &str) -> bool {
    MIRRORS.alias_names().any(|alias| alias == name)
}

/// Whether the type `name` is an alias of `pkl:reflect`, read through an import
/// (`reflect.Modifier`).
pub(super) fn names_mirror_alias(scope: &Scope, name: &str) -> bool {
    name.split_once('.').is_some_and(|(root, member)| {
        scope.module_identity(root).map(String::as_str) == Some(MODULE) && is_mirror_alias(member)
    })
}

/// Whether `value` is an instance of a class of `pkl:reflect`.
pub(super) fn is_mirror(value: &Value) -> bool {
    matches!(value, Value::Object(_, Some(source))
        if source.type_identity.as_deref().and_then(mirror_class_name).is_some())
}

/// Whether `source` is a class of `pkl:reflect` that only the library makes
/// instances of.
pub(super) fn is_external_class(source: &ObjectSource) -> bool {
    source
        .type_identity
        .as_deref()
        .and_then(mirror_class_name)
        .and_then(|(library, name)| reflect_base::find(library, name))
        .is_some_and(|class| class.modifiers.contains(&"external"))
}

fn is_module_mirror(source: &ObjectSource) -> bool {
    source.type_identity.as_deref() == Some("pkl:reflect#Module")
}

/// Whether `name` is a member of a `Module` mirror that is described when read.
fn is_computed_member(name: &str) -> bool {
    matches!(name, "classes" | "typeAliases")
}

impl Evaluator {
    /// The class to amend for the class value `class` of a standard library
    /// module that holds none of the class's members: `None` when `class` is not
    /// one, and an error when it has no instances to amend.
    pub(super) fn amendable_stdlib_class(&mut self, class: &ObjectSource) -> Result<Option<Value>> {
        let identity = class.type_identity.as_deref().unwrap_or_default();
        let external = |name: &str| {
            Error::eval(format!(
                "Cannot instantiate, or amend an instance of, external class `{name}`."
            ))
        };
        if class.kind != ObjectKind::Class {
            return match identity {
                "pkl:base#TypeAlias" => Err(external("TypeAlias")),
                _ => Ok(None),
            };
        }
        let base = super::instances::base_class_name(identity);
        let declared = match base {
            Some(name) => reflect_base::find(&BASE, name),
            None => mirror_class_name(identity)
                .and_then(|(library, name)| reflect_base::find(library, name)),
        };
        let Some(declared) = declared else {
            return Ok(None);
        };
        let name = qualified_class_name(Some(identity), class.type_name.as_deref().unwrap_or(""));
        if declared.modifiers.contains(&"abstract") {
            return Err(Error::eval(format!(
                "Cannot instantiate abstract class `{name}`."
            )));
        }
        if declared.modifiers.contains(&"external") {
            return Err(external(&name));
        }
        match base {
            Some(name) if class.entries.is_empty() => Ok(self.builtin_class(name)?.filter(
                |class| matches!(class, Value::Object(_, Some(s)) if !s.entries.is_empty()),
            )),
            _ => Ok(None),
        }
    }
}

/// Whether `value` is the `pkl:reflect` module object.
pub(super) fn is_module(value: &Value) -> bool {
    matches!(value, Value::Object(_, Some(source)) if source.type_identity.as_deref() == Some(MODULE))
}

fn strings<'a>(names: impl IntoIterator<Item = &'a str>) -> Value {
    Value::List(ListValue::new(
        ListKind::Set,
        names
            .into_iter()
            .map(|name| Value::String(name.into()))
            .collect::<Vec<_>>(),
    ))
}

fn modifier_name(modifier: &Modifier) -> Option<&'static str> {
    Some(match modifier {
        // `Modifier` has no `local`: a local declaration is not reflected on.
        Modifier::Local => return None,
        Modifier::Const => "const",
        Modifier::Fixed => "fixed",
        Modifier::Hidden => "hidden",
        Modifier::Abstract => "abstract",
        Modifier::Open => "open",
        Modifier::External => "external",
    })
}

fn modifier_names(modifiers: &[Modifier]) -> Vec<&'static str> {
    modifiers.iter().filter_map(modifier_name).collect()
}

fn unknown_type() -> Value {
    mirror("UnknownType", ObjectMap::default())
}

fn list_of(kind: ListKind, items: Vec<Value>) -> Value {
    Value::List(ListValue::new(kind, items))
}

fn string_or_null(text: Option<&str>) -> Value {
    text.map_or(Value::Null, |text| Value::String(text.into()))
}

fn map_of(entries: ObjectMap) -> Value {
    Value::Object(Arc::new(entries), None)
}

/// Where a declaration starts, as `pkl:reflect` reports it.
#[derive(Clone)]
struct Location {
    line: u32,
    column: u32,
    display_uri: String,
}

impl Location {
    /// A position in the module whose type namespace is `namespace`.
    fn in_module(namespace: &str, at: SourcePos) -> Location {
        let uri = if namespace.starts_with('/') {
            format!("file://{namespace}")
        } else {
            namespace.to_string()
        };
        Location {
            line: at.line,
            column: at.col,
            display_uri: format!("{uri}, line {}", at.line),
        }
    }

    /// A position in a module of the standard library.
    fn in_library(library: &Library, line: u32, column: u32) -> Location {
        Location {
            line,
            column,
            display_uri: library.display_uri(line),
        }
    }

    fn value(&self) -> Value {
        let mut members = ObjectMap::default();
        members.insert("line".into(), Value::Int(i64::from(self.line)));
        members.insert("column".into(), Value::Int(i64::from(self.column)));
        members.insert(
            "displayUri".into(),
            Value::String(self.display_uri.as_str().into()),
        );
        mirror("SourceLocation", members)
    }
}

/// A type parameter, such as `out Element`.
#[derive(Clone)]
struct TypeParameter {
    variance: &'static str,
    name: String,
}

impl TypeParameter {
    fn value(&self) -> Value {
        let mut members = ObjectMap::default();
        members.insert("name".into(), Value::String(self.name.as_str().into()));
        members.insert(
            "variance".into(),
            string_or_null(Some(self.variance).filter(|variance| !variance.is_empty())),
        );
        mirror("TypeParameter", members)
    }
}

/// A property or method as its declaration gives it.
struct MemberData {
    is_method: bool,
    name: String,
    location: Option<Location>,
    doc: Option<String>,
    annotations: Vec<Value>,
    modifiers: Vec<&'static str>,
    type_parameters: Vec<TypeParameter>,
    parameters: Vec<String>,
    /// A property's declared type, or a method's return type.
    ty: Option<Value>,
    /// The types of a method's parameters, by position.
    parameter_types: Vec<Value>,
    /// What a property is declared to be when nothing amends it.
    default: Value,
}

/// A class as its declaration gives it, and its superclasses.
struct ClassData {
    name: String,
    location: Option<Location>,
    doc: Option<String>,
    annotations: Vec<Value>,
    modifiers: Vec<&'static str>,
    type_parameters: Vec<TypeParameter>,
    members: Vec<MemberData>,
    /// The `extends` clause as written, when it names type arguments.
    extends: Option<&'static str>,
    superclass: Option<Box<ClassData>>,
}

/// A class mirror, with the members it declares and inherits.
struct ClassMirror {
    value: Value,
    all_properties: ObjectMap,
    all_methods: ObjectMap,
}

impl MemberData {
    /// The mirror of this member. `inherited` is the mirror of the member this
    /// one overrides, whose modifiers and annotations a property merges in.
    fn mirror(&self, inherited: Option<&Value>) -> Value {
        let mut members = ObjectMap::default();
        members.insert(
            "location".into(),
            self.location.as_ref().map_or(Value::Null, Location::value),
        );
        members.insert("docComment".into(), string_or_null(self.doc.as_deref()));
        members.insert(
            "annotations".into(),
            list_of(ListKind::List, self.annotations.clone()),
        );
        members.insert("modifiers".into(), strings(self.modifiers.iter().copied()));
        members.insert("name".into(), Value::String(self.name.as_str().into()));
        if self.is_method {
            members.insert(
                "typeParameters".into(),
                list_of(
                    ListKind::List,
                    self.type_parameters
                        .iter()
                        .map(TypeParameter::value)
                        .collect(),
                ),
            );
            let parameters = self
                .parameters
                .iter()
                .map(|name| {
                    let mut parameter = ObjectMap::default();
                    parameter.insert("name".into(), Value::String(name.as_str().into()));
                    let index = self.parameters.iter().position(|p| p == name).unwrap_or(0);
                    let ty = self
                        .parameter_types
                        .get(index)
                        .cloned()
                        .unwrap_or_else(unknown_type);
                    (
                        name.as_str().into(),
                        mirror_with_hidden("MethodParameter", parameter, vec![("type", ty)]),
                    )
                })
                .collect();
            members.insert("parameters".into(), map_of(parameters));
            let return_type = self.ty.clone().unwrap_or_else(unknown_type);
            return mirror_with_hidden("Method", members, vec![("returnType", return_type)]);
        }
        let inherited_members = match inherited {
            Some(Value::Object(members, _)) => Some(members),
            _ => None,
        };
        let mut all_modifiers: Vec<Value> = Vec::new();
        let mut all_annotations = self.annotations.clone();
        if let Some(inherited) = inherited_members {
            if let Some(Value::List(list)) = inherited.get("allModifiers") {
                all_modifiers.extend(list.iter().cloned());
            }
            if let Some(Value::List(list)) = inherited.get("allAnnotations") {
                all_annotations.extend(list.iter().cloned());
            }
        }
        for modifier in &self.modifiers {
            let modifier = Value::String((*modifier).into());
            if !all_modifiers.contains(&modifier) {
                all_modifiers.push(modifier);
            }
        }
        // The merged modifiers come in the declaration order of `Modifier`.
        const ORDER: [&str; 7] = [
            "external", "abstract", "open", "local", "hidden", "fixed", "const",
        ];
        all_modifiers.sort_by_key(|modifier| {
            ORDER
                .iter()
                .position(|name| matches!(modifier, Value::String(s) if &**s == *name))
        });
        members.insert("allModifiers".into(), list_of(ListKind::Set, all_modifiers));
        members.insert(
            "allAnnotations".into(),
            list_of(ListKind::List, all_annotations),
        );
        mirror_with_hidden(
            "Property",
            members,
            vec![
                ("type", self.ty.clone().unwrap_or_else(unknown_type)),
                ("defaultValue", self.default.clone()),
            ],
        )
    }
}

impl ClassData {
    fn mirror(&self) -> ClassMirror {
        let parent = self.superclass.as_deref().map(ClassData::mirror);
        let mut all_properties = parent
            .as_ref()
            .map_or_else(ObjectMap::default, |parent| parent.all_properties.clone());
        let mut all_methods = parent
            .as_ref()
            .map_or_else(ObjectMap::default, |parent| parent.all_methods.clone());
        let mut properties = ObjectMap::default();
        let mut methods = ObjectMap::default();
        for member in &self.members {
            let (own, all) = if member.is_method {
                (&mut methods, &mut all_methods)
            } else {
                (&mut properties, &mut all_properties)
            };
            let key: Arc<str> = member.name.as_str().into();
            let mirror = member.mirror(all.get(&key));
            own.insert(key.clone(), mirror.clone());
            all.insert(key, mirror);
        }
        let mut members = ObjectMap::default();
        members.insert(
            "location".into(),
            self.location.as_ref().map_or(Value::Null, Location::value),
        );
        members.insert("docComment".into(), string_or_null(self.doc.as_deref()));
        members.insert(
            "annotations".into(),
            list_of(ListKind::List, self.annotations.clone()),
        );
        members.insert("modifiers".into(), strings(self.modifiers.iter().copied()));
        members.insert("name".into(), Value::String(self.name.as_str().into()));
        members.insert(
            "typeParameters".into(),
            list_of(
                ListKind::List,
                self.type_parameters
                    .iter()
                    .map(TypeParameter::value)
                    .collect(),
            ),
        );
        let (superclass, supertype) = match (&parent, &self.superclass) {
            (Some(parent), Some(superclass)) => {
                let arguments = self.supertype_arguments(superclass);
                (
                    parent.value.clone(),
                    declared_type_value(parent.value.clone(), arguments),
                )
            }
            _ => (Value::Null, Value::Null),
        };
        members.insert("superclass".into(), superclass);
        members.insert("supertype".into(), supertype);
        members.insert("properties".into(), map_of(properties));
        members.insert("allProperties".into(), map_of(all_properties.clone()));
        members.insert("methods".into(), map_of(methods));
        members.insert("allMethods".into(), map_of(all_methods.clone()));
        ClassMirror {
            value: mirror("Class", members),
            all_properties,
            all_methods,
        }
    }

    /// The type arguments of this class's supertype, `Element` in
    /// `class Set<Element> extends Collection<Element>`.
    fn supertype_arguments(&self, superclass: &ClassData) -> Vec<Value> {
        let arguments = self
            .extends
            .and_then(|extends| extends.split_once('<'))
            .map(|(_, rest)| split_arguments(rest.strip_suffix('>').unwrap_or(rest)))
            .unwrap_or_default();
        (0..superclass.type_parameters.len())
            .map(|index| match arguments.get(index) {
                Some(argument) => self.type_argument(argument, 0),
                None => mirror("UnknownType", ObjectMap::default()),
            })
            .collect()
    }

    /// The mirror of a type written in a `base.pkl` `extends` clause.
    fn type_argument(&self, written: &str, nesting: usize) -> Value {
        let written = written.trim();
        if let Some(parameter) = self.type_parameters.iter().find(|p| p.name == written) {
            let mut members = ObjectMap::default();
            members.insert("referent".into(), parameter.value());
            return mirror("TypeVariable", members);
        }
        let unknown = || mirror("UnknownType", ObjectMap::default());
        let (name, arguments) = match written.split_once('<') {
            Some((name, rest)) => (
                name,
                split_arguments(rest.strip_suffix('>').unwrap_or(rest)),
            ),
            None => (written, Vec::new()),
        };
        if nesting > 4 {
            return unknown();
        }
        let Some(class) = base_class_data(name) else {
            return unknown();
        };
        let arguments = (0..class.type_parameters.len())
            .map(|index| match arguments.get(index) {
                Some(argument) => self.type_argument(argument, nesting + 1),
                None => unknown(),
            })
            .collect();
        declared_type_value(class.mirror().value, arguments)
    }
}

/// The top-level, comma-separated parts of a type argument list.
fn split_arguments(list: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0usize, 0usize);
    for (index, ch) in list.char_indices() {
        match ch {
            '<' | '(' => depth += 1,
            '>' | ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&list[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&list[start..]);
    parts
}

/// The declaration of the class or type alias `name`. A declaration at the top
/// of its module wins over a nested one of the same name.
fn find_declaration<'a>(
    declarations: &'a [Declaration],
    name: &str,
    is_class: bool,
) -> Option<&'a Declaration> {
    declarations
        .iter()
        .filter(|d| d.is_class == is_class && *d.name == *name)
        .min_by_key(|d| d.nested)
}

/// The `pkl:base` class named `name`, with its superclasses.
fn base_class_data(name: &str) -> Option<ClassData> {
    let class = reflect_base::find(&BASE, name)?;
    Some(base_class_data_of(class))
}

/// The class of the standard library with this identity.
fn library_class_data(identity: &str) -> Option<ClassData> {
    if let Some(name) = instances::base_class_name(identity) {
        return base_class_data(name);
    }
    let (library, name) = mirror_class_name(identity)?;
    reflect_base::find(library, name).map(base_class_data_of)
}

fn base_class_data_of(class: BaseClass) -> ClassData {
    let superclass_name = match class.extends {
        Some(extends) => extends.split('<').next().unwrap_or(extends),
        None if class.name == "Any" => "",
        None => "Typed",
    };
    let superclass = (!superclass_name.is_empty())
        .then(|| {
            reflect_base::find(class.library, superclass_name)
                .map(base_class_data_of)
                .or_else(|| base_class_data(superclass_name))
        })
        .flatten()
        .map(Box::new);
    let type_parameters = |params: &[reflect_base::TypeParam]| {
        params
            .iter()
            .map(|param| TypeParameter {
                variance: param.variance,
                name: param.name.to_string(),
            })
            .collect::<Vec<_>>()
    };
    let members = class
        .members
        .iter()
        .map(|member| MemberData {
            is_method: member.is_method,
            name: member.name.to_string(),
            location: Some(Location::in_library(class.library, member.line, 3)),
            doc: member.doc.clone(),
            annotations: member.annotations.iter().map(base_annotation).collect(),
            modifiers: member.modifiers.clone(),
            type_parameters: type_parameters(&member.type_params),
            parameters: member.params.iter().map(|p| p.to_string()).collect(),
            ty: None,
            parameter_types: Vec::new(),
            default: Value::Null,
        })
        .collect();
    ClassData {
        name: class.name.to_string(),
        location: Some(Location::in_library(class.library, class.line, 1)),
        doc: class.doc.clone(),
        annotations: class.annotations.iter().map(base_annotation).collect(),
        modifiers: class.modifiers.clone(),
        type_parameters: type_parameters(&class.type_params),
        members,
        extends: class.extends,
        superclass,
    }
}

/// The value of an annotation of a standard library declaration.
fn base_annotation(annotation: &reflect_base::Annotation) -> Value {
    let mut members = ObjectMap::default();
    for (key, value) in &annotation.properties {
        let value = match value {
            AnnotationValue::String(text) => Value::String((*text).into()),
            AnnotationValue::Strings(items) => list_of(
                ListKind::Listing,
                items
                    .iter()
                    .map(|item| Value::String((*item).into()))
                    .collect(),
            ),
        };
        members.insert((*key).into(), value);
    }
    typed_object(annotation.name, members)
}

/// `DeclaredType` of a class or type alias mirror.
fn declared_type_value(referent: Value, arguments: Vec<Value>) -> Value {
    let mut members = ObjectMap::default();
    members.insert("referent".into(), referent);
    members.insert("typeArguments".into(), list_of(ListKind::List, arguments));
    mirror("DeclaredType", members)
}

/// What `reflect.DeclaredType(referent)` returns: its type arguments default to
/// `unknownType`.
fn declared_type(referent: &Value) -> Result<Value> {
    let parameters = match referent {
        Value::Object(members, Some(source))
            if matches!(
                source.type_identity.as_deref(),
                Some("pkl:reflect#Class" | "pkl:reflect#TypeAlias")
            ) =>
        {
            match members.get("typeParameters") {
                Some(Value::List(list)) => list.iter().count(),
                _ => 0,
            }
        }
        _ => return Err(super::stdlib::type_mismatch("TypeDeclaration", referent)),
    };
    Ok(declared_type_value(
        referent.clone(),
        (0..parameters)
            .map(|_| mirror("UnknownType", ObjectMap::default()))
            .collect(),
    ))
}

fn union_type(members: &Value) -> Result<Value> {
    let Value::List(list) = members else {
        return Err(super::stdlib::type_mismatch("List", members));
    };
    let mut object = ObjectMap::default();
    object.insert(
        "members".into(),
        list_of(ListKind::List, list.iter().cloned().collect()),
    );
    Ok(mirror("UnionType", object))
}

fn string_literal_type(value: &Value) -> Result<Value> {
    let Value::String(_) = value else {
        return Err(super::stdlib::type_mismatch("String", value));
    };
    let mut object = ObjectMap::default();
    object.insert("value".into(), value.clone());
    Ok(mirror("StringLiteralType", object))
}

fn type_variable(parameter: &Value) -> Result<Value> {
    match parameter {
        Value::Object(_, Some(source))
            if source.type_identity.as_deref() == Some("pkl:reflect#TypeParameter") =>
        {
            let mut object = ObjectMap::default();
            object.insert("referent".into(), parameter.clone());
            Ok(mirror("TypeVariable", object))
        }
        _ => Err(super::stdlib::type_mismatch("TypeParameter", parameter)),
    }
}

/// What `pkl:reflect` knows about the modules it is describing, until the
/// outermost is done.
#[derive(Default)]
pub(super) struct Reflection {
    /// How many it is describing, one inside another.
    modules: usize,
    /// The default values of their properties, by module and name. `None`
    /// while one is being evaluated: what it reads may reflect the module again.
    defaults: HashMap<(String, Name), Option<Value>>,
    /// How many defaults are being evaluated, one inside another.
    evaluating: usize,
    /// The `defaults` that read one still being evaluated.
    pending: Vec<(String, Name)>,
}

/// Whether `module` imports `pkl:reflect`.
pub(super) fn is_imported_by(module: &Module) -> bool {
    module.imports.iter().any(|import| import.uri == MODULE)
}

/// What a module evaluates its members with, for reflecting their defaults.
pub(super) struct ModuleScope {
    /// Its imports and what it inherits: its scope before its own members.
    outer: Scope,
    /// The members of the module object, as far as they are evaluated. A
    /// function that reflects the module may not have captured it.
    pub(super) members: Arc<ObjectMap>,
    /// Its `local` members and what its type aliases are bound to. The former
    /// are no members of the module object.
    pub(super) locals: HashMap<Name, Value>,
}

impl ModuleScope {
    pub(super) fn new(outer: &Scope, inherited: &Arc<ObjectMap>) -> Self {
        Self {
            outer: outer.clone(),
            members: Arc::clone(inherited),
            locals: HashMap::default(),
        }
    }
}

/// The error of reading a default value that is needed to find itself.
const PENDING_DEFAULT: &str =
    "Cannot read the default value of a property while it is being evaluated.";

fn is_pending_default(error: &Error) -> bool {
    matches!(error, Error::Eval(message) if message.contains(PENDING_DEFAULT))
}

impl Evaluator {
    /// A call of a `pkl:reflect` function, such as `Class(c)`, `Module(m)`,
    /// `TypeAlias(a)` or `DeclaredType(d)`. `None` when `method` is not one of them.
    #[inline(never)]
    pub(super) fn reflect_call(
        &mut self,
        method: &str,
        arg_exprs: &[Expr],
        args: &[Value],
        scope: &Scope,
        depth: usize,
    ) -> Option<Result<Value>> {
        if !matches!(
            method,
            "Class"
                | "Module"
                | "TypeAlias"
                | "DeclaredType"
                | "UnionType"
                | "StringLiteralType"
                | "TypeVariable"
        ) {
            return None;
        }
        let [arg] = args else {
            return Some(Err(Error::eval(format!(
                "Expected 1 function arguments but got {}.",
                args.len()
            ))));
        };
        Some(match method {
            "Class" => self.reflect_class(arg, scope, depth),
            "TypeAlias" => self.reflect_type_alias(arg, scope, depth, &mut Vec::new()),
            "DeclaredType" => declared_type(arg),
            "UnionType" => union_type(arg),
            "StringLiteralType" => string_literal_type(arg),
            "TypeVariable" => type_variable(arg),
            _ => {
                let is_module_binding =
                    matches!(arg_exprs, [Expr::Ident(name)] if name == "module");
                // The value an import is bound to does not say which module it is.
                let import = match arg_exprs {
                    [Expr::Ident(name)] => scope
                        .module_identity(name)
                        .cloned()
                        .map(|namespace| self.import_source(&namespace)),
                    _ => None,
                };
                self.reflect_module(arg, is_module_binding, import.as_ref(), scope, depth)
            }
        })
    }

    fn reflect_class(&mut self, class: &Value, scope: &Scope, depth: usize) -> Result<Value> {
        let source = instances::class_arg(std::slice::from_ref(class))?;
        // The class of a module (`module.getClass()`).
        if let Some(identity) = source
            .type_identity
            .as_deref()
            .filter(|identity| module_class_name(identity).is_some())
        {
            return Ok(self.module_mirror(identity, scope, depth)?.1);
        }
        // The class of an instance names the class without its members.
        let definition = source
            .entries
            .is_empty()
            .then(|| self.class_definition(source))
            .flatten();
        let source = match &definition {
            Some(Value::Object(_, Some(definition))) => definition,
            _ => source,
        };
        let data = self.class_data(source, scope, depth)?;
        Ok(data.mirror().value)
    }

    /// The class `source` describes: a standard library class from `base.pkl`'s
    /// declarations, any other from the module that declares it.
    fn class_data(
        &mut self,
        source: &ObjectSource,
        scope: &Scope,
        depth: usize,
    ) -> Result<ClassData> {
        let name = source.type_name().unwrap_or("Class");
        let key = format!(
            "{}#{name}",
            object_source_type_namespace(source).unwrap_or_default()
        );
        // A class that reaches itself through a member's type is a stub there.
        if self.reflecting_classes.contains(&key) {
            return Ok(empty_class(name));
        }
        self.reflecting_classes.push(key);
        let data = self.declared_class_data(source, scope, depth);
        self.reflecting_classes.pop();
        data
    }

    fn declared_class_data(
        &mut self,
        source: &ObjectSource,
        scope: &Scope,
        depth: usize,
    ) -> Result<ClassData> {
        let name = source.type_name().unwrap_or("Class");
        if let Some(data) = source.type_identity.as_deref().and_then(library_class_data) {
            return Ok(data);
        }
        let namespace = object_source_type_namespace(source);
        // A class of the module being evaluated sees all of its declarations,
        // including ones that follow the class.
        let class_scope = if scope.type_namespace == namespace {
            scope.clone()
        } else {
            definition_type_scope(source)
        };
        let declarations = namespace
            .as_ref()
            .and_then(|namespace| self.module_declarations.get(namespace))
            .cloned();
        let declaration = declarations
            .as_deref()
            .and_then(|all| find_declaration(all, name, true));
        let mut members = Vec::new();
        for (index, entry) in source.entries.iter().enumerate() {
            // Only what this class declares; the entries it inherits from a
            // parent class carry the parent's scope.
            if source.entry_scopes.get(index).is_some_and(Option::is_some) {
                continue;
            }
            let Entry::Property(prop) = entry else {
                continue;
            };
            if prop.modifiers.contains(&Modifier::Local) {
                continue;
            }
            let at = declaration.and_then(|declaration| {
                declaration
                    .members
                    .iter()
                    .find(|(member, _)| *member == prop.name)
                    .map(|(_, at)| *at)
            });
            let location = at
                .zip(namespace.as_deref())
                .map(|(at, namespace)| Location::in_module(namespace, at));
            members.push(self.member_data(
                prop,
                None,
                location,
                declaration.map_or(&[][..], |d| d.signatures.as_slice()),
                &class_scope,
                depth,
            )?);
        }
        if let Some(declaration) = declaration
            && !declaration.bodyless_methods.is_empty()
        {
            for method in &declaration.bodyless_methods {
                let location = namespace
                    .as_deref()
                    .map(|namespace| Location::in_module(namespace, method.at));
                let signature = declaration
                    .signatures
                    .iter()
                    .find(|signature| signature.name == method.name);
                let mut parameter_types = Vec::new();
                let mut return_type = unknown_type();
                if let Some(signature) = signature {
                    for (_, ty) in &signature.parameters {
                        parameter_types.push(match ty {
                            Some(ty) => {
                                self.type_mirror(ty, &[], &class_scope, depth, &mut Vec::new())?
                            }
                            None => unknown_type(),
                        });
                    }
                    if let Some(ty) = &signature.return_type {
                        return_type =
                            self.type_mirror(ty, &[], &class_scope, depth, &mut Vec::new())?;
                    }
                }
                members.push(MemberData {
                    is_method: true,
                    name: method.name.to_string(),
                    location,
                    doc: method.doc.as_deref().map(str::to_string),
                    annotations: self.eval_annotations(&method.annotations, &class_scope, depth)?,
                    modifiers: modifier_names(&method.modifiers),
                    type_parameters: Vec::new(),
                    parameters: method.parameters.clone(),
                    ty: Some(return_type),
                    parameter_types,
                    default: Value::Null,
                });
            }
            // Members read in the order the class declares them.
            members.sort_by_key(|member| {
                member
                    .location
                    .as_ref()
                    .map_or((u32::MAX, 0), |at| (at.line, at.column))
            });
        }
        let parent_name = declaration.and_then(|declaration| declaration.parent.as_deref());
        let parent = parent_name.and_then(|name| resolve_dotted(&class_scope, name));
        let superclass = match &parent {
            Some(Value::Object(_, Some(parent))) if parent.kind == ObjectKind::Class => {
                self.class_data(parent, &class_scope, depth)?
            }
            _ => base_class_data("Typed").unwrap_or_else(|| empty_class("Typed")),
        };
        let annotations = match declaration {
            Some(declaration) => {
                self.eval_annotations(&declaration.annotations, &class_scope, depth)?
            }
            None => Vec::new(),
        };
        let modifiers = match declaration {
            Some(declaration) => modifier_names(&declaration.modifiers),
            None => {
                let mut modifiers = Vec::new();
                if source.is_abstract {
                    modifiers.push("abstract");
                }
                if source.is_open {
                    modifiers.push("open");
                }
                modifiers
            }
        };
        Ok(ClassData {
            name: name.to_string(),
            location: declaration
                .zip(namespace.as_deref())
                .map(|(declaration, namespace)| Location::in_module(namespace, declaration.at)),
            doc: declaration
                .and_then(|declaration| declaration.doc.as_deref())
                .map(str::to_string),
            annotations,
            modifiers,
            type_parameters: Vec::new(),
            members,
            extends: None,
            superclass: Some(Box::new(superclass)),
        })
    }

    fn reflect_module(
        &mut self,
        module: &Value,
        is_module_binding: bool,
        import: Option<&Arc<ObjectSource>>,
        scope: &Scope,
        depth: usize,
    ) -> Result<Value> {
        let Value::Object(props, source) = module else {
            return Err(super::stdlib::type_mismatch("Module", module));
        };
        let with_class;
        let source = match source {
            Some(source) if !source.is_module_binding() => Some(source),
            _ if import.is_some() => import,
            _ if is_module_binding => {
                with_class = self.module_with_class(props, scope);
                match &with_class {
                    Value::Object(_, source) => source.as_ref(),
                    _ => None,
                }
            }
            _ => None,
        };
        let identity = source
            .and_then(|source| source.type_identity.as_deref())
            .filter(|identity| module_class_name(identity).is_some());
        let Some(identity) = identity else {
            return Err(unsupported_module());
        };
        let name = module_class_name(identity).unwrap_or_default().to_string();
        let (parsed, module_class) = self.module_mirror(identity, scope, depth)?;
        let mut imports = ObjectMap::default();
        for import in &parsed.imports {
            if import.is_glob {
                continue;
            }
            let key = import.alias.clone().unwrap_or_else(|| {
                let last = import.uri.rsplit(['/', ':']).next().unwrap_or(&import.uri);
                last.strip_suffix(".pkl").unwrap_or(last).to_string()
            });
            imports.insert(key.into(), Value::String(import.uri.as_str().into()));
        }
        let mut members = ObjectMap::default();
        members.insert("name".into(), Value::String(name.as_str().into()));
        members.insert("imports".into(), Value::Object(Arc::new(imports), None));
        members.insert("moduleClass".into(), module_class);
        let Value::Object(members, Some(source)) = mirror("Module", members) else {
            unreachable!("mirror builds an object with a source")
        };
        let mut source = Arc::unwrap_or_clone(source);
        source
            .captured
            .parts_mut()
            .values
            .insert(REFLECTED_MODULE.into(), Value::String(identity.into()));
        Ok(Value::Object(members, Some(Arc::new(source))))
    }

    /// What `method`, one of `hasProperty`, `getProperty` and
    /// `getPropertyOrNull`, returns for a member `name` of `mirror` that
    /// [`Self::module_mirror_member`] answers.
    pub(super) fn module_mirror_property(
        &mut self,
        mirror: &ObjectSource,
        method: &str,
        name: &str,
        depth: usize,
    ) -> Option<Result<Value>> {
        if method == "hasProperty" {
            return (is_module_mirror(mirror) && is_computed_member(name))
                .then_some(Ok(Value::Bool(true)));
        }
        self.module_mirror_member(mirror, name, &Scope::default(), depth)
    }

    /// `classes` or `typeAliases` of a `Module` mirror, which are described when
    /// they are read: each class describes everything it refers to.
    pub(super) fn module_mirror_member(
        &mut self,
        mirror: &ObjectSource,
        field: &str,
        scope: &Scope,
        depth: usize,
    ) -> Option<Result<Value>> {
        if !is_computed_member(field) || !is_module_mirror(mirror) {
            return None;
        }
        let Some(Value::String(identity)) = mirror.scope().get(REFLECTED_MODULE) else {
            return None;
        };
        let namespace = module_class_namespace(identity)?.to_string();
        let parsed = match self.parse_file(Path::new(&namespace)) {
            Ok(parsed) => parsed,
            Err(error) => return Some(Err(error)),
        };
        let scope = self.declaring_scope(&parsed, &namespace, scope);
        self.reflection.modules += 1;
        let mirrors = self.declaration_mirrors(&namespace, field == "classes", &scope, depth);
        self.reflection.modules -= 1;
        if self.reflection.modules == 0 {
            self.reflection = Reflection::default();
        }
        Some(Ok(map_of(mirrors)))
    }

    /// The mirrors of the classes, or of the type aliases, that the module with
    /// type namespace `namespace` declares, but for its `local` ones. One that
    /// cannot be reflected fails when it is read.
    fn declaration_mirrors(
        &mut self,
        namespace: &str,
        classes: bool,
        scope: &Scope,
        depth: usize,
    ) -> ObjectMap {
        let mut mirrors = ObjectMap::default();
        let declarations = self.module_declarations.get(namespace).cloned();
        for declaration in declarations.as_deref().into_iter().flatten() {
            // The declaration of the module itself is named by a keyword.
            if declaration.is_class != classes
                || &*declaration.name == "module"
                || declaration.nested
                || declaration.modifiers.contains(&Modifier::Local)
            {
                continue;
            }
            let name = &*declaration.name;
            let mirrored = if classes {
                let class = match scope.get(name) {
                    Some(class @ Value::Object(_, Some(source)))
                        // The module may see another class under the name.
                        if source.kind == ObjectKind::Class
                            && source.type_identity.as_deref()
                                == Some(&*format!("{namespace}.{name}")) =>
                    {
                        Some(class.clone())
                    }
                    _ => self.defined_class(&format!("{namespace}.{name}"), name),
                };
                match class {
                    Some(class) => self.reflect_class(&class, scope, depth),
                    None => Err(Error::eval(format!("Cannot find property `{name}`."))),
                }
            } else {
                let namespace = Some(namespace.to_string());
                self.alias_mirror(namespace, name, scope, depth, &mut Vec::new())
            };
            let mirrored = mirrored.unwrap_or_else(|error| {
                self.failed_seen = true;
                Value::Failed(error.to_string().into())
            });
            mirrors.insert(Arc::clone(&declaration.name), mirrored);
        }
        mirrors
    }

    /// The mirror of the class of the module with class identity `identity`,
    /// and the module's parsed source.
    fn module_mirror(
        &mut self,
        identity: &str,
        scope: &Scope,
        depth: usize,
    ) -> Result<(Arc<Module>, Value)> {
        self.reflection.modules += 1;
        let mirrored = self.mirror_module(identity, scope, depth);
        self.reflection.modules -= 1;
        if self.reflection.modules == 0 {
            self.reflection = Reflection::default();
        }
        mirrored
    }

    fn mirror_module(
        &mut self,
        identity: &str,
        scope: &Scope,
        depth: usize,
    ) -> Result<(Arc<Module>, Value)> {
        let Some(namespace) = module_class_namespace(identity) else {
            return Err(unsupported_module());
        };
        let name = module_class_name(identity).unwrap_or_default().to_string();
        let parsed = self.parse_file(Path::new(namespace))?;
        let mut modifiers = Vec::new();
        for annotation in &parsed.annotations {
            match annotation.name.as_str() {
                "pklr:module:Open" => modifiers.push("open"),
                "pklr:module:Abstract" => modifiers.push("abstract"),
                _ => {}
            }
        }
        let scope = &self.declaring_scope(&parsed, namespace, scope);
        let mut members = Vec::new();
        for entry in parsed.body.iter() {
            let Entry::Property(prop) = entry else {
                continue;
            };
            if prop.modifiers.contains(&Modifier::Local) {
                continue;
            }
            members.push(self.member_data(prop, Some(identity), None, &[], scope, depth)?);
        }
        let data = ClassData {
            name,
            location: None,
            doc: None,
            annotations: Vec::new(),
            modifiers,
            type_parameters: Vec::new(),
            members,
            extends: None,
            superclass: base_class_data("Module").map(Box::new),
        };
        Ok((parsed, data.mirror().value))
    }

    /// [`Self::reflected_scope`] of a module that may not be the one `scope` is
    /// in: its types resolve in the module, and not where its mirror is read.
    fn declaring_scope(&mut self, parsed: &Module, namespace: &str, scope: &Scope) -> Scope {
        let own = (scope.type_namespace.as_deref() != Some(namespace)
            && !self.reflected_modules.contains_key(namespace))
        .then(|| self.module_type_scope(namespace))
        .flatten();
        self.reflected_scope(parsed, namespace, own.as_ref().unwrap_or(scope))
    }

    /// What the members of the module `parsed` with type namespace `namespace`
    /// read, for code in `scope` that reflects it.
    fn reflected_scope(&mut self, parsed: &Module, namespace: &str, scope: &Scope) -> Scope {
        // The members read what the module has under a name, not what the code
        // around the call to `reflect.Module` has, or lacks, under it.
        let known = self.reflected_modules.get(namespace);
        let mut module_scope = known.map_or(scope, |known| &known.outer).child();
        let module = match known {
            Some(known) => Some(Value::Object(Arc::clone(&known.members), None)),
            None => scope
                .get("module")
                .filter(|_| scope.type_namespace.as_deref() == Some(namespace))
                .cloned(),
        };
        if let Some(module @ Value::Object(props, _)) = &module {
            // What the module declares itself, unlike what it inherits, comes
            // before the members of an object that reads it.
            let declared: HashSet<&str> =
                parsed.body.iter().filter_map(module_member_name).collect();
            let locals = super::module::module_local_names(parsed);
            for (name, value) in props.iter() {
                // An inherited member that a `local` hides.
                if locals.contains(&**name) {
                    continue;
                }
                if declared.contains(&**name) {
                    module_scope.declare(name, value.clone());
                } else {
                    module_scope.set(name, value.clone());
                }
            }
            let aliases = || {
                parsed.body.iter().filter_map(|entry| match entry {
                    Entry::TypeAlias(name, ty, generic) => Some((name, ty, generic)),
                    _ => None,
                })
            };
            if let Some(known) = known {
                let alias_names: HashSet<&str> =
                    aliases().map(|(name, ..)| name.as_str()).collect();
                for name in &locals {
                    if alias_names.contains(&**name) {
                        continue;
                    }
                    match known.locals.get(&**name) {
                        Some(value) => module_scope.declare(&**name, value.clone()),
                        // It has not been evaluated yet, or failed.
                        None => module_scope.declare_poisoned(
                            &**name,
                            format!(
                                "Cannot find property `{}`.",
                                crate::parser::method_name(name)
                            )
                            .into(),
                        ),
                    }
                }
            }
            for (name, ty, generic) in aliases() {
                self.eval_type_alias(name, ty, generic.as_ref(), &mut module_scope);
                if let Some(value) = known.and_then(|known| known.locals.get(name.as_str())) {
                    module_scope.declare(name, value.clone());
                }
            }
            module_scope.set("this", module.clone());
            module_scope.set("module", module.clone());
        }
        module_scope
    }

    /// The annotations of the property `name` of an instance of the class
    /// `source` describes, evaluated where the class was declared.
    pub(super) fn property_annotation_values(
        &mut self,
        source: &ObjectSource,
        name: &str,
        depth: usize,
    ) -> Result<Vec<Value>> {
        let mut annotations = Vec::new();
        self.collect_property_annotations(source, name, depth, true, &mut annotations)?;
        Ok(annotations)
    }

    /// Append the annotations of the property `name` of `source` to `out`.
    /// `inherited` says whether to include those a module or class inherits.
    fn collect_property_annotations(
        &mut self,
        source: &ObjectSource,
        name: &str,
        depth: usize,
        inherited: bool,
        out: &mut Vec<Value>,
    ) -> Result<()> {
        // What a module or class inherits comes first, each annotation
        // evaluated where its declaration is.
        let mut chain = Vec::new();
        let mut next = source.module_annotations.as_ref().filter(|_| inherited);
        while let Some(level) = next {
            chain.push(level);
            next = level.parent.as_ref();
        }
        for level in chain.into_iter().rev() {
            let scope = super::scope::restore_scope(&level.scope);
            for (_, list) in level.properties.iter().filter(|(n, _)| &**n == name) {
                out.extend(self.eval_annotations(list, &scope, depth)?);
            }
        }
        let scope = definition_type_scope(source);
        let mut declared_here = false;
        let mut annotated = false;
        for (index, entry) in source.entries.iter().enumerate() {
            let Entry::Property(prop) = entry else {
                continue;
            };
            if &*prop.name != name {
                continue;
            }
            declared_here = true;
            // An entry copied from a parent keeps the scope it was declared in.
            let declared = source
                .entry_scopes
                .get(index)
                .and_then(Option::as_ref)
                .map(|captured| super::scope::restore_scope(captured));
            let scope = declared.as_ref().unwrap_or(&scope);
            // `pkl:base`'s own annotations never convert a property.
            let own: Vec<Annotation> = prop
                .annotations
                .iter()
                .filter(|annotation| {
                    !super::module::is_stdlib_annotation(
                        &annotation.name,
                        scope.get(&annotation.name),
                    )
                })
                .cloned()
                .collect();
            // Only an annotation that can convert replaces the prototype's.
            annotated |= !own.is_empty();
            out.extend(self.eval_annotations(&own, scope, depth)?);
        }
        // An amendment (`new C { a = 1 }`) replaces the property without its
        // annotations, which the object it amends still declares.
        if declared_here
            && !annotated
            && let Some(Value::Object(_, Some(prototype))) = &source.prototype
        {
            let inherited = source.module_annotations.is_none();
            self.collect_property_annotations(prototype, name, depth, inherited, out)?;
        }
        Ok(())
    }

    /// The values of `annotations`, each the instance its declaration writes.
    fn eval_annotations(
        &mut self,
        annotations: &[Annotation],
        scope: &Scope,
        depth: usize,
    ) -> Result<Vec<Value>> {
        let mut values = Vec::with_capacity(annotations.len());
        for annotation in annotations {
            let expr = Expr::New(
                Some(annotation.name.to_string()),
                Arc::clone(&annotation.body),
                Vec::new(),
            );
            let value = self
                .eval_expr(&expr, scope, depth + 1)
                .located(annotation.name.location())?;
            // An instance of a standard-library annotation class carries no
            // class of its own, so it names the annotation when printed.
            values.push(match value {
                Value::Object(map, None) => stdlib::typed_object(&annotation.name, (*map).clone()),
                Value::Object(map, Some(source))
                    if source.type_name.is_none()
                        && source.kind == ObjectKind::Object
                        && source.elements.is_empty() =>
                {
                    let mut source = Arc::unwrap_or_clone(source);
                    source.type_name = Some(annotation.name.to_string());
                    Value::Object(map, Some(Arc::new(source)))
                }
                other => other,
            });
        }
        Ok(values)
    }

    /// The value `prop` declares, or null when evaluating it fails. A property
    /// of the module `module` is evaluated once, however often its module is
    /// reflected on the way.
    fn default_value(
        &mut self,
        prop: &Property,
        module: Option<&str>,
        scope: &Scope,
        depth: usize,
    ) -> Value {
        let Some(module) = module else {
            return self
                .eval_property(prop, scope, depth + 1)
                .ok()
                .flatten()
                .unwrap_or_default();
        };
        let key = (module.to_string(), prop.name.clone());
        match self.reflection.defaults.get(&key) {
            Some(Some(known)) => return known.clone(),
            Some(None) => {
                self.failed_seen = true;
                return Value::Failed(PENDING_DEFAULT.into());
            }
            None => {}
        }
        self.reflection.defaults.insert(key.clone(), None);
        self.reflection.evaluating += 1;
        let result = self
            .eval_property(prop, scope, depth + 1)
            .map(Option::unwrap_or_default)
            .and_then(|value| {
                self.raise_deep_failed(&value)
                    .map(|()| value.clone())
                    .or_else(|error| {
                        if is_pending_default(&error) {
                            Err(error)
                        } else {
                            Ok(value)
                        }
                    })
            });
        self.reflection.evaluating -= 1;
        let pending = matches!(&result, Err(error) if is_pending_default(error));
        let value = if self.reflection.evaluating == 0 {
            // What was found while this default was missing can be found now.
            for key in std::mem::take(&mut self.reflection.pending) {
                self.reflection.defaults.remove(&key);
            }
            result.unwrap_or_default()
        } else if pending {
            self.reflection.pending.push(key.clone());
            Value::Failed(PENDING_DEFAULT.into())
        } else {
            result.unwrap_or_default()
        };
        self.reflection.defaults.insert(key, Some(value.clone()));
        value
    }

    /// A property or method of a user's class, or of the module `module`.
    #[allow(clippy::too_many_arguments)]
    fn member_data(
        &mut self,
        prop: &Property,
        module: Option<&str>,
        location: Option<Location>,
        signatures: &[MethodSignature],
        scope: &Scope,
        depth: usize,
    ) -> Result<MemberData> {
        let parameters = match &prop.value {
            Some(Expr::Lambda(parameters, _)) if prop.is_method => {
                parameters.iter().map(|name| name.to_string()).collect()
            }
            _ => Vec::new(),
        };
        let signature = signatures.iter().find(|signature| {
            prop.is_method && *signature.name == *crate::parser::method_name(&prop.name)
        });
        let (ty, parameter_types) = self.signature_types(prop, signature, scope, depth)?;
        let default = match &prop.value {
            Some(_) if !prop.is_method => self.default_value(prop, module, scope, depth),
            _ => Value::Null,
        };
        Ok(MemberData {
            is_method: prop.is_method,
            name: crate::parser::method_name(&prop.name).to_string(),
            location,
            doc: prop.doc.as_deref().map(str::to_string),
            annotations: self.eval_annotations(&prop.annotations, scope, depth)?,
            modifiers: modifier_names(&prop.modifiers),
            type_parameters: Vec::new(),
            parameters,
            ty: Some(ty),
            parameter_types,
            default,
        })
    }

    /// The type of a property, or the return type and parameter types of a
    /// method. What a declaration leaves out is `unknown`.
    fn signature_types(
        &mut self,
        prop: &Property,
        signature: Option<&MethodSignature>,
        scope: &Scope,
        depth: usize,
    ) -> Result<(Value, Vec<Value>)> {
        let mirror_of = |this: &mut Self, ty: Option<&TypeExpr>| match ty {
            Some(ty) => this.type_mirror(ty, &[], scope, depth, &mut Vec::new()),
            None => Ok(unknown_type()),
        };
        if !prop.is_method {
            return Ok((mirror_of(self, prop.type_ann.as_ref())?, Vec::new()));
        }
        let Some(signature) = signature else {
            return Ok((unknown_type(), Vec::new()));
        };
        let mut parameters = Vec::new();
        for (_, ty) in &signature.parameters {
            parameters.push(mirror_of(self, ty.as_ref())?);
        }
        Ok((mirror_of(self, signature.return_type.as_ref())?, parameters))
    }

    /// The module that declares the type alias `name` of the module `namespace`:
    /// that one, or the nearest one it amends or extends that does.
    fn alias_module(&mut self, namespace: String, name: &str) -> String {
        let own = namespace.clone();
        let declares = |this: &Self, namespace: &str| {
            this.module_declarations
                .get(namespace)
                .and_then(|all| find_declaration(all, name, false))
                // A `local` alias is not inherited.
                .is_some_and(|found| {
                    namespace == own || !found.modifiers.contains(&Modifier::Local)
                })
        };
        if declares(self, &namespace) {
            return namespace;
        }
        let inheriting: Vec<PathBuf> = self.inherited_bases.keys().cloned().collect();
        let mut next = inheriting
            .into_iter()
            .find(|path| self.module_type_namespace(path) == namespace);
        let mut seen: Vec<PathBuf> = Vec::new();
        while let Some(path) = next.filter(|path| !seen.contains(path)) {
            next = self.inherited_bases.get(&path).cloned();
            seen.push(path);
            if let Some(base) = &next {
                let base = self.module_type_namespace(base);
                if declares(self, &base) {
                    return base;
                }
            }
        }
        namespace
    }

    fn reflect_type_alias(
        &mut self,
        alias: &Value,
        scope: &Scope,
        depth: usize,
        seen: &mut Vec<String>,
    ) -> Result<Value> {
        let members = match alias {
            Value::Object(members, Some(source))
                if source.type_identity.as_deref() == Some("pkl:base#TypeAlias") =>
            {
                members
            }
            _ => return Err(super::stdlib::type_mismatch("TypeAlias", alias)),
        };
        let Some(Value::String(name)) = members.get(TYPE_ALIAS_NAME_KEY) else {
            return Err(super::stdlib::type_mismatch("TypeAlias", alias));
        };
        let namespace = match members.get(TYPE_ALIAS_IDENTITY_KEY) {
            Some(Value::String(identity)) => identity
                .strip_suffix(&format!(".{name}"))
                .map(str::to_string),
            _ => None,
        };
        self.alias_mirror(namespace, name, scope, depth, seen)
    }

    /// The mirror of the type alias `name` that the module with type namespace
    /// `namespace` declares. `seen` holds the aliases being mirrored, so an
    /// alias that refers to itself reads as unknown where it recurs.
    fn alias_mirror(
        &mut self,
        namespace: Option<String>,
        name: &str,
        scope: &Scope,
        depth: usize,
        seen: &mut Vec<String>,
    ) -> Result<Value> {
        let library = match namespace.as_deref() {
            Some("pkl:base") => Some(&BASE),
            Some(MODULE) => Some(&MIRRORS),
            _ => None,
        };
        if let Some(mirror) = library.and_then(|library| self.library_alias(library, name, depth)) {
            return mirror;
        }
        let namespace = namespace.map(|namespace| self.alias_module(namespace, name));
        let key = format!("{}.{name}", namespace.as_deref().unwrap_or_default());
        if seen.contains(&key) {
            return Ok(mirror("UnknownType", ObjectMap::default()));
        }
        seen.push(key);
        // The alias's annotations and target resolve where its module declares
        // it, which is not the caller's scope for an imported alias.
        let declaring_scope = if scope.type_namespace == namespace {
            None
        } else {
            namespace
                .as_deref()
                .and_then(|namespace| self.module_type_scope(namespace))
        };
        let scope = declaring_scope.as_ref().unwrap_or(scope);
        let declarations = namespace
            .as_ref()
            .and_then(|namespace| self.module_declarations.get(namespace))
            .cloned();
        let declaration = declarations
            .as_deref()
            .and_then(|all| find_declaration(all, name, false));
        let mut mirror_members = ObjectMap::default();
        let location = declaration
            .zip(namespace.as_deref())
            .map(|(declaration, namespace)| Location::in_module(namespace, declaration.at));
        mirror_members.insert(
            "location".into(),
            location.as_ref().map_or(Value::Null, Location::value),
        );
        mirror_members.insert(
            "docComment".into(),
            string_or_null(declaration.and_then(|declaration| declaration.doc.as_deref())),
        );
        let annotations = match declaration {
            Some(declaration) => self.eval_annotations(&declaration.annotations, scope, depth)?,
            None => Vec::new(),
        };
        mirror_members.insert("annotations".into(), list_of(ListKind::List, annotations));
        let modifiers = declaration
            .map(|declaration| modifier_names(&declaration.modifiers))
            .unwrap_or_default();
        mirror_members.insert("modifiers".into(), strings(modifiers));
        mirror_members.insert("name".into(), Value::String(name.into()));
        let parameters: Vec<String> = declaration
            .map(|declaration| declaration.type_parameters.clone())
            .unwrap_or_default();
        mirror_members.insert(
            "typeParameters".into(),
            list_of(
                ListKind::List,
                parameters
                    .iter()
                    .map(|name| {
                        TypeParameter {
                            variance: "",
                            name: name.clone(),
                        }
                        .value()
                    })
                    .collect(),
            ),
        );
        if let Some(target) = declaration.and_then(|declaration| declaration.target.as_ref()) {
            let referent = self.type_mirror(target, &parameters, scope, depth, seen)?;
            mirror_members.insert("referent".into(), referent);
        }
        seen.pop();
        Ok(mirror("TypeAlias", mirror_members))
    }

    /// The mirror of the type alias `name` that `library` declares.
    fn library_alias(
        &mut self,
        library: &'static Library,
        name: &str,
        depth: usize,
    ) -> Option<Result<Value>> {
        let alias = library.find_alias(name)?;
        let referent = if alias.target == "syntax.SourceLocation" {
            library_class_data("pkl:syntax#SourceLocation")
                .map(|data| declared_type_value(data.mirror().value, Vec::new()))
        } else {
            // The constraint is not reflected; the type it constrains is.
            let written = match alias.target.split_once('(') {
                Some((constrained, _)) if !constrained.is_empty() => constrained,
                _ => alias.target,
            };
            let parameters: Vec<String> = alias
                .type_params
                .iter()
                .map(|parameter| parameter.name.to_string())
                .collect();
            match crate::parser::parse_type_name(written) {
                Ok(ty) => {
                    let scope = Scope::default();
                    match self.type_mirror(&ty, &parameters, &scope, depth, &mut Vec::new()) {
                        Ok(referent) => Some(referent),
                        Err(error) => return Some(Err(error)),
                    }
                }
                Err(_) => None,
            }
        };
        let mut members = ObjectMap::default();
        members.insert(
            "location".into(),
            Location::in_library(alias.library, alias.line, 1).value(),
        );
        members.insert("docComment".into(), string_or_null(alias.doc.as_deref()));
        let annotations = alias.annotations.iter().map(base_annotation).collect();
        members.insert("annotations".into(), list_of(ListKind::List, annotations));
        members.insert("modifiers".into(), strings(alias.modifiers));
        members.insert("name".into(), Value::String(alias.name.into()));
        let parameters = alias
            .type_params
            .iter()
            .map(|parameter| {
                TypeParameter {
                    variance: parameter.variance,
                    name: parameter.name.to_string(),
                }
                .value()
            })
            .collect();
        members.insert("typeParameters".into(), list_of(ListKind::List, parameters));
        members.insert("referent".into(), referent.unwrap_or_else(unknown_type));
        Some(Ok(mirror("TypeAlias", members)))
    }

    /// The `pkl:reflect` mirror of the type `ty` written in `scope`.
    /// `parameters` are the type parameters of the declaration it is part of.
    fn type_mirror(
        &mut self,
        ty: &TypeExpr,
        parameters: &[String],
        scope: &Scope,
        depth: usize,
        seen: &mut Vec<String>,
    ) -> Result<Value> {
        let unknown = || mirror("UnknownType", ObjectMap::default());
        Ok(match ty {
            TypeExpr::Nullable(inner) => {
                let mut members = ObjectMap::default();
                members.insert(
                    "member".into(),
                    self.type_mirror(inner, parameters, scope, depth, seen)?,
                );
                mirror("NullableType", members)
            }
            // The result of a function type.
            TypeExpr::Union(alternatives) if alternatives.len() == 1 => {
                self.type_mirror(&alternatives[0], parameters, scope, depth, seen)?
            }
            TypeExpr::Union(alternatives) => {
                let mut members = Vec::with_capacity(alternatives.len());
                for alternative in alternatives {
                    members.push(self.type_mirror(alternative, parameters, scope, depth, seen)?);
                }
                union_type(&list_of(ListKind::List, members))?
            }
            // The constraint is not reflected; the type it constrains is.
            TypeExpr::Constrained(base, _, form) => match form {
                BaseForm::Text => match crate::parser::parse_type_name(base) {
                    Ok(inner) => self.type_mirror(&inner, parameters, scope, depth, seen)?,
                    Err(_) => unknown(),
                },
                _ => self.named_type_mirror(base, &[], parameters, scope, depth, seen)?,
            },
            TypeExpr::Named(name) => {
                self.named_type_mirror(name, &[], parameters, scope, depth, seen)?
            }
            TypeExpr::Generic(name, types) if is_function_type(name, types) => {
                let mut types = types
                    .iter()
                    .map(|ty| self.type_mirror(ty, parameters, scope, depth, seen))
                    .collect::<Result<Vec<_>>>()?;
                let result = types.pop().unwrap_or_else(unknown_type);
                let mut members = ObjectMap::default();
                members.insert("parameterTypes".into(), list_of(ListKind::List, types));
                members.insert("returnType".into(), result);
                mirror("FunctionType", members)
            }
            TypeExpr::Generic(name, arguments) => {
                self.named_type_mirror(name, arguments, parameters, scope, depth, seen)?
            }
        })
        .map(|value| {
            // A type this does not model reads as unknown rather than wrong.
            if matches!(value, Value::Null) {
                unknown()
            } else {
                value
            }
        })
    }

    fn named_type_mirror(
        &mut self,
        name: &str,
        arguments: &[TypeExpr],
        parameters: &[String],
        scope: &Scope,
        depth: usize,
        seen: &mut Vec<String>,
    ) -> Result<Value> {
        let unknown = || mirror("UnknownType", ObjectMap::default());
        let name = name.trim_start_matches('*');
        if let Some(literal) = super::types::string_literal_type_value(name) {
            return string_literal_type(&Value::String(literal.into()));
        }
        match name {
            "unknown" => return Ok(unknown()),
            "nothing" => return Ok(mirror("NothingType", ObjectMap::default())),
            "module" => return Ok(mirror("ModuleType", ObjectMap::default())),
            _ => {}
        }
        if parameters.iter().any(|parameter| parameter == name) {
            let parameter = TypeParameter {
                variance: "",
                name: name.to_string(),
            };
            return type_variable(&parameter.value());
        }
        // An alias comes first: `typealias A = C` binds `A` to the class `C`,
        // but the type is the alias.
        // `m.A` names the alias `A` of the module imported as `m`.
        let imported = name
            .split_once('.')
            .filter(|(_, member)| !member.contains('.'))
            .and_then(|(root, member)| {
                let identity = scope.module_identity(root)?.clone();
                let module_scope = self.module_type_scope(&identity)?;
                module_scope.get_type_alias(member)?;
                Some((identity, member))
            });
        let referent = match resolve_dotted(scope, name) {
            _ if imported.is_some() => {
                let (identity, member) = imported.unwrap_or_default();
                Some(self.alias_mirror(Some(identity), member, scope, depth, seen)?)
            }
            _ if scope.get_type_alias(name).is_some() => {
                let namespace = scope.type_namespace.clone();
                Some(self.alias_mirror(namespace, name, scope, depth, seen)?)
            }
            Some(class @ Value::Object(_, Some(_))) => {
                let is_alias = matches!(&class, Value::Object(members, _)
                    if members.contains_key(TYPE_ALIAS_NAME_KEY));
                if is_alias {
                    Some(self.reflect_type_alias(&class, scope, depth, seen)?)
                } else {
                    Some(self.reflect_class(&class, scope, depth)?)
                }
            }
            _ => self.unbound_type_mirror(name, scope, depth)?,
        };
        let Some(referent) = referent else {
            return Ok(unknown());
        };
        let is_alias = matches!(&referent, Value::Object(_, Some(source))
            if source.type_identity.as_deref() == Some("pkl:reflect#TypeAlias"));
        let count = match &referent {
            // Unlike those of a class, the arguments of an alias are only the
            // ones that are written.
            _ if is_alias && arguments.is_empty() => 0,
            Value::Object(members, _) => match members.get("typeParameters") {
                Some(Value::List(list)) => list.len(),
                _ => 0,
            },
            _ => 0,
        };
        let mut types = Vec::with_capacity(count);
        for index in 0..count {
            types.push(match arguments.get(index) {
                Some(argument) => self.type_mirror(argument, parameters, scope, depth, seen)?,
                None => unknown(),
            });
        }
        Ok(declared_type_value(referent, types))
    }

    /// The mirror of the class or type alias of `pkl:base` that `name`, which
    /// nothing in `scope` is bound to, stands for: `UInt8`, or `base.UInt8`
    /// through an import.
    fn unbound_type_mirror(
        &mut self,
        name: &str,
        scope: &Scope,
        depth: usize,
    ) -> Result<Option<Value>> {
        let name = match name.split_once('.') {
            Some((root, member))
                if scope.module_identity(root).map(String::as_str) == Some("pkl:base") =>
            {
                member
            }
            _ => name,
        };
        let alias = reflect_base::is_base_alias(name)
            .then(|| self.library_alias(&BASE, name, depth))
            .flatten();
        match alias {
            Some(alias) => alias.map(Some),
            None => Ok(base_class_data(name).map(|data| data.mirror().value)),
        }
    }

    /// Make the type aliases of `pkl:reflect` known to the name check of
    /// types, as those of an imported module are. Its classes are members of
    /// the module object.
    pub(super) fn register_mirror_aliases(&mut self) {
        let path = PathBuf::from(MODULE);
        if self.module_scopes.contains_key(&path) {
            return;
        }
        let mut type_aliases = crate::value::TypeAliasMap::default();
        for name in MIRRORS.alias_names() {
            if let Some(alias) = MIRRORS.find_alias(name)
                && let Ok(ty) = crate::parser::parse_type_name(alias.target)
            {
                type_aliases.insert(name.into(), Arc::new(ty));
            }
        }
        let mut syntax = ObjectMap::default();
        for (name, modifiers) in SYNTAX.classes() {
            syntax.insert(
                name.into(),
                mirror_class_value(SYNTAX_MODULE, name, modifiers),
            );
        }
        let mut values = crate::value::ScopeMap::default();
        for (name, modifiers) in MIRRORS.classes() {
            values.insert(name.into(), mirror_class_value(MODULE, name, modifiers));
        }
        let exported_types = type_aliases.keys().chain(values.keys()).cloned().collect();
        values.insert("syntax".into(), map_of(syntax));
        self.module_scopes.insert(
            path,
            ModuleScopeSnapshot {
                values: Arc::new(values),
                exported_types,
                type_aliases: Arc::new(type_aliases),
                alias_definers: HashMap::default(),
                local_names: HashSet::default(),
                dynamic_local_names: HashSet::default(),
                module_identities: IndexMap::from_iter([(
                    "syntax".to_string(),
                    SYNTAX_MODULE.to_string(),
                )]),
                late_properties: Vec::new(),
                annotations: None,
            },
        );
    }
}

/// Whether `name<types>` is written as a function type, `(A) -> B`, and not as
/// the class `Function1<A, B>`: the parser wraps the result of the former.
fn is_function_type(name: &str, types: &[TypeExpr]) -> bool {
    name.starts_with("Function")
        && matches!(types.last(), Some(TypeExpr::Union(result)) if result.len() == 1)
}

/// A class with nothing declared, for one that cannot be found.
fn empty_class(name: &str) -> ClassData {
    ClassData {
        name: name.to_string(),
        location: None,
        doc: None,
        annotations: Vec::new(),
        modifiers: Vec::new(),
        type_parameters: Vec::new(),
        members: Vec::new(),
        extends: None,
        superclass: None,
    }
}

fn unsupported_module() -> Error {
    Error::Eval(
        "reflect.Module() is not supported on this module: pklr does not track its source".into(),
    )
}

/// A mirror with hidden members: ones a read finds but rendering skips.
fn mirror_with_hidden(
    type_name: &str,
    members: ObjectMap,
    hidden: Vec<(&'static str, Value)>,
) -> Value {
    let Value::Object(members, Some(source)) = mirror(type_name, members) else {
        unreachable!("mirror builds an object with a source")
    };
    let mut source = Arc::unwrap_or_clone(source);
    for (name, value) in hidden {
        source.evaluated_properties.push(name.into());
        source
            .captured
            .parts_mut()
            .values
            .insert(name.into(), value);
    }
    Value::Object(members, Some(Arc::new(source)))
}

/// A `pkl:reflect` mirror of the given type, which names its own class rather
/// than a `pkl:base` one.
fn mirror(type_name: &str, members: ObjectMap) -> Value {
    let Value::Object(members, Some(source)) = typed_object(type_name, members) else {
        unreachable!("typed_object builds an object with a source")
    };
    let mut source = Arc::unwrap_or_clone(source);
    if type_name == "SourceLocation" {
        source.type_identity = Some(format!("{SYNTAX_MODULE}#{type_name}"));
    } else {
        source.type_identity = Some(format!("{MODULE}#{type_name}"));
    }
    source.parent_type_names = reflect_base::mirror_superclasses(type_name)
        .iter()
        .map(|parent| (*parent).to_string())
        .collect();
    source.parent_type_identities = mirror_superclass_identities(type_name);
    Value::Object(members, Some(Arc::new(source)))
}
