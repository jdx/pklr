//! The declarations `pkl:reflect` describes: where a class, type alias or
//! member is declared, its doc comment, its annotations and its supertypes.
//! Expected results are what `pkl` 0.32 prints for the same snippets.

use super::*;
use serde_json::json;

const SNIPPET: &str = r#"
import "pkl:reflect"

/// A pet.
///
/// Pets have names.
@Deprecated { message = "use Animal" }
open class Pet {
  /// The pet's name.
  name: String

  hidden age: Int = 1

  /// Feeds the pet.
  function feed(food: String, amount: Int): String = food
}

class Dog extends Pet {
  breed: String
}

typealias Name = String | "none"

/// An optional name.
typealias MaybeName = Name?
"#;

fn with_snippet(tail: &str) -> serde_json::Value {
    eval(&format!("{SNIPPET}\n{tail}"))
}

#[test]
fn a_class_reports_where_it_is_declared() {
    let result = with_snippet(
        r#"
loc = reflect.Class(Pet).location
member = reflect.Class(Pet).properties["name"].location
method = reflect.Class(Pet).methods["feed"].location
"#,
    );
    assert_eq!(
        result["loc"],
        json!({"line": 8, "column": 1, "displayUri": "test.pkl, line 8"})
    );
    assert_eq!(
        result["member"],
        json!({"line": 10, "column": 3, "displayUri": "test.pkl, line 10"})
    );
    assert_eq!(result["method"]["line"], json!(15));
    assert_eq!(result["method"]["column"], json!(3));
}

#[test]
fn a_class_carries_its_doc_comment_and_annotations() {
    let result = with_snippet(
        r#"
doc = reflect.Class(Pet).docComment
none = reflect.Class(Dog).docComment
annotations = reflect.Class(Pet).annotations.map((a) -> a.message)
memberDoc = reflect.Class(Pet).properties["name"].docComment
methodDoc = reflect.Class(Pet).methods["feed"].docComment
"#,
    );
    assert_eq!(result["doc"], json!("A pet.\n\nPets have names."));
    assert_eq!(result["none"], json!(null));
    assert_eq!(result["annotations"], json!(["use Animal"]));
    assert_eq!(result["memberDoc"], json!("The pet's name."));
    assert_eq!(result["methodDoc"], json!("Feeds the pet."));
}

#[test]
fn a_class_reports_its_modifiers_and_method_parameters() {
    let result = with_snippet(
        r#"
modifiers = reflect.Class(Pet).modifiers.toList()
memberModifiers = reflect.Class(Pet).properties["age"].modifiers.toList()
parameters = reflect.Class(Pet).methods["feed"].parameters.keys.toList()
"#,
    );
    assert_eq!(result["modifiers"], json!(["open"]));
    assert_eq!(result["memberModifiers"], json!(["hidden"]));
    assert_eq!(result["parameters"], json!(["food", "amount"]));
}

#[test]
fn the_superclass_of_a_class_is_the_class_it_extends_or_typed() {
    let result = with_snippet(
        r#"
dog = reflect.Class(Dog).superclass.name
pet = reflect.Class(Pet).superclass.name
typed = reflect.Class(Pet).superclass.superclass.name
any = reflect.Class(Pet).superclass.superclass.superclass.name
supertype = reflect.Class(Dog).supertype.referent.name
"#,
    );
    assert_eq!(
        result,
        json!({"dog": "Pet", "pet": "Typed", "typed": "Object", "any": "Any",
               "supertype": "Pet"})
    );
}

#[test]
fn all_properties_and_methods_include_the_inherited_ones() {
    let result = with_snippet(
        r#"
own = reflect.Class(Dog).properties.keys.toList()
all = reflect.Class(Dog).allProperties.keys.toList()
methods = reflect.Class(Dog).allMethods.keys.toList().contains("feed")
base = reflect.Class(Dog).allMethods.keys.toList().contains("getClass")
"#,
    );
    assert_eq!(
        result,
        json!({"own": ["breed"], "all": ["name", "age", "breed"], "methods": true, "base": true})
    );
}

#[test]
fn a_standard_library_class_carries_the_declarations_of_base_pkl() {
    let result = eval(
        r#"
import "pkl:reflect"
c = reflect.Class(Boolean)
name = c.name
modifiers = c.modifiers.toList()
doc = c.docComment.split("\n").first
loc = c.location.displayUri
xor = c.methods["xor"].location.line
xorParameters = c.methods["xor"].parameters.keys.toList()
length = reflect.Class(String).properties["length"].annotations[0].names.toList()
generic = reflect.Class(List).typeParameters.map((p) -> p.name)
"#,
    );
    assert_eq!(
        result,
        json!({
            "c": result["c"],
            "name": "Boolean",
            "modifiers": ["external"],
            "doc": "A boolean value, either [true] or [false].",
            "loc": "https://github.com/apple/pkl/blob/0.32.2/stdlib/base.pkl#L1217",
            "xor": 1227,
            "xorParameters": ["other"],
            "length": ["size", "count"],
            "generic": ["Element"]
        })
    );
}

#[test]
fn a_type_alias_reports_its_declaration_and_referent() {
    let result = with_snippet(
        r#"
alias = reflect.TypeAlias(MaybeName)
name = alias.name
doc = alias.docComment
line = alias.location.line
"#,
    );
    assert_eq!(result["name"], json!("MaybeName"));
    assert_eq!(result["doc"], json!("An optional name."));
    assert_eq!(result["line"], json!(25));
}

#[test]
fn a_type_alias_mirrors_its_target_type() {
    let result = with_snippet(
        r#"
union = reflect.TypeAlias(Name).referent
members = union.members.length
first = union.members[0].referent.name
literal = union.members[1].value
nullable = reflect.TypeAlias(MaybeName).referent.member.referent.name
"#,
    );
    assert_eq!(result["members"], json!(2));
    assert_eq!(result["first"], json!("String"));
    assert_eq!(result["literal"], json!("none"));
    assert_eq!(result["nullable"], json!("Name"));
}

#[test]
fn declared_type_wraps_a_class_with_unknown_type_arguments() {
    let result = eval(
        r#"
import "pkl:reflect"
class Foo {}
foo = reflect.DeclaredType(reflect.Class(Foo))
name = foo.referent.name
arguments = foo.typeArguments.length
list = reflect.DeclaredType(reflect.Class(List)).typeArguments.length
literal = reflect.StringLiteralType("x").value
union = reflect.UnionType(List(foo, foo)).members.length
"#,
    );
    assert_eq!(result["name"], json!("Foo"));
    assert_eq!(result["arguments"], json!(0));
    assert_eq!(result["list"], json!(1));
    assert_eq!(result["literal"], json!("x"));
    assert_eq!(result["union"], json!(2));
}

#[test]
fn a_property_merges_the_modifiers_of_the_one_it_overrides() {
    let result = eval(
        r#"
import "pkl:reflect"
open class A {
  /// The id.
  hidden id: Int = 1
}
class B extends A {
  id = 2
}
own = reflect.Class(B).properties["id"].modifiers.toList()
all = reflect.Class(B).properties["id"].allModifiers.toList()
"#,
    );
    assert_eq!(result["own"], json!([]));
    assert_eq!(result["all"], json!(["hidden"]));
}

/// Evaluates `main` next to the other `files`.
fn with_files(files: &[(&str, &str)], main: &str) -> serde_json::Value {
    let dir = TestTempDir::new("reflect");
    for (name, source) in files {
        std::fs::write(dir.path().join(name), source).unwrap();
    }
    let path = dir.path().join("main.pkl");
    let mut ev = Evaluator::new();
    ev.eval_source(main, &path).unwrap().to_json()
}

#[test]
fn an_imported_alias_is_mirrored_where_its_module_declares_it() {
    let result = with_files(
        &[(
            "lib.pkl",
            "typealias Inner = String | \"x\"\n/// outer doc\ntypealias Outer = Inner?\n",
        )],
        r#"
import "pkl:reflect"
import "lib.pkl"
typealias Mine = lib.Outer
alias = reflect.TypeAlias(Mine).referent.referent
doc = alias.docComment
inner = alias.referent.member.referent.name
"#,
    );
    assert_eq!(result["doc"], json!("outer doc"));
    assert_eq!(result["inner"], json!("Inner"));
}

#[test]
fn a_chain_of_aliases_mirrors_each_alias() {
    let result = with_snippet(
        r#"
class Base {}
typealias First = Base
typealias Second = First?
chain = reflect.TypeAlias(Second).referent.member.referent.name
"#,
    );
    assert_eq!(result["chain"], json!("First"));
}

#[test]
fn a_constrained_generic_mirrors_the_type_it_constrains() {
    let result = with_snippet(
        r#"
typealias Some = List<Int>(length > 0)
referent = reflect.TypeAlias(Some).referent.referent.name
argument = reflect.TypeAlias(Some).referent.typeArguments[0].referent.name
"#,
    );
    assert_eq!(result["referent"], json!("List"));
    assert_eq!(result["argument"], json!("Int"));
}

#[test]
fn annotations_are_lists() {
    let result = with_snippet(
        r#"
cls = reflect.Class(Pet).annotations is List
prop = reflect.Class(Pet).properties["name"].annotations is List
all = reflect.Class(Pet).properties["name"].allAnnotations is List
"#,
    );
    assert_eq!(result, json!({"cls": true, "prop": true, "all": true}));
}

#[test]
fn an_import_only_an_annotation_uses_is_bound() {
    let result = with_files(
        &[("ann.pkl", "message = \"hi\"\n")],
        r#"
import "pkl:reflect"
import "ann.pkl" as ann
@Deprecated { message = ann.message }
class C {}
message = reflect.Class(C).annotations[0].message
"#,
    );
    assert_eq!(result["message"], json!("hi"));
}

#[test]
fn a_nested_class_does_not_stand_for_a_module_level_one() {
    let result = with_snippet(
        r#"
class Outer { class N { a: Int } }
/// top level
class N { b: Int }
doc = reflect.Class(N).docComment
members = reflect.Class(N).properties.keys.toList()
"#,
    );
    assert_eq!(result["doc"], json!("top level"));
    assert_eq!(result["members"], json!(["b"]));
}

#[test]
fn a_method_without_a_body_is_reflected() {
    let result = with_snippet(
        r#"
abstract class Shape {
  /// The area.
  abstract function area(x: Int, y: Int): Number
  name: String
  function perimeter(): Number = 1
}
methods = reflect.Class(Shape).methods.keys.toList()
parameters = reflect.Class(Shape).methods["area"].parameters.keys.toList()
doc = reflect.Class(Shape).methods["area"].docComment
modifiers = reflect.Class(Shape).methods["area"].modifiers.toList()
"#,
    );
    assert_eq!(result["methods"], json!(["area", "perimeter"]));
    assert_eq!(result["parameters"], json!(["x", "y"]));
    assert_eq!(result["doc"], json!("The area."));
    assert_eq!(result["modifiers"], json!(["abstract"]));
}

#[test]
fn the_implicit_parent_of_an_external_class_is_any() {
    let result = with_snippet("parent = reflect.Class(Boolean).superclass.name");
    assert_eq!(result["parent"], json!("Any"));
}

#[test]
fn base_methods_keep_their_whole_parameter_lists() {
    let result = with_snippet(
        r#"
filter = reflect.Class(List).methods["filterNonNull"].parameters.keys.toList()
toMap = reflect.Class(List).methods["toMap"].parameters.keys.toList()
"#,
    );
    assert_eq!(result["filter"], json!([]));
    assert_eq!(result["toMap"], json!(["keyExtractor", "valueExtractor"]));
}

#[test]
fn an_import_shared_with_an_annotation_keeps_the_fields_it_reads() {
    let result = with_files(
        &[("ann.pkl", "message = \"hi\"\nother = 1\n")],
        r#"
import "pkl:reflect"
import "ann.pkl" as ann
used = ann.other
@Deprecated { message = ann.message }
class C {}
message = reflect.Class(C).annotations[0].message
"#,
    );
    assert_eq!(result["message"], json!("hi"));
    assert_eq!(result["used"], json!(1));
}

#[test]
fn an_import_only_a_bodyless_method_annotation_uses_is_bound() {
    let result = with_files(
        &[("ann.pkl", "message = \"hi\"\nother = 1\n")],
        r#"
import "pkl:reflect"
import "ann.pkl" as ann
used = ann.other
abstract class Shape {
  @Deprecated { message = ann.message }
  abstract function area(): Int
}
message = reflect.Class(Shape).methods["area"].annotations[0].message
"#,
    );
    assert_eq!(result["message"], json!("hi"));
}

#[test]
fn members_mirror_their_types_and_defaults() {
    let result = with_snippet(
        r#"
local name = reflect.Class(Pet).properties["name"]
local age = reflect.Class(Pet).properties["age"]
local feed = reflect.Class(Pet).methods["feed"]
nameType = name.type.referent.name
ageDefault = age.defaultValue
returnType = feed.returnType.referent.name
parameterType = feed.parameters["amount"].type.referent.name
"#,
    );
    assert_eq!(result["nameType"], json!("String"));
    assert_eq!(result["ageDefault"], json!(1));
    assert_eq!(result["returnType"], json!("String"));
    assert_eq!(result["parameterType"], json!("Int"));
}

#[test]
fn type_and_return_type_are_hidden_members() {
    let result = with_snippet(
        r#"
local name = reflect.Class(Pet).properties["name"]
hasType = name.type != null
rendered = name.toMap().containsKey("type")
"#,
    );
    assert_eq!(result["hasType"], json!(true));
    assert_eq!(result["rendered"], json!(false));
}

#[test]
fn a_class_that_names_itself_in_a_member_type_reflects() {
    let result = eval(
        r#"
import "pkl:reflect"

class Rec {
  rec: Rec?
}

name = reflect.DeclaredType(reflect.Class(Rec)).referent.name
"#,
    );
    assert_eq!(result["name"], json!("Rec"));
}

#[test]
fn all_modifiers_follow_the_declaration_order_of_modifier() {
    let result = eval(
        r#"
import "pkl:reflect"

open class A {
  fixed x: Int = 1
}

class B extends A {
  hidden fixed x: Int = 2
}

modifiers = reflect.Class(B).allProperties["x"].allModifiers.toList()
"#,
    );
    assert_eq!(result["modifiers"], json!(["hidden", "fixed"]));
}

#[test]
fn an_object_answers_has_property_and_get_property() {
    let result = eval(
        r#"
local obj = new Dynamic { a = 1 }
has = obj.hasProperty("a")
hasNot = obj.hasProperty("b")
get = obj.getProperty("a")
orNull = obj.getPropertyOrNull("b")
"#,
    );
    assert_eq!(result["has"], json!(true));
    assert_eq!(result["hasNot"], json!(false));
    assert_eq!(result["get"], json!(1));
    assert_eq!(result["orNull"], json!(null));
}

#[test]
fn an_object_reads_its_hidden_members_through_get_property() {
    let result = eval(
        r#"
class C {
  hidden h = 1
  v = 2
}
local obj = new C {}
has = obj.hasProperty("h")
get = obj.getPropertyOrNull("h")
"#,
    );
    assert_eq!(result["has"], json!(true));
    assert_eq!(result["get"], json!(1));
}

#[test]
fn a_bodyless_method_signature_loads_the_import_it_names() {
    let dir = std::env::temp_dir().join(format!("pklr-sig-import-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("lib.pkl"), "class C {}\n").unwrap();
    let main = dir.join("main.pkl");
    std::fs::write(
        &main,
        r#"import "pkl:reflect"
import "lib.pkl"
abstract class A { abstract function f(x: *lib.C(true) | String): lib.C }
name = reflect.Class(A).methods["f"].returnType.referent.name
"#,
    )
    .unwrap();
    let result = pklr::eval_to_json(&main).unwrap();
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(result["name"], json!("C"));
}

#[test]
fn many_properties_can_reflect_their_own_module() {
    let mut source = "import \"pkl:reflect\"\n".to_string();
    for i in 0..30 {
        source += &format!("p{i} = reflect.Module(module).name\n");
    }
    let temp = TestTempDir::new("pklr_reflect_many");
    let path = temp.path().join("test.pkl");
    std::fs::write(&path, source).unwrap();
    let json = pklr::eval_to_json(&path).unwrap();
    assert_eq!(json["p0"], "test");
    assert_eq!(json["p29"], "test");
}

#[test]
fn a_module_evaluated_during_a_reflection_reflects_all_its_members() {
    let temp = TestTempDir::new("pklr_reflect_nested");
    let write = |name: &str, source: &str| {
        let path = temp.path().join(name);
        std::fs::write(&path, source).unwrap();
        path
    };
    // `b` reflects the module before `y` exists, when `z` has no value yet.
    write(
        "dep.pkl",
        "import \"pkl:reflect\"\nb = reflect.Module(module).name\ny = 2\nz = y + 1\nc = reflect.Module(module).moduleClass.properties[\"z\"].defaultValue\n",
    );
    let main = write(
        "main.pkl",
        "import \"pkl:reflect\"\nm = reflect.Module(module).name\nx = import(\"dep.pkl\")\n",
    );
    let json = pklr::eval_to_json(&main).unwrap();
    assert_eq!(
        json,
        json!({"m": "main", "x": {"b": "dep", "c": 3, "y": 2, "z": 3}})
    );
}

/// Evaluates `source`, whose `D` stands for reading a property's default.
fn eval_reflecting_defaults(source: &str) -> serde_json::Value {
    let temp = TestTempDir::new("pklr_reflect_defaults");
    let path = temp.path().join("test.pkl");
    let mut source = source.to_string();
    for name in ["p", "x", "z"] {
        source = source.replace(
            &format!("D({name})"),
            &format!("reflect.Module(module).moduleClass.properties[\"{name}\"].defaultValue"),
        );
    }
    std::fs::write(&path, format!("import \"pkl:reflect\"\n{source}")).unwrap();
    pklr::eval_to_json(&path).unwrap()
}

#[test]
fn a_reflected_default_can_read_another() {
    let json =
        eval_reflecting_defaults("p = reflect.Module(module).name\nx = D(p)\nresult = D(x)\n");
    assert_eq!(json, json!({"p": "test", "x": "test", "result": "test"}));
}

#[test]
fn a_reflected_default_reads_the_members_of_its_module() {
    let json = eval_reflecting_defaults(
        "y = 2\nz = y + 1\no { local y = 10; r = D(z) }\nfunction f(y) = D(z)\nr = f(10)\nq = let (y = 20) D(z)\n",
    );
    assert_eq!(json, json!({"y": 2, "z": 3, "o": {"r": 3}, "r": 3, "q": 3}));
}

#[test]
fn a_reflected_default_equals_the_property_when_a_predicate_reads_the_module() {
    let list = "base = new Listing { new Listing { 1; 2 } }\nz = (base) { [[length == 9]] = 0 }\nr = D(z)\n";
    let json = eval_reflecting_defaults(&format!("length = 9\n{list}"));
    assert_eq!(json["z"], json!([0]));
    assert_eq!(json["r"], json!([0]));

    // An inherited `length` does not come before that of the element.
    let temp = TestTempDir::new("pklr_reflect_inherited");
    std::fs::write(
        temp.path().join("base.pkl"),
        "open module base\nlength = 9\n",
    )
    .unwrap();
    let path = temp.path().join("test.pkl");
    let list = list.replace(
        "D(z)",
        "reflect.Module(module).moduleClass.properties[\"z\"].defaultValue",
    );
    std::fs::write(
        &path,
        format!("extends \"base.pkl\"\nimport \"pkl:reflect\"\n{list}"),
    )
    .unwrap();
    let json = pklr::eval_to_json(&path).unwrap();
    assert_eq!(json["z"], json!([[1, 2]]));
    assert_eq!(json["r"], json!([[1, 2]]));
}

#[test]
fn a_reflected_default_reads_the_locals_of_its_module() {
    // Not what a parameter, `let` or object around the call has under the
    // name, nor what a function that does not mention the local lacks.
    let json = eval_reflecting_defaults(
        "local y = 2\nz = y + 1\nfunction f(y) = D(z)\nfunction g() = D(z)\nfrom {\n  f(10)\n  g()\n  let (y = 20) D(z)\n  List(1).map((y) -> D(z)).first\n}\no { local y = 30; r = D(z) }\n",
    );
    assert_eq!(json, json!({"z": 3, "from": [3, 3, 3, 3], "o": {"r": 3}}));
}

#[test]
fn a_reflected_default_reads_a_local_that_hides_an_inherited_member() {
    let temp = TestTempDir::new("pklr_reflect_hidden");
    std::fs::write(temp.path().join("base.pkl"), "open module base\ny = 5\n").unwrap();
    let path = temp.path().join("test.pkl");
    std::fs::write(
        &path,
        "extends \"base.pkl\"\nimport \"pkl:reflect\"\nlocal y = 2\nz = y + 1\nr = reflect.Module(module).moduleClass.properties[\"z\"].defaultValue\n",
    )
    .unwrap();
    let json = pklr::eval_to_json(&path).unwrap();
    assert_eq!(json, json!({"y": 5, "z": 3, "r": 3}));

    // A local that reads an inherited member sees what this module changes.
    std::fs::write(
        temp.path().join("base.pkl"),
        "open module base\na = 1\nb = a + 1\n",
    )
    .unwrap();
    std::fs::write(
        &path,
        "extends \"base.pkl\"\nimport \"pkl:reflect\"\nlocal y = b\nz = y + 1\nr = List(reflect.Module(module).moduleClass.properties[\"z\"].defaultValue, y).first\na = 5\n",
    )
    .unwrap();
    let json = pklr::eval_to_json(&path).unwrap();
    assert_eq!(json, json!({"a": 5, "b": 6, "z": 7, "r": 7}));
}

#[test]
fn a_reflected_default_reads_the_type_aliases_of_its_module() {
    for alias in [
        "local typealias A = String | \"x\"",
        "local typealias A = String",
        "typealias A = Int | Boolean",
    ] {
        let json = eval_reflecting_defaults(&format!(
            "{alias}\nz = A.toString()\nr = D(z)\nfunction f(A) = D(z)\ns = f(3)\nq = let (A = 20) D(z)\n"
        ));
        let name = json!("test#A");
        assert_eq!(
            json,
            json!({"z": name, "r": name, "s": name, "q": name}),
            "{alias}"
        );
    }
    let json = eval_reflecting_defaults(
        "local typealias A = Listing<Int>\nz = new A { 1 }\nr = D(z)\nfunction f(A) = D(z)\ns = f(3)\n",
    );
    assert_eq!(json, json!({"z": [1], "r": [1], "s": [1]}));
    let json = eval_reflecting_defaults(
        "local typealias B = A\nlocal class K { a = 4 }\nlocal typealias A = K\nz = new B {}.a\nfunction f(A, B) = D(z)\nr = f(1, 2)\nq = D(z)\n",
    );
    assert_eq!(json, json!({"z": 4, "r": 4, "q": 4}));
}

#[test]
fn a_type_alias_does_not_construct_the_inherited_class_it_hides() {
    let temp = TestTempDir::new("pklr_alias_hides_class");
    std::fs::write(
        temp.path().join("base.pkl"),
        "open module base\nclass K { v = 6 }\nclass C { w = 7 }\ntypealias A = K\n",
    )
    .unwrap();
    let path = temp.path().join("test.pkl");
    let default = "reflect.Module(module).moduleClass.properties[\"z\"].defaultValue";
    for (alias, new, expected) in [
        (
            "local typealias A = Listing<Int>",
            "new A { 1 }",
            json!([1]),
        ),
        ("typealias A = Listing<Int>", "new A { 1 }", json!([1])),
        (
            "local typealias C = Listing<Int>",
            "new C { 1 }",
            json!([1]),
        ),
        (
            "local typealias A = Mapping<String, Int>",
            "new A { [\"k\"] = 1 }",
            json!({"k": 1}),
        ),
    ] {
        std::fs::write(
            &path,
            format!("extends \"base.pkl\"\nimport \"pkl:reflect\"\n{alias}\nz = {new}\nr = {default}\nfunction f(A, C) = {default}\ns = f(1, 2)\n"),
        )
        .unwrap();
        let json = pklr::eval_to_json(&path).unwrap();
        assert_eq!(
            json,
            json!({"z": expected, "r": expected, "s": expected}),
            "{alias}"
        );
    }
}

#[test]
fn a_reflected_default_reads_the_imports_and_inherited_classes_of_its_module() {
    // The functions mention neither, so they do not capture them.
    let temp = TestTempDir::new("pklr_reflect_outer");
    std::fs::write(
        temp.path().join("base.pkl"),
        "open module base\nclass K { v = 6 }\n",
    )
    .unwrap();
    let path = temp.path().join("test.pkl");
    let default = "reflect.Module(module).moduleClass.properties[\"z\"].defaultValue";
    for (header, class) in [
        ("extends \"base.pkl\"\nimport \"pkl:reflect\"", "K"),
        ("import \"pkl:reflect\"\nimport \"base.pkl\" as b", "b.K"),
    ] {
        std::fs::write(
            &path,
            format!("{header}\nz = new {class} {{}}.v\nfunction f() = {default}\nr = f()\n"),
        )
        .unwrap();
        let json = pklr::eval_to_json(&path).unwrap();
        assert_eq!(json, json!({"z": 6, "r": 6}), "{class}");
    }
}

#[test]
fn a_reflected_default_does_not_need_its_caller_to_have_the_module() {
    // The function is given the module's class and mentions no other member.
    let get = "reflect.Class(c).properties[\"z\"].defaultValue";
    for y in ["y = 2", "local y = 2"] {
        let json = eval_reflecting_defaults(&format!(
            "{y}\nz = y + 1\nfunction g(c) = {get}\nr = g(module.getClass())\nfunction h(c, y) = List(y, {get})\ns = h(module.getClass(), 8)\n"
        ));
        assert_eq!(json["r"], json!(3), "{y}");
        assert_eq!(json["s"], json!([8, 3]), "{y}");
    }
}

#[test]
fn an_imported_module_can_reflect_the_members_its_importer_does_not_read() {
    let temp = TestTempDir::new("pklr_reflect_import");
    let write = |name: &str, source: &str| {
        let path = temp.path().join(name);
        std::fs::write(&path, source).unwrap();
        path
    };
    let default = "reflect.Module(module).moduleClass.properties[\"z\"].defaultValue";
    write(
        "lib.pkl",
        &format!("import \"pkl:reflect\"\ny = 2\nz = y + 1\na = 1\nfunction g() = {default}\n"),
    );
    write("other.pkl", "import \"lib.pkl\"\nv = lib.a\n");
    let main = write(
        "main.pkl",
        "import \"lib.pkl\"\nimport \"other.pkl\"\nr = lib.g()\ns = other.v\nt = lib.g()\n",
    );
    let json = pklr::eval_to_json(&main).unwrap();
    assert_eq!(json, json!({"r": 3, "s": 1, "t": 3}));

    // A member that fails, or needs a file that is missing, still only fails
    // an importer that reads it.
    write(
        "bad.pkl",
        "import \"pkl:reflect\"\nimport \"missing.pkl\"\na = 1\nb: Int(isPositive) = -1\nc = missing.x\n",
    );
    let main = write("main.pkl", "import \"bad.pkl\"\nr = bad.a\n");
    assert_eq!(pklr::eval_to_json(&main).unwrap(), json!({"r": 1}));
    let main = write("main.pkl", "import \"bad.pkl\"\nr = bad.b\n");
    let error = pklr::eval_to_json(&main).unwrap_err().to_string();
    assert!(error.contains("`isPositive` violated"), "{error}");
}
