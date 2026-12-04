//! A class member that fails to evaluate is an error only when it is read, as
//! in pkl: an amendment may change what it reads first.

#![cfg(feature = "native-io")]

use serde_json::json;

fn eval(src: &str) -> pklr::Result<serde_json::Value> {
    let dir = std::env::temp_dir().join(format!(
        "pklr_lazy_class_members_{}_{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.pkl");
    std::fs::write(&path, src).unwrap();
    let result = pklr::eval_to_json(&path);
    std::fs::remove_dir_all(&dir).unwrap();
    result
}

fn eval_text(src: &str) -> pklr::Result<String> {
    let dir = std::env::temp_dir().join(format!(
        "pklr_lazy_class_members_text_{}_{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.pkl");
    std::fs::write(&path, src).unwrap();
    let result = pklr::EvaluatorBuilder::new().eval_to_text(&path);
    std::fs::remove_dir_all(&dir).unwrap();
    result
}

#[track_caller]
fn assert_fails(src: &str, message: &str) {
    match eval(src) {
        Ok(value) => panic!("expected `{message}`, got {value}\n{src}"),
        Err(error) => assert!(error.to_string().contains(message), "{error}\n{src}"),
    }
}

const REQUIRED: &str = r#"
open class Step { check: String? }
class S extends Step {
  hidden scheme: String
  check = "echo \(scheme)"
}
local x = new S {}
"#;

const UNDEFINED: &str = "Tried to read property `scheme` but its value is undefined.";

#[test]
fn required_property_is_reported_through_converters() {
    for converter in [
        "(s) -> s.toDynamic()",
        "(s) -> s.toMap()",
        "(s) -> new Dynamic { kind = \"step\"; ...s.toMap().mapValues((_, v) -> v).toDynamic() }",
    ] {
        assert_fails(
            &format!(
                "{REQUIRED}y = x\noutput {{ renderer {{ converters {{ [Step] = {converter} }} }} }}\n"
            ),
            UNDEFINED,
        );
    }
}

#[test]
fn converting_an_object_keeps_its_failed_members() {
    for read in [
        "x.toMap()",
        "x.toDynamic()",
        "x.toDynamic().check",
        "x.toDynamic().toMap().keys",
        "(x.toDynamic()) { extra = 1 }",
        "new Dynamic { ...x.toDynamic() }",
    ] {
        assert_fails(&format!("{REQUIRED}y = {read}\n"), UNDEFINED);
    }
}

#[test]
fn converted_dynamic_can_replace_a_failed_member() {
    let value = eval(&format!(
        "{REQUIRED}y = (x.toDynamic()) {{ check = \"ok\" }}\n"
    ))
    .unwrap();
    assert_eq!(value, json!({"y": {"check": "ok"}}));
}

const THROWS: &str = r#"
open class Step { check: String? }
class S extends Step {
  hidden scheme: String?
  check = "echo \(scheme ?? throw("set scheme"))"
}
"#;

#[test]
fn amending_an_instance_that_throws_evaluates_late() {
    for src in [
        "y = new S { scheme = \"ok\" }",
        "y = (new S {}) { scheme = \"ok\" }",
        "local x = new S {}\ny = (x) { scheme = \"ok\" }",
        "local x: S = new {}\ny = (x) { scheme = \"ok\" }",
        "y = (new S {}) { check = \"echo ok\" }",
    ] {
        let value = eval(&format!("{THROWS}{src}\n")).unwrap();
        assert_eq!(value, json!({"y": {"check": "echo ok"}}), "{src}");
    }
}

#[test]
fn instance_that_throws_fails_when_the_member_is_read() {
    for read in [
        "new S {}",
        "new S {}.check",
        "new Listing { new S {} }",
        "new S {}.toString()",
        "\"\\(new S {})\"",
        "new S {} == new S { scheme = \"ok\" }",
        "new S {}.getProperty(\"check\")",
        "Set(new S {})",
        "new JsonRenderer {}.renderValue(new S {})",
    ] {
        assert_fails(&format!("{THROWS}y = {read}\n"), "set scheme");
    }
}

#[test]
fn members_that_are_not_read_do_not_fail() {
    let value = eval(
        r#"
class S {
  n = 0
  hidden h = throw("never")
  check = if (n == 0) throw("boom") else "ok"
}
local x = new S {}
a = x.n
b = x.hasProperty("check")
"#,
    )
    .unwrap();
    assert_eq!(value, json!({"a": 0, "b": true}));
}

#[test]
fn subclass_member_that_throws_can_be_amended() {
    let value = eval(
        r#"
open class A { n = 1; check = "a" }
class B extends A {
  check = if (n == 1) throw("b") else "b\(n)"
  quoted = "<\(check)>"
  through = this.check
}
y = new B { n = 2 }
"#,
    )
    .unwrap();
    assert_eq!(
        value,
        json!({"y": {"n": 2, "check": "b2", "quoted": "<b2>", "through": "b2"}})
    );
}

#[test]
fn null_coalescing_short_circuits() {
    let value = eval(
        r#"
local s: String? = "ok"
a = s ?? throw("no")
b = "ok" ?? throw("no")
c = s.toUpperCase() ?? throw("no")
"#,
    )
    .unwrap();
    assert_eq!(value, json!({"a": "ok", "b": "ok", "c": "OK"}));
}

#[test]
fn comparing_collections_reads_their_members() {
    for read in [
        "a == b",
        "a != b",
        "Set(new S {}).length",
        "new S {} == new S { scheme = \"ok\" }",
    ] {
        assert_fails(
            &format!(
                "{THROWS}local a = List(new S {{}})\nlocal b = List(new S {{ scheme = \"ok\" }})\ny = {read}\n"
            ),
            "set scheme",
        );
    }
    let value = eval(&format!("{THROWS}local a = List(new S {{}})\ny = a == a\n")).unwrap();
    assert_eq!(value, json!({"y": true}));
}

#[test]
fn instances_that_fail_alike_are_equal() {
    for src in [
        format!("{THROWS}y = new S {{}} == new S {{}}\n"),
        "class S { hidden m: String; check = m }\ny = new S {} == new S {}\n".to_string(),
    ] {
        assert_eq!(eval(&src).unwrap(), json!({"y": true}), "{src}");
    }
}

#[test]
fn comparing_reads_an_undefined_hidden_property() {
    for read in ["new S {} == new S { m = \"a\" }", "Set(new S {}).length"] {
        assert_fails(
            &format!("class S {{ hidden m: String; check = m }}\ny = {read}\n"),
            "Tried to read property `m` but its value is undefined.",
        );
    }
}

#[test]
fn printing_a_class_reads_no_member() {
    let value =
        eval("class S { check = throw(\"boom\") }\ny = S.toString().endsWith(\"S\")\n").unwrap();
    assert_eq!(value, json!({"y": true}));
}

#[test]
fn a_local_does_not_replace_a_failed_member() {
    assert_fails(
        "class S { check = throw(\"boom\") }\nlocal x = new S {}\ny = (x.toDynamic()) { local check = \"ok\" }\n",
        "boom",
    );
}

#[test]
fn spread_and_generated_values_replace_a_failed_member() {
    for body in [
        "...new Dynamic { check = \"ok\" }",
        "when (true) { check = \"ok\" }",
        "when (true) { local q = \"ok\"; check = q }",
    ] {
        let value = eval(&format!(
            "class S {{ check = throw(\"boom\") }}\nlocal x = new S {{ {body} }}\ny = x.check\n"
        ))
        .unwrap();
        assert_eq!(value, json!({"y": "ok"}), "{body}");
    }
}

#[test]
fn lists_of_the_same_failed_instances_are_equal() {
    for src in [
        "local a = List(x)\nlocal b = List(x)\ny = a == b",
        "y = List(new S {}) == List(new S {})",
    ] {
        let value = eval(&format!("{THROWS}local x = new S {{}}\n{src}\n")).unwrap();
        assert_eq!(value, json!({"y": true}), "{src}");
    }
    for read in [
        "Set(x) == Set(x)",
        "new T { s = x } == new T { s = x }",
        "List(x) == List(new S { scheme = \"ok\" })",
    ] {
        assert_fails(
            &format!("{THROWS}class T {{ s: S }}\nlocal x = new S {{}}\ny = {read}\n"),
            "set scheme",
        );
    }
}

#[test]
fn another_objects_missing_property_is_not_a_failed_member() {
    assert_fails(
        "class S { check = throw(\"boom\"); other = new Dynamic {}.check }\ny = new S {}.other\n",
        "Cannot find property `check`",
    );
}

#[test]
fn spread_replaces_a_failed_member_that_has_later_siblings() {
    let value = eval(
        "class S { check = throw(\"boom\"); z = \"\" }\ny = new S { ...new Dynamic { check = \"ok\" } }\n",
    )
    .unwrap();
    assert_eq!(value, json!({"y": {"check": "ok", "z": ""}}));
}

#[test]
fn comparing_reads_an_unset_required_property() {
    for read in [
        "new S {} == new S { m = \"a\" }",
        "new S { n = 1 } != new S { m = \"a\" }",
        "local x: S = new {}\ny = x == new S { m = \"a\" }",
        "Set(new S {}).length",
    ] {
        let read = if read.starts_with("local") {
            read.to_string()
        } else {
            format!("y = {read}")
        };
        assert_fails(
            &format!("class S {{ m: String; n = 0 }}\n{read}\n"),
            "Tried to read property `m` but its value is undefined.",
        );
    }
    let value = eval("class S { m: String }\ny = new S {} == new S {}\n").unwrap();
    assert_eq!(value, json!({"y": true}));
}

#[test]
fn comparing_reads_an_imported_modules_required_property() {
    let dir = std::env::temp_dir().join(format!("pklr_required_module_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("m.pkl"), "req: String\n").unwrap();
    let path = dir.join("test.pkl");
    std::fs::write(&path, "import \"m.pkl\"\ny = m == (m) { req = \"a\" }\n").unwrap();
    let result = pklr::eval_to_json(&path);
    std::fs::remove_dir_all(&dir).unwrap();
    let error = result.expect_err("`req` is unset").to_string();
    assert!(
        error.contains("Tried to read property `req` but its value is undefined."),
        "{error}"
    );
}

#[test]
fn hidden_members_reading_a_failed_one_through_this_do_not_fail_unread() {
    const CLASS: &str = "class S { hidden a = throw(\"boom\"); hidden b = this.a; hidden c = \"\\(this.b)\"; z = 1 }\n";
    for (read, expected) in [
        ("y = new S {}", json!({"y": {"z": 1}})),
        (
            "local x = new S { a = \"ok\" }\ny = x.c",
            json!({"y": "ok"}),
        ),
    ] {
        assert_eq!(
            eval(&format!("{CLASS}{read}\n")).unwrap(),
            expected,
            "{read}"
        );
    }
    assert_fails(&format!("{CLASS}local x = new S {{}}\ny = x.c\n"), "boom");
}

#[test]
fn comparing_shared_lists_stops_at_a_difference() {
    // Each list holds the previous one twice: 2^40 leaves, 40 lists.
    let mut src = String::from(
        "class S { n = 1; u = throw(\"u\") }\nunrelated = new S {}.n\nlocal a0 = 0\nlocal b0 = 1\n",
    );
    for i in 1..=40 {
        for list in ["a", "b"] {
            src += &format!("local {list}{i} = List({list}{}, {list}{})\n", i - 1, i - 1);
        }
    }
    src += "y = a40 == b40\n";
    assert_eq!(eval(&src).unwrap(), json!({"unrelated": 1, "y": false}));
}

#[test]
fn this_does_not_report_an_enclosing_failure() {
    for src in [
        "class S { check = throw(\"boom\"); i = new Dynamic { other = this.check } }\nlocal x = new S {}\ny = x.i\n",
        "local check = throw(\"boom\")\ny = new Dynamic { other = this.check }\n",
    ] {
        assert_fails(src, "Cannot find property `check`");
    }
}

#[test]
fn amending_a_converted_dynamic_with_an_element_keeps_its_failed_members() {
    const CLASS: &str =
        "class S { check = throw(\"boom\") }\nlocal x = (new S {}.toDynamic()) { 1 }\n";
    for read in ["x", "x.check"] {
        assert_fails(&format!("{CLASS}y = {read}\n"), "boom");
    }
    let value = eval(&format!("{CLASS}y = x[0]\n")).unwrap();
    assert_eq!(value, json!({"y": 1}));
}

#[test]
fn comparing_reaches_a_deeply_nested_failure() {
    let mut src =
        format!("{THROWS}local a0 = new S {{}}\nlocal b0 = new S {{ scheme = \"ok\" }}\n");
    for i in 1..=70 {
        src += &format!(
            "local a{i} = List(a{})\nlocal b{i} = List(b{})\n",
            i - 1,
            i - 1
        );
    }
    for read in ["a70 == b70", "Set(a70).length"] {
        assert_fails(&format!("{src}y = {read}\n"), "set scheme");
    }
}

#[test]
fn values_of_different_types_differ_without_being_read() {
    const CLASSES: &str = "class S { m: String }\nclass T { m: String }\n";
    for read in [
        "new S {} == S",
        "new S {} == new T {}",
        "new S {} == new Dynamic {}",
        "new S {} == null",
        "new S {} == 1",
        "List(new S {}) == List(new T {})",
        "List(new S {}) == List(1, 2)",
    ] {
        let value = eval(&format!("{CLASSES}y = {read}\n")).unwrap();
        assert_eq!(value, json!({"y": false}), "{read}");
    }
}

#[test]
fn comparing_lists_reads_nothing_past_the_first_difference() {
    const CLASS: &str = "class S { check = throw(\"boom\") }\n";
    const OK: &str = "new S { check = \"ok\" }";
    for (read, expected) in [
        (format!("List(0, new S {{}}) == List(1, {OK})"), false),
        (format!("List(0, new S {{}}) != List(1, {OK})"), true),
        (
            format!("List(List(0), new S {{}}) == List(List(1), {OK})"),
            false,
        ),
    ] {
        let value = eval(&format!("{CLASS}y = {read}\n")).unwrap();
        assert_eq!(value, json!({"y": expected}), "{read}");
    }
    assert_fails(
        &format!("{CLASS}y = List(new S {{}}, 0) == List({OK}, 1)\n"),
        "boom",
    );
}

#[test]
fn comparing_dynamics_reads_their_failed_members() {
    const CLASS: &str = "class S { check = throw(\"boom\") }\nlocal x = new S {}\n";
    for read in [
        "new S {}.toDynamic() == new S {}.toDynamic()",
        "(new S {}.toDynamic()) { new S {} } == (new S {}.toDynamic()) { new S {} }",
        "new Dynamic { new S {} } == new Dynamic { new S {} }",
        "new Dynamic { x } == new Dynamic { x }",
    ] {
        assert_fails(&format!("{CLASS}y = {read}\n"), "boom");
    }
}

#[test]
fn classes_do_not_read_their_defaults() {
    let value = eval(
        "class T { check = throw(\"boom\") }\nclass S { child = new T {} }\nclass U {}\nn = new T { check = \"\" }.check\ny = Set(S, U).length\n",
    )
    .unwrap();
    assert_eq!(value, json!({"n": "", "y": 2}));
}

#[test]
fn a_dynamic_differs_from_an_instance_or_mapping_without_reading_it() {
    for (read, expected) in [
        ("new Dynamic { 1 } == new S {}", false),
        ("new S {} == new Dynamic { 1 }", false),
        ("new Dynamic { 1 } != new S {}", true),
        ("new Dynamic { 1 } == Map(\"k\", new S {})", false),
        (
            "new Dynamic { 1 } == new Mapping { [\"k\"] = new S {} }",
            false,
        ),
    ] {
        let value = eval(&format!("class S {{ m: String }}\ny = {read}\n")).unwrap();
        assert_eq!(value, json!({"y": expected}), "{read}");
    }
}

#[test]
fn a_dynamic_differs_from_a_module_without_reading_it() {
    let dir = std::env::temp_dir().join(format!("pklr_dynamic_module_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("m.pkl"), "req: String\n").unwrap();
    let path = dir.join("test.pkl");
    std::fs::write(
        &path,
        "import \"m.pkl\"\na = new Dynamic { 1 } == m\nb = m == new Dynamic { 1 }\nc = new Dynamic { x = 1 } == m\nd = (m) {} == new Dynamic { 1 }\n",
    )
    .unwrap();
    let result = pklr::eval_to_json(&path);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(
        result.unwrap(),
        json!({"a": false, "b": false, "c": false, "d": false})
    );
}

#[test]
fn comparing_dynamics_of_different_lengths_reads_them() {
    assert_fails(
        "class F { check = throw(\"boom\") }\ny = new Dynamic { 1; new F {} } == new Dynamic { 2 }\n",
        "boom",
    );
}

#[test]
fn comparing_a_module_with_one_amending_it_reads_the_unset_property() {
    let dir = std::env::temp_dir().join(format!("pklr_amending_module_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("m.pkl"), "req: String\n").unwrap();
    std::fs::write(dir.join("set.pkl"), "amends \"m.pkl\"\nreq = \"a\"\n").unwrap();
    std::fs::write(dir.join("unset.pkl"), "amends \"m.pkl\"\n").unwrap();
    let results: Vec<_> = ["set", "unset"]
        .into_iter()
        .map(|other| {
            let path = dir.join(format!("test_{other}.pkl"));
            std::fs::write(
                &path,
                format!("import \"m.pkl\"\nimport \"{other}.pkl\"\ny = m == {other}\n"),
            )
            .unwrap();
            pklr::eval_to_json(&path)
        })
        .collect();
    std::fs::remove_dir_all(&dir).unwrap();
    for result in results {
        let error = result.expect_err("`req` is unset").to_string();
        assert!(
            error.contains("Tried to read property `req` but its value is undefined."),
            "{error}"
        );
    }
}

#[test]
fn a_module_differs_from_a_map_or_object_with_other_members_without_reading_it() {
    let dir = std::env::temp_dir().join(format!("pklr_module_unlike_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("m.pkl"), "req: String\n").unwrap();
    let path = dir.join("test.pkl");
    std::fs::write(
        &path,
        "import \"m.pkl\"\nlocal o: Dynamic = new { x = 1 }\na = m != Map(\"a\", 1)\nb = Map(\"x\", 1) == m\nc = m == o\n",
    )
    .unwrap();
    let result = pklr::eval_to_json(&path);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(result.unwrap(), json!({"a": true, "b": false, "c": false}));
}

#[test]
fn members_written_in_a_body_fail_only_when_read() {
    const CLASS: &str = "class S { check = \"base\"; n = 1 }\n";
    for src in [
        "local x = new S { check = throw(\"boom\") }\ny = x.n",
        "local x: S = new { check = throw(\"boom\") }\ny = x.n",
        "local x = (new S {}) { check = throw(\"boom\") }\ny = x.n",
        "local x = new Dynamic { n = 1; check = throw(\"boom\") }\ny = x.n",
        "local x = (new Dynamic { n = 1 }) { check = throw(\"boom\") }\ny = x.n",
        "local x: Dynamic = new { n = 1; check = throw(\"boom\") }\ny = x.n",
        "local x = new { n = 1; check = throw(\"boom\") }\ny = x.n",
        "local x = new { n = 1; inner { check = throw(\"boom\") } }\ny = x.n",
        "local x = new Dynamic { inner { check = throw(\"boom\"); n = 1 } }\ny = x.inner.n",
        "local x = new Dynamic { when (true) { check = throw(\"boom\") }; n = 1 }\ny = x.n",
        "local x = new Dynamic { 1; n = 1; check = throw(\"boom\") }\ny = x.n",
    ] {
        let value = eval(&format!("{CLASS}{src}\n")).unwrap_or_else(|e| panic!("{e}\n{src}"));
        assert_eq!(value, json!({"y": 1}), "{src}");
    }
}

#[test]
fn a_failed_member_written_in_a_body_fails_when_read() {
    const CLASS: &str = "class S { check = \"base\"; n = 1 }\n";
    for body in [
        "new S { check = throw(\"boom\") }",
        "(new S {}) { check = throw(\"boom\") }",
        "new Dynamic { check = throw(\"boom\") }",
        "new Dynamic { 1; check = throw(\"boom\") }",
        "new Dynamic { when (true) { check = throw(\"boom\") } }",
    ] {
        for read in ["local x = {}\ny = x.check", "y = {}", "y = {}.toMap()"] {
            let src = if read.starts_with("local") {
                format!("{CLASS}local x = {body}\ny = x.check\n")
            } else {
                format!("{CLASS}{}\n", read.replace("{}", body))
            };
            assert_fails(&src, "boom");
        }
    }
}

#[test]
fn an_untyped_member_that_throws_can_be_amended() {
    const BASE: &str =
        "local d = new Dynamic { n = 0; check = if (n == 0) throw(\"x\") else \"ok\" }\n";
    let value = eval(&format!("{BASE}y = (d) {{ n = 1 }}\n")).unwrap();
    assert_eq!(value, json!({"y": {"n": 1, "check": "ok"}}));
    let value = eval(&format!("{BASE}y = (d) {{ check = \"set\" }}\n")).unwrap();
    assert_eq!(value, json!({"y": {"n": 0, "check": "set"}}));
    assert_fails(&format!("{BASE}y = (d) {{ other = 1 }}\n"), "x");
}

#[test]
fn a_failed_member_read_through_this_in_a_lambda_reports_itself() {
    const CLASS: &str = "class S { hidden a = throw(\"mine\"); ";
    assert_fails(
        &format!("{CLASS}b = List(1).map((_) -> this.a) }}\ny = new S {{}}.b\n"),
        "mine",
    );
    for member in [
        "hidden b = List(1).map((_) -> this.a)",
        "hidden b = List(1).map((_) -> List(2).map((_) -> this.a))",
        "b = (_) -> this.a; hidden z = 1",
    ] {
        let value = eval(&format!("{CLASS}{member}; c = 1 }}\ny = new S {{}}.c\n"))
            .unwrap_or_else(|e| panic!("{e}\n{member}"));
        assert_eq!(value, json!({"y": 1}), "{member}");
    }
}

#[test]
fn an_unset_hidden_property_read_through_this_is_undefined() {
    const UNSET: &str = "Tried to read property `m` but its value is undefined.";
    for member in ["check = this.m", "check = List(1).map((_) -> this.m)"] {
        assert_fails(
            &format!("class S {{ hidden m: String; {member} }}\ny = new S {{}}\n"),
            UNSET,
        );
        let value = eval(&format!(
            "class S {{ hidden m: String; c = 1; hidden {member} }}\ny = new S {{}}.c\n"
        ))
        .unwrap_or_else(|e| panic!("{e}\n{member}"));
        assert_eq!(value, json!({"y": 1}), "{member}");
    }
    let value =
        eval("class S { hidden m: String; check = this.m }\ny = new S { m = \"a\" }\n").unwrap();
    assert_eq!(value, json!({"y": {"check": "a"}}));
}

#[test]
fn amending_a_property_with_no_default_is_an_error() {
    const CLASS: &str =
        "class E {\n  aa: Listing<String> | String\n  bb: Listing<String> = aa\n}\n";
    for src in ["res = new E {}", "local r = new E { bb {} }\nres = r.bb"] {
        assert_fails(
            &format!("{CLASS}{src}\n"),
            "Tried to read property `aa` but its value is undefined.",
        );
    }
    assert_fails(
        "class Example {\n  aa: Listing<String> | String\n  bb: Listing<String> = aa\n}\nres: Example = new {\n  bb {}\n}\n",
        "Tried to read property `aa` but its value is undefined.",
    );
}

#[test]
fn output_members_that_fail_are_reported() {
    for output in ["value = throw(\"boom\")", "renderer = throw(\"boom\")"] {
        assert_fails(&format!("n = 1\noutput {{ {output} }}\n"), "boom");
    }
}

#[test]
fn a_failed_renderer_or_parser_setting_is_reported() {
    for src in [
        "y = new JsonRenderer { indent = throw(\"boom\") }.renderValue(1)",
        "y = new PcfRenderer { indent = throw(\"boom\") }.renderValue(1)",
        "y = new YamlRenderer { mode = throw(\"boom\") }.renderValue(1)",
        "n = 1\noutput { renderer { converters = throw(\"boom\") } }",
        "n = 1\noutput { renderer = new JsonRenderer { omitNullProperties = throw(\"boom\") } }",
        "import \"pkl:json\"\ny = new json.Parser { useMapping = throw(\"boom\") }.parse(\"{}\")",
        "import \"pkl:json\"\ny = new json.Parser { converters = throw(\"boom\") }.parse(\"{}\")",
        "import \"pkl:yaml\"\ny = new yaml.Parser { mode = throw(\"boom\") }.parse(\"a: 1\")",
    ] {
        assert_fails(&format!("{src}\n"), "boom");
    }
}

#[test]
fn output_text_does_not_read_the_value_or_renderer() {
    for output in [
        "text = \"ok\"; value = throw(\"unused\")",
        "text = \"ok\"; renderer = throw(\"unused\")",
    ] {
        let text = eval_text(&format!("n = 1\noutput {{ {output} }}\n")).unwrap();
        assert_eq!(text, "ok", "{output}");
    }
    for output in [
        "value = throw(\"boom\")",
        "renderer = throw(\"boom\")",
        "text = throw(\"boom\")",
    ] {
        let error = eval_text(&format!("n = 1\noutput {{ {output} }}\n")).unwrap_err();
        assert!(error.to_string().contains("boom"), "{error}\n{output}");
    }
}

#[test]
fn a_failed_generated_member_is_still_checked() {
    for (src, message) in [
        (
            "y = new Dynamic { n = 1; when (true) { a = throw(\"boom\") }; when (true) { a = 1 } }.n",
            "Duplicate definition of member `a`.",
        ),
        (
            "y = new Dynamic { n = 1; a = 2; when (true) { a = throw(\"boom\") } }.n",
            "Duplicate definition of member `a`.",
        ),
        (
            "class C { n = 1 }\ny = new C { when (true) { zzz = throw(\"boom\") } }.n",
            "cannot add property 'zzz' to non-open class C",
        ),
        (
            "class C { n = 1; fixed f = 2 }\ny = new C { when (true) { f = throw(\"boom\") } }.n",
            "Cannot assign to fixed property `f`.",
        ),
    ] {
        assert_fails(&format!("{src}\n"), message);
    }
}

#[test]
fn a_generated_failure_replaces_the_inherited_value() {
    const BASE: &str = "local base = new Dynamic { a = 2 }\n";
    assert_fails(
        &format!("{BASE}y = ((base) {{ when (true) {{ a = throw(\"boom\") }}; c = this.a }}).c\n"),
        "boom",
    );
    let value = eval(&format!(
        "{BASE}local m = (base) {{ when (true) {{ a = throw(\"boom\") }} }}\ny = (m) {{ a = 7 }}\n"
    ))
    .unwrap();
    assert_eq!(value, json!({"y": {"a": 7}}));
    // The base body, and its failing generator, is evaluated again.
    let value = eval(
        "local m = new Dynamic { b = 1; when (true) { a = throw(\"boom\") } }\ny = (m) { a = 7; c = this.a }\n",
    )
    .unwrap();
    assert_eq!(value, json!({"y": {"a": 7, "b": 1, "c": 7}}));
}

#[test]
fn a_starred_literal_union_has_its_default() {
    for ty in ["*\"a\" | String", "*\"a\" | \"b\""] {
        let value = eval(&format!("class C {{ x: {ty} }}\ny = new C {{}}\n")).unwrap();
        assert_eq!(value, json!({"y": {"x": "a"}}), "{ty}");
    }
}

#[test]
fn super_text_reports_a_failed_inherited_value() {
    let dir = std::env::temp_dir().join(format!(
        "pklr_lazy_class_members_super_{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("base.pkl"),
        "open module base\nn = 1\noutput { value = throw(\"boom\") }\n",
    )
    .unwrap();
    let path = dir.join("child.pkl");
    std::fs::write(&path, "amends \"base.pkl\"\noutput { text = super.text }\n").unwrap();
    let result = pklr::EvaluatorBuilder::new().eval_to_text(&path);
    std::fs::remove_dir_all(&dir).unwrap();
    let error = result.unwrap_err().to_string();
    assert!(error.contains("boom"), "{error}");
}

#[test]
fn interpolating_an_object_reports_a_nested_failed_member() {
    const BAD: &str = "new Dynamic { bad = throw(\"boom\") }";
    for src in [
        format!("local d = new Dynamic {{ child = {BAD} }}\ny = \"\\(d)\""),
        format!("local d = new Dynamic {{ child = new Listing {{ {BAD} }} }}\ny = d.toString()"),
        format!("y = \"\\(List({BAD}))\""),
    ] {
        assert_fails(&format!("{src}\n"), "boom");
    }
}

#[test]
fn a_null_safe_read_of_this_reports_a_failed_member() {
    const FAILED: &str = "a = throw(\"boom\")";
    for body in [
        "b = this?.a",
        "f = () -> this?.a; b = f.apply()",
        "local t = this; b = t?.a",
    ] {
        assert_fails(
            &format!("local d = new Dynamic {{ {FAILED}; {body} }}\ny = d.b\n"),
            "boom",
        );
    }
    assert_fails(
        "local d = new Dynamic { when (true) { a = throw(\"boom\") }; b = this?.a }\ny = d.b\n",
        "boom",
    );
    assert_fails(
        "class C { m: Int; b = this?.m }\ny = new C {}.b\n",
        "Tried to read property `m` but its value is undefined.",
    );
    let value = eval(&format!(
        "local d = new Dynamic {{ {FAILED}; b = this?.a; c = 1 }}\ny = d.c\nz = (d) {{ a = 3 }}.b\n"
    ))
    .unwrap();
    assert_eq!(value, json!({"y": 1, "z": 3}));
}

#[test]
fn printing_reports_failed_elements() {
    for object in [
        "new Dynamic { n = 1; new Dynamic { bad = throw(\"boom\") } }",
        "new Dynamic { c = new Listing { throw(\"boom\") } }",
        "new Dynamic { c = new Mapping { [\"k\"] = throw(\"boom\") } }",
        "new Dynamic { c = new Dynamic { n = 1; new Listing { throw(\"boom\") } } }",
        "new Listing { throw(\"boom\") }",
    ] {
        assert_fails(&format!("local d = {object}\ny = d.toString()\n"), "boom");
    }
}

#[test]
fn a_failed_generated_member_leaves_no_inherited_value_in_this() {
    assert_fails(
        "local base = new Dynamic { a = 2 }\nlocal m = (base) { when (true) { local q = 1; a = throw(\"boom\") }; c = this.a }\ny = m.c\n",
        "boom",
    );
    let value = eval(
        "local base = new Dynamic { a = 2; b = 1 }\nlocal m = (base) { when (true) { local q = 1; a = throw(\"boom\") }; c = this.b }\ny = m.c\n",
    )
    .unwrap();
    assert_eq!(value, json!({"y": 1}));
}
