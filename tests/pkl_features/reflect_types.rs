//! The classes and type aliases of `pkl:reflect` as types, and what the
//! mirrors of members typed with an alias, of a class reached through an
//! instance, and of a module hold.
//! Expected results are what `pkl` 0.33.2 gives for the same source.

use super::*;
use serde_json::json;

const PROPS: &str = r#"
import "pkl:reflect"
import "pkl:test"

/// A port.
typealias Port = Int(this > 0)

class Props {
  plain: Int = 1
  nullable: String?
  alias: UInt16 = 5
  union: "a"|"b" = "a"
  port: Port = 1
  callback: (Int) -> String = (n) -> "\(n)"
  callable: Function1<Int, String> = (n) -> "\(n)"
}

hidden props = reflect.Class(Props).properties
"#;

fn with_props(tail: &str) -> serde_json::Value {
    with_files(&[("main.pkl", &format!("{PROPS}\n{tail}"))])
}

/// Evaluate `main.pkl` of `files`: a module is reflected from its file.
fn with_files(files: &[(&str, &str)]) -> serde_json::Value {
    let dir = TestTempDir::new("reflect-types");
    for (name, source) in files {
        std::fs::write(dir.path().join(name), source).unwrap();
    }
    let path = dir.path().join("main.pkl");
    let source = std::fs::read_to_string(&path).unwrap();
    let mut ev = Evaluator::new();
    ev.eval_source(&source, &path).unwrap().to_json()
}

#[test]
fn a_mirror_is_an_instance_of_its_class_and_superclasses() {
    let json = with_props(
        r#"
function kind(t): String =
  if (t is reflect.DeclaredType) "declared \(t.referent.name)"
  else if (t is reflect.NullableType) "nullable \(kind(t.member))"
  else if (t is reflect.UnionType) "union of \(t.members.length)"
  else if (t is reflect.FunctionType) "function to \(kind(t.returnType))"
  else "other"
kinds = props.mapValues((_, p) -> kind(p.type))
types = props.values.every((p) -> p.type is reflect.Type)
isClass = List(
  reflect.Class(Props) is reflect.Class,
  reflect.Class(Props) is reflect.TypeDeclaration,
  reflect.Class(Props) is reflect.Declaration,
  reflect.Class(Props) is Typed)
notClass = List(
  reflect.Class(Props) is reflect.Type,
  reflect.Class(Props) is reflect.TypeAlias,
  reflect.Class(Props) is Dynamic)
others = List(
  props["plain"] is reflect.Property,
  reflect.TypeAlias(Port) is reflect.TypeAlias,
  reflect.Module(module) is reflect.Module,
  reflect.Class(Props).location is reflect.SourceLocation,
  "const" is reflect.Modifier,
  !("other" is reflect.Modifier))
"#,
    );
    assert_eq!(
        json["kinds"],
        json!({
            "plain": "declared Int",
            "nullable": "nullable declared String",
            "alias": "declared UInt16",
            "union": "union of 2",
            "port": "declared Port",
            "callback": "function to declared String",
            "callable": "declared Function1",
        })
    );
    assert_eq!(json["types"], true);
    assert_eq!(json["isClass"], json!([true, true, true, true]));
    assert_eq!(json["notClass"], json!([false, false, false]));
    assert_eq!(json["others"], json!([true, true, true, true, true, true]));
}

#[test]
fn a_mirror_class_annotates_parameters_and_properties() {
    let json = with_props(
        r#"
function names(c: reflect.Class): List<String> = c.properties.keys.toList()
function nameOf(p: reflect.Property): String = p.name
function isUnion(t: reflect.Type): Boolean = t is reflect.UnionType
class Holder { hidden mirror: reflect.Class; name = mirror.name }
names = names(reflect.Class(Props)).take(2)
name = nameOf(props["alias"])
union = isUnion(props["union"].type)
cast = (reflect.Class(Props) as reflect.Class).name
held = new Holder { mirror = reflect.Class(Props) }
mirrors = List(reflect.Class(Props), props["plain"]).filterIsInstance(reflect.Class).length
wrongArgument = test.catch(() -> nameOf(3))
wrongCast = test.catch(() -> "a" as reflect.Type)
"#,
    );
    assert_eq!(json["names"], json!(["plain", "nullable"]));
    assert_eq!(json["name"], "alias");
    assert_eq!(json["union"], true);
    assert_eq!(json["cast"], "Props");
    assert_eq!(json["held"], json!({"name": "Props"}));
    assert_eq!(json["mirrors"], 1);
    assert_eq!(
        json["wrongArgument"],
        "Expected value of type `pkl.reflect#Property`, but got type `Int`. Value: 3"
    );
    assert_eq!(
        json["wrongCast"],
        "Expected value of type `pkl.reflect#Type`, but got type `String`. Value: \"a\""
    );
}

#[test]
fn only_the_library_makes_mirrors() {
    let error = |tail: &str| eval_fails(&format!("import \"pkl:reflect\"\n{tail}"));
    assert!(
        error("a = new reflect.Type {}")
            .contains("Cannot instantiate abstract class `pkl.reflect#Type`.")
    );
    assert!(error("a = new reflect.Class {}").contains(
        "Cannot instantiate, or amend an instance of, external class `pkl.reflect#Class`."
    ));
    assert!(error("a = (reflect.Class(Int)) { name = \"b\" }").contains(
        "Cannot instantiate, or amend an instance of, external class `pkl.reflect#Class`."
    ));
    assert!(
        error("class C extends reflect.Type {}")
            .contains("Cannot extend external class `pkl.reflect#Type`.")
    );
    assert!(error("a: reflect.Class").contains("Tried to read property `a`"));
}

#[test]
fn a_member_typed_with_an_alias_refers_to_the_alias() {
    let json = with_props(
        r#"
local builtin = props["alias"].type.referent
local own = props["port"].type.referent
aliases = List(builtin is reflect.TypeAlias, own is reflect.TypeAlias)
names = List(builtin.name, builtin.referent.referent.name, own.name, own.docComment)
direct = reflect.TypeAlias(UInt16).name
charsets = reflect.TypeAlias(Charset).referent.members.map((m) -> m.value)
mixin = reflect.TypeAlias(Mixin).referent.returnType.referent.name
notAlias = test.catch(() -> reflect.Class(UInt16))
"#,
    );
    assert_eq!(json["aliases"], json!([true, true]));
    assert_eq!(json["names"], json!(["UInt16", "Int", "Port", "A port."]));
    assert_eq!(json["direct"], "UInt16");
    assert_eq!(json["charsets"], json!(["UTF-8", "UTF-16", "ISO-8859-1"]));
    assert_eq!(json["mixin"], "Type");
    assert_eq!(
        json["notAlias"],
        "Expected value of type `Class`, but got type `TypeAlias`. Value: UInt16"
    );
}

#[test]
fn the_class_of_an_instance_lists_its_members() {
    let json = with_props(
        r#"
class Sub extends Base { b: Int = 2 }
open class Base { a: Int = 1 }
keys = reflect.Class(new Props {}.getClass()).properties.keys.toList().take(4)
all = reflect.Class(new Sub {}.getClass()).allProperties.keys
amended = reflect.Class(((new Sub {}) { b = 3 }).getClass()).properties.keys
equal = reflect.Class(new Sub {}.getClass()) == reflect.Class(Sub)
builtin = reflect.Class(new JsonRenderer {}.getClass()).superclass.name
mirror = reflect.Class(reflect.Class(Int).getClass()).superclass.name
"#,
    );
    assert_eq!(json["keys"], json!(["plain", "nullable", "alias", "union"]));
    assert_eq!(json["all"], json!(["a", "b"]));
    assert_eq!(json["amended"], json!(["b"]));
    assert_eq!(json["equal"], true);
    assert_eq!(json["builtin"], "ValueRenderer");
    assert_eq!(json["mirror"], "TypeDeclaration");
}

#[test]
fn a_module_mirror_has_the_classes_and_aliases_it_declares() {
    let json = with_files(&[(
        "main.pkl",
        r#"
import "pkl:reflect"
class A { a: Int = 1 }
open class B
class C extends B {}
local class Hidden {}
typealias T = Int
local typealias U = Int
local m = reflect.Module(module)
classes = m.classes.keys
superclass = m.classes["C"].superclass.name
properties = m.classes["A"].properties.keys
same = m.classes["A"] == reflect.Class(A)
aliases = m.typeAliases.mapValues((_, a) -> a.referent.referent.name)
"#,
    )]);
    assert_eq!(json["classes"], json!(["A", "B", "C"]));
    assert_eq!(json["superclass"], "B");
    assert_eq!(json["properties"], json!(["a"]));
    assert_eq!(json["same"], true);
    assert_eq!(json["aliases"], json!({"T": "Int"}));
}

#[test]
fn a_module_mirror_leaves_out_what_the_module_inherits() {
    let json = with_files(&[
        (
            "base.pkl",
            "open module base\nclass InBase {}\ntypealias InBaseToo = Int\n",
        ),
        (
            "main.pkl",
            r#"extends "base.pkl"
import "pkl:reflect"
import "base.pkl"
class InChild {}
own = reflect.Module(module).classes.keys
aliases = reflect.Module(module).typeAliases.keys
imported = reflect.Module(base).classes.keys
"#,
        ),
    ]);
    assert_eq!(json["own"], json!(["InChild"]));
    assert_eq!(json["aliases"], json!([]));
    assert_eq!(json["imported"], json!(["InBase"]));
}

#[test]
fn a_module_mirror_has_its_classes_as_properties() {
    let json = with_files(&[(
        "main.pkl",
        r#"
import "pkl:reflect"
class A
typealias T = Int
local m = reflect.Module(module)
has = m.hasProperty("classes") && m.hasProperty("typeAliases")
classes = m.getProperty("classes").keys
aliases = m.getPropertyOrNull("typeAliases")?.keys
other = m.getPropertyOrNull("other")
"#,
    )]);
    assert_eq!(json["has"], true);
    assert_eq!(json["classes"], json!(["A"]));
    assert_eq!(json["aliases"], json!(["T"]));
    assert_eq!(json["other"], json!(null));
}

#[test]
fn a_module_mirror_describes_the_classes_of_its_own_module() {
    let json = with_files(&[
        (
            "other.pkl",
            r#"
class A { fromOther: B; aliased: T }
class B { inOther: Int = 1 }
open class C { inOther: Int = 1 }
class D extends C
typealias T = B
"#,
        ),
        (
            "main.pkl",
            r#"
import "pkl:reflect"
import "other.pkl"
class A { fromMain: B }
class B { inMain: Int = 1 }
open class C { inMain: Int = 1 }
class D extends C
typealias T = C
local classes = reflect.Module(other).classes
properties = classes["A"].properties.keys
type = classes["A"].properties["fromOther"].type.referent.properties.keys
alias = classes["A"].properties["aliased"].type.referent.referent.referent.properties.keys
superclass = classes["D"].superclass.properties.keys
same = classes["B"] == reflect.Class(other.B)
"#,
        ),
    ]);
    assert_eq!(json["properties"], json!(["fromOther", "aliased"]));
    assert_eq!(json["type"], json!(["inOther"]));
    assert_eq!(json["alias"], json!(["inOther"]));
    assert_eq!(json["superclass"], json!(["inOther"]));
    assert_eq!(json["same"], true);
}

#[test]
fn the_class_of_an_imported_module_names_the_types_of_that_module() {
    let json = with_files(&[
        (
            "other.pkl",
            "class A { fromOther: Int = 1 }\nx: A = new A {}\n",
        ),
        (
            "main.pkl",
            "import \"pkl:reflect\"\nimport \"other.pkl\"\nclass A { mine: Int = 1 }\n\
             r = reflect.Module(other).moduleClass.properties[\"x\"].type.referent.properties.keys\n",
        ),
    ]);
    assert_eq!(json["r"], json!(["fromOther"]));
}

#[test]
fn a_type_alias_that_a_module_inherits_has_its_target() {
    let json = with_files(&[
        ("base.pkl", "open module base\ntypealias T = Int\n"),
        ("mid.pkl", "open module mid\nextends \"base.pkl\"\n"),
        ("child.pkl", "extends \"mid.pkl\"\nclass C { x: T = 1 }\n"),
        (
            "main.pkl",
            "import \"pkl:reflect\"\nimport \"child.pkl\"\n\
             local t = reflect.Module(child).classes[\"C\"].properties[\"x\"].type\n\
             alias = t.referent.name\ntarget = t.referent.referent.referent.name\n",
        ),
    ]);
    assert_eq!(json, json!({"alias": "T", "target": "Int"}));
}

#[test]
fn an_alias_parameter_stands_for_the_class_of_the_caller() {
    let json = with_files(&[
        (
            "other.pkl",
            "class T {}\ntypealias Wrap<T> = Class<T>\ntypealias Same<U> = Class<U>\n",
        ),
        (
            "main.pkl",
            "import \"other.pkl\"\nclass T {}\nwrap = T is other.Wrap<T>\n\
             same = T is other.Same<T>\ntheirs = other.T is other.Wrap<T>\n",
        ),
    ]);
    assert_eq!(json, json!({"wrap": true, "same": true, "theirs": false}));
}

#[test]
fn a_parent_that_another_module_names_by_an_alias_is_the_class() {
    let json = with_files(&[
        (
            "base.pkl",
            "open module base\nimport \"pkl:base\" as b\n\
             typealias Ann = Annotation\ntypealias Full = b.Annotation\n",
        ),
        (
            "main.pkl",
            "extends \"base.pkl\"\nimport \"base.pkl\"\nclass A extends Ann {}\n\
             class B extends base.Ann {}\nclass C extends base.Full {}\n\
             n = List(new A {}, new B {}, new C {}, 1).filterIsInstance(Annotation).length\n",
        ),
    ]);
    assert_eq!(json, json!({"n": 3}));
}
