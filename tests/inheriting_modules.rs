//! What a module may read, amend and assign of the module it amends or
//! extends. Every case was compared with pkl 0.33.2.

#![cfg(feature = "native-io")]

use std::sync::atomic::{AtomicUsize, Ordering};

/// Evaluates the last of `files`, a base module and those that inherit it.
fn eval(files: &[(&str, &str)]) -> Result<serde_json::Value, String> {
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
