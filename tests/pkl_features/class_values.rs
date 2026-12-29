//! Methods that take a class as a value: `filterIsInstance`.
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
