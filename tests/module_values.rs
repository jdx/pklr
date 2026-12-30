//! Modules used as values: amended, rendered, and read from. Every case was
//! compared with pkl 0.33.2; the messages of errors can differ.

#![cfg(feature = "native-io")]

use std::sync::atomic::{AtomicUsize, Ordering};

/// Evaluates the last of `files`, after writing the ones it loads.
fn eval(files: &[(&str, &str)]) -> Result<serde_json::Value, String> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "pklr-module-values-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, source) in files {
        std::fs::write(dir.join(name), source).unwrap();
    }
    let (main, _) = files.last().unwrap();
    let result = pklr::eval_to_json(&dir.join(main)).map_err(|error| error.to_string());
    let _ = std::fs::remove_dir_all(&dir);
    result
}

#[track_caller]
fn fails_with(files: &[(&str, &str)], message: &str) {
    match eval(files) {
        Ok(json) => panic!("{files:?} gave {json}, not {message:?}"),
        Err(error) => assert!(error.contains(message), "{files:?}: {error}"),
    }
}

const BASE: (&str, &str) = (
    "base.pkl",
    r#"
open module base
class T { a: Int = 1; b: Int = a + 1 }
name: String = "default"
greeting: String = "hello \(name)"
port: UInt16 = 80
t: T
l: Listing<String> = new { name }
hidden h: Int = port + 1
viaH: Int = h
function f(x) = "\(name) \(x)"
local loc = "loc \(name)"
viaLoc: String = loc
"#,
);

/// Evaluates `source`, which can load `base.pkl`.
fn with_base(source: &str) -> Result<serde_json::Value, String> {
    eval(&[BASE, ("main.pkl", source)])
}

// Amending an imported module gives that module, amended (jdx/pklr#608).
#[test]
fn an_amended_module_value_binds_late() {
    let source = r#"
import "base.pkl"
r = (base) { name = "w"; t { a = 5 } }
still = base.greeting
"#;
    assert_eq!(
        with_base(source).unwrap(),
        serde_json::json!({
            "r": {
                "name": "w", "greeting": "hello w", "port": 80, "t": {"a": 5, "b": 6},
                "l": ["w"], "viaH": 81, "viaLoc": "loc w"
            },
            "still": "hello default"
        })
    );
}

#[test]
fn an_amended_module_value_is_still_that_module() {
    for (expr, expected) in [
        ("amended.getClass().toString()", serde_json::json!("base")),
        ("amended is base", serde_json::json!(true)),
        (
            "amended.output.value.greeting",
            serde_json::json!("hello w"),
        ),
        ("amended.f(1)", serde_json::json!("w 1")),
        (
            "((amended) { port = 1 }).greeting",
            serde_json::json!("hello w"),
        ),
        ("((amended) { port = 1 }).h", serde_json::json!(2)),
        ("g(amended)", serde_json::json!("w")),
        (
            "new base { name = \"n\" }.greeting",
            serde_json::json!("hello n"),
        ),
    ] {
        let source = format!(
            "import \"base.pkl\"\nlocal amended = (base) {{ name = \"w\" }}\n\
             function g(b: base) = b.name\nr = {expr}\n"
        );
        let json = with_base(&source).map(|json| json["r"].clone());
        assert_eq!(json, Ok(expected), "{expr}");
    }
}

#[test]
fn the_body_of_an_amended_module_value_reads_the_names_around_it() {
    let source = r#"
import "base.pkl"
local p = 9
local name = "outer"
function g(x) = x + 1
r = (base) { port = g(p); t { a = p }; greeting = "\(p)" }
s = new Listing { for (n in List("x", "y")) { (base) { name = n } } }
"#;
    let json = with_base(source).unwrap();
    assert_eq!(json["r"]["port"], 10);
    assert_eq!(json["r"]["t"], serde_json::json!({"a": 9, "b": 10}));
    assert_eq!(json["r"]["greeting"], "9");
    assert_eq!(json["s"][0]["greeting"], "hello x");
    assert_eq!(json["s"][1]["greeting"], "hello y");
}

#[test]
fn an_amended_module_value_is_checked_as_the_module_is() {
    for (body, message) in [
        ("nope = 1", "Cannot find property `nope`"),
        (
            "port = 99999",
            "Type constraint `isBetween(0, 65535)` violated.",
        ),
        (
            "name = 1",
            "Expected value of type `String`, but got type `Int`.",
        ),
    ] {
        let source = format!("import \"base.pkl\"\nr = (base) {{ {body} }}\n");
        fails_with(&[BASE, ("main.pkl", &source)], message);
    }
}

#[test]
fn a_module_can_amend_itself_in_its_output() {
    let source = r#"
name: String = "default"
greeting: String = "hello \(name)"
hidden again: Boolean = false

output {
  value =
    if (!again)
      let (m = module)
      ((m) { again = true; name = "world" }).output.value
    else module
}
"#;
    assert_eq!(
        eval(&[("main.pkl", source)]),
        Ok(serde_json::json!({"name": "world", "greeting": "hello world"}))
    );
    let source = "amends \"base.pkl\"\nport = 1\noutput { value = (module) { name = \"x\" } }\n";
    let json = with_base(source).unwrap();
    assert_eq!(json["greeting"], "hello x");
    assert_eq!(json["viaH"], 2);
}

#[test]
fn a_failed_member_of_a_module_value_fails_where_it_is_read() {
    let lib = ("lib.pkl", "bad = throw(\"boom\")\nok = 1\n");
    let read = "import \"lib.pkl\"\nlocal v = (lib) { ok = 2 }\nr = v.ok\n";
    assert_eq!(
        eval(&[lib, ("main.pkl", read)]),
        Ok(serde_json::json!({"r": 2}))
    );
    let rendered = "import \"lib.pkl\"\nr = (lib) { ok = 2 }\n";
    fails_with(&[lib, ("main.pkl", rendered)], "boom");
    let replaced = "import \"lib.pkl\"\nr = (lib) { bad = 2 }\n";
    assert_eq!(
        eval(&[lib, ("main.pkl", replaced)]),
        Ok(serde_json::json!({"r": {"bad": 2, "ok": 1}}))
    );
}

// A module leaves out its `hidden` members wherever it is rendered, and they
// can still be read (jdx/pklr#609).
#[test]
fn a_module_value_does_not_render_its_hidden_members() {
    let shown = serde_json::json!({"v": 2});
    for (value, expected) in [
        ("module", shown.clone()),
        ("m", shown.clone()),
        ("f()", shown.clone()),
        ("k", shown.clone()),
        ("if (v == 2) module else null", shown.clone()),
        ("List(module)", serde_json::json!([shown])),
        ("module.toDynamic()", shown.clone()),
        ("(module) { v = 3 }", serde_json::json!({"v": 3})),
        ("module.h", serde_json::json!(1)),
    ] {
        let source = format!(
            "hidden h: Int = 1\nv: Int = 2\nlocal m = module\nhidden k = module\n\
             function f() = module\noutput {{ value = {value} }}\n"
        );
        assert_eq!(eval(&[("main.pkl", &source)]), Ok(expected), "{value}");
    }
}

#[test]
fn an_imported_module_does_not_render_its_hidden_members() {
    let lib = ("lib.pkl", "hidden h: Int = 1\nv: Int = h + 1\n");
    let source = "import \"lib.pkl\"\nr = lib\ns = lib.h\nt = (lib) { h = 5 }\nu = t.h\n";
    assert_eq!(
        eval(&[lib, ("main.pkl", source)]),
        Ok(serde_json::json!({"r": {"v": 2}, "s": 1, "t": {"v": 6}, "u": 5}))
    );
}

#[test]
fn a_module_value_takes_the_properties_of_a_spread_object_only() {
    let spread = |value: &str| {
        with_base(&format!(
            "import \"base.pkl\"\nhidden s = 1\nr = (base) {{ ...{value} }}\n"
        ))
    };
    let json = spread("new Dynamic { name = \"y\" }").unwrap();
    assert_eq!(json["r"]["greeting"], "hello y");
    for value in ["base", "module", "Map(\"name\", \"y\")"] {
        let error = spread(value).unwrap_err();
        assert!(error.contains("Cannot spread a module"), "{value}: {error}");
    }
}

#[test]
fn the_output_value_of_a_module_renders_neither_hidden_members_nor_classes() {
    let lib = (
        "lib.pkl",
        "hidden h: Int = 1\nv: Int = 2\nclass K { a: Int = 1 }\nk: K\n",
    );
    let source = "import \"lib.pkl\"\nr = lib.output.value\n\
                  s = (lib) { v = 3; h = 4 }.output.value\nt = s.h\n";
    assert_eq!(
        eval(&[lib, ("main.pkl", source)]),
        Ok(serde_json::json!({
            "r": {"v": 2, "k": {"a": 1}},
            "s": {"v": 3, "k": {"a": 1}},
            "t": 4
        }))
    );
}

#[test]
fn a_type_constraint_in_an_amendment_reads_the_names_around_it() {
    let lib = ("lib.pkl", "x: Int = 0\n");
    let amended = |value: &str| {
        let source = format!("import \"lib.pkl\"\nlocal limit = 5\nr = (lib) {{ x = {value} }}\n");
        eval(&[lib, ("main.pkl", &source)])
    };
    for value in [
        "1 as Int(this < limit)",
        "if (1 is Int(this < limit)) 1 else 2",
        "((n: Int(isBetween(0, limit))) -> n).apply(1)",
        "new Dynamic { local q: List<Int(this < limit)> = List(1); z = q.first }.z",
    ] {
        assert_eq!(amended(value).unwrap()["r"]["x"], 1, "{value}");
    }
    let source = "import \"lib.pkl\"\n\
                  r = new Dynamic { limit = 5; q = (lib) { x = 1 as Int(this < outer.limit) } }\n";
    let json = eval(&[lib, ("main.pkl", source)]).unwrap();
    assert_eq!(json["r"]["q"]["x"], 1);
    let error = amended("let (v: Int(this < limit) = 9) v").unwrap_err();
    assert!(error.contains("`this < limit` violated"), "{error}");
}

#[test]
fn an_amendment_names_types_through_aliases_around_it() {
    let source = "import \"lib.pkl\"\nclass K { a: Int = 1 }\n\
                  local typealias U = Int\nlocal typealias T = U\nlocal typealias L = K\n\
                  r = (lib) { x = (1 as T) }\ns = (lib) { x = (new K {} as L).a }\n";
    let json = eval(&[("lib.pkl", "x: Int = 0\n"), ("main.pkl", source)]).unwrap();
    assert_eq!(json["r"]["x"], 1);
    assert_eq!(json["s"]["x"], 1);
}

#[test]
fn the_constraint_of_an_alias_reads_the_names_around_the_alias() {
    let source = "import \"lib.pkl\"\nlocal const limit = 5\nlocal const function ok(n) = n < limit\n\
                  local typealias Small = Int(this < limit)\nlocal typealias Ok = Int(ok(this))\n\
                  r = (lib) { x = (1 as Small) + (2 as Ok) }\nbad = (lib) { x = if (9 is Small) 1 else 2 }\n";
    let json = eval(&[("lib.pkl", "x: Int = 0\n"), ("main.pkl", source)]).unwrap();
    assert_eq!(json["r"]["x"], 3);
    assert_eq!(json["bad"]["x"], 2);
}

#[test]
fn rendering_a_module_ignores_a_failure_inside_a_hidden_member() {
    let lib = (
        "lib.pkl",
        "hidden h = new Listing { throw(\"boom\") }\nv = 2\n",
    );
    let run = |source: &str| {
        eval(&[
            lib,
            ("main.pkl", &format!("import \"lib.pkl\"\n{source}\n")),
        ])
    };
    for (source, expected) in [
        ("r = lib", serde_json::json!({"r": {"v": 2}})),
        ("r = List(lib)", serde_json::json!({"r": [{"v": 2}]})),
        ("output { value = lib }", serde_json::json!({"v": 2})),
        (
            "r = lib\noutput { renderer { converters { [Int] = (i) -> i + 1 } } }",
            serde_json::json!({"r": {"v": 3}}),
        ),
    ] {
        assert_eq!(run(source), Ok(expected), "{source}");
    }
    assert!(run("r = lib.h").unwrap_err().contains("boom"));
}

#[test]
fn modules_that_hide_different_members_are_not_equal() {
    let a = ("a.pkl", "hidden h = 1\nv = 2\n");
    let b = ("b.pkl", "h = 1\nhidden v = 2\n");
    let source =
        "import \"a.pkl\"\nimport \"b.pkl\"\nr = a == b\ns = Set(a, b).length\nt = a == a\n";
    let json = eval(&[a, b, ("main.pkl", source)]).unwrap();
    assert_eq!(json, serde_json::json!({"r": false, "s": 2, "t": true}));
}

#[test]
fn a_hidden_member_of_the_wrong_type_stays_out_of_a_rendered_module() {
    let base = ("base.pkl", "open module base\nhidden bad: Int = 1\nv = 2\n");
    let run = |value: &str| {
        let child = format!("amends \"base.pkl\"\nbad = \"wrong\"\noutput {{ value = {value} }}\n");
        eval(&[base, ("child.pkl", &child)])
    };
    assert_eq!(run("module"), Ok(serde_json::json!({"v": 2})));
    assert_eq!(run("List(module)"), Ok(serde_json::json!([{"v": 2}])));
    let error = run("module.bad").unwrap_err();
    assert!(error.contains("Expected value of type `Int`"), "{error}");
}
