//! The declarations of the standard library's `pkl:base` and `pkl:reflect`
//! classes and type aliases that `pkl:reflect` describes: doc comments,
//! modifiers, annotations and where in the module each is declared.
//!
//! pklr implements these modules natively and embeds no pkl source for them,
//! so these tables (`reflect_base.txt` and `reflect_mirrors.txt`, see
//! `scripts/gen-reflect-base.py`) are the one place the declarations live. They
//! are only read when a script reflects a standard library class or names one
//! as a value, and then only as far as the class and its superclasses.

use std::collections::HashMap;
use std::sync::LazyLock;

/// The declarations of one standard library module.
pub(super) struct Library {
    /// The module's file name.
    file: &'static str,
    /// The pkl release the declarations were taken from, and the one their
    /// source locations refer to.
    version: &'static str,
    table: &'static str,
}

const TABLE: &str = include_str!("reflect_base.txt");

/// `pkl:base`.
pub(super) static BASE: Library = Library {
    file: "base.pkl",
    version: "0.32.2",
    table: TABLE,
};

/// `pkl:reflect`, the classes of the mirrors.
pub(super) static MIRRORS: Library = Library {
    file: "reflect.pkl",
    version: "0.33.2",
    table: include_str!("reflect_mirrors.txt"),
};

/// The one class of `pkl:syntax` that a mirror holds.
pub(super) static SYNTAX: Library = Library {
    file: "syntax.pkl",
    version: "0.33.2",
    table: "\
C\t252\t\tSourceLocation\t\t
D\tA position in source code, given as a 1-based line and column.
P\t254\t\tline
D\tThe 1-based line number of this source location.
P\t257\t\tcolumn
D\tThe 1-based column number of this source location.
P\t263\t\tdisplayUri
D\tA URI identifying this source location, suitable for display.
D\t
D\tThe exact format depends on where this location came from and on the editor configured in the
D\tPkl settings file.
",
};

/// A type parameter, such as `out Element`.
pub(super) struct TypeParam {
    /// `in`, `out` or nothing.
    pub(super) variance: &'static str,
    pub(super) name: &'static str,
}

/// An annotation of a standard library declaration, such as
/// `@AlsoKnownAs { names { "size"; "count" } }`.
pub(super) struct Annotation {
    pub(super) name: &'static str,
    /// Each property the annotation sets: its name and value.
    pub(super) properties: Vec<(&'static str, AnnotationValue)>,
}

pub(super) enum AnnotationValue {
    String(&'static str),
    /// A listing of strings.
    Strings(Vec<&'static str>),
}

/// A member of a standard library class.
pub(super) struct BaseMember {
    pub(super) is_method: bool,
    pub(super) line: u32,
    pub(super) modifiers: Vec<&'static str>,
    pub(super) name: &'static str,
    pub(super) type_params: Vec<TypeParam>,
    pub(super) params: Vec<&'static str>,
    pub(super) doc: Option<String>,
    pub(super) annotations: Vec<Annotation>,
}

/// A class of a standard library module.
pub(super) struct BaseClass {
    pub(super) library: &'static Library,
    pub(super) line: u32,
    pub(super) modifiers: Vec<&'static str>,
    pub(super) name: &'static str,
    pub(super) type_params: Vec<TypeParam>,
    /// The `extends` clause as written, such as `Collection<Element>`.
    pub(super) extends: Option<&'static str>,
    pub(super) doc: Option<String>,
    pub(super) annotations: Vec<Annotation>,
    pub(super) members: Vec<BaseMember>,
}

/// A type alias of a standard library module.
pub(super) struct BaseAlias {
    pub(super) library: &'static Library,
    pub(super) line: u32,
    pub(super) modifiers: Vec<&'static str>,
    pub(super) name: &'static str,
    pub(super) type_params: Vec<TypeParam>,
    /// The type it stands for, as written.
    pub(super) target: &'static str,
    pub(super) doc: Option<String>,
    pub(super) annotations: Vec<Annotation>,
}

impl Library {
    /// The source location the module's declarations report.
    pub(super) fn display_uri(&self, line: u32) -> String {
        format!(
            "https://github.com/apple/pkl/blob/{}/stdlib/{}#L{line}",
            self.version, self.file
        )
    }

    /// The type alias named `name`, when the module declares one.
    pub(super) fn find_alias(&'static self, name: &str) -> Option<BaseAlias> {
        let mut lines = self.table.lines();
        let mut alias = lines.by_ref().find_map(|line| {
            let mut fields = line.strip_prefix("T\t")?.split('\t');
            let mut field = || fields.next().unwrap_or_default();
            let (line, modifiers, declared) = (field(), field(), field());
            (declared == name).then(|| BaseAlias {
                library: self,
                line: line.parse().unwrap_or_default(),
                modifiers: list(modifiers),
                name: declared,
                type_params: type_params(field()),
                target: field(),
                doc: None,
                annotations: Vec::new(),
            })
        })?;
        for line in lines {
            if let Some(text) = line.strip_prefix("D\t") {
                push_doc(&mut alias.doc, text);
            } else if line.starts_with("A\t") {
                alias
                    .annotations
                    .push(annotation(&line.split('\t').collect::<Vec<_>>()));
            } else {
                break;
            }
        }
        Some(alias)
    }

    /// The names and modifiers of the classes the module declares.
    pub(super) fn classes(&self) -> impl Iterator<Item = (&'static str, &'static str)> {
        self.table.lines().filter_map(|line| {
            let mut fields = line.strip_prefix("C\t")?.split('\t').skip(1);
            let modifiers = fields.next()?;
            Some((fields.next()?, modifiers))
        })
    }

    /// The names of the type aliases the module declares.
    pub(super) fn alias_names(&self) -> impl Iterator<Item = &'static str> {
        self.table
            .lines()
            .filter_map(|line| line.strip_prefix("T\t")?.split('\t').nth(2))
    }
}

/// The superclass of each class of `pkl:base` but `Any`.
static BASE_SUPERCLASSES: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
    TABLE
        .lines()
        .filter_map(|line| line.strip_prefix("C\t"))
        .filter_map(|line| {
            let fields: Vec<&'static str> = line.split('\t').collect();
            let name = *fields.get(2)?;
            (name != "Any").then(|| (name, superclass_name(fields.get(4).copied())))
        })
        .collect()
});

/// The class an `extends` clause names. A class without one extends `Typed`.
fn superclass_name(extends: Option<&'static str>) -> &'static str {
    match extends {
        None | Some("") => "Typed",
        Some(extends) => extends.split('<').next().unwrap_or(extends),
    }
}

/// The classes of `pkl:base`, sorted: every parsed module is searched for these
/// names, which must not cost reading the table.
const BASE_CLASSES: &[&str] = &[
    "AlsoKnownAs",
    "Annotation",
    "Any",
    "BaseValueRenderer",
    "Boolean",
    "Bytes",
    "BytesRenderer",
    "Class",
    "Collection",
    "ConvertProperty",
    "DataSize",
    "Deprecated",
    "DocExample",
    "Duration",
    "Dynamic",
    "FileOutput",
    "Float",
    "Function",
    "Function0",
    "Function1",
    "Function2",
    "Function3",
    "Function4",
    "Function5",
    "Int",
    "IntSeq",
    "JsonRenderer",
    "List",
    "Listing",
    "Map",
    "Mapping",
    "Module",
    "ModuleInfo",
    "ModuleOutput",
    "Null",
    "Number",
    "Object",
    "PListRenderer",
    "Pair",
    "PcfRenderDirective",
    "PcfRenderer",
    "PropertiesRenderer",
    "Regex",
    "RegexMatch",
    "RenderDirective",
    "Resource",
    "Set",
    "Since",
    "SourceCode",
    "String",
    "TypeAlias",
    "Typed",
    "Unlisted",
    "ValueRenderer",
    "VarArgs",
    "YamlRenderer",
];

/// The type aliases of `pkl:base`, sorted.
const BASE_ALIASES: &[&str] = &[
    "Char",
    "Charset",
    "Comparable",
    "DataSizeUnit",
    "DurationUnit",
    "Int16",
    "Int32",
    "Int8",
    "Mixin",
    "NonNull",
    "UInt",
    "UInt16",
    "UInt32",
    "UInt8",
    "Uri",
];

/// The name of the class `name`, when `pkl:base` declares one.
pub(super) fn base_class(name: &str) -> Option<&'static str> {
    let index = BASE_CLASSES.binary_search(&name).ok()?;
    Some(BASE_CLASSES[index])
}

/// Whether `pkl:base` declares a type alias `name`.
pub(super) fn is_base_alias(name: &str) -> bool {
    BASE_ALIASES.binary_search(&name).is_ok()
}

/// The superclasses of each class of `pkl:reflect`, nearest first, without
/// those of `pkl:base`.
static MIRROR_SUPERCLASSES: LazyLock<HashMap<&'static str, Vec<&'static str>>> =
    LazyLock::new(|| {
        MIRRORS
            .classes()
            .map(|(name, _)| {
                let mut parents = Vec::new();
                let mut current = find(&MIRRORS, name).and_then(|class| class.extends);
                while let Some(parent) = current {
                    parents.push(parent);
                    current = find(&MIRRORS, parent).and_then(|class| class.extends);
                }
                (name, parents)
            })
            .collect()
    });

/// The superclasses in `pkl:reflect` of the class `name` it declares.
pub(super) fn mirror_superclasses(name: &str) -> &'static [&'static str] {
    MIRROR_SUPERCLASSES.get(name).map_or(&[], Vec::as_slice)
}

/// Whether the class `name` of `pkl:base` is the class `ancestor` of it or one
/// of its subclasses.
pub(super) fn is_base_subclass(name: &str, ancestor: &str) -> bool {
    let mut current = name;
    loop {
        if current == ancestor {
            return true;
        }
        match BASE_SUPERCLASSES.get(current) {
            Some(parent) => current = parent,
            None => return false,
        }
    }
}

fn annotation(fields: &[&'static str]) -> Annotation {
    let properties = fields[2..]
        .iter()
        .filter_map(|property| {
            let (key, value) = property.split_once('=')?;
            Some(match key.strip_suffix("[]") {
                Some(key) => (
                    key,
                    AnnotationValue::Strings(
                        value.split('\u{1f}').filter(|v| !v.is_empty()).collect(),
                    ),
                ),
                None => (key, AnnotationValue::String(value)),
            })
        })
        .collect();
    Annotation {
        name: fields[1],
        properties,
    }
}

fn type_params(field: &'static str) -> Vec<TypeParam> {
    field
        .split(',')
        .filter(|param| !param.is_empty())
        .map(|param| {
            let (variance, name) = param.split_once(':').unwrap_or(("", param));
            TypeParam { variance, name }
        })
        .collect()
}

fn list(field: &'static str) -> Vec<&'static str> {
    field.split(',').filter(|item| !item.is_empty()).collect()
}

fn push_doc(doc: &mut Option<String>, text: &str) {
    match doc {
        Some(doc) => {
            doc.push('\n');
            doc.push_str(text);
        }
        None => *doc = Some(text.to_string()),
    }
}

/// The names of the methods the classes of `pkl:base` declare, sorted. The
/// parser asks about most calls, and searching `TABLE` costs too much there.
#[rustfmt::skip]
const METHODS: &[&str] = &[
    "add", "and", "any", "apply", "applyToList", "capitalize", "contains", "containsKey",
    "containsValue", "count", "decapitalize", "decodeToString", "difference", "distinctBy",
    "drop", "dropLast", "dropLastWhile", "dropWhile", "encodeToBytes", "endsWith", "every",
    "filter", "filterIndexed", "filterIsInstance", "filterNonNull", "find", "findIndex",
    "findIndexOrNull", "findLast", "findLastIndex", "findLastIndexOrNull", "findLastOrNull",
    "findMatchesIn", "findOrNull", "flatMap", "flatMapIndexed", "flatten", "fold", "foldBack",
    "foldIndexed", "getClass", "getOrDefault", "getOrNull", "getProperty", "getPropertyOrNull",
    "groupBy", "hasProperty", "ifNonNull", "implies", "indexOf", "indexOfOrNull", "intersect",
    "isBetween", "isDistinctBy", "join", "lastIndexOf", "lastIndexOfOrNull", "length", "map",
    "mapIndexed", "mapKeys", "mapNonNull", "mapNonNullIndexed", "mapValues", "matchEntire",
    "matches", "maxBy", "maxByOrNull", "maxWith", "maxWithOrNull", "minBy", "minByOrNull",
    "minWith", "minWithOrNull", "or", "padEnd", "padStart", "partition", "put", "reduce",
    "reduceOrNull", "relativePathTo", "remove", "renderDocument", "renderValue", "repeat",
    "replace", "replaceAll", "replaceAllMapped", "replaceFirst", "replaceFirstMapped",
    "replaceLast", "replaceLastMapped", "replaceOrNull", "replaceRange", "replaceRangeOrNull",
    "reverse", "round", "shl", "shr", "sort", "sortBy", "sortWith", "split", "splitLimit",
    "splitOrNull", "startsWith", "step", "sublist", "sublistOrNull", "substring",
    "substringOrNull", "take", "takeLast", "takeLastWhile", "takeWhile", "toBinaryUnit",
    "toBoolean", "toBooleanOrNull", "toBytes", "toChar", "toDataSize", "toDecimalUnit",
    "toDuration", "toDynamic", "toFixed", "toFloat", "toFloatOrNull", "toInt", "toIntOrNull",
    "toList", "toListing", "toLowerCase", "toMap", "toMapping", "toRadixString", "toSet",
    "toString", "toTyped", "toUnit", "toUpperCase", "trim", "trimEnd", "trimStart", "truncate",
    "ushr", "xor", "zip",
];

/// Whether a class of `pkl:base` declares a method `name`.
pub(crate) fn is_builtin_class_method(name: &str) -> bool {
    METHODS.binary_search(&name).is_ok()
}

/// The class named `name`, when `library` declares one.
pub(super) fn find(library: &'static Library, name: &str) -> Option<BaseClass> {
    let mut class: Option<BaseClass> = None;
    let mut in_member = false;
    for line in library.table.lines() {
        let fields: Vec<&'static str> = line.split('\t').collect();
        let field = |index: usize| fields.get(index).copied().unwrap_or_default();
        match field(0) {
            "C" => {
                if class.is_some() {
                    break;
                }
                if field(3) != name {
                    continue;
                }
                in_member = false;
                class = Some(BaseClass {
                    library,
                    line: field(1).parse().unwrap_or_default(),
                    modifiers: list(field(2)),
                    name: field(3),
                    type_params: type_params(field(4)),
                    extends: Some(field(5)).filter(|extends| !extends.is_empty()),
                    doc: None,
                    annotations: Vec::new(),
                    members: Vec::new(),
                });
            }
            "T" if class.is_some() => break,
            kind @ ("P" | "M") => {
                let Some(class) = &mut class else { continue };
                let is_method = kind == "M";
                in_member = true;
                class.members.push(BaseMember {
                    is_method,
                    line: field(1).parse().unwrap_or_default(),
                    modifiers: list(field(2)),
                    name: field(3),
                    type_params: type_params(field(4)),
                    params: list(field(5)),
                    doc: None,
                    annotations: Vec::new(),
                });
            }
            "D" => {
                let Some(class) = &mut class else { continue };
                let target = match class.members.last_mut() {
                    Some(member) if in_member => &mut member.doc,
                    _ => &mut class.doc,
                };
                push_doc(target, field(1));
            }
            "A" => {
                let Some(class) = &mut class else { continue };
                let annotation = annotation(&fields);
                match class.members.last_mut() {
                    Some(member) if in_member => member.annotations.push(annotation),
                    _ => class.annotations.push(annotation),
                }
            }
            _ => {}
        }
    }
    class
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sorted_names_are_those_of_the_table() {
        let mut classes: Vec<_> = BASE.classes().map(|(name, _)| name).collect();
        classes.sort_unstable();
        assert_eq!(classes, BASE_CLASSES);
        let mut aliases: Vec<_> = BASE.alias_names().collect();
        aliases.sort_unstable();
        assert_eq!(aliases, BASE_ALIASES);
    }

    #[test]
    fn methods_lists_the_methods_of_the_table() {
        let mut names: Vec<&str> = TABLE
            .lines()
            .filter(|line| line.starts_with("M\t"))
            .filter_map(|line| line.split('\t').nth(3))
            .collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(METHODS, names);
    }
}
