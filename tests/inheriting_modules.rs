//! What a module may read, amend and assign of the module it amends or
//! extends. Every case was compared with pkl 0.33.2.

#![cfg(feature = "native-io")]

use std::sync::atomic::{AtomicUsize, Ordering};

/// Evaluates the last of `files`, a base module and those that inherit it.
fn eval(files: &[(&str, &str)]) -> Result<serde_json::Value, String> {
    eval_with(files, pklr::eval_to_json)
}

fn eval_with<T>(
    files: &[(&str, &str)],
    eval: impl Fn(&std::path::Path) -> pklr::Result<T>,
) -> Result<T, String> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "pklr-inheriting-modules-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, source) in files {
        std::fs::write(dir.join(name), source).unwrap();
    }
    let (main, _) = files.last().unwrap();
    let result = eval(&dir.join(main)).map_err(|error| error.to_string());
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

const NAMES: &str = r#"
open module base
class C { port: Int = 5; q: Int = 0 }
port: Int = 8080
name: String = "n"
lines: Listing<String>
m: Mapping<String, String>
c: C
d: Dynamic
function f(x) = x + 1
"#;

// A bare name inside an object body does not see what the module only
// inherits (jdx/pklr#602).
#[test]
fn an_object_body_does_not_see_an_inherited_member_by_its_bare_name() {
    for (body, name) in [
        ("lines { \"\\(port)\" }", "property `port`"),
        ("m { [\"a\"] = name }", "property `name`"),
        (
            "local l = new Listing<String> { \"\\(port)\" }\nlines = l",
            "property `port`",
        ),
        ("d { x { y = port } }", "property `port`"),
        ("d { p = List(1).map((x) -> x + port) }", "property `port`"),
        ("d { p = let (z = port) z }", "property `port`"),
        (
            "local class K { z = port }\nd { k = new K {} }",
            "property `port`",
        ),
        ("output { text = \"\\(port)\" }", "property `port`"),
        ("d { p = f(1) }", "method `f`"),
        ("lines { \"\\(f(1))\" }", "method `f`"),
    ] {
        for inherits in ["amends", "extends"] {
            let child = format!("{inherits} \"base.pkl\"\n{body}\n");
            fails_with(
                &[("base.pkl", NAMES), ("child.pkl", &child)],
                &format!("Cannot find {name}."),
            );
        }
    }
}

#[test]
fn the_error_of_a_bare_inherited_name_says_how_to_read_it() {
    let child = "amends \"base.pkl\"\nm { [\"a\"] = name }\n";
    fails_with(
        &[("base.pkl", NAMES), ("child.pkl", child)],
        "use `module.name` here",
    );
}

#[test]
fn names_an_object_body_does_see_still_resolve() {
    for (body, member, expected) in [
        // At the top of the module, `this` is the module.
        ("name = \"\\(port)\"", "name", serde_json::json!("8080")),
        (
            "name = List(1).map((x) -> x + port).join(\"\")",
            "name",
            serde_json::json!("8081"),
        ),
        // So it is for the keys, spreads, conditions and collections of a body.
        ("m { [name] = \"x\" }", "m", serde_json::json!({"n": "x"})),
        ("lines { ...List(name) }", "lines", serde_json::json!(["n"])),
        (
            "lines { when (port > 1) { \"x\" } }",
            "lines",
            serde_json::json!(["x"]),
        ),
        (
            "lines { for (i in List(port)) { \"\\(i)\" } }",
            "lines",
            serde_json::json!(["8080"]),
        ),
        // What the module declares itself is in scope.
        (
            "port = 1\nlines { \"\\(port)\" }",
            "lines",
            serde_json::json!(["1"]),
        ),
        (
            "local l = port\nlines { \"\\(l)\" }",
            "lines",
            serde_json::json!(["8080"]),
        ),
        (
            "local function g() = f(port)\nd { p = g() }",
            "d",
            serde_json::json!({"p": 8081}),
        ),
        // Otherwise the name is a member of `this`.
        (
            "c { q = port }",
            "c",
            serde_json::json!({"port": 5, "q": 5}),
        ),
        ("d { p = module.port }", "d", serde_json::json!({"p": 8080})),
        (
            "d { for (port in List(4)) { new { z = port } } }",
            "d",
            serde_json::json!([{"z": 4}]),
        ),
    ] {
        let child = format!("amends \"base.pkl\"\n{body}\n");
        let json = eval(&[("base.pkl", NAMES), ("child.pkl", &child)]);
        assert_eq!(
            json.map(|json| json[member].clone()),
            Ok(expected),
            "{body}"
        );
    }
}

#[test]
fn a_base_name_wins_over_an_inherited_function() {
    let base = "import \"pkl:base\"\nfunction Regex(p) = base.Regex(p)\nd: Dynamic\n";
    let child = "amends \"base.pkl\"\nd { p = Regex(\"a\").pattern }\n";
    let json = eval(&[("base.pkl", base), ("child.pkl", child)]).unwrap();
    assert_eq!(json["d"]["p"], "a");
}

const NULLS: &str = r#"
open module base
class Tls { certificate: String = "d" }
explicit: Tls? = null
implied: Tls?
list: Listing<String>? = null
dynamic: Dynamic? = null
port: Int = 1
"#;

// Amending an explicit `null` makes a `Dynamic` (jdx/pklr#603).
#[test]
fn amending_an_inherited_explicit_null_makes_a_dynamic() {
    let tls = "Expected value of type `base#Tls`, but got type `Dynamic`.";
    let between = ("between.pkl", "amends \"base.pkl\"\nport = 2\n");
    for (child, message) in [
        ("amends \"base.pkl\"\nexplicit { certificate = \"x\" }", tls),
        ("amends \"base.pkl\"\nexplicit {}", tls),
        (
            "amends \"base.pkl\"\nexplicit = new { certificate = \"x\" }",
            tls,
        ),
        (
            "extends \"base.pkl\"\nexplicit { certificate = \"x\" }",
            tls,
        ),
        (
            "amends \"between.pkl\"\nexplicit { certificate = \"x\" }",
            tls,
        ),
        (
            "amends \"base.pkl\"\nlist { \"x\" }",
            "Expected value of type `Listing`, but got type `Dynamic`.",
        ),
    ] {
        fails_with(
            &[("base.pkl", NULLS), between, ("child.pkl", child)],
            message,
        );
    }
}

#[test]
fn a_nullable_property_without_an_explicit_null_amends_its_type() {
    let x = serde_json::json!({"certificate": "x"});
    for (body, member, expected) in [
        ("implied { certificate = \"x\" }", "implied", &x),
        ("implied = new { certificate = \"x\" }", "implied", &x),
        ("explicit = new Tls { certificate = \"x\" }", "explicit", &x),
        ("dynamic { certificate = \"x\" }", "dynamic", &x),
    ] {
        let child = format!("amends \"base.pkl\"\n{body}\n");
        let json = eval(&[("base.pkl", NULLS), ("child.pkl", &child)]);
        assert_eq!(
            json.map(|json| json[member].clone()),
            Ok(expected.clone()),
            "{body}"
        );
    }
}

const TYPED: &str = r#"
open module base
port: UInt16 = 8080
level: "info"|"warn" = "info"
count: Int = 1
max: Int = 10
low: Int(this <= max) = 5
hidden secret: Int(this < 5) = 1
"#;

// A value is checked however far out it was assigned (jdx/pklr#604).
#[test]
fn a_value_is_checked_when_the_module_assigning_it_is_inherited() {
    for (assigned, message) in [
        (
            "port = 99999",
            "Type constraint `isBetween(0, 65535)` violated.",
        ),
        (
            "level = \"loud\"",
            "Expected value of type `\"info\"|\"warn\"`",
        ),
        (
            "count = \"many\"",
            "Expected value of type `Int`, but got type `String`.",
        ),
    ] {
        for inherits in ["amends", "extends"] {
            let values = format!("open module values\n{inherits} \"base.pkl\"\n{assigned}\n");
            let values = match inherits {
                "amends" => values.replace("open module values\n", ""),
                _ => values,
            };
            let base = ("base.pkl", TYPED);
            let values = ("values.pkl", values.as_str());
            let top = ("top.pkl", "amends \"values.pkl\"\n");
            fails_with(&[base, values, top], message);
            fails_with(
                &[base, values, top, ("far.pkl", "amends \"top.pkl\"\n")],
                message,
            );
            // A replacement of another member does not hide it.
            let other = ("top.pkl", "amends \"values.pkl\"\nmax = 11\n");
            fails_with(&[base, values, other], message);
        }
    }
}

#[test]
fn a_default_of_an_inherited_module_is_checked() {
    let base = "port: UInt16 = 99999\n";
    fails_with(
        &[("base.pkl", base), ("child.pkl", "amends \"base.pkl\"\n")],
        "Type constraint `isBetween(0, 65535)` violated.",
    );
    // Its constraint reads the members of the module that inherits it.
    fails_with(
        &[
            ("base.pkl", TYPED),
            ("child.pkl", "amends \"base.pkl\"\nmax = 3\n"),
        ],
        "Type constraint `this <= max` violated.",
    );
}

#[test]
fn an_inherited_value_that_breaks_its_type_fails_only_where_it_is_read() {
    let base = ("base.pkl", TYPED);
    let values = (
        "values.pkl",
        "amends \"base.pkl\"\nport = 99999\nsecret = 9\n",
    );
    let replaced = ("top.pkl", "amends \"values.pkl\"\nport = 1\n");
    assert_eq!(eval(&[base, values, replaced]).unwrap()["port"], 1);
    let count = ("top.pkl", "import \"values.pkl\" as v\nx = v.count\n");
    assert_eq!(
        eval(&[base, values, count]),
        Ok(serde_json::json!({"x": 1}))
    );
    let output = (
        "top.pkl",
        "amends \"values.pkl\"\noutput { value = module.count }\n",
    );
    assert_eq!(eval(&[base, values, output]), Ok(serde_json::json!(1)));
}

// Findings of the review of the three fixes above.
#[test]
fn a_local_does_not_replace_the_inherited_value_that_is_checked() {
    let values = ("values.pkl", "amends \"base.pkl\"\nport = 99999\n");
    let top = ("top.pkl", "amends \"values.pkl\"\nlocal port = 1\n");
    fails_with(
        &[("base.pkl", TYPED), values, top],
        "Type constraint `isBetween(0, 65535)` violated.",
    );
}

#[test]
fn an_inherited_value_is_checked_against_the_type_its_module_names() {
    for declared in [
        "typealias T = Int(this > 0)",
        "local typealias T = Int(this > 0)",
    ] {
        for own in [
            "typealias T = String",
            "local typealias T = Int",
            "class T {}",
        ] {
            let child = format!("extends \"base.pkl\"\n{own}\n");
            let base = |x: i32| format!("open module base\n{declared}\nx: T = {x}\n");
            let (bad, good) = (base(-1), base(1));
            if !(own.starts_with("class") || own.starts_with("typealias"))
                || declared.starts_with("local")
            {
                fails_with(
                    &[("base.pkl", &bad), ("child.pkl", &child)],
                    "Type constraint `this > 0` violated.",
                );
                let json = eval(&[("base.pkl", &good), ("child.pkl", &child)]).unwrap();
                assert_eq!(json["x"], 1, "{declared}, {own}");
            }
        }
    }
}

#[test]
fn a_computed_null_is_an_explicit_null() {
    let base = "class T { x: String }\nhidden off = true\n\
                t: T? = if (off) null else new T { x = \"x\" }\n";
    let base = ("base.pkl", base);
    fails_with(
        &[
            base,
            ("child.pkl", "amends \"base.pkl\"\nt { x = \"y\" }\n"),
        ],
        "Expected value of type `base#T`, but got type `Dynamic`.",
    );
    let on = "amends \"base.pkl\"\noff = false\nt { x = \"y\" }\n";
    let json = eval(&[base, ("child.pkl", on)]).unwrap();
    assert_eq!(json["t"]["x"], "y");
}

#[test]
fn an_amended_null_is_checked_against_the_type_its_module_names() {
    let base = "open module base\nlocal typealias T = Dynamic(this.toMap().length < 2)\n\
                typealias U = Dynamic\nt: T? = null\nu: U? = null\n";
    let base = ("base.pkl", base);
    let child = "extends \"base.pkl\"\nlocal typealias U = Int\nt { a = 1 }\nu { a = 5 }\n";
    let json = eval(&[base, ("child.pkl", child)]).unwrap();
    assert_eq!(json, serde_json::json!({"t": {"a": 1}, "u": {"a": 5}}));
    let child = "extends \"base.pkl\"\nlocal typealias T = Dynamic\nt { a = 1; b = 2 }\n";
    fails_with(
        &[base, ("child.pkl", child)],
        "Type constraint `this.toMap().length < 2` violated.",
    );
}

#[test]
fn a_failed_member_the_output_does_not_read_does_not_fail_it() {
    for body in ["explicit {}", "port = throw(\"x\")"] {
        let child = format!("amends \"base.pkl\"\n{body}\noutput {{ value = 1 }}\n");
        let json = eval(&[("base.pkl", NULLS), ("child.pkl", &child)]);
        assert_eq!(json, Ok(serde_json::json!(1)), "{body}");
        let child = format!("amends \"base.pkl\"\n{body}\noutput {{ value = module }}\n");
        assert!(
            eval(&[("base.pkl", NULLS), ("child.pkl", &child)]).is_err(),
            "{body}"
        );
    }
}

#[test]
fn a_failed_entry_does_not_rule_out_a_later_alternative_of_a_mapping_union() {
    let base = "m: *Mapping<Int, Int>|Mapping<String, Any> = new Mapping<String, Any> {}\n";
    let child = "amends \"base.pkl\"\nm { [\"bad\"] = name; [\"ok\"] = 1 }\n\
                 output { value = module.m[\"ok\"] }\n";
    assert!(eval(&[("base.pkl", base), ("child.pkl", child)]).is_ok());
}

#[test]
fn a_type_names_what_the_module_declaring_it_does_in_a_longer_chain() {
    let base = "open module base\nlocal typealias T = Int(this > 0)\n\
                class K { n: Int = 1 }\nx: T = 5\nk: K = new K {}\n";
    let base = ("base.pkl", base);
    let middle = (
        "middle.pkl",
        "open module middle\nextends \"base.pkl\"\nlocal typealias T = String\n",
    );
    for own in ["local typealias T = Boolean", "local class K { z = 1 }"] {
        let child = format!("extends \"middle.pkl\"\n{own}\n");
        let json = eval(&[base, middle, ("child.pkl", &child)]).unwrap();
        assert_eq!(json, serde_json::json!({"x": 5, "k": {"n": 1}}), "{own}");
    }
}

#[test]
fn an_output_that_uses_the_module_meets_an_inherited_value_of_the_wrong_type() {
    let base = ("base.pkl", "port: UInt16 = 1\nn = 2\n");
    let values = ("values.pkl", "amends \"base.pkl\"\nport = 99999\n");
    for value in [
        "module",
        "module.port",
        "m",
        "List(module)",
        "module.toMap().keys",
    ] {
        let top =
            format!("amends \"values.pkl\"\nlocal m = module\noutput {{ value = {value} }}\n");
        fails_with(
            &[base, values, ("top.pkl", &top)],
            "Type constraint `isBetween(0, 65535)` violated.",
        );
    }
    for value in ["module.n", "\"\\(module.n)\".toInt()"] {
        let top = format!("amends \"values.pkl\"\noutput {{ value = {value} }}\n");
        let json = eval(&[base, values, ("top.pkl", &top)]);
        assert_eq!(json, Ok(serde_json::json!(2)), "{value}");
    }
}

#[test]
fn a_class_reads_what_its_parent_class_declares_but_not_what_the_module_inherits() {
    let base = ("base.pkl", "open module base\nconst port = 8080\n");
    let class = |member: &str| {
        format!(
            "extends \"base.pkl\"\nopen class A {{ port = 5; function f() = 3 }}\n\
             open class M extends A {{}}\nclass B extends M {{ {member} }}\n\
             result = new B {{ port = 7 }}.r\n"
        )
    };
    for (member, value) in [
        ("r = port", 7),
        ("r = f()", 3),
        ("r = List(1).map((x) -> port + x).first", 8),
    ] {
        let json = eval(&[base, ("child.pkl", &class(member))]).unwrap();
        assert_eq!(json["result"], value, "{member}");
    }
    fails_with(
        &[base, ("child.pkl", &class("r = new Dynamic { p = port }"))],
        "Cannot find property `port`.",
    );
}

#[test]
fn an_inherited_value_keeps_the_class_that_an_alias_of_the_same_name_hides() {
    let base = "open module base\nclass T { x: String; y = 1 }\nt: T = new T { x = \"a\" }\n";
    for alias in ["local typealias T = Int", "typealias T = Int\nq: T = 3"] {
        let child = format!("extends \"base.pkl\"\n{alias}\n");
        let json = eval(&[("base.pkl", base), ("child.pkl", &child)]).unwrap();
        assert_eq!(json["t"], serde_json::json!({"x": "a", "y": 1}), "{alias}");
    }
}

#[test]
fn an_inherited_output_that_reads_a_value_of_the_wrong_type_fails() {
    let base = "port: UInt16 = 1\nn = 2\noutput { value = port }\n";
    let values = "amends \"base.pkl\"\nport = 99999\n";
    let files = [("base.pkl", base), ("values.pkl", values)];
    fails_with(
        &[files[0], files[1], ("top.pkl", "amends \"values.pkl\"\n")],
        "Type constraint `isBetween(0, 65535)` violated.",
    );
    // A `local` of the amending module is not the member it reads.
    let local = |parent: &str| format!("amends \"{parent}.pkl\"\nlocal port = 3\n");
    fails_with(
        &[files[0], files[1], ("top.pkl", &local("values"))],
        "Type constraint `isBetween(0, 65535)` violated.",
    );
    assert_eq!(
        eval(&[files[0], ("top.pkl", &local("base"))]),
        Ok(serde_json::json!(1))
    );
}

#[test]
fn an_inherited_constraint_reads_the_locals_of_its_module() {
    let base = "open module base\nconst local limit = 5\n\
                local typealias T = Int(this < limit)\nx: T = 4\n";
    let child = "extends \"base.pkl\"\nlocal typealias T = String\nlimit = 1\n";
    let json = eval(&[("base.pkl", base), ("child.pkl", child)]).unwrap();
    assert_eq!(json["x"], 4);
}

#[test]
fn an_inherited_value_keeps_the_class_that_an_alias_of_its_module_names() {
    let base = "open module base\nclass K { x: String; z = 1 }\ntypealias T = K\n\
                t: T = new T { x = \"a\" }\n";
    let child = "extends \"base.pkl\"\nlocal typealias T = Int\n";
    let json = eval(&[("base.pkl", base), ("child.pkl", child)]).unwrap();
    assert_eq!(json["t"], serde_json::json!({"x": "a", "z": 1}));
}

#[test]
fn a_class_does_not_read_a_local_of_its_parent_class() {
    let base = ("base.pkl", "open module base\nconst port = 8080\n");
    let child = "extends \"base.pkl\"\nopen class A { local port = 3 }\n\
                 class B extends A { r = port }\nresult = new B {}\n";
    fails_with(
        &[base, ("child.pkl", child)],
        "Cannot find property `port`.",
    );
}

#[test]
fn a_call_does_not_find_an_inherited_method_through_a_property_or_variable() {
    let base = (
        "base.pkl",
        "open module base\nd: Dynamic\nfunction f(x) = x + 1\n",
    );
    for body in [
        "f = 0; p = f(1)",
        "f = (x) -> 9; p = f(1)",
        "p = let (f = (x) -> 9) f(1)",
        "local f = (x) -> 9; p = f(1)",
    ] {
        let child = format!("extends \"base.pkl\"\nd {{ {body} }}\n");
        fails_with(&[base, ("child.pkl", &child)], "Cannot find method `f`.");
    }
    let child = "extends \"base.pkl\"\nd { local function f(x) = 9; p = f(1) }\n";
    let json = eval(&[base, ("child.pkl", child)]).unwrap();
    assert_eq!(json["d"]["p"], 9);
}

#[test]
fn an_inherited_output_fails_with_the_member_it_reads() {
    let base = (
        "base.pkl",
        "open module base\nport: Int = 1\nother: Int = 2\noutput { value = port }\n",
    );
    for keyword in ["amends", "extends"] {
        let child = format!("{keyword} \"base.pkl\"\nport = throw(\"broken\")\n");
        fails_with(&[base, ("child.pkl", &child)], "broken");
        let child = format!("{keyword} \"base.pkl\"\nother = throw(\"broken\")\n");
        assert_eq!(
            eval(&[base, ("child.pkl", &child)]),
            Ok(serde_json::json!(1))
        );
    }
    let base = (
        "base.pkl",
        "open module base\nport: Int = 1\nother: Int = 2\noutput { value = module.port }\n",
    );
    let child = "amends \"base.pkl\"\nport = throw(\"broken\")\n";
    fails_with(&[base, ("child.pkl", child)], "broken");
    let child = "amends \"base.pkl\"\nother = throw(\"broken\")\n";
    assert_eq!(
        eval(&[base, ("child.pkl", child)]),
        Ok(serde_json::json!(1))
    );
    // Nor does it read a `local` of the child in place of a failed member.
    let base = (
        "base.pkl",
        "open module base\nn: Int = throw(\"broken\")\noutput { value = n }\n",
    );
    let child = "extends \"base.pkl\"\nlocal n = 3\n";
    let error = eval(&[base, ("child.pkl", child)]).unwrap_err();
    assert!(error.contains("n"), "{error}");
}

#[test]
fn an_output_that_a_generator_sets_reports_an_inherited_type_failure() {
    let base = (
        "base.pkl",
        "open module base\nport: UInt16 = 99999\nn: Any = 1\n",
    );
    for output in [
        "output { when (true) { value = module } }",
        "m = module\noutput { when (true) { value = m } }",
    ] {
        let child = format!("extends \"base.pkl\"\n{output}\n");
        fails_with(
            &[base, ("child.pkl", &child)],
            "Type constraint `isBetween(0, 65535)` violated.",
        );
    }
    let child = "extends \"base.pkl\"\noutput { when (true) { value = 1 } }\n";
    assert_eq!(
        eval(&[base, ("child.pkl", child)]),
        Ok(serde_json::json!(1))
    );
}

#[test]
fn an_output_that_a_nearer_module_replaces_does_not_use_the_module() {
    let base = |output: &str| {
        format!(
            "open module base\nport: UInt16 = 99999\nn: Int = 1\nm: Any = module\noutput {{ value = {output} }}\n"
        )
    };
    for (output, child, expected) in [
        ("module", "output { value = 1 }", 1),
        ("module", "output { value = module.n }", 1),
        ("module", "output { value = -module.n }", -1),
        ("m", "m = 3", 3),
        ("n; local unused = module", "", 1),
        ("n; local value2 = module.n", "output { value = 4 }", 4),
        ("held; local held = module.n", "", 1),
        ("m; local m = 6", "", 6),
    ] {
        let child = format!("amends \"base.pkl\"\n{child}\n");
        assert_eq!(
            eval(&[("base.pkl", &base(output)), ("child.pkl", &child)]),
            Ok(serde_json::json!(expected)),
            "{child}"
        );
    }
    for child in [
        "",
        "output { local value = 1 }",
        "output { local held = module; value = held }",
        "output { value = super.value }",
        "output { renderer = new JsonRenderer {} }",
    ] {
        let child = format!("amends \"base.pkl\"\n{child}\n");
        fails_with(
            &[("base.pkl", &base("module")), ("child.pkl", &child)],
            "Type constraint `isBetween(0, 65535)` violated.",
        );
    }
}

#[test]
fn a_class_whose_parent_is_named_by_an_alias_does_not_read_inherited_names() {
    let base = ("base.pkl", "open module base\nconst port = 8080\n");
    let child = |members: &str| {
        format!(
            "extends \"base.pkl\"\nopen class A {{ {members} }}\nlocal typealias Parent = A\n\
             class B extends Parent {{ r = port }}\nresult = new B {{}}.r\n"
        )
    };
    fails_with(
        &[base, ("child.pkl", &child(""))],
        "Cannot find property `port`.",
    );
    let json = eval(&[base, ("child.pkl", &child("port = 5"))]).unwrap();
    assert_eq!(json["result"], 5);
}

#[test]
fn an_output_that_does_not_reach_the_module_ignores_its_failed_members() {
    let base = "open module base\nport: UInt16 = 99999\nn: Int = 1\nflag = true\n";
    let run = |output: &str, inherited: bool, flag: bool| {
        let output = format!("output {{ value = {output} }}\n");
        let (of_base, of_child) = if inherited {
            (&*output, "")
        } else {
            ("", &*output)
        };
        let base = format!("{base}{of_base}");
        let child = format!("amends \"base.pkl\"\nflag = {flag}\n{of_child}");
        eval(&[("base.pkl", &base), ("child.pkl", &child)])
    };
    for output in [
        "if (flag) module.n else module",
        "if (flag) module.n else List(module)",
        "if (flag) module.n else module.toMap()",
        "if (flag) module.n else new Dynamic { m = module }",
    ] {
        for inherited in [false, true] {
            assert_eq!(
                run(output, inherited, true),
                Ok(serde_json::json!(1)),
                "{output}"
            );
            let error = run(output, inherited, false).unwrap_err();
            let expected = "Type constraint `isBetween(0, 65535)` violated.";
            assert!(error.contains(expected), "{output}: {error}");
        }
    }
    let class = run("module.getClass().simpleName", false, true);
    assert_eq!(class, Ok(serde_json::json!("ModuleClass")));
}

#[test]
fn a_local_property_does_not_make_an_inherited_method_callable_by_its_name() {
    let base = (
        "base.pkl",
        "open module base\nd: Dynamic\nfunction f(x) = x + 1\n",
    );
    let child = |body: &str| format!("extends \"base.pkl\"\nlocal f = 0\nd {{ p = {body} }}\n");
    assert!(eval(&[base, ("child.pkl", &child("f(1)"))]).is_err());
    let json = eval(&[base, ("child.pkl", &child("module.f(1) + f"))]).unwrap();
    assert_eq!(json["d"]["p"], 2);
}

#[test]
fn an_inherited_output_does_not_read_the_locals_of_the_child() {
    let base = |output: &str| {
        format!(
            "open module base\nport: UInt16 = 99999\nn: Int = 1\nlocal m = module\noutput {{ value = {output} }}\n"
        )
    };
    let child = ("child.pkl", "extends \"base.pkl\"\nlocal n = module\n");
    let json = eval(&[("base.pkl", &base("n")), child]);
    assert_eq!(json, Ok(serde_json::json!(1)));
    fails_with(
        &[("base.pkl", &base("m")), child],
        "Type constraint `isBetween(0, 65535)` violated.",
    );
}

#[test]
fn an_output_can_read_healthy_members_through_functions_and_other_members() {
    let base = "open module base\nport: UInt16 = 99999\nn: Int = 1\nq = module.n\n\
                function get() = n\nfunction viaModule() = module.n\nfunction self() = module\n\
                function bare() = port\nfunction indirect() = module.bare()\nfunction direct() = module.port\n";
    let run = |value: &str| {
        let child = format!("amends \"base.pkl\"\nn = 5\noutput {{ value = {value} }}\n");
        eval(&[("base.pkl", base), ("child.pkl", &child)])
    };
    for value in ["module.get()", "module.viaModule()", "module.q"] {
        assert_eq!(run(value), Ok(serde_json::json!(5)), "{value}");
    }
    for value in [
        "module.self()",
        "module.bare()",
        "module.indirect()",
        "module.direct()",
    ] {
        let error = run(value).unwrap_err();
        assert!(
            error.contains("`isBetween(0, 65535)` violated"),
            "{value}: {error}"
        );
    }
}

#[test]
fn an_output_fails_only_when_a_function_reads_the_failed_member() {
    let base = "open module base\nport: UInt16 = 1\nn: Int = 1\nflag = true\n\
                function branch() = if (flag) n else module.port\n\
                hidden bare = () -> port\nhidden viaModule = () -> module.port\nhidden healthy = () -> n\n\
                let_ = let (z = 1) module.n + z\nsafe = module?.n\nbody { a = module.n }\n\
                function withParam(port) = port + n\nlocal held = module\nfunction viaLocal() = held.port\n\
                function port_() = module.port\n";
    let run = |members: &str, value: &str| {
        let child = format!(
            "amends \"base.pkl\"\nimport \"base.pkl\"\nport = 99999\nn = 5\n{members}\noutput {{ value = {value} }}\n"
        );
        eval(&[("base.pkl", base), ("child.pkl", &child)])
    };
    for (value, expected) in [
        ("module.branch()", serde_json::json!(5)),
        ("module.healthy.apply()", serde_json::json!(5)),
        ("module.let_", serde_json::json!(6)),
        ("module.safe", serde_json::json!(5)),
        ("module.body", serde_json::json!({"a": 5})),
        ("module.withParam(2)", serde_json::json!(7)),
        // The imported module is another one, whose `port` is valid.
        ("base.port_()", serde_json::json!(1)),
    ] {
        assert_eq!(run("", value), Ok(expected), "{value}");
    }
    for (members, value) in [
        ("flag = false", "module.branch()"),
        ("flag = false", "List(1).map((x) -> module.branch())"),
        ("", "module.bare.apply()"),
        ("", "module.viaModule.apply()"),
        ("", "module.viaLocal()"),
    ] {
        let error = run(members, value).unwrap_err();
        assert!(
            error.contains("`isBetween(0, 65535)` violated"),
            "{value}: {error}"
        );
    }
}

#[test]
fn a_local_an_output_reads_hides_the_member_of_an_extending_module() {
    let base = "open module base\nport: UInt16 = 1\nlocal x = 1\noutput { value = x }\n";
    for member in ["port = 99999", "bad = throw(\"boom\")"] {
        let child = format!("extends \"base.pkl\"\n{member}\nx = module\n");
        assert_eq!(
            eval(&[("base.pkl", base), ("child.pkl", &child)]),
            Ok(serde_json::json!(1)),
            "{member}"
        );
    }
}

#[test]
fn a_value_equal_to_a_failed_member_is_not_taken_for_it() {
    let base = "open module base\nport: UInt16 = 99999\nn: Int = 1\n\
                m = Map(\"port\", 99999, \"ok\", 7)\nhidden bound = let (port = 99999) () -> port\n\
                function get(key) = m[key]\nfunction same(port) = List(1).map((x) -> port)\n";
    let other = "module other\nport: Int = 99999\nfunction get() = module.port\n";
    let run = |value: &str| {
        let child = format!(
            "amends \"base.pkl\"\nimport \"other.pkl\"\nlocal data = Map(\"port\", 99999, \"label\", \"ok\")\n\
             output {{ value = {value} }}\n"
        );
        eval(&[
            ("base.pkl", base),
            ("other.pkl", other),
            ("child.pkl", &child),
        ])
    };
    for (value, expected) in [
        ("module.m[\"ok\"]", serde_json::json!(7)),
        ("module.get(\"port\")", serde_json::json!(99999)),
        ("data", serde_json::json!({"port": 99999, "label": "ok"})),
        ("module.bound.apply()", serde_json::json!(99999)),
        ("module.same(99999)", serde_json::json!([99999])),
        ("other.get()", serde_json::json!(99999)),
    ] {
        assert_eq!(run(value), Ok(expected), "{value}");
    }
}

#[test]
fn an_output_never_reads_the_inherited_value_that_a_failed_one_replaces() {
    let base = "open module base\nport: Int = 1\nn: Int = 1\nfunction bare() = port\n\
                hidden viaModule = () -> module.port\nfunction pick(b) = if (b) n else port\n";
    let run = |value: &str| {
        let child =
            format!("amends \"base.pkl\"\nport = throw(\"boom\")\noutput {{ value = {value} }}\n");
        eval(&[("base.pkl", base), ("child.pkl", &child)])
    };
    for value in ["module.n", "module.pick(true)"] {
        assert_eq!(run(value), Ok(serde_json::json!(1)), "{value}");
    }
    for value in [
        "module.port",
        "module.bare()",
        "module.viaModule.apply()",
        "module.pick(false)",
    ] {
        let error = run(value).unwrap_err();
        assert!(error.contains("boom"), "{value}: {error}");
    }
}

#[test]
fn a_deeply_nested_copy_of_the_module_reports_its_failed_member() {
    let base = "open module base\nport: UInt16 = 99999\nn: Int = 1\n";
    let nested = format!("{}module{}", "List(".repeat(65), ")".repeat(65));
    let run = |name: &str| {
        let child = format!(
            "amends \"base.pkl\"\nlocal nested = {nested}\noutput {{ value = nested{}.{name} }}\n",
            ".first".repeat(65)
        );
        eval(&[("base.pkl", base), ("child.pkl", &child)])
    };
    assert_eq!(run("n"), Ok(serde_json::json!(1)));
    let error = run("port").unwrap_err();
    assert!(error.contains("`isBetween(0, 65535)` violated"), "{error}");
}

#[test]
fn a_member_that_holds_the_module_does_not_report_a_hidden_failure() {
    let base = "open module base\nhidden port: UInt16 = 99999\nn: Int = 1\n";
    let run = |value: &str| {
        let child = format!(
            "extends \"base.pkl\"\nhidden holder = new Dynamic {{ held = module; own = 3 }}\n\
             output {{ value = {value} }}\n"
        );
        eval(&[("base.pkl", base), ("child.pkl", &child)])
    };
    assert_eq!(
        run("module.holder"),
        Ok(serde_json::json!({"held": {"n": 1}, "own": 3}))
    );
    assert_eq!(run("module.holder.held.n"), Ok(serde_json::json!(1)));
    let error = run("module.holder.held.port").unwrap_err();
    assert!(error.contains("`isBetween(0, 65535)` violated"), "{error}");
}

#[test]
fn a_function_that_reads_a_local_does_not_report_a_failed_member_of_its_name() {
    let base =
        "open module base\nport: UInt16 = 99999\nlocal inner = 7\nhidden own = () -> inner\n";
    let run = |members: &str, value: &str| {
        let child = format!("extends \"base.pkl\"\n{members}\noutput {{ value = {value} }}\n");
        eval(&[("base.pkl", base), ("child.pkl", &child)])
    };
    for local in [3, 99999] {
        let members = format!(
            "local port = {local}\nhidden f = () -> port\nfunction g() = port\n\
             hidden nested = () -> () -> port\nhidden viaModule = () -> module.port"
        );
        for value in [
            "module.f.apply()",
            "module.g()",
            "module.nested.apply().apply()",
        ] {
            assert_eq!(
                run(&members, value),
                Ok(serde_json::json!(local)),
                "{value}"
            );
        }
        let error = run(&members, "module.viaModule.apply()").unwrap_err();
        assert!(error.contains("`isBetween(0, 65535)` violated"), "{error}");
    }
    // The `local` of the base is what its own function reads.
    assert_eq!(
        run("inner = throw(\"boom\")", "module.own.apply()"),
        Ok(serde_json::json!(7))
    );
}

#[test]
fn a_base_local_equal_to_a_failed_member_stays_readable() {
    let base = "open module base\nlocal x = \"bad\"\nhidden own = () -> x\nfunction get() = x\n";
    let middle = "open module middle\nextends \"base.pkl\"\nx: Int = 5\nhidden member = () -> x\n";
    let run = |value: &str| {
        let child = format!("extends \"middle.pkl\"\nx = \"bad\"\noutput {{ value = {value} }}\n");
        eval(&[
            ("base.pkl", base),
            ("middle.pkl", middle),
            ("child.pkl", &child),
        ])
    };
    for value in ["module.own.apply()", "module.get()"] {
        assert_eq!(run(value), Ok(serde_json::json!("bad")), "{value}");
    }
    let error = run("module.member.apply()").unwrap_err();
    assert!(error.contains("Expected value of type `Int`"), "{error}");
}

#[test]
fn a_function_made_in_a_call_keeps_what_the_call_binds_over_a_failed_member() {
    let base = "open module base\nx: UInt16 = 5\n\
                function param(x) = () -> x\n\
                hidden held = List(param(3), (let (x = 3) () -> x))\n";
    let run = |value: &str| {
        let child = format!(
            "extends \"base.pkl\"\nx = 99999\n\
             function own(x) = () -> x\n\
             function bound() = let (x = 3) () -> x\n\
             function member() = () -> x\n\
             function named() = () -> let (all = module) x\n\
             hidden lambda = (x) -> () -> x\n\
             function deep(x) = () -> () -> x\n\
             hidden made = List(own(3), bound(), lambda.apply(3), deep(3).apply(), param(3), member(), \
             module.member(), module.named())\n\
             output {{ value = module.{value}.apply() }}\n"
        );
        eval(&[("base.pkl", base), ("child.pkl", &child)])
    };
    for value in [
        "made[0]", "made[1]", "made[2]", "made[3]", "made[4]", "held[0]", "held[1]",
    ] {
        assert_eq!(run(value), Ok(serde_json::json!(3)), "{value}");
    }
    for value in ["made[5]", "made[6]", "made[7]"] {
        let error = run(value).unwrap_err();
        assert!(error.contains("`isBetween(0, 65535)` violated"), "{error}");
    }
}

#[test]
fn a_member_that_fails_only_until_what_it_reads_is_bound_has_its_value() {
    let base = "open module base\nx: Int = 1\nderived = x\nport: UInt16 = 80\n";
    let run = |main: &str, middle: &str| {
        eval(&[
            ("base.pkl", base),
            ("middle.pkl", middle),
            ("child.pkl", main),
        ])
    };
    let late = "if (derived == 1) throw(\"unsettled\") else 3";
    for modifier in ["", "hidden "] {
        let module = format!(
            "extends \"base.pkl\"\nx = 2\n{modifier}result = {late}\n\
             hidden get = () -> module.result\n"
        );
        for value in ["module.result", "result", "module.get.apply()"] {
            let child = format!("{module}output {{ value = {value} }}\n");
            assert_eq!(run(&child, ""), Ok(serde_json::json!(3)), "{child}");
        }
    }
    // An importer reads it as well.
    assert_eq!(
        run(
            "import \"middle.pkl\"\nvalue = middle.result\n",
            &format!("open module middle\nextends \"base.pkl\"\nx = 2\nresult = {late}\n")
        ),
        Ok(serde_json::json!({"value": 3})),
    );
    // Rendering the module reads it too, and keeps the order of its members,
    // which the text shows: parsed JSON sorts them.
    let child = format!("extends \"base.pkl\"\nx = 2\nresult = {late}\nlast = 4\n");
    assert_eq!(
        run(&child, ""),
        Ok(serde_json::json!({"x": 2, "derived": 2, "port": 80, "result": 3, "last": 4}))
    );
    let child = format!("{child}output {{ renderer = new PcfRenderer {{}} }}\n");
    assert_eq!(
        eval_with(
            &[("base.pkl", base), ("child.pkl", &child)],
            pklr::eval_to_text
        )
        .as_deref(),
        Ok("x = 2\nderived = 2\nport = 80\nresult = 3\nlast = 4\n")
    );
    let child = format!("amends \"base.pkl\"\nx = 2\nport = {late}\n");
    assert_eq!(
        run(&child, ""),
        Ok(serde_json::json!({"x": 2, "derived": 2, "port": 3}))
    );
    // One that still fails does so.
    let child =
        "extends \"base.pkl\"\nx = 2\nresult = if (derived == 2) throw(\"settled\") else 3\n";
    assert!(run(child, "").unwrap_err().contains("settled"));
}

#[test]
fn a_listing_that_holds_a_module_with_a_failed_member_keeps_its_default() {
    let base = "open module base\nport: UInt16 = 1\n";
    let run = |value: &str| {
        let child = format!(
            "extends \"base.pkl\"\nport = 99999\n\
             hidden items = new Listing {{ default {{ n = 1 }}; module }}\n\
             output {{ value = {value} }}\n"
        );
        eval(&[("base.pkl", base), ("child.pkl", &child)])
    };
    for value in [
        "module.items.default.apply(0).n",
        "module.items.getOrDefault(5).n",
        "(module.items) { new { m = 2 } }[1].n",
    ] {
        assert_eq!(run(value), Ok(serde_json::json!(1)), "{value}");
    }
}

#[test]
fn a_method_called_by_another_one_reads_its_object_over_a_failed_member() {
    let base = "open module base\nx: UInt16 = 5\nfunction ofModule() = () -> x\n\
                class K {\n  x: Int = 3\n  function make() = () -> x\n\
                \x20 function direct() = make()\n  function indirect() = direct()\n}\n\
                function viaModule() = ofModule()\n\
                hidden made = List(new K {}.direct(), new K {}.indirect(), \
                 new Dynamic { x = 8; f = ofModule() }.f, viaModule(), module.viaModule())\n";
    let run = |index: usize| {
        let child = format!(
            "extends \"base.pkl\"\nx = 99999\noutput {{ value = module.made[{index}].apply() }}\n"
        );
        eval(&[("base.pkl", base), ("child.pkl", &child)])
    };
    assert_eq!(run(0), Ok(serde_json::json!(3)));
    assert_eq!(run(1), Ok(serde_json::json!(3)));
    // A function of the module reads the module's, whatever calls it.
    for index in [2, 3, 4] {
        let error = run(index).unwrap_err();
        assert!(error.contains("`isBetween(0, 65535)` violated"), "{error}");
    }
}

#[test]
fn amending_what_holds_the_module_does_not_bring_back_an_invalid_value() {
    let base = "open module base\nport: UInt16 = 1\nn: Int = 5\n";
    let run = |port: &str, value: &str| {
        let child = format!(
            "extends \"base.pkl\"\nport = {port}\n\
             hidden list = new Listing {{ default {{ n = 1 }}; module; new {{ p = 3 }} }}\n\
             hidden map = new Mapping {{ default {{ n = 1 }}; [\"a\"] = module }}\n\
             hidden object {{ held = module; bare = port; q = 1 }}\n\
             output {{ value = {value} }}\n"
        );
        eval(&[("base.pkl", base), ("child.pkl", &child)])
    };
    for value in [
        "((module.list) { default { n = 2 } })[0].port",
        "module.map[\"a\"].port",
        "((module.map) { default { n = 2 } })[\"a\"].port",
        "((module.map) { [\"b\"] = 1 })[\"a\"].port",
        "((module.object) { q = 2 }).held.port",
        "((module.object) { q = 2 }).bare",
    ] {
        assert_eq!(run("7", value), Ok(serde_json::json!(7)), "{value}");
        let error = run("99999", value).unwrap_err();
        assert!(error.contains("`isBetween(0, 65535)` violated"), "{error}");
        assert!(run("throw(\"boom\")", value).unwrap_err().contains("boom"));
    }
    // What does not read the member still works.
    for (value, expected) in [
        ("((module.list) { default { n = 2 } })[0].n", 5),
        ("((module.list) { default { n = 2 } })[1].n", 2),
        ("((module.map) { default { n = 2 } })[\"a\"].n", 5),
        ("((module.object) { q = 2 }).q", 2),
    ] {
        assert_eq!(
            run("99999", value),
            Ok(serde_json::json!(expected)),
            "{value}"
        );
    }
}

#[test]
fn a_mapping_default_amends_only_what_is_written_as_a_body() {
    let other = "n = 5\n";
    let run = |entry: &str| {
        let main = format!(
            "hidden o {{ n = 5 }}\nhidden n = 5\n\
             r = new Mapping {{ default {{ z = 1 }}; [\"a\"] {entry} }}\n"
        );
        eval(&[("other.pkl", other), ("main.pkl", &main)])
    };
    for entry in [
        "= import(\"other.pkl\")",
        "= o",
        "= module.o",
        "= if (true) o else o",
        "= if (true) o else new { m = 1 }",
        "= if (true) new Dynamic { n = 5 } else o",
        "= trace(o)",
        "= if (true) new Mapping { default { y = 1 }; [\"n\"] = 5 } else o",
        "= let (c = false) if (c) new { m = 1 } else o",
        "= let (x = o) x",
        "= Map(\"n\", 5)",
        "= new Dynamic { n = 5 }",
    ] {
        assert_eq!(
            run(entry),
            Ok(serde_json::json!({"r": {"a": {"n": 5}}})),
            "{entry}"
        );
    }
    for entry in [
        "{ n = 5 }",
        "= new { n = 5 }",
        "= if (false) o else new { n = 5 }",
        "= trace(new { n = 5 })",
        "= let (_ = false) new { n = 5 }",
        "= if (new Mapping { default { y = 1 }; [\"q\"] = o }[\"q\"].n == 5) new { n = 5 } else o",
    ] {
        assert_eq!(
            run(entry),
            Ok(serde_json::json!({"r": {"a": {"n": 5, "z": 1}}})),
            "{entry}"
        );
    }
}

#[test]
fn a_new_object_that_fails_only_until_what_it_reads_is_bound_has_its_value() {
    let base = "open module base\nx: Int = 1\nderived = x\n";
    let child = "extends \"base.pkl\"\nx = 2\n\
                 hidden made { [if (module.derived == 1) throw(\"unsettled\") else \"k\"] = 3 }\n\
                 output { value = module.made }\n";
    assert_eq!(
        eval(&[("base.pkl", base), ("child.pkl", child)]),
        Ok(serde_json::json!({"k": 3}))
    );
}

#[test]
fn a_binding_with_the_value_of_a_failed_member_is_not_that_member() {
    let base = "open module base\nport: UInt16 = 1\n";
    for (members, value) in [
        (
            "hidden o { port = 99999; inner { held = port } }",
            "((module.o.inner) { q = 2 }).held",
        ),
        (
            "hidden o { local port = 99999; inner { held = port } }",
            "((module.o.inner) { q = 2 }).held",
        ),
        (
            "function f(port) = new Dynamic { held = port }",
            "((module.f(99999)) { q = 2 }).held",
        ),
        (
            "hidden o = let (port = 99999) new Dynamic { held = port }",
            "((module.o) { q = 2 }).held",
        ),
        (
            "hidden o { local port = 99999; list = new Listing { default { n = 1 }; port } }",
            "((module.o.list) { default { n = 2 } })[0]",
        ),
        (
            "hidden o { local port = 99999; map = new Mapping { [\"a\"] = port } }",
            "((module.o.map) { [\"b\"] = 2 })[\"a\"]",
        ),
        (
            "hidden m = new Mapping { [\"a\"] = 1 }\n\
             hidden o { local port = 99999; map = (m) { [\"b\"] = port } }",
            "((module.o.map) { [\"c\"] = 2 })[\"b\"]",
        ),
    ] {
        let child = format!(
            "extends \"base.pkl\"\nport = 99999\n{members}\noutput {{ value = {value} }}\n"
        );
        assert_eq!(
            eval(&[("base.pkl", base), ("child.pkl", &child)]),
            Ok(serde_json::json!(99999)),
            "{members}"
        );
    }
    // The entry of the amendment reads the module, not what is around the base.
    let child = "extends \"base.pkl\"\nport = 99999\n\
                 hidden o { local port = 3; map = new Mapping { [\"a\"] = port } }\n\
                 hidden amended = (module.o.map) { [\"b\"] = port }\n\
                 output { value = ((module.amended) { [\"c\"] = 1 })[KEY] }\n";
    let run = |key: &str| {
        let child = child.replace("KEY", key);
        eval(&[("base.pkl", base), ("child.pkl", &child)])
    };
    assert_eq!(run("\"a\""), Ok(serde_json::json!(3)));
    assert!(
        run("\"b\"")
            .unwrap_err()
            .contains("`isBetween(0, 65535)` violated")
    );
}

#[test]
fn a_binding_captured_before_the_module_has_a_failed_member_is_not_that_member() {
    for (member, value) in [
        ("hidden o = let (port = 3) () -> port", "module.o.apply()"),
        (
            "hidden o = let (port = 3) new Dynamic { held = port }",
            "((module.o) { q = 2 }).held",
        ),
    ] {
        let main = format!("{member}\nport = throw(\"boom\")\noutput {{ value = {value} }}\n");
        assert_eq!(
            eval(&[("main.pkl", &main)]),
            Ok(serde_json::json!(3)),
            "{member}"
        );
    }
}

#[test]
fn an_object_a_function_makes_keeps_what_the_call_binds() {
    let base = "open module base\nport: UInt16 = 1\nn: Int = 5\n";
    for (function, value) in [
        (
            "function f(port) = new Dynamic { held = port; m = module.n }",
            "((module.f(99999)) { q = 2 }).held",
        ),
        (
            "function f() = let (port = 99999) new Dynamic { held = port; m = module.n }",
            "((module.f()) { q = 2 }).held",
        ),
        (
            "hidden o = module.f(99999)\nfunction f(port) = new Dynamic { held = port; m = module.n }",
            "((module.o) { q = 2 }).held",
        ),
        (
            "hidden o = List(99999).map((port) -> new Dynamic { held = port; m = module.n })",
            "((module.o[0]) { q = 2 }).held",
        ),
        (
            "function f(port) = new Mapping { [\"a\"] = port; [\"m\"] = module.n }",
            "((module.f(99999)) { [\"b\"] = 2 })[\"a\"]",
        ),
    ] {
        let child = format!(
            "extends \"base.pkl\"\nport = 99999\n{function}\noutput {{ value = {value} }}\n"
        );
        assert_eq!(
            eval(&[("base.pkl", base), ("child.pkl", &child)]),
            Ok(serde_json::json!(99999)),
            "{function}"
        );
    }
}

#[test]
fn amending_what_a_function_makes_does_not_bring_back_an_invalid_value() {
    let base = "open module base\nport: UInt16 = 1\n";
    for (function, value) in [
        (
            "function f(x) = new Dynamic { held = port; own = x }",
            "((module.f(1)) { q = 2 }).held",
        ),
        (
            "hidden f = (x) -> new Dynamic { held = port; own = x }",
            "((module.f.apply(1)) { q = 2 }).held",
        ),
        (
            "function f(x) = new Mapping { [\"a\"] = port; [\"own\"] = x }",
            "((module.f(1)) { [\"b\"] = 2 })[\"a\"]",
        ),
    ] {
        let run = |port: &str, value: &str| {
            let child = format!(
                "extends \"base.pkl\"\nport = {port}\n{function}\noutput {{ value = {value} }}\n"
            );
            eval(&[("base.pkl", base), ("child.pkl", &child)])
        };
        assert_eq!(run("7", value), Ok(serde_json::json!(7)), "{function}");
        let error = run("99999", value).unwrap_err();
        assert!(error.contains("`isBetween(0, 65535)` violated"), "{error}");
        assert!(run("throw(\"boom\")", value).unwrap_err().contains("boom"));
        // What does not read the member still works.
        let own = value
            .replace(".held", ".own")
            .replace("[\"a\"]", "[\"own\"]");
        assert_eq!(run("99999", &own), Ok(serde_json::json!(1)), "{function}");
    }
}

#[test]
fn a_typed_new_in_a_mapping_has_the_defaults_of_its_class_only() {
    let run = |entry: &str| {
        let main = format!(
            "class Step {{ n: Int = 1; d: Int = 2 }}\nhidden c = true\n\
             r: Mapping<String, Step> = new {{ default {{ d = 9 }}; [\"a\"] {entry} }}\n"
        );
        eval(&[("main.pkl", &main)])
    };
    for entry in [
        "= new Step { n = 5 }",
        "= if (c) new Step { n = 5 } else new Step {}",
        "= let (q = 5) new Step { n = q }",
    ] {
        assert_eq!(
            run(entry),
            Ok(serde_json::json!({"r": {"a": {"n": 5, "d": 2}}})),
            "{entry}"
        );
    }
    for entry in ["{ n = 5 }", "= new { n = 5 }"] {
        assert_eq!(
            run(entry),
            Ok(serde_json::json!({"r": {"a": {"n": 5, "d": 9}}})),
            "{entry}"
        );
    }
}

#[test]
fn a_typed_new_in_a_mapping_computes_its_class_defaults_from_its_own_members() {
    for default in [
        "default { d = 9; m = \"z\" }",
        "default = new Step { d = 9 }",
        "default = other",
        "default = (other) { m = \"y\" }",
    ] {
        let main = format!(
            "class Step {{ n: Int = 1; d: Int = 2; m: String = \"x\\(n)\" }}\n\
             hidden other = new Step {{ d = 8 }}\n\
             r = new Mapping<String, Step> {{ {default}; [\"a\"] = new Step {{ n = 5 }} }}\n"
        );
        assert_eq!(
            eval(&[("main.pkl", &main)]),
            Ok(serde_json::json!({"r": {"a": {"n": 5, "d": 2, "m": "x5"}}})),
            "{default}"
        );
    }
}

const LATE: &str = "open module base\nx: Int = 1\nderived = x\n";

/// The `made` of a module that inherits [`LATE`] and sets `x` to 2.
#[track_caller]
fn late_made(files: &[(&str, &str)]) -> serde_json::Value {
    eval(files).unwrap_or_else(|error| panic!("{files:?}: {error}"))["made"].take()
}

// Each late-binding pass makes a member anew. It does not add to what the pass
// before it made from the values the base module had.
#[test]
fn a_body_that_reads_a_late_bound_member_is_made_once() {
    use serde_json::json;
    for (body, expected) in [
        ("module.derived", json!([2])),
        ("\"a\"; module.derived", json!(["a", 2])),
        ("...List(module.derived)", json!([2])),
        ("...new Listing { module.derived; 9 }", json!([2, 9])),
        ("...Map(\"a\", module.derived)", json!({"a": 2})),
        (
            "for (i in List(1, 2)) { i + module.derived }",
            json!([3, 4]),
        ),
        (
            "for (i in List(1, 2)) { [\"k\\(i * module.derived)\"] = i }",
            json!({"k2": 1, "k4": 2}),
        ),
        (
            "when (module.derived == 2) { \"two\" } else { \"other\" }",
            json!(["two"]),
        ),
        (
            "when (module.derived == 1) { stale = 1 } else { fresh = 2 }",
            json!({"fresh": 2}),
        ),
        ("[\"k\\(module.derived)\"] = 1", json!({"k2": 1})),
        ("inner { module.derived }", json!({"inner": [2]})),
        (
            "inner { for (i in List(1)) { i + module.derived } }",
            json!({"inner": [3]}),
        ),
    ] {
        let own = format!("extends \"base.pkl\"\nx = 2\nmade {{ {body} }}\n");
        assert_eq!(
            late_made(&[("base.pkl", LATE), ("main.pkl", &own)]),
            expected,
            "{body}"
        );
        let base = format!("{LATE}made {{ {body} }}\n");
        for kind in ["extends", "amends"] {
            // The member is hidden, and the output reads it.
            let read = "x = 2\noutput { value = module.made }\n";
            let hidden = format!("{LATE}hidden made {{ {body} }}\n");
            let main = format!("{kind} \"base.pkl\"\n{read}");
            assert_eq!(
                eval(&[("base.pkl", &hidden), ("main.pkl", &main)]).unwrap(),
                expected,
                "{kind} {body}"
            );
            let main = format!("{kind} \"base.pkl\"\nx = 2\n");
            assert_eq!(
                late_made(&[("base.pkl", &base), ("main.pkl", &main)]),
                expected,
                "{kind} {body}"
            );
            // The body is of a module between the two.
            let mid = format!("open module mid\nextends \"base.pkl\"\nmade {{ {body} }}\n");
            let main = format!("{kind} \"mid.pkl\"\nx = 2\n");
            assert_eq!(
                late_made(&[("base.pkl", LATE), ("mid.pkl", &mid), ("main.pkl", &main)]),
                expected,
                "{kind} mid {body}"
            );
        }
        let hidden = format!(
            "extends \"base.pkl\"\nx = 2\nhidden made {{ {body} }}\n\
             output {{ value = module.made }}\n"
        );
        assert_eq!(
            eval(&[("base.pkl", LATE), ("main.pkl", &hidden)]).unwrap(),
            expected,
            "hidden {body}"
        );
    }
}

#[test]
fn an_amendment_adds_to_what_the_late_bound_body_it_amends_makes() {
    use serde_json::json;
    for (base, body, expected) in [
        ("made { module.derived }", "\"more\"", json!([2, "more"])),
        (
            "made { ...List(module.derived) }",
            "module.x",
            json!([2, 2]),
        ),
        (
            "local loc = derived\nmade { for (i in List(1, 2)) { i + loc } }",
            "\"more\"",
            json!([3, 4, "more"]),
        ),
        (
            "made { when (module.derived == 1) { stale = 1 } }",
            "b = 1",
            json!({"b": 1}),
        ),
        // The member has a declared type and no body in the base.
        ("made: Listing<Int>", "...List(module.derived)", json!([2])),
        (
            "made: Mapping<String, Int>",
            "[\"k\\(module.derived)\"] = 1",
            json!({"k2": 1}),
        ),
        (
            "class C { a: Int = 0; inner: Listing<Int> }\nmade: C",
            "inner { module.derived }",
            json!({"a": 0, "inner": [2]}),
        ),
        (
            "made: Listing<Int> = new { 0; derived }",
            "for (i in List(1)) { i + module.derived }",
            json!([0, 2, 3]),
        ),
    ] {
        let base = format!("{LATE}{base}\n");
        for kind in ["extends", "amends"] {
            let main = format!("{kind} \"base.pkl\"\nx = 2\nmade {{ {body} }}\n");
            assert_eq!(
                late_made(&[("base.pkl", &base), ("main.pkl", &main)]),
                expected,
                "{kind} {base} {body}"
            );
        }
    }
}

#[test]
fn a_body_that_adds_elements_can_fail_until_the_members_it_reads_are_bound() {
    use serde_json::json;
    let failing = "if (module.derived == 1) throw(\"early\") else 3";
    for (body, expected) in [
        (failing.to_string(), json!([3])),
        (format!("...List({failing})"), json!([3])),
        (
            format!("for (i in List(1, 2)) {{ i + ({failing}) }}"),
            json!([4, 5]),
        ),
    ] {
        let visible = format!("extends \"base.pkl\"\nx = 2\nmade {{ {body} }}\n");
        assert_eq!(
            late_made(&[("base.pkl", LATE), ("main.pkl", &visible)]),
            expected,
            "{body}"
        );
        let read = format!(
            "extends \"base.pkl\"\nx = 2\nhidden made {{ {body} }}\n\
             output {{ value = module.made }}\n"
        );
        assert_eq!(
            eval(&[("base.pkl", LATE), ("main.pkl", &read)]).unwrap(),
            expected,
            "hidden {body}"
        );
        // It still fails when binding them does not help.
        let unbound = format!("extends \"base.pkl\"\nmade {{ {body} }}\n");
        fails_with(&[("base.pkl", LATE), ("main.pkl", &unbound)], "early");
    }
}

// The nearest body is not the whole member when a module further up made the
// value it amends, or when its declared type means something else here.
#[test]
fn an_amendment_keeps_what_the_modules_further_up_gave_the_member() {
    use serde_json::json;
    let class = "class C { a: Int = 1; b: Int = 0; l: Listing<Int> }";
    let local = format!("local {class}\nmade: C");
    let public = format!("{class}\nmade: C");
    let shadow = "class C { zz: Int = 4 }\n";
    let when = "when (true) { b = 2 }";
    for (base, mid, own, body, expected) in [
        (
            "made { a = 1 }",
            "b = 2",
            "",
            "c { module.derived }",
            json!({"a": 1, "b": 2, "c": [2]}),
        ),
        (
            "made { a = 1 }",
            "c = 3",
            "",
            when,
            json!({"a": 1, "c": 3, "b": 2}),
        ),
        (
            "other = new Dynamic { a = 1 }\nmade = other",
            when,
            "",
            "c = 3",
            json!({"a": 1, "b": 2, "c": 3}),
        ),
        (&local, when, "", "a = 3", json!({"a": 3, "b": 2, "l": []})),
        (
            &local,
            "b = 2",
            "",
            "l { module.derived }",
            json!({"a": 1, "b": 2, "l": [2]}),
        ),
        (
            &public,
            when,
            shadow,
            "a = 3",
            json!({"a": 3, "b": 2, "l": []}),
        ),
    ] {
        let base = format!("{LATE}{base}\n");
        let mid = format!("open module mid\nextends \"base.pkl\"\nmade {{ {mid} }}\n");
        let main = format!("extends \"mid.pkl\"\n{own}x = 2\nmade {{ {body} }}\n");
        assert_eq!(
            late_made(&[("base.pkl", &base), ("mid.pkl", &mid), ("main.pkl", &main)]),
            expected,
            "{base} {mid} {main}"
        );
    }
}

#[test]
fn a_late_bound_body_can_read_its_own_member() {
    use serde_json::json;
    for (body, expected) in [
        ("a = module.derived; b = made.a", json!({"a": 2, "b": 2})),
        ("b = made.a; a = module.derived", json!({"a": 2, "b": 2})),
        (
            "a = module.derived; b = made.a; c = made.b",
            json!({"a": 2, "b": 2, "c": 2}),
        ),
        (
            "a { module.derived }; b = made.a[0]",
            json!({"a": [2], "b": 2}),
        ),
        ("module.derived; made[0]", json!([2, 2])),
        (
            "a = module.derived; b = made.a; when (module.derived == 1) { stale = 1 }",
            json!({"a": 2, "b": 2}),
        ),
        // The body has a member of that name, which it reads instead.
        (
            "made = 1; when (module.derived == 1) { stale = made }",
            json!({"made": 1}),
        ),
        (
            "c { made = 1; d = made }; when (module.derived == 1) { stale = 1 }",
            json!({"c": {"made": 1, "d": 1}}),
        ),
    ] {
        let main = format!("extends \"base.pkl\"\nx = 2\nmade {{ {body} }}\n");
        assert_eq!(
            late_made(&[("base.pkl", LATE), ("main.pkl", &main)]),
            expected,
            "{body}"
        );
        // The base evaluates `made[0]` before there is a `made`.
        if body.contains('[') {
            continue;
        }
        let base = format!("{LATE}made {{ {body} }}\n");
        assert_eq!(
            late_made(&[
                ("base.pkl", &base),
                ("main.pkl", "extends \"base.pkl\"\nx = 2\n")
            ]),
            expected,
            "inherited {body}"
        );
    }
    let base = format!("{LATE}made {{ a = module.derived; when (true) {{ b = made.a }} }}\n");
    let main = "extends \"base.pkl\"\nx = 2\n";
    assert_eq!(
        late_made(&[("base.pkl", &base), ("main.pkl", main)]),
        json!({"a": 2, "b": 2})
    );
}

// The declared type of the member names what the base module declares, also
// when it does so through a type alias.
#[test]
fn an_amended_member_keeps_its_class_when_a_nearer_module_redeclares_the_type() {
    use serde_json::json;
    let base = format!("{LATE}class K {{ a: Int = 0; b: Int = 0 }}\ntypealias T = K\nmade: T\n");
    let first = "open module first\nextends \"base.pkl\"\nmade { when (true) { a = 2 } }\n";
    for own in ["local typealias T = Int\n", "class K { q: Int = 1 }\n"] {
        let main = format!("extends \"first.pkl\"\n{own}x = 2\nmade {{ b = 3 }}\n");
        assert_eq!(
            late_made(&[
                ("base.pkl", &base),
                ("first.pkl", first),
                ("main.pkl", &main)
            ]),
            json!({"a": 2, "b": 3}),
            "{own}"
        );
    }
    // The default alternative of a union names the class as well.
    let union = base.replace("made: T", "made: *K | Int");
    let main = "extends \"first.pkl\"\nclass K { q: Int = 1 }\nmade { b = 3 }\n";
    assert_eq!(
        late_made(&[
            ("base.pkl", &union),
            ("first.pkl", first),
            ("main.pkl", main)
        ]),
        json!({"a": 2, "b": 3})
    );
    let second =
        "open module second\nextends \"first.pkl\"\nlocal typealias T = Int\nmade { b = 3 }\n";
    let main = "extends \"second.pkl\"\nx = 2\n";
    assert_eq!(
        late_made(&[
            ("base.pkl", &base),
            ("first.pkl", first),
            ("second.pkl", second),
            ("main.pkl", main)
        ]),
        json!({"a": 2, "b": 3})
    );
}

// The module is the default `output.value`, but not a parent that an untyped
// `new` amends.
#[test]
fn an_untyped_new_output_value_is_a_dynamic() {
    let plain = |value: &str| eval(&[("main.pkl", &format!("x = 1\noutput {{ {value} }}\n"))]);
    for (value, expected) in [
        ("value = new { made = 2 }", serde_json::json!({"made": 2})),
        ("value = new {}", serde_json::json!({})),
        ("value = new { 1; x }", serde_json::json!([1, 1])),
        (
            "value = new { x = 2; y = x; z = module.x }",
            serde_json::json!({"x": 2, "y": 2, "z": 1}),
        ),
        (
            "value = if (x == 1) new { made = 2 } else new { made = 3 }",
            serde_json::json!({"made": 2}),
        ),
        (
            "value = let (q = 3) new { made = q }",
            serde_json::json!({"made": 3}),
        ),
        (
            "value = new { a = 1 }; renderer { converters { [Int] = (i) -> i + 10 } }",
            serde_json::json!({"a": 11}),
        ),
        // Amending the default still amends the module.
        ("value { x = 2 }", serde_json::json!({"x": 2})),
        (
            "value = (super.value) { x = 4 }",
            serde_json::json!({"x": 4}),
        ),
    ] {
        assert_eq!(plain(value), Ok(expected), "{value}");
    }
}

#[test]
fn an_untyped_new_output_value_does_not_hold_the_members_of_an_inherited_module() {
    let base = "open module base\nx: Int = 1\nderived = x\n";
    for header in ["amends", "extends"] {
        for (value, expected) in [
            (
                "new { made = module.derived }",
                serde_json::json!({"made": 2}),
            ),
            (
                "new { x = 7; made = module.x }",
                serde_json::json!({"x": 7, "made": 2}),
            ),
        ] {
            let main = format!("{header} \"base.pkl\"\nx = 2\noutput {{ value = {value} }}\n");
            assert_eq!(
                eval(&[("base.pkl", base), ("main.pkl", &main)]),
                Ok(expected),
                "{main}"
            );
        }
    }
}

#[test]
fn an_inherited_untyped_new_output_value_is_amended_or_replaced() {
    let base = "open module base\nx: Int = 1\noutput { value = new { made = x; late = made } }\n";
    for header in ["amends", "extends"] {
        for (output, expected) in [
            ("", serde_json::json!({"made": 5, "late": 5})),
            (
                "output { value { made = 9; extra = 1 } }",
                serde_json::json!({"made": 9, "late": 9, "extra": 1}),
            ),
            (
                "output { value = new { extra = 1 } }",
                serde_json::json!({"extra": 1}),
            ),
        ] {
            let main = format!("{header} \"base.pkl\"\nx = 5\n{output}\n");
            assert_eq!(
                eval(&[("base.pkl", base), ("main.pkl", &main)]),
                Ok(expected),
                "{main}"
            );
        }
    }
}

#[test]
fn an_untyped_new_output_value_reads_a_late_bound_body() {
    let main = "extends \"base.pkl\"\nx = 2\nhidden made { module.derived }\n\
                output { value = new { made = module.made } }\n";
    assert_eq!(
        eval(&[("base.pkl", LATE), ("main.pkl", main)]),
        Ok(serde_json::json!({"made": [2]}))
    );
}

// A module between keeps the member as it was made, whatever `local`s it has.
#[test]
fn a_local_does_not_change_what_an_amended_member_keeps() {
    use serde_json::json;
    let base = "open module base\nx: Int = 1\nother = new Dynamic { a = 1 }\nmade = other\n";
    let first = "open module first\nextends \"base.pkl\"\nmade { when (true) { b = 2 } }\n";
    for local in ["", "local unused = x\n"] {
        let second =
            format!("open module second\nextends \"first.pkl\"\n{local}made {{ c = 3 }}\n");
        for (own, expected) in [
            ("", json!({"a": 1, "b": 2, "c": 3})),
            ("x = 2\n", json!({"a": 1, "b": 2, "c": 3})),
            ("made { d = 4 }\n", json!({"a": 1, "b": 2, "c": 3, "d": 4})),
        ] {
            let main = format!("extends \"second.pkl\"\n{own}");
            assert_eq!(
                late_made(&[
                    ("base.pkl", base),
                    ("first.pkl", first),
                    ("second.pkl", &second),
                    ("main.pkl", &main)
                ]),
                expected,
                "{local}{own}"
            );
        }
    }
}

// The kept body still reads the `local`s of the module that declares it, as
// the members they depend on are bound in the end.
#[test]
fn an_amended_member_reads_the_locals_of_the_module_that_amends_it() {
    use serde_json::json;
    let first = "open module first\nextends \"base.pkl\"\nmade { when (true) { b = 2 } }\n";
    for made in [
        "other = new Dynamic { a = 1 }\nmade = other",
        "made { a = 1 }",
        "local class C { a: Int = 1; b: Int = 0; c: Int = 0 }\nmade: C",
    ] {
        let base = format!("open module base\nx: Int = 1\n{made}\n");
        for body in ["c = used", "when (true) { c = used }"] {
            let second = format!(
                "open module second\nextends \"first.pkl\"\nlocal used = x\nmade {{ {body} }}\n"
            );
            for (own, expected) in [
                ("", json!({"a": 1, "b": 2, "c": 1})),
                ("x = 2\n", json!({"a": 1, "b": 2, "c": 2})),
                (
                    "made { when (true) { a = 4 } }\n",
                    json!({"a": 4, "b": 2, "c": 1}),
                ),
            ] {
                let main = format!("extends \"second.pkl\"\n{own}");
                assert_eq!(
                    late_made(&[
                        ("base.pkl", &base),
                        ("first.pkl", first),
                        ("second.pkl", &second),
                        ("main.pkl", &main)
                    ]),
                    expected,
                    "{made} {body} {own}"
                );
            }
        }
    }
}

// A type that names no one class gives the member no default, so the nearest
// body is all of it.
#[test]
fn an_amended_member_of_a_nullable_union_drops_what_is_no_longer_made() {
    let base = "open module base\nx: Int = 1\nmade: (Dynamic|Int)?\n";
    let first = "open module first\nextends \"base.pkl\"\nlocal used = x\n\
                 made { when (used == 1) { stale = 1 } }\n";
    let main = "extends \"first.pkl\"\nx = 2\nmade { c = 5 }\n";
    assert_eq!(
        late_made(&[("base.pkl", base), ("first.pkl", first), ("main.pkl", main)]),
        serde_json::json!({"c": 5})
    );
}

// Made anew without what the last pass made of it, the member can still be
// read by the bodies that make it.
#[test]
fn an_amended_member_of_a_nullable_union_reads_itself() {
    use serde_json::json;
    let base = "open module base\nx: Int = 1\nmade: (Dynamic|Int)?\n";
    for (body, own, expected) in [
        (
            "a = 4\n when (used == 1) { b = made.a }",
            "made { c = 5 }",
            json!({"a": 4, "b": 4, "c": 5}),
        ),
        (
            "a = 4\n when (used == 1) { b = made.a }",
            "x = 2\nmade { c = 5 }",
            json!({"a": 4, "c": 5}),
        ),
        (
            "b = used\n c = made.a",
            "made { a = 3 }",
            json!({"a": 3, "b": 1, "c": 3}),
        ),
        (
            "when (true) { b = used; c = made.a }",
            "x = 2\nmade { a = 3 }",
            json!({"a": 3, "b": 2, "c": 3}),
        ),
    ] {
        let first =
            format!("open module first\nextends \"base.pkl\"\nlocal used = x\nmade {{ {body} }}\n");
        let main = format!("extends \"first.pkl\"\n{own}\n");
        assert_eq!(
            late_made(&[
                ("base.pkl", base),
                ("first.pkl", &first),
                ("main.pkl", &main)
            ]),
            expected,
            "{body} {own}"
        );
    }
}

// However many modules amend it after one whose body reads a `local`, a member
// keeps what the modules further up gave it.
#[test]
fn a_member_amended_by_many_modules_keeps_what_the_first_ones_made() {
    use serde_json::json;
    let first = "open module first\nextends \"base.pkl\"\nmade { when (true) { b = 2 } }\n";
    let third = "open module third\nextends \"second.pkl\"\nmade { d = 4 }\n";
    for made in [
        "other = new Dynamic { a = 1 }\nmade = other",
        "made { a = 1 }",
    ] {
        let base = format!("open module base\nx: Int = 1\n{made}\n");
        for body in ["c = used", "when (true) { c = used }"] {
            let second = format!(
                "open module second\nextends \"first.pkl\"\nlocal used = x\nmade {{ {body} }}\n"
            );
            for (own, expected) in [
                ("", json!({"a": 1, "b": 2, "c": 1, "d": 4})),
                ("x = 2\n", json!({"a": 1, "b": 2, "c": 2, "d": 4})),
                (
                    "made { e = 5 }\n",
                    json!({"a": 1, "b": 2, "c": 1, "d": 4, "e": 5}),
                ),
            ] {
                let main = format!("extends \"third.pkl\"\n{own}");
                assert_eq!(
                    late_made(&[
                        ("base.pkl", &base),
                        ("first.pkl", first),
                        ("second.pkl", &second),
                        ("third.pkl", third),
                        ("main.pkl", &main)
                    ]),
                    expected,
                    "{made} {body} {own}"
                );
            }
            let main = "extends \"third.pkl\"\nx = 2\nmade { e = 5 }\n";
            let made_here = late_made(&[
                ("base.pkl", &base),
                ("first.pkl", first),
                ("second.pkl", &second),
                ("third.pkl", third),
                ("main.pkl", main),
            ]);
            for (name, value) in [("a", 1), ("b", 2), ("d", 4), ("e", 5)] {
                assert_eq!(made_here[name], json!(value), "{made} {body} {name}");
            }
            // `c` is 2 in pkl, but may keep the value it had before `x` changed.
            assert!(made_here["c"].is_number(), "{made} {body} c");
        }
    }
}

// A member that several bodies make in full is made anew from all of them.
#[test]
fn a_nullable_union_amended_by_many_modules_drops_what_is_no_longer_made() {
    let base = "open module base\nx: Int = 1\nmade: (Dynamic|Int)?\n";
    let first = "open module first\nextends \"base.pkl\"\nlocal used = x\nmade { b = used }\n";
    let second = "open module second\nextends \"first.pkl\"\nlocal used = x\n\
                  made { when (used == 1) { stale = 1 } }\n";
    let third = "open module third\nextends \"second.pkl\"\nmade { d = 4 }\n";
    let main = "extends \"third.pkl\"\nx = 2\n";
    assert_eq!(
        late_made(&[
            ("base.pkl", base),
            ("first.pkl", first),
            ("second.pkl", second),
            ("third.pkl", third),
            ("main.pkl", main)
        ]),
        serde_json::json!({"b": 2, "d": 4})
    );
}

/// Checks what `made` is when a child sets `x = 2` and declares `own`, whether
/// it amends or extends the base and whether the member is hidden.
#[track_caller]
fn made_with_x_overridden(base: &str, own: &str, expected: &serde_json::Value) {
    for kind in ["extends", "amends"] {
        let visible = base.replace("MADE", "made");
        let main = format!("{kind} \"base.pkl\"\nx = 2\n{own}\n");
        assert_eq!(
            &late_made(&[
                ("base.pkl", &format!("{LATE}{visible}\n")),
                ("main.pkl", &main)
            ]),
            expected,
            "{kind} {base} {own}"
        );
        let hidden = base.replace("MADE", "hidden made");
        let main = format!("{main}output {{ value = module.made }}\n");
        assert_eq!(
            &eval(&[
                ("base.pkl", &format!("{LATE}{hidden}\n")),
                ("main.pkl", &main)
            ])
            .unwrap(),
            expected,
            "hidden {kind} {base} {own}"
        );
    }
}

#[test]
fn an_amendment_through_super_amends_what_the_overrides_make_of_the_member() {
    use serde_json::json;
    for (base, body, expected) in [
        ("MADE { module.derived }", "\"s\"", json!([2, "s"])),
        (
            "MADE { a = module.derived }",
            "b = 1",
            json!({"a": 2, "b": 1}),
        ),
        (
            "MADE = new Dynamic { a = derived }",
            "a = super.a + 1",
            json!({"a": 3}),
        ),
        (
            "MADE: Listing = new { 0; derived }",
            "\"s\"",
            json!([0, 2, "s"]),
        ),
        (
            "class C { a: Int = 0; b: Int = 0 }\nMADE: C = new { a = derived }",
            "b = module.derived",
            json!({"a": 2, "b": 2}),
        ),
    ] {
        let own = format!("made = (super.made) {{ {body} }}");
        made_with_x_overridden(base, &own, &expected);
    }
    // So does one in a module between the two.
    for own in ["", "made { \"t\" }\n", "made = (super.made) { \"t\" }\n"] {
        let base = format!("{LATE}made {{ module.derived }}\n");
        let mid = "open module mid\nextends \"base.pkl\"\nmade = (super.made) { \"s\" }\n";
        let main = format!("amends \"mid.pkl\"\nx = 2\n{own}");
        let expected = if own.is_empty() {
            json!([2, "s"])
        } else {
            json!([2, "s", "t"])
        };
        assert_eq!(
            late_made(&[("base.pkl", &base), ("mid.pkl", mid), ("main.pkl", &main)]),
            expected,
            "{own}"
        );
    }
}

#[test]
fn an_amendment_of_plain_members_keeps_the_others_late_bound() {
    use serde_json::json;
    for (base, body, expected) in [
        (
            "MADE { a = module.derived }",
            "[\"q\"] = 1",
            json!({"a": 2, "q": 1}),
        ),
        (
            "MADE { a = module.derived; b = a }",
            "c = 3",
            json!({"a": 2, "b": 2, "c": 3}),
        ),
        // The value the base gives the member is computed.
        (
            "other { a = module.derived }\nMADE = other",
            "b = 1",
            json!({"a": 2, "b": 1}),
        ),
        (
            "function make(n) = new Dynamic { a = n }\nMADE = make(derived)",
            "b = 1",
            json!({"a": 2, "b": 1}),
        ),
    ] {
        made_with_x_overridden(base, &format!("made {{ {body} }}"), &expected);
    }
}

#[test]
fn an_amendment_can_fail_until_the_members_it_reads_are_bound() {
    use serde_json::json;
    let listing = "MADE: Listing = new { 0; derived }";
    let failing = "if (module.derived == 1) throw(\"early\") else 4";
    for (base, body, expected) in [
        (
            listing,
            "when (module.derived == 1) { [\"stale\"] = 1 }".to_string(),
            json!([0, 2]),
        ),
        (listing, failing.to_string(), json!([0, 2, 4])),
        (
            "MADE { a = module.derived }",
            format!("b = {failing}"),
            json!({"a": 2, "b": 4}),
        ),
        // The element it replaces is only there once `x` is overridden.
        (
            "MADE: Listing = new { when (derived == 2) { 1 } }",
            "[0] = 8".to_string(),
            json!([8]),
        ),
    ] {
        for own in [
            format!("made {{ {body} }}"),
            format!("made = (super.made) {{ {body} }}"),
        ] {
            made_with_x_overridden(base, &own, &expected);
        }
    }
}

#[test]
fn an_amendment_that_still_fails_once_all_is_bound_fails_the_module() {
    let class = "class C { a: Int = 0; b: Int = 0 }\n";
    let early = "if (module.derived == 1) throw(\"early\") else";
    for (base, own, message) in [
        (
            "made { a = 1 }",
            format!("b = {early} throw(\"late\")"),
            "late",
        ),
        // The amendment that failed is still checked as the module writes it.
        (
            "made: C",
            "[\"q\"] = module.derived".to_string(),
            "cannot have an entry",
        ),
        ("made: C", "\"s\"".to_string(), "cannot have an element"),
    ] {
        let base = format!("{LATE}{class}{base}\n");
        let main = format!("extends \"base.pkl\"\nx = 2\nmade = (super.made) {{ {own} }}\n");
        fails_with(&[("base.pkl", &base), ("main.pkl", &main)], message);
    }
    // Nothing overrides what it reads.
    let base = format!("{LATE}made {{ a = 1 }}\n");
    let main = format!("extends \"base.pkl\"\nmade {{ b = {early} 4 }}\n");
    fails_with(&[("base.pkl", &base), ("main.pkl", &main)], "early");
}

// The class that a module further up declares as `local` still gives the
// member its defaults, and the late-binding passes make them once.
#[test]
fn an_amended_member_of_a_local_class_keeps_its_defaults() {
    use serde_json::json;
    let base = format!("{LATE}local class C {{ a: Int = 1; b: Int = 0 }}\nmade: C\n");
    for (body, expected) in [
        (
            "when (module.derived == 1) { b = 9 }",
            json!({"a": 1, "b": 0}),
        ),
        ("a = super.a + 1", json!({"a": 2, "b": 0})),
    ] {
        for made in ["made", "made = (super.made)"] {
            let mid = format!("open module mid\nextends \"base.pkl\"\n{made} {{ {body} }}\n");
            assert_eq!(
                late_made(&[
                    ("base.pkl", &base),
                    ("mid.pkl", &mid),
                    ("main.pkl", "amends \"mid.pkl\"\nx = 2\n")
                ]),
                expected,
                "{made} {body}"
            );
        }
    }
}

#[test]
fn an_amendment_of_an_inherited_null_through_super_makes_what_its_body_does() {
    use serde_json::json;
    let class = "class C { a: Int = 1; b: Int = 0 }\n";
    let own = "made = (super.made) { b = 3 }\n";
    for kind in ["extends", "amends"] {
        let main = format!("{kind} \"base.pkl\"\n{own}");
        let base = format!("{LATE}made: Dynamic? = null\n");
        assert_eq!(
            late_made(&[("base.pkl", &base), ("main.pkl", &main)]),
            json!({"b": 3}),
            "{kind}"
        );
        // It is a `Dynamic`, not a `C`.
        let base = format!("{LATE}{class}made: C? = null\n");
        fails_with(
            &[("base.pkl", &base), ("main.pkl", &main)],
            "but got type `Dynamic`",
        );
    }
    // Without a value there is no such null: it amends the type's default.
    let base = format!("{LATE}{class}made: C?\n");
    let main = format!("amends \"base.pkl\"\n{own}");
    assert_eq!(
        late_made(&[("base.pkl", &base), ("main.pkl", &main)]),
        json!({"a": 1, "b": 3})
    );
}

#[test]
fn a_fixed_member_stays_fixed_when_its_override_fails_until_all_is_bound() {
    let early = "if (module.derived == 1) throw(\"early\") else";
    for (base, own) in [
        (
            "class C { b: Int = 0 }\nfixed made: C",
            format!("made {{ when ({early} true) {{}}; b = 4 }}"),
        ),
        (
            "fixed made { a = 1 }",
            format!("made = (super.made) {{ b = {early} 4 }}"),
        ),
        ("fixed made: Int = 3", format!("made = {early} 4")),
    ] {
        let base = format!("{LATE}{base}\n");
        let main = format!("extends \"base.pkl\"\nx = 2\n{own}\n");
        fails_with(
            &[("base.pkl", &base), ("main.pkl", &main)],
            "fixed property `made`",
        );
    }
}

#[test]
fn an_amended_member_keeps_the_classes_an_alias_hides() {
    use serde_json::json;
    let base = |made: &str| format!("{LATE}class C {{ a: Int = 0; b: Int = 0 }}\n{made}\n");
    let hidden = "class D { z: Int = 1 }\ntypealias C = D\n";
    let early = "if (module.derived == 1) throw(\"early\") else 4";
    let untyped = base("made = new C { a = derived }");
    let nested = base("made { c = new C { a = module.derived } }");
    for (base, body, made) in [
        (&untyped, "b = 3".to_string(), json!({"a": 2, "b": 3})),
        (&untyped, format!("b = {early}"), json!({"a": 2, "b": 4})),
        // What this module writes names its own alias.
        (
            &untyped,
            "b = new C { z = module.derived }.z".to_string(),
            json!({"a": 2, "b": 2}),
        ),
        (
            &nested,
            format!("q = {early}"),
            json!({"c": {"a": 2, "b": 0}, "q": 4}),
        ),
    ] {
        let main = format!("extends \"base.pkl\"\n{hidden}x = 2\nmade {{ {body} }}\n");
        assert_eq!(
            late_made(&[("base.pkl", base), ("main.pkl", &main)]),
            made,
            "{base}{main}"
        );
        // The alias of a module in between hides it as well.
        if !body.contains("throw") {
            let mid = format!("open module mid\nextends \"base.pkl\"\n{hidden}made {{ {body} }}\n");
            let main = "extends \"mid.pkl\"\nx = 2\n";
            assert_eq!(
                late_made(&[("base.pkl", base), ("mid.pkl", &mid), ("main.pkl", main)]),
                made,
                "{base}{mid}{main}"
            );
        }
    }
    let mid = format!("open module mid\nextends \"base.pkl\"\n{hidden}");
    let main = "extends \"mid.pkl\"\nx = 2\nmade { q = 1 }\n";
    assert_eq!(
        late_made(&[("base.pkl", &nested), ("mid.pkl", &mid), ("main.pkl", main)]),
        json!({"c": {"a": 2, "b": 0}, "q": 1})
    );
}

#[test]
fn a_body_keeps_the_classes_an_alias_hides_and_what_it_amends() {
    use serde_json::json;
    let class = "class C { a: Int = 0; b: Int = 0 }\n";
    let hidden = "class D { z: Int = 1 }\ntypealias C = D\n";
    let hidden_again = "class E { y: Int = 1 }\ntypealias C = E\n";
    let main = |own: &str| format!("extends \"mid.pkl\"\n{hidden_again}x = 2\n{own}\n");
    for (top, own, made) in [
        // The type comes from a module further up.
        ("made: Dynamic", "", json!({"c": {"a": 2, "b": 0}, "m": 1})),
        (
            "made: Mapping",
            "made { [\"q\"] = 1 }",
            json!({"c": {"a": 2, "b": 0}, "m": 1, "q": 1}),
        ),
        // The body amends a value made further up.
        (
            "made = new Dynamic { t = derived }",
            "made { [\"q\"] = 1 }",
            json!({"t": 2, "c": {"a": 2, "b": 0}, "m": 1, "q": 1}),
        ),
    ] {
        let top = format!("open module top\nx: Int = 1\nderived = x\n{class}{top}\n");
        let base = "open module base\nextends \"top.pkl\"\n\
                    made { [\"c\"] = new C { a = module.derived } }\n";
        let mid =
            format!("open module mid\nextends \"base.pkl\"\n{hidden}made {{ [\"m\"] = 1 }}\n");
        assert_eq!(
            late_made(&[
                ("top.pkl", &top),
                ("base.pkl", base),
                ("mid.pkl", &mid),
                ("main.pkl", &main(own)),
            ]),
            made,
            "{top}{own}"
        );
    }
}

#[test]
fn the_types_in_a_body_keep_the_classes_an_alias_hides() {
    use serde_json::json;
    let new_c = "new C { a = module.derived }";
    for body in [
        format!("local c: C = {new_c}; d = c.a"),
        format!("local f = (c: C) -> c.a; d = f.apply({new_c})"),
        format!("local function g(c: C): C = c; d = g({new_c}).a"),
    ] {
        let base = format!("open module base\nextends \"top.pkl\"\nmade {{ {body} }}\n");
        for hidden in ["", "class D { z: Int = 1 }\ntypealias C = D\n"] {
            let mid = format!("open module mid\nextends \"base.pkl\"\n{hidden}");
            for main in ["", "class E { y: Int = 1 }\ntypealias C = E\n"] {
                let main = format!("extends \"mid.pkl\"\n{main}x = 2\nmade {{ [\"q\"] = 1 }}\n");
                assert_eq!(
                    late_made(&[
                        (
                            "top.pkl",
                            "open module top\nx: Int = 1\nderived = x\n\
                             class C { a: Int = 0; b: Int = 0 }\nmade: Dynamic\n",
                        ),
                        ("base.pkl", &base),
                        ("mid.pkl", &mid),
                        ("main.pkl", &main),
                    ]),
                    json!({"d": 2, "q": 1}),
                    "{base}{mid}{main}"
                );
            }
        }
    }
}

#[test]
fn a_local_of_an_amended_body_is_still_checked() {
    let base = format!("{LATE}made {{ local c: String = module.derived; d = c }}\n");
    let main = "extends \"base.pkl\"\nx = 2\nmade { [\"q\"] = 1 }\n";
    fails_with(
        &[("base.pkl", &base), ("main.pkl", main)],
        "Expected value of type `String`",
    );
}

#[test]
fn the_names_a_body_declares_hide_a_class_an_alias_hides() {
    use serde_json::json;
    let top = "open module top\nx: Int = 1\nderived = x\n\
               class C { a: Int = 0; b: Int = 0 }\nmade: Dynamic\n";
    for (body, made) in [
        (
            "C = 7; b = C + 1; a = module.derived",
            json!({"C": 7, "b": 8, "a": 2, "q": 1}),
        ),
        (
            "[\"n\"] { C = 7; b = C + module.derived }",
            json!({"n": {"C": 7, "b": 9}, "q": 1}),
        ),
        (
            "for (C in List(1, 2)) { [\"k\\(C)\"] = C + module.derived }",
            json!({"k1": 3, "k2": 4, "q": 1}),
        ),
        // What is evaluated around the body still names the class.
        (
            "when (new C { a = module.derived }.a == 2) { [\"w\"] = new C { a = 5 } }",
            json!({"w": {"a": 5, "b": 0}, "q": 1}),
        ),
    ] {
        let base = format!("open module base\nextends \"top.pkl\"\nmade {{ {body} }}\n");
        let main = "extends \"base.pkl\"\nclass D { z: Int = 1 }\ntypealias C = D\n\
                    x = 2\nmade { [\"q\"] = 1 }\n";
        assert_eq!(
            late_made(&[("top.pkl", top), ("base.pkl", &base), ("main.pkl", main)]),
            made,
            "{base}"
        );
    }
}
