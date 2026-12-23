//! Methods, which Pkl keeps apart from properties, and the errors of reading
//! a property that has no value.

use super::{TestTempDir, eval, eval_fails};
use serde_json::{Value, json};

/// The JSON of `main`, evaluated next to `files`.
fn eval_files(files: &[(&str, &str)], main: &str) -> Result<Value, String> {
    let temp = TestTempDir::new("pklr_methods");
    for (name, source) in files {
        std::fs::write(temp.path().join(name), source).unwrap();
    }
    let path = temp.path().join("main.pkl");
    std::fs::write(&path, main).unwrap();
    pklr::eval_to_json(&path).map_err(|error| error.to_string())
}

#[track_caller]
fn assert_error(result: Result<Value, String>, expected: &str) {
    let error = result.unwrap_err();
    assert!(error.contains(expected), "{error}");
}

#[test]
fn a_property_is_not_callable_as_a_method() {
    for (src, expected) in [
        (
            "class A { v = 1 }\nr = new A {}.v()",
            "Cannot find method `v` in class `test#A`.",
        ),
        (
            "class A { f = (x) -> x }\nr = new A {}.f(1)",
            "Cannot find method `f` in class `test#A`.",
        ),
        (
            "class A { v = 1 }\na = new A {}\nr = a?.v()",
            "Cannot find method `v` in class `test#A`.",
        ),
        ("o = 1\nr = o()", "Cannot find method `o`."),
        ("f = (x) -> x\nr = f(1)", "Cannot find method `f`."),
        ("x = 1\nr = module.x()", "Cannot find method `x`"),
    ] {
        let error = eval_fails(src);
        assert!(error.contains(expected), "{src}: {error}");
    }
    assert_eq!(eval("f = (x) -> x + 1\nr = f.apply(1)")["r"], 2);
}

#[test]
fn an_imported_property_is_not_callable_as_a_method() {
    assert_error(
        eval_files(&[("dep.pkl", "v = 1")], "import \"dep.pkl\"\nr = dep.v()"),
        "Cannot find method `v`",
    );
}

#[test]
fn a_method_is_not_readable_as_a_property() {
    for src in [
        "function f(x) = x\nr = List(1, 2).map(f)",
        "class A { function f() = 1 }\nr = new A {}.f.apply()",
        "function f() = 1\nr = module.f",
    ] {
        let error = eval_fails(src);
        assert!(error.contains("Cannot find property `f`"), "{src}: {error}");
    }
    let json = eval("function f(x) = x + 1\nr = List(1, 2).map((x) -> f(x))");
    assert_eq!(json["r"], json!([2, 3]));
}

#[test]
fn a_property_and_a_method_can_share_a_name() {
    let json = eval(
        "class A { v = 1; function v() = 2 }\nlocal a = new A {}\np = a.v\nm = a.v()\nf = \"p\"\nfunction f() = \"m\"\nr = f + f()",
    );
    assert_eq!(json["p"], 1);
    assert_eq!(json["m"], 2);
    assert_eq!(json["r"], "pm");
}

#[test]
fn a_bare_call_reaches_the_methods_of_this() {
    let json = eval(
        "class A { function g() = toString() }\nr = new A {}.g()\nl = new Listing { 1; 5 } { [[isBetween(0, 3)]] = 0 }\nx: Int(isBetween(0, 3)) = 2",
    );
    assert_eq!(json["r"], "new test#A {}");
    assert_eq!(json["l"], json!([0, 5]));
    assert_eq!(json["x"], 2);
}

#[test]
fn a_declared_method_wins_over_one_of_this() {
    let json = eval(
        "function toString() = \"module\"\nclass A { function toString() = \"class\"; function g() = toString() }\no { r = toString() }\na = new A {}.g()",
    );
    assert_eq!(json["o"]["r"], "module");
    assert_eq!(json["a"], "class");
}

#[test]
fn a_bare_call_finds_the_methods_of_every_body_around_it() {
    let json = eval(
        r#"
class A {
  function toString() = "A"
  o { p { r = toString(); s = "\(toString())" } }
}
class B { function g() = toString() }
class C { function toString() = "C"; function g() = toString() }
a = new A {}
b = new B {}.g()
c = new C {}.g()
"#,
    );
    assert_eq!(json["a"]["o"]["p"], json!({"r": "A", "s": "A"}));
    assert_eq!(json["b"], "new test#B {}");
    assert_eq!(json["c"], "C");
}

#[test]
fn a_bare_call_reaches_this_before_a_method_the_module_inherits() {
    // As in pkl, only the methods the enclosing bodies declare come first.
    let json = eval_files(
        &[(
            "base.pkl",
            "open module base\nfunction isBetween(a, b) = false\n",
        )],
        "extends \"base.pkl\"\nl = new Listing { 1; 5 } { [[isBetween(0, 3)]] = 0 }",
    )
    .unwrap();
    assert_eq!(json, json!({"l": [0, 5]}));
}

#[test]
fn a_missing_method_does_not_satisfy_a_constraint() {
    for src in [
        "class A {}\nr = new A {} is A((x) -> x.missing())",
        "class A {}\nr: A((x) -> x.missing()) = new A {}",
    ] {
        let error = eval_fails(src);
        assert!(
            error.contains("Cannot find method `missing` in class `test#A`."),
            "{src}: {error}"
        );
    }
}

#[test]
fn a_member_predicate_reads_the_properties_of_a_listing_element() {
    let base = "base = new Listing { new Listing { 1; 2 } }\n";
    let matches = |condition: &str| {
        eval(&format!("{base}res = (base) {{ [[{condition}]] = 0 }}"))["res"] == json!([0])
    };
    assert!(matches(
        "length == 2 && lastIndex == 1 && !isEmpty && isNotEmpty"
    ));
    assert!(matches("isDistinct && first == 1 && lastOrNull == 2"));
    assert!(matches("singleOrNull == null"));
    // A failing property only fails a predicate that reads it.
    assert!(!matches("false && single == 1"));
    let error = eval_fails(&format!("{base}res = (base) {{ [[single == 1]] = 0 }}"));
    assert!(
        error.contains("Expected a single-element Listing."),
        "{error}"
    );
    // As in pkl, what an enclosing body declares comes first.
    let json = eval(&format!(
        "local length = 9\nlocal single = 8\n{base}res = (base) {{ [[length == 9 && single == 8]] = 0 }}"
    ));
    assert_eq!(json["res"], json!([0]));
}

#[test]
fn a_method_of_an_imported_class_calls_a_function_that_builds_the_class() {
    let lib = "const function make() = new Thing {}\nconst function twice(n) = new Thing { v = n * 2 }\nlocal const function secret(n) = new Thing { v = n }\nclass Thing {\n  v = 0\n  function again() = make()\n  function more(n) = twice(n)\n  function same() = secret(v)\n}\n";
    let json = eval_files(
        &[("lib.pkl", lib)],
        "import \"lib.pkl\"\na = new lib.Thing { v = 1 }.again()\nb = new lib.Thing {}.again().more(4).same()\nc = lib.make().more(2)",
    )
    .unwrap();
    assert_eq!(json, json!({"a": {"v": 0}, "b": {"v": 8}, "c": {"v": 4}}));

    // The importer's own function of that name is not the one the class calls.
    let json = eval_files(
        &[("lib.pkl", lib)],
        "import \"lib.pkl\"\nfunction make() = \"mine\"\na = new lib.Thing {}.again()",
    )
    .unwrap();
    assert_eq!(json, json!({"a": {"v": 0}}));
}

#[test]
fn functions_that_call_each_other_work_from_an_imported_class() {
    let json = eval_files(
        &[(
            "lib.pkl",
            "const function even(n) = if (n == 0) new Thing { v = \"even\" } else odd(n - 1)\nconst function odd(n) = if (n == 0) new Thing { v = \"odd\" } else even(n - 1)\nclass Thing {\n  v = \"\"\n  function go(n) = even(n)\n}\n",
        )],
        "import \"lib.pkl\"\na = new lib.Thing {}.go(3)\nb = new lib.Thing {}.go(2)",
    )
    .unwrap();
    assert_eq!(json, json!({"a": {"v": "odd"}, "b": {"v": "even"}}));
}

#[test]
fn new_builds_the_type_an_imported_alias_names() {
    let lib = "typealias Names = Listing<String>\ntypealias Table = Mapping<String, Names>\n";
    let json = eval_files(
        &[("lib.pkl", lib)],
        "import \"lib.pkl\"\na: lib.Names = new { \"x\" }\nb: Mapping<String, lib.Names> = new { [\"k\"] = new { \"z\" } }\nc: lib.Table = new { [\"k\"] { \"y\" } }",
    )
    .unwrap();
    assert_eq!(
        json,
        json!({"a": ["x"], "b": {"k": ["z"]}, "c": {"k": ["y"]}})
    );
}

const UNDEFINED: &str = "Tried to read property `name` but its value is undefined.";

#[test]
fn an_inherited_property_without_a_value_is_an_error() {
    let base = (
        "base.pkl",
        "open module base\nname: String\nother: Int = 1\n",
    );
    assert_error(
        eval_files(&[base], "amends \"base.pkl\"\nother = 2"),
        UNDEFINED,
    );
    assert_error(
        eval_files(&[base], "extends \"base.pkl\"\nother = 2"),
        UNDEFINED,
    );
    assert_eq!(
        eval_files(&[base], "amends \"base.pkl\"\nname = \"x\"").unwrap(),
        json!({"name": "x", "other": 1})
    );
    // Only rendering or reading the property raises the error.
    let child = ("child.pkl", "amends \"base.pkl\"\nother = 2\n");
    assert_eq!(
        eval_files(&[base, child], "import \"child.pkl\"\nx = child.other").unwrap(),
        json!({"x": 2})
    );
    for main in ["x = child.name", "x = child"] {
        assert_error(
            eval_files(&[base, child], &format!("import \"child.pkl\"\n{main}")),
            UNDEFINED,
        );
    }
}

#[test]
fn types_with_a_default_are_not_undefined_when_inherited() {
    let base = (
        "base.pkl",
        "class B { x = 1 }\nb: B\nl: Listing<Int>\nq: Int?\nd: *\"a\"|\"b\"\nhidden h: String\nv = 1\n",
    );
    assert_eq!(
        eval_files(&[base], "amends \"base.pkl\"\nv = 2").unwrap(),
        json!({"b": {"x": 1}, "l": [], "d": "a", "v": 2})
    );
}

#[test]
fn a_local_does_not_give_an_inherited_property_a_value() {
    let base = ("base.pkl", "name: String\nuses = \"hi \\(name)\"\n");
    let main = "amends \"base.pkl\"\nlocal name = \"local\"\n";
    assert_error(eval_files(&[base], main), UNDEFINED);
    // A module that amends this one still can.
    assert_eq!(
        eval_files(
            &[base, ("mid.pkl", main)],
            "amends \"mid.pkl\"\nname = \"x\""
        )
        .unwrap(),
        json!({"name": "x", "uses": "hi x"})
    );
}

#[test]
fn a_type_alias_can_hide_an_inherited_type_or_property() {
    let base = (
        "base.pkl",
        "open module base\nclass K { v = 6 }\nclass C { w = 7 }\ntypealias A = K\n",
    );
    let data = ("data.pkl", "open module data\nA = 5\n");
    // The inherited class is not output, so the module still renders.
    for (alias, value, expected) in [
        ("typealias A = Listing<Int>", "new A { 1 }", json!([1])),
        ("local typealias A = C", "new A {}.w", json!(7)),
        (
            "local typealias A = String | Int",
            "A.toString()",
            json!("main#A"),
        ),
    ] {
        let main = format!("extends \"base.pkl\"\n{alias}\nz = {value}\n");
        assert_eq!(
            eval_files(&[base], &main).unwrap(),
            json!({"z": expected}),
            "{alias}"
        );
    }
    // An importer sees the alias, unless it is `local`.
    for (alias, value, expected) in [
        ("typealias A = C", "new m.A {}.w", 7),
        ("local typealias A = C", "new m.A {}.v", 6),
    ] {
        let mid = format!("extends \"base.pkl\"\n{alias}\n");
        let main = format!("import \"mid.pkl\" as m\nz = {value}\n");
        assert_eq!(
            eval_files(&[base, ("mid.pkl", &mid)], &main).unwrap(),
            json!({"z": expected}),
            "{alias}"
        );
    }
    // A `local` alias leaves an inherited property alone; a public one
    // replaces it, and cannot be rendered.
    let main = "extends \"data.pkl\"\nlocal typealias A = String\nz = A.toString()\n";
    assert_eq!(
        eval_files(&[data], main).unwrap(),
        json!({"A": 5, "z": "main#A"})
    );
    let main = "extends \"data.pkl\"\ntypealias A = String\nz = 1\n";
    let error = eval_files(&[data], main).unwrap_err();
    assert!(
        error.contains("Cannot render value of type `TypeAlias`"),
        "{error}"
    );
}
