//! Methods that take a class as a value: `filterIsInstance` and `toTyped`.
//! Expected results are what `pkl` 0.33.2 gives for the same source.

use super::*;
use serde_json::json;

/// Evaluate `declarations`, then a property for each expression, and compare
/// the properties with the expected values.
fn check(declarations: &str, cases: &[(&str, serde_json::Value)]) {
    let mut source = format!("import \"pkl:test\"\n{declarations}\n");
    for (index, (expr, _)) in cases.iter().enumerate() {
        source.push_str(&format!("case{index} = {expr}\n"));
    }
    let result = eval(&source);
    for (index, (expr, expected)) in cases.iter().enumerate() {
        assert_eq!(&result[format!("case{index}")], expected, "{expr}");
    }
}

#[test]
fn filter_is_instance_keeps_the_elements_of_a_builtin_class() {
    check(
        r#"
local mixed = List(1, 1.5, "a", null, true, new Dynamic { a = 1 }, new Mapping { ["b"] = 1 },
  new Listing { 1 }, List(1), Set(1), 1.s, 1.mb, Regex("r"), Pair(1, 2), IntSeq(1, 2),
  (x) -> x, Int, Bytes(1))
local function n(c) = mixed.filterIsInstance(c).map((it) -> it.getClass().simpleName)
"#,
        &[
            (r#"List(1, "a", 2).filterIsInstance(Int)"#, json!([1, 2])),
            ("n(Number)", json!(["Int", "Float"])),
            ("n(String)", json!(["String"])),
            ("n(Null)", json!(["Null"])),
            ("n(Dynamic)", json!(["Dynamic"])),
            ("n(Mapping)", json!(["Mapping"])),
            ("n(Listing)", json!(["Listing"])),
            ("n(Collection)", json!(["List", "Set"])),
            ("n(Pair)", json!(["Pair"])),
            ("n(IntSeq)", json!(["IntSeq"])),
            ("n(Function)", json!(["Function1"])),
            ("n(Function2)", json!([])),
            ("n(Class)", json!(["Class"])),
            ("n(Typed)", json!(["Regex"])),
            (
                "n(Object)",
                json!(["Dynamic", "Mapping", "Listing", "Regex"]),
            ),
            ("n(Any).length", json!(18)),
            ("n(1.getClass())", json!(["Int"])),
        ],
    );
}

#[test]
fn filter_is_instance_keeps_the_kind_of_the_collection() {
    check(
        "",
        &[
            (r#"Set(1, "a", 2).filterIsInstance(Int)"#, json!([1, 2])),
            (
                r#"Set(1, "a", 2).filterIsInstance(Int) is Set"#,
                json!(true),
            ),
            ("List(1).filterIsInstance(String) is List", json!(true)),
        ],
    );
}

#[test]
fn filter_is_instance_finds_the_instances_of_a_subclass() {
    check(
        r#"
import "pkl:semver"
class A { x: Int = 1 }
abstract class Base { b: Int = 2 }
class Sub extends Base { s: Int = 3 }
class Mark extends Annotation { m: Int = 4 }
local all = List(new A {}, new Sub {}, new Mark {}, semver.Version("1.0.0"), new JsonRenderer {})
local function n(c) = all.filterIsInstance(c).map((it) -> it.getClass().simpleName)
"#,
        &[
            ("all.filterIsInstance(A)", json!([{"x": 1}])),
            ("all.filterIsInstance(Base)", json!([{"b": 2, "s": 3}])),
            ("n(new Sub {}.getClass())", json!(["Sub"])),
            ("n(Annotation)", json!(["Mark"])),
            ("n(semver.Version)", json!(["Version"])),
            ("n(ValueRenderer)", json!(["JsonRenderer"])),
            ("n(Typed).length", json!(5)),
        ],
    );
}

#[test]
fn filter_is_instance_takes_one_class_and_is_a_method_of_list_and_set() {
    check(
        "typealias Alias = Int",
        &[
            (
                "test.catch(() -> List(1).filterIsInstance(Alias))",
                json!(
                    "Expected value of type `Class`, but got type `TypeAlias`. Value: test#Alias"
                ),
            ),
            (
                "test.catch(() -> List(1).filterIsInstance(UInt8))",
                json!("Expected value of type `Class`, but got type `TypeAlias`. Value: UInt8"),
            ),
            (
                "test.catch(() -> List(1).filterIsInstance(1))",
                json!("Expected value of type `Class`, but got type `Int`. Value: 1"),
            ),
            (
                "test.catch(() -> List(1).filterIsInstance(null))",
                json!("Expected value of type `Class`, but got `null`."),
            ),
            (
                "test.catch(() -> List(1).filterIsInstance())",
                json!("Expected 1 function argument but got 0."),
            ),
            (
                "test.catch(() -> new Listing { 1 }.filterIsInstance(Int))",
                json!("Cannot find method `filterIsInstance` in class `Listing`."),
            ),
            (
                "test.catch(() -> IntSeq(0, 2).filterIsInstance(Int))",
                json!("Cannot find method `filterIsInstance` in class `IntSeq`."),
            ),
        ],
    );
}

#[test]
fn a_standard_library_type_is_a_value() {
    check(
        "import \"pkl:base\"",
        &[
            (
                "List(Any, Number, Map, Module, Function2, Pair, JsonRenderer, UInt8, Uri).toString()",
                json!("List(Any, Number, Map, Module, Function2, Pair, JsonRenderer, UInt8, Uri)"),
            ),
            ("Pair(1, 2).getClass() == Pair", json!(true)),
            (
                "new JsonRenderer {}.getClass() == JsonRenderer",
                json!(true),
            ),
            ("UInt8 == UInt8 && UInt8 != UInt16", json!(true)),
            ("UInt8 is TypeAlias && !(UInt8 is Class)", json!(true)),
            ("Int is TypeAlias", json!(false)),
            ("base.Int == Int && base.UInt8 == UInt8", json!(true)),
        ],
    );
}

#[test]
fn a_member_named_like_a_standard_library_type_is_that_member() {
    let result = eval(
        r#"
early = Number
Number = 3
object = new Dynamic { early = Module; Module = 5 }
class C { early = Collection; Collection: Int = 7 }
instance = new C {}
"#,
    );
    assert_eq!(result["early"], json!(3));
    assert_eq!(result["object"]["early"], json!(5));
    assert_eq!(result["instance"]["early"], json!(7));
}

const TYPED: &str = r#"
class Props { name: String; port: Int(this > 0) = 8080 }
open class Op { a: Int = 1; b: Int = a + 1 }
class Sub extends Op { c: Int = b * 2 }
abstract class Abs { z: Int = 0 }
class Url { name: String; url: String = "http://\(name)" }
class Hid { hidden h: Int = 1; v: Int = h + 1; fixed fx: Int = 3 }
class Meth { a: Int = 1; function f() = a + 1 }
class Nest { p: Props }
typealias Alias = Props
"#;

#[test]
fn to_typed_makes_an_instance_from_a_map_or_a_dynamic() {
    check(
        TYPED,
        &[
            (
                r#"Map("name", "app").toTyped(Props)"#,
                json!({"name": "app", "port": 8080}),
            ),
            (
                r#"new Dynamic { name = "app"; port = 3 }.toTyped(Props)"#,
                json!({"name": "app", "port": 3}),
            ),
            (r#"Map("name", "a").toTyped(Props) is Props"#, json!(true)),
            (
                r#"Map("name", "a").toTyped(Props) == new Props { name = "a" }"#,
                json!(true),
            ),
            (
                r#"Map("name", "a").toTyped(new Props { name = "q"; port = 7 }.getClass())"#,
                json!({"name": "a", "port": 8080}),
            ),
            (
                r#"(Map("name", "a").toTyped(Props)) { port = 1 }"#,
                json!({"name": "a", "port": 1}),
            ),
            (r#"Map("a", 5).toTyped(Meth).f()"#, json!(6)),
            (r#"Map("fx", 1).toTyped(Hid).fx"#, json!(1)),
            (
                r#"new Dynamic { p = new Props { name = "n" } }.toTyped(Nest).p.name"#,
                json!("n"),
            ),
        ],
    );
}

#[test]
fn to_typed_takes_defaults_from_the_class() {
    check(
        TYPED,
        &[
            // The default of `b` reads the default of `a`, not the given value.
            (
                r#"Map("a", 5).toTyped(Sub)"#,
                json!({"a": 5, "b": 2, "c": 4}),
            ),
            (
                r#"test.catch(() -> Map("name", "x").toTyped(Url).url)"#,
                json!("Tried to read property `name` but its value is undefined."),
            ),
            (r#"Map("name", "x").toTyped(Url).name"#, json!("x")),
            // A hidden property is not set.
            (r#"Map("h", 5).toTyped(Hid).h"#, json!(1)),
        ],
    );
}

#[test]
fn to_typed_ignores_what_is_no_property_of_the_class() {
    check(
        TYPED,
        &[
            (
                r#"Map("name", "a", "other", 1, 2, 3).toTyped(Props)"#,
                json!({"name": "a", "port": 8080}),
            ),
            (
                r#"new Dynamic { name = "a"; other = 1; 5; ["port"] = 3 }.toTyped(Props)"#,
                json!({"name": "a", "port": 8080}),
            ),
            (r#"new Dynamic { 1 }.toTyped(Op).a"#, json!(1)),
            (r#"Map("f", 1).toTyped(Meth).f()"#, json!(2)),
        ],
    );
}

#[test]
fn to_typed_checks_a_property_when_it_is_read() {
    check(
        TYPED,
        &[
            (
                r#"test.catch(() -> Map("name", "a", "port", -1).toTyped(Props).port)"#,
                json!("Type constraint `this > 0` violated. Value: -1"),
            ),
            (
                r#"Map("name", "a", "port", -1).toTyped(Props).name"#,
                json!("a"),
            ),
            (
                r#"test.catch(() -> Map("name", 1).toTyped(Props).name)"#,
                json!("Expected value of type `String`, but got type `Int`. Value: 1"),
            ),
            (
                r#"test.catch(() -> Map().toTyped(Props).name)"#,
                json!("Tried to read property `name` but its value is undefined."),
            ),
            (r#"Map().toTyped(Props).port"#, json!(8080)),
        ],
    );
}

#[test]
fn to_typed_rejects_what_has_no_instances() {
    let error = |argument: &str| {
        let source = format!(
            "import \"pkl:test\"\n{TYPED}\nr = test.catch(() -> Map(\"a\", 1).toTyped({argument}))"
        );
        eval(&source)["r"].as_str().unwrap().to_owned()
    };
    assert_eq!(
        error("Abs"),
        "Cannot instantiate abstract class `test#Abs`."
    );
    assert_eq!(error("Typed"), "Cannot instantiate abstract class `Typed`.");
    assert_eq!(
        error("Dynamic"),
        "Class `Dynamic` is not a subtype of `Typed`."
    );
    assert_eq!(
        error("String"),
        "Class `String` is not a subtype of `Typed`."
    );
    assert_eq!(
        error("Alias"),
        "Expected value of type `Class`, but got type `TypeAlias`. Value: test#Alias"
    );
    assert_eq!(
        error("3"),
        "Expected value of type `Class`, but got type `Int`. Value: 3"
    );
    assert_eq!(error(""), "Expected 1 function argument but got 0.");
}

#[test]
fn the_argument_of_a_class_type_is_checked() {
    check(
        r#"
open class A
open class B
class C extends A
typealias Alias = A
typealias Classes<T> = List<Class<T>>
"#,
        &[
            ("C is Class<A> && C is Class<Alias>", json!(true)),
            ("C is Class && C is Class<unknown>", json!(true)),
            ("C is Class<Typed> && Int is Class<Number>", json!(true)),
            ("List(A, C) is Classes<A>", json!(true)),
            ("C is Class<B>", json!(false)),
            ("C is Class<Int> || C is Class<Dynamic>", json!(false)),
            // The argument has to be a class, not a type made of classes.
            ("C is Class<A|B> || C is Class<A?>", json!(false)),
            (
                "test.catch(() -> C as Class<B>)",
                json!("Expected value of type `Class<test#B>`, but got type `Class<test#C>`."),
            ),
            (
                "test.catch(() -> List(A) as Classes<A|B>)",
                json!(
                    "Expected value of type `Class<test#A | test#B>`, but got type `Class<test#A>`."
                ),
            ),
        ],
    );
}

#[test]
fn a_member_does_not_hide_a_standard_library_type_outside_its_scope() {
    check(
        r#"
import "pkl:base"
object = new Dynamic { Number = 3 }
class Holder { Number: Int = 3 }
function f(Number: Int) = Number
bound = let (Number = 4) Number
"#,
        &[
            ("Number.simpleName", json!("Number")),
            (r#"List(1, "a").filterIsInstance(Number)"#, json!([1])),
            ("f(2) + bound", json!(6)),
            ("new Holder {}.Number", json!(3)),
            (
                "new Dynamic { a = Number.simpleName; b { Number = 1 } }.a",
                json!("Number"),
            ),
        ],
    );
    // An evaluator that is used again does not remember them either.
    let mut evaluator = pklr::Evaluator::new();
    let path = std::path::Path::new("test.pkl");
    evaluator.eval_source("Number = 3", path).unwrap();
    let value = evaluator
        .eval_source("name = Number.simpleName", path)
        .unwrap();
    assert_eq!(value.to_json(), json!({"name": "Number"}));
}

#[test]
fn a_member_of_a_body_is_read_before_it_is_bound() {
    check(
        "",
        &[
            ("new Dynamic { a { b = Any }; Any = 4 }.a.b", json!(4)),
            (
                "new Dynamic { a = List(1).map((x) -> Any); Any = 4 }.a",
                json!([4]),
            ),
            (
                "new Dynamic { local f = () -> Any; a = f.apply(); Any = 4 }.a",
                json!(4),
            ),
            (
                "new Dynamic { a = Any; when (true) { Any = 4 } }.a",
                json!(4),
            ),
            ("new Listing { Any; local Any = 4 }", json!([4])),
        ],
    );
}

#[test]
fn a_standard_library_module_keeps_its_types_under_another_name() {
    check(
        r#"
import "pkl:base"
import "pkl:reflect"
local copied = base
local mirrors = reflect
class Holder { held = base; name = held.Number.simpleName }
"#,
        &[
            ("copied.Number.simpleName", json!("Number")),
            ("copied.UInt8 == UInt8", json!(true)),
            ("mirrors.Modifier.toString()", json!("pkl.reflect#Modifier")),
            ("List(base)[0].Number.simpleName", json!("Number")),
            ("new Holder {}.name", json!("Number")),
            (
                "List(1).map((x) -> base.UInt8.toString())",
                json!(["UInt8"]),
            ),
            // The nearest binding of the name is not the module.
            (
                "test.catch(() -> let (base = new Dynamic {}) base.Number)",
                json!("Cannot find property `Number` in object of type `Dynamic`."),
            ),
        ],
    );
}

#[test]
fn the_argument_of_a_class_type_may_be_a_generic_alias() {
    check(
        r#"
class A
class B
typealias Id<T> = T
typealias Second<S, T> = Id<T>
typealias Always<T> = A
typealias Classes<T> = Class<Id<T>>
typealias Optional<T> = T?
"#,
        &[
            ("String is Class<Id<Int>>", json!(false)),
            ("Int is Class<Id<Int>>", json!(true)),
            ("Int is Class<Id<Int|String>>", json!(false)),
            ("Int is Class<Optional<Int>>", json!(false)),
            ("B is Class<Second<A, B>>", json!(true)),
            ("A is Class<Second<A, B>>", json!(false)),
            ("A is Class<Always<Int>>", json!(true)),
            ("B is Class<Always<Int>>", json!(false)),
            ("A is Classes<A>", json!(true)),
            ("B is Classes<A>", json!(false)),
        ],
    );
}

#[test]
fn to_typed_uses_a_class_named_like_a_standard_library_one() {
    check(
        "class Resource { x: Int = 0 }\nclass JsonRenderer { x: Int = 0 }",
        &[
            (r#"Map("x", 7).toTyped(Resource)"#, json!({"x": 7})),
            (
                r#"Map("x", 7).toTyped(new Resource {}.getClass())"#,
                json!({"x": 7}),
            ),
            (r#"Map("x", 7).toTyped(JsonRenderer).x"#, json!(7)),
        ],
    );
}

#[test]
fn to_typed_leaves_out_every_entry_of_a_dynamic() {
    check(
        r#"
import "pkl:json"
local key = "port"
class Props { port: Int = 8080; a: Int = 1 }
"#,
        &[
            ("new Dynamic { [key] = 3 }.toTyped(Props).port", json!(8080)),
            (
                r#"new Dynamic { for (k in List("port")) { [k] = 3 } }.toTyped(Props).port"#,
                json!(8080),
            ),
            (
                "new Dynamic { when (true) { [key] = 3 } }.toTyped(Props).port",
                json!(8080),
            ),
            (
                "new Dynamic { ...Map(key, 3) }.toTyped(Props).port",
                json!(8080),
            ),
            (
                "new Dynamic { ...new Dynamic { [key] = 3; a = 5 } }.toTyped(Props)",
                json!({"port": 8080, "a": 5}),
            ),
            (
                "(new Dynamic { [key] = 3 }) { a = 7 }.toTyped(Props)",
                json!({"port": 8080, "a": 7}),
            ),
            (
                "(new Dynamic { [key] = 3 }) { port = 7 }.toTyped(Props).port",
                json!(7),
            ),
            ("Map(key, 3).toDynamic().toTyped(Props).port", json!(3)),
            (
                r##"new json.Parser {}.parse(#"{"port": 3}"#).toTyped(Props).port"##,
                json!(3),
            ),
        ],
    );
}

#[test]
fn a_standard_library_class_value_is_amended_as_the_class() {
    check(
        "import \"pkl:reflect\"\nimport \"pkl:base\"",
        &[
            (r#"(JsonRenderer) { indent = "x" }.indent"#, json!("x")),
            (
                r#"(base.YamlRenderer) { mode = "1.2" } is YamlRenderer"#,
                json!(true),
            ),
            (
                "test.catch(() -> (Number) {})",
                json!("Cannot instantiate abstract class `Number`."),
            ),
            (
                "test.catch(() -> (reflect.Type) { a = 1 })",
                json!("Cannot instantiate abstract class `pkl.reflect#Type`."),
            ),
            (
                "test.catch(() -> (reflect.Class) {})",
                json!(
                    "Cannot instantiate, or amend an instance of, external class `pkl.reflect#Class`."
                ),
            ),
            (
                "test.catch(() -> (UInt8) {})",
                json!("Cannot instantiate, or amend an instance of, external class `TypeAlias`."),
            ),
        ],
    );
}

#[test]
fn a_class_passed_to_nested_aliases_of_another_module_is_the_callers() {
    let dir = TestTempDir::new("class-values");
    std::fs::write(
        dir.path().join("other.pkl"),
        "class A { q: Int = 1 }\ntypealias Id<U> = U\ntypealias Wrap<U> = Id<U>\n",
    )
    .unwrap();
    let source = "import \"other.pkl\"\nclass A\n\
                  a = A is Class<other.Wrap<A>>\nb = other.A is Class<other.Wrap<A>>\n\
                  c = new A {} is other.Wrap<A>\nd = new other.A {} is other.Wrap<A>\n";
    let result = Evaluator::new()
        .eval_source(source, &dir.path().join("main.pkl"))
        .unwrap();
    assert_eq!(
        result.to_json(),
        json!({"a": true, "b": false, "c": true, "d": false})
    );
}

#[test]
fn to_typed_reads_only_the_properties_a_dynamic_has() {
    check(
        "class Props { port: Int = 8080 }",
        &[
            (
                "new Dynamic { when (false) { port = 7 }; [\"port\"] = 3 }.toTyped(Props).port",
                json!(8080),
            ),
            (
                "new Dynamic { when (true) { port = 7 } }.toTyped(Props).port",
                json!(7),
            ),
            (
                "new Dynamic { throw(\"unread\") }.toTyped(Props).port",
                json!(8080),
            ),
        ],
    );
}

#[test]
fn a_class_that_pkl_base_constructs_is_a_class_through_its_import() {
    check(
        "import \"pkl:base\"",
        &[
            ("base.Regex is Class", json!(true)),
            (
                "List(Regex(\"a\"), 1).filterIsInstance(base.Regex).length",
                json!(1),
            ),
            ("base.Regex(\"a+\").pattern", json!("a+")),
        ],
    );
}

#[test]
fn an_instance_has_the_class_that_its_parent_names_by_an_alias() {
    check(
        "typealias Ann = Annotation\ntypealias Other = Ann\nclass Mark extends Other {}",
        &[
            (
                "List(new Mark {}).filterIsInstance(Annotation).length",
                json!(1),
            ),
            ("new Mark {} is Annotation", json!(true)),
        ],
    );
}

#[test]
fn an_alias_argument_names_the_class_of_the_module_that_writes_it() {
    let dir = std::env::temp_dir().join(format!("pklr-alias-argument-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("other.pkl"),
        "import \"pkl:base\" as b\nopen class Annotation {}\n\
         typealias Ann = b.Annotation\ntypealias Wrap<T> = Class<T>\n\
         typealias Twice<T> = Wrap<T>\ntypealias Same<T> = T\n",
    )
    .unwrap();
    let main = dir.join("main.pkl");
    std::fs::write(
        &main,
        "import \"pkl:base\" as b\nimport \"other.pkl\"\n\
         twice = Int is other.Twice<K>\nsame: other.Same<K> = new { a = 2 }\n\
         class String {}\nclass K { a: Int = 1 }\nclass Mark extends other.Ann {}\n\
         own = String is other.Wrap<String>\nlibrary = b.String is other.Wrap<String>\n\
         k = K is other.Wrap<K>\nint = Int is other.Wrap<K>\n\
         marks = List(new Mark {}).filterIsInstance(b.Annotation).length\n\
         others = List(new Mark {}).filterIsInstance(other.Annotation).length\n",
    )
    .unwrap();
    let json = pklr::eval_to_json(&main);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        json.unwrap(),
        serde_json::json!({
            "own": true, "library": false, "k": true, "int": false,
            "twice": false, "same": {"a": 2}, "marks": 1, "others": 0
        })
    );
}
