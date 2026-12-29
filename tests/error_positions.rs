//! Where evaluation errors say they were raised.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Evaluate `files` (name and source), the first being the entry module, and
/// return the message of its error, the file it names and its line and column.
fn failure(files: &[(&str, &str)]) -> (String, Option<(String, usize, usize)>) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "pklr_error_positions_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, source) in files {
        std::fs::write(dir.join(name), source).unwrap();
    }
    let result = pklr::eval_to_json(&dir.join(files[0].0));
    std::fs::remove_dir_all(&dir).unwrap();
    let error = result.unwrap_err();
    let pklr::Error::Eval(failure) = &error else {
        panic!("not an evaluation error: {error:?}");
    };
    assert_eq!(error.source_name(), failure.source_name());
    assert_eq!(error.source_offset(), failure.source_offset());
    let place = failure.line_column().map(|(line, column)| {
        let name = Path::new(failure.source_name().unwrap()).file_name();
        (name.unwrap().to_str().unwrap().to_string(), line, column)
    });
    (failure.message().to_string(), place)
}

#[track_caller]
fn fails_at(source: &str, message: &str, line: usize, column: usize) {
    let (text, place) = failure(&[("main.pkl", source)]);
    assert!(text.contains(message), "{text}");
    assert_eq!(
        place,
        Some(("main.pkl".to_string(), line, column)),
        "{text}"
    );
}

#[test]
fn a_missing_property_is_located_where_it_is_read() {
    let source = "class Upstream {\n  url: String\n}\n\nupstream: Upstream = new { url = \"http://localhost:9000\" }\n\ntarget = upstream.uri\n";
    fails_at(source, "Cannot find property `uri`", 7, 10);
}

#[test]
fn the_innermost_expression_is_located() {
    fails_at(
        "a = 1\nb = List(\n  1,\n  2 + \"x\".missing\n)\n",
        "cannot access field 'missing'",
        4,
        7,
    );
    fails_at(
        "a =\n  unknownName\n",
        "Cannot find property `unknownName`",
        2,
        3,
    );
    fails_at("a = \"\\(1 + unknownName)\"\n", "unknownName", 1, 12);
    fails_at("a = -\"x\"\n", "Operator `-`", 1, 5);
    fails_at("a = List(1)[4]\n", "", 1, 5);
    fails_at("a = null!!\n", "null", 1, 5);
}

#[test]
fn columns_count_characters() {
    fails_at("a = \"é\" + unknownName\n", "unknownName", 1, 11);
}

#[test]
fn throw_and_refused_reads_are_located() {
    fails_at("a {\n  b = throw(\n    \"boom\")\n}\n", "boom", 2, 7);
    fails_at("a = 1\nb = read(\"nope:x\")\n", "nope:x", 2, 5);
}

#[test]
fn a_violated_constraint_is_located_where_it_is_written() {
    fails_at(
        "port: Int(isPositive, this < 10) = 80\n",
        "Type constraint `this < 10` violated",
        1,
        23,
    );
    fails_at(
        "typealias Port = Int(this > 0)\n\nclass Server {\n  port: Port\n}\n\ns: Server = new { port = -1 }\n",
        "Type constraint `this > 0` violated",
        1,
        22,
    );
}

#[test]
fn a_value_of_the_wrong_type_is_located_at_its_property() {
    fails_at(
        "a = 1\nlocal b = 2\nc: String = b\n",
        "Expected value of type `String`",
        3,
        1,
    );
    fails_at(
        "class C {\n  n: Int\n}\nc: C = new {\n  n = \"x\"\n}\n",
        "Expected value of type `Int`",
        5,
        3,
    );
}

#[test]
fn a_property_without_a_value_is_located_where_it_is_declared() {
    fails_at("a = 1\nb: String\n", "its value is undefined", 2, 1);
}

#[test]
fn a_failure_in_a_function_is_located_in_the_function() {
    fails_at(
        "function f(x) =\n  x.missing\n\na = f(\"s\")\n",
        "cannot access field 'missing'",
        2,
        3,
    );
}

#[test]
fn a_deferred_failure_keeps_its_place() {
    let listing = "l: Listing<Int> = new {\n  1\n  throw(\"late\")\n}\n\nn = l.length\nm = l[1]\n";
    fails_at(listing, "late", 3, 3);
    let mapping = "m = new Mapping {\n  [\"a\"] = 1\n  [\"b\"] = throw(\"late\")\n}\n";
    fails_at(mapping, "late", 3, 11);
    fails_at("local a = throw(\"late\")\nb = 1\nc = a\n", "late", 1, 11);
    let captured = "local a = throw(\"late\")\nlocal f = (x) -> x + a\nc = f.apply(1)\n";
    fails_at(captured, "late", 1, 11);
}

#[test]
fn equal_messages_are_told_apart() {
    // `catch` takes the first of two failures with one message.
    let source = "import \"pkl:test\"\na = test.catch(() -> \"x\".missing)\nb = \"x\".missing\n";
    fails_at(source, "missing", 3, 5);
}

#[test]
fn a_value_an_inherited_type_rejects_is_located_at_the_value() {
    fails_at(
        "open class A {\n  n: Int = 1\n}\nclass B extends A {}\nb = new B {\n  n = \"x\"\n}\n",
        "Expected value of type `Int`",
        6,
        3,
    );
}

#[test]
fn a_failure_names_the_module_it_is_in() {
    let (message, place) = failure(&[
        ("main.pkl", "import \"lib.pkl\"\n\na = lib.f(\"s\")\n"),
        ("lib.pkl", "x = 1\n\nfunction f(s) = s.missing\n"),
    ]);
    assert!(message.contains("missing"), "{message}");
    assert_eq!(place, Some(("lib.pkl".into(), 3, 17)));

    let (message, place) = failure(&[
        ("main.pkl", "amends \"base.pkl\"\n\nport = \"x\"\n"),
        ("base.pkl", "module base\n\nport: Int = 1\n"),
    ]);
    assert!(
        message.contains("Expected value of type `Int`"),
        "{message}"
    );
    assert_eq!(place, Some(("main.pkl".into(), 3, 1)));
}

#[test]
fn an_error_a_host_makes_has_no_place() {
    let error = pklr::Error::eval("refused");
    assert_eq!(error.to_string(), "Eval error: refused");
    assert_eq!(error.source_name(), None);
    assert_eq!(error.source_offset(), None);
}

#[cfg(feature = "diagnostics")]
#[test]
fn a_diagnostic_shows_the_source() {
    use jdx_err::DiagnosticExt;

    let text = "a = 1\nb = \"x\".missing\n";
    let mut evaluator = pklr::EvaluatorBuilder::new().build();
    let error = evaluator
        .eval_source(text, Path::new("main.pkl"))
        .unwrap_err();
    let message = error.to_string();
    let report = error.into_report();
    let source = report.get_source_code().unwrap();
    assert_eq!((source.name(), source.text()), ("main.pkl", text));
    let [label] = report.labels() else {
        panic!("not one label: {:?}", report.labels());
    };
    assert_eq!(label.span.offset, 10);
    assert!(message.ends_with(label.message.as_deref().unwrap()));
}

#[test]
fn a_mistyped_member_of_a_collection_is_located_at_the_collection() {
    fails_at(
        "names: Listing<String> = new {\n  \"a\"\n  1\n}\n",
        "Expected value of type `String`",
        1,
        1,
    );
    fails_at(
        "ports: Mapping<String, Int> = new {\n  [\"a\"] = \"b\"\n}\n",
        "Expected value of type `Int`",
        1,
        1,
    );
}

#[test]
fn a_name_that_a_constraint_cannot_resolve_is_located() {
    fails_at(
        "typealias Port = Int(missingName)\n\nport: Port = 1\n",
        "missingName",
        1,
        22,
    );
}

#[test]
fn a_constraint_of_the_standard_library_is_located_at_the_property() {
    fails_at("a = 1\nport: UInt8 = 300\n", "isBetween(0, 255)", 2, 1);
}

#[test]
fn an_import_that_fails_is_located() {
    fails_at(
        "\nimport* \"{a{b}}.pkl\" as globbed\n\na = globbed\n",
        "Invalid glob pattern",
        2,
        1,
    );
}

#[test]
fn a_class_that_cannot_be_extended_is_located() {
    fails_at(
        "class Base {}\n\nclass Derived extends Base {}\n\na = new Derived {}\n",
        "Cannot extend non-open class",
        3,
        7,
    );
}

#[test]
fn an_undeclared_property_is_located_where_it_is_assigned() {
    let base = ("base.pkl", "open module base\n\na = 1\n");
    let (text, place) = failure(&[("main.pkl", "amends \"base.pkl\"\n\na = 2\nb = 3\n"), base]);
    assert!(text.contains("Cannot find property `b`"), "{text}");
    assert_eq!(place, Some(("main.pkl".to_string(), 4, 1)));
    fails_at(
        "class Server {\n  port = 1\n}\n\nserver = new Server {\n  prot = 2\n}\n",
        "prot",
        6,
        3,
    );
}

#[test]
fn a_fixed_property_is_located_where_it_is_assigned() {
    let base = ("base.pkl", "open module base\n\nfixed a = 1\n");
    let (text, place) = failure(&[("main.pkl", "amends \"base.pkl\"\n\na = 2\n"), base]);
    assert!(text.contains("fixed property `a`"), "{text}");
    assert_eq!(place, Some(("main.pkl".to_string(), 3, 1)));
}

#[test]
fn an_annotation_that_is_no_annotation_class_is_located() {
    fails_at(
        "class NotOne {}\n\n@NotOne\na = 1\n",
        "Expected an annotation class",
        3,
        2,
    );
}

#[test]
fn a_generator_that_cannot_iterate_is_located() {
    fails_at(
        "a = new Listing {\n  for (x in true) {\n    x\n  }\n}\n",
        "Cannot iterate over",
        2,
        13,
    );
}

/// The error of `main.pkl` reading `lib.f()` is in `lib.pkl`.
#[track_caller]
fn fails_in_function(lib: &str, message: &str, line: usize, column: usize) {
    let main = "import \"lib.pkl\"\n\nresult = lib.f()\n";
    let (text, place) = failure(&[("main.pkl", main), ("lib.pkl", lib)]);
    assert!(text.contains(message), "{text}");
    assert_eq!(place, Some(("lib.pkl".to_string(), line, column)), "{text}");
}

#[test]
fn a_result_of_the_wrong_type_is_located_in_the_function() {
    fails_in_function(
        "module lib\n\nfunction f(): Int = 1.toString()\n",
        "Expected value of type `Int`",
        3,
        21,
    );
}

#[test]
fn a_mistyped_member_of_a_collection_a_function_makes_is_located_in_the_function() {
    fails_in_function(
        "module lib\n\nfunction f(): Listing<Int> = new Listing { \"bad\" }\n",
        "Expected value of type `Int`",
        3,
        30,
    );
    fails_in_function(
        "module lib\n\nfunction f() = new Listing { \"bad\" } as Listing<Int>\n",
        "Expected value of type `Int`",
        3,
        16,
    );
    fails_in_function(
        "module lib\n\nfunction f() = new Listing<Int> { \"bad\" }\n",
        "Expected value of type `Int`",
        3,
        16,
    );
}

#[test]
fn an_import_expression_that_fails_is_located_where_it_is_written() {
    fails_in_function(
        "module lib\n\nfunction f() = import*(\"{a{b}}.pkl\")\n",
        "Invalid glob pattern",
        3,
        16,
    );
}

#[test]
fn an_argument_of_the_wrong_type_is_located_at_the_call() {
    fails_at(
        "function f(x: Int) = x\n\na = f(\"b\")\n",
        "Expected value of type `Int`",
        3,
        5,
    );
}

#[test]
fn a_mistyped_member_of_an_argument_is_located_at_the_call() {
    fails_in_function(
        "module lib\n\nfunction f() = takes(new Listing { \"bad\" })\n\nfunction takes(xs: Listing<Int>) = xs.first\n",
        "Expected value of type `Int`",
        3,
        16,
    );
    // The innermost call, also after an argument that is a call itself.
    fails_in_function(
        "module lib\n\nfunction f() = id(\n  takes(id(new Listing { \"bad\" })))\n\nfunction id(x) = x\n\nfunction takes(xs: Listing<Int>) = xs.first\n",
        "Expected value of type `Int`",
        4,
        3,
    );
}

#[test]
fn amending_a_failed_member_in_a_generator_keeps_its_place() {
    // `p` is not rendered, so only `r` reports the failure.
    fails_at(
        "hidden p {\n  a = throw(\"boom\")\n}\n\nr = (p) {\n  when (true) {\n    a { y = 1 }\n  }\n}\n",
        "boom",
        2,
        7,
    );
}

#[test]
fn a_value_that_a_when_generator_assigns_is_located_at_its_assignment() {
    fails_at(
        "class C {\n  x: Int = 1\n}\n\ny = new C {\n  when (true) {\n    x = \"bad\"\n  }\n}\n",
        "Expected value of type `Int`",
        7,
        5,
    );
    // Of several branches, in the one that ran.
    fails_at(
        "class C {\n  x: Int = 1\n}\n\ny = new C {\n  when (true) {\n    x = \"bad\"\n  } else {\n    x = 2\n  }\n}\n",
        "Expected value of type `Int`",
        7,
        5,
    );
}

#[test]
fn a_local_of_the_wrong_type_is_located_where_it_is_declared() {
    fails_at(
        "local x: String = 1\n\ny = x\n",
        "Expected value of type `String`",
        1,
        7,
    );
    fails_at(
        "y {\n  local x: String = 1\n  z = x\n}\n",
        "Expected value of type `String`",
        2,
        9,
    );
}

#[test]
fn a_constraint_that_is_no_boolean_is_located() {
    fails_at(
        "typealias T = Int(this + 1)\n\nx: T = 1\n",
        "Expected value of type `Boolean` or `Function`",
        1,
        19,
    );
}

#[test]
fn an_annotation_that_reflection_cannot_instantiate_is_located() {
    fails_at(
        "import \"pkl:reflect\"\n\nabstract class A extends Annotation {}\n\n@A\nclass C {}\n\nx = reflect.Class(C).annotations\n",
        "abstract",
        5,
        2,
    );
}

#[test]
fn a_local_that_is_evaluated_again_is_located_where_it_is_declared() {
    // The literal `new` has no place of its own.
    fails_at(
        "abstract class A {}\n\ny {\n  local x = new A {}\n  z = x\n}\n",
        "abstract",
        4,
        9,
    );
}

#[test]
fn an_abstract_property_without_a_value_is_located() {
    let base = "abstract module base\n\nabstract a: Int\n";
    let (text, place) = failure(&[
        ("main.pkl", "extends \"base.pkl\"\n\nabstract b: Int\n"),
        ("base.pkl", base),
    ]);
    assert!(text.contains("abstract"), "{text}");
    assert_eq!(place.map(|(_, line, _)| line), Some(3), "{text}");
}

#[test]
fn a_value_from_a_generator_that_stays_one_is_located_at_the_generator() {
    // A typed local keeps the generator, whose value is checked when the
    // object is amended.
    fails_at(
        "class C { x: Int = 1; z: Int = 1 }\nc = new C {\n  when (true) {\n    local k: Int = 1\n    x = \"bad\"\n  }\n}\ny = (c) { z = 3 }\n",
        "Expected value of type `Int`",
        5,
        5,
    );
    // One that assigns nothing is not where the value is from.
    fails_at(
        "class C { x: Int = 1; z: Int = 1 }\nc = new C {}\ny = (c) {\n  x = \"bad\"\n  when (false) {\n    local k: Int = 1\n    x = 2\n  }\n}\n",
        "Expected value of type `Int`",
        4,
        3,
    );
}

#[test]
fn a_condition_that_is_no_boolean_is_located_at_the_condition() {
    fails_at(
        "class C { x: Int = 1 }\ny = new C {\n  when (1) {\n    x = 2\n  }\n}\n",
        "Boolean",
        3,
        9,
    );
}

#[test]
fn a_default_that_reads_a_member_without_a_value_is_located_at_that_member() {
    fails_at(
        "class C {\n  m: Int\n  n = m\n}\n\ny = new C {}.n\n",
        "Tried to read property `m`",
        2,
        3,
    );
}

#[test]
fn an_inherited_abstract_property_without_a_value_is_located() {
    let (text, place) = failure(&[
        ("main.pkl", "extends \"base.pkl\"\n\nb = 1\n"),
        ("base.pkl", "abstract module base\n\nabstract a: Int\n"),
    ]);
    assert!(text.contains("must be assigned a value"), "{text}");
    assert_eq!(place, Some(("base.pkl".to_string(), 3, 10)));
}

#[test]
fn a_mistyped_member_of_a_local_is_located_at_the_local() {
    let message = "Expected value of type `Int`";
    fails_at(
        "local xs: Listing<Int> = new Listing { \"bad\" }\n\ny = xs[0]\n",
        message,
        1,
        7,
    );
    fails_at(
        "y {\n  local xs: Listing<Int> = new Listing { \"bad\" }\n  z = xs[0]\n}\n",
        message,
        2,
        9,
    );
}

#[test]
fn a_constraint_that_cannot_be_called_is_located() {
    fails_at("typealias T = Int(() -> true)\n\nx: T = 1\n", "", 1, 19);
}

#[test]
fn a_generator_that_did_not_run_is_not_blamed() {
    let bad = "class C { x: Int = 1; z: Int = 1 }\nc = new C {\n  when (true) {\n    local k: Int = 1\n    x = \"bad\"\n  }\n}\nlocal on = false\n";
    for amended in [
        // One that stays a generator, and one that becomes a property.
        "y = (c) {\n  when (on) {\n    local k: Int = 1\n    x = 2\n  }\n}\n",
        "y = (c) {\n  when (on) {\n    x = 2\n  }\n}\n",
        "y = (c) {\n  when (super.z == 2) {\n    x = 2\n  }\n}\n",
        "y = (c) {\n  when (!on) {\n    when (on) {\n      x = 2\n    }\n  }\n}\n",
    ] {
        fails_at(
            &format!("{bad}{amended}"),
            "Expected value of type `Int`",
            5,
            5,
        );
    }
    // The base's own generator that did not run.
    fails_at(
        "class C { x: Int = 1; z: Int = 1 }\nlocal on = false\nc = new C {\n  when (!on) {\n    local k: Int = 1\n    x = \"bad\"\n  }\n  when (on) {\n    local k: Int = 1\n    x = 2\n  }\n}\ny = (c) { z = 3 }\n",
        "Expected value of type `Int`",
        6,
        5,
    );
}

#[test]
fn a_generator_whose_condition_reads_around_it_is_blamed_only_when_it_ran() {
    let class = "class C { hidden h: Int = 1; x: Int = 1; z: Int = 1 }\nc = new C {\n  when (true) {\n    local k: Int = 1\n    x = \"bad\"\n  }\n}\n";
    for amended in [
        // A local of the object that the amendment is in.
        "o {\n  local on = false\n  y = (c) {\n    when (on) {\n      local k: Int = 1\n      x = 2\n    }\n  }\n}\n",
        // A hidden member of the object that is amended.
        "y = (c) {\n  when (super.h == 2) {\n    local k: Int = 1\n    x = 2\n  }\n}\n",
    ] {
        fails_at(
            &format!("{class}{amended}"),
            "Expected value of type `Int`",
            5,
            5,
        );
    }
}

#[test]
fn another_instance_from_the_same_generator_does_not_change_the_place() {
    // `child` runs the other branch of the same generator before `x` of the
    // object around it is checked.
    for local in ["local k: Int = 1", ""] {
        fails_at(
            &format!(
                "class C {{ x: Int = 1; child: Any = null; z: Int = 1 }}\nlocal c = new C {{}}\nfunction f(on) = (c) {{\n  when (on) {{\n    {local}\n    x = \"bad\"\n  }} else {{\n    {local}\n    x = 2\n  }}\n  child = if (on) f(false) else null\n}}\ny = (f(true)) {{ z = 3 }}\n"
            ),
            "Expected value of type `Int`",
            6,
            5,
        );
    }
}

#[test]
fn an_inherited_generator_that_did_not_run_is_not_blamed() {
    // `x` fails once `z` is 2. The generator, by then part of the base, left
    // it alone.
    for body in [
        "local k: Int = 1\n    x = 3",
        "x = 3",
        "when (true) {\n      x = 3\n    }",
    ] {
        fails_at(
            &format!(
                "class C {{\n  x: Int = if (z == 1) 1 else \"bad\"\n  z: Int = 1\n}}\nb = new C {{}}\nc = (b) {{\n  when (false) {{\n    {body}\n  }}\n}}\ny = (c) {{ z = 2 }}\n"
            ),
            "Expected value of type `Int`",
            2,
            3,
        );
    }
}

#[test]
fn generators_of_several_amendments_that_did_not_run_are_not_blamed() {
    let base = "class C {\n  x: Int = if (z == 1) 1 else \"bad\"\n  z: Int = 1\n}\nb = new C {}\n";
    let amended = "c = (b) {\n  when (false) {\n    x = 3\n  }\n}\nd = (c) {\n  when (false) {\n    x = 4\n  }\n}\ne = (d) {\n  when (false) {\n    x = 5\n  }\n}\n";
    let message = "Expected value of type `Int`";
    fails_at(
        &format!("{base}{amended}y = (e) {{ z = 2 }}\n"),
        message,
        2,
        3,
    );
    // The amendment that changes `z` has a generator of its own.
    fails_at(
        &format!("{base}{amended}y = (e) {{\n  z = 2\n  when (false) {{\n    x = 6\n  }}\n}}\n"),
        message,
        2,
        3,
    );
    // The one in the middle ran.
    fails_at(
        "class C {\n  x: Int = 1\n  z: Int = 1\n}\nlocal on = true\nb = new C {}\nc = (b) {\n  when (on) {\n    x = if (z == 1) 3 else \"bad\"\n  }\n}\nd = (c) {\n  when (!on) {\n    x = 4\n  }\n}\ny = (d) { z = 2 }\n",
        message,
        9,
        5,
    );
}

#[test]
fn a_generator_that_reads_a_local_an_amendment_shadows_is_blamed_only_when_it_ran() {
    // The value the generator gives is wrapped to keep reading the first `n`.
    for (on, line, column) in [("false", 2, 3), ("true", 9, 5)] {
        fails_at(
            &format!(
                "class C {{\n  x: Int = if (w == 1) 1 else \"bad\"\n  w: Int = 1\n}}\nb = new C {{}}\nc = (b) {{\n  local n = 3\n  when ({on}) {{\n    x = if (w == 1) n else \"bad\"\n  }}\n}}\nd = (c) {{\n  local n = 9\n  w = 1\n}}\ny = (d) {{ w = 2 }}\n"
            ),
            "Expected value of type `Int`",
            line,
            column,
        );
    }
}
