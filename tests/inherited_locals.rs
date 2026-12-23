//! A module's `local` members stay in that module: a module that amends or
//! extends it cannot name them, while the base's own members keep reading
//! them.

#![cfg(feature = "native-io")]

fn eval(dir_name: &str, files: &[(&str, &str)]) -> Result<serde_json::Value, String> {
    let dir = std::env::temp_dir().join(format!(
        "pklr-inherited-locals-{dir_name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (name, source) in files {
        std::fs::write(dir.join(name), source).unwrap();
    }
    let result = pklr::eval_to_json(&dir.join("child.pkl")).map_err(|error| error.to_string());
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn fails(dir_name: &str, base: &str, child: &str) -> String {
    match eval(dir_name, &[("Base.pkl", base), ("child.pkl", child)]) {
        Ok(value) => panic!("expected an error, got {value}"),
        Err(error) => error,
    }
}

fn evals(dir_name: &str, base: &str, child: &str) -> serde_json::Value {
    eval(dir_name, &[("Base.pkl", base), ("child.pkl", child)]).expect("evaluation failed")
}

const AMENDED: &str = "local class C { a = 1 }\n\
    local typealias A = Int\n\
    local x = 1\n\
    local function f() = 1\n\
    target: Any = null\n";

const EXTENDED: &str = "open module Base\n\
    local class C { a = 1 }\n\
    local typealias A = Int\n\
    local x = 1\n\
    local function f() = 1\n";

#[test]
fn amending_module_cannot_instantiate_a_local_class() {
    let error = fails(
        "amend-new",
        AMENDED,
        "amends \"Base.pkl\"\ntarget = new C {}\n",
    );
    assert!(error.contains("Cannot find type `C`."), "{error}");
}

#[test]
fn amending_module_cannot_name_a_local_class_as_a_type() {
    let error = fails(
        "amend-is",
        AMENDED,
        "amends \"Base.pkl\"\ntarget = 1 is C\n",
    );
    assert!(error.contains("Cannot find type `C`."), "{error}");
    let error = fails(
        "amend-annotation",
        AMENDED,
        "amends \"Base.pkl\"\nlocal y: C? = null\ntarget = y\n",
    );
    assert!(error.contains("Cannot find type `C`."), "{error}");
}

#[test]
fn amending_module_cannot_read_a_local_class_as_a_value() {
    let error = fails("amend-value", AMENDED, "amends \"Base.pkl\"\ntarget = C\n");
    assert!(error.contains("Cannot find property `C`"), "{error}");
}

#[test]
fn amending_module_cannot_name_a_local_type_alias() {
    let error = fails(
        "amend-alias",
        AMENDED,
        "amends \"Base.pkl\"\nlocal y: A = 1\ntarget = y\n",
    );
    assert!(error.contains("Cannot find type `A`."), "{error}");
}

#[test]
fn amending_module_cannot_read_a_local_property_or_method() {
    let error = fails("amend-prop", AMENDED, "amends \"Base.pkl\"\ntarget = x\n");
    assert!(error.contains("Cannot find property `x`."), "{error}");
    let error = fails(
        "amend-method",
        AMENDED,
        "amends \"Base.pkl\"\ntarget = f()\n",
    );
    assert!(error.contains("`f`"), "{error}");
}

#[test]
fn extending_module_cannot_use_local_members() {
    for (name, body, missing) in [
        ("ext-new", "t = new C {}", "Cannot find type `C`."),
        (
            "ext-alias",
            "local y: A = 1\nt = y",
            "Cannot find type `A`.",
        ),
        ("ext-prop", "t = x", "Cannot find property `x`."),
        ("ext-method", "t = f()", "`f`"),
    ] {
        let error = fails(name, EXTENDED, &format!("extends \"Base.pkl\"\n{body}\n"));
        assert!(error.contains(missing), "{name}: {error}");
    }
}

#[test]
fn a_local_class_stays_out_of_reach_two_modules_down() {
    let error = match eval(
        "grandchild",
        &[
            (
                "Grand.pkl",
                "local class C {}\nlocal x = 1\ntarget: Any = null\n",
            ),
            ("Base.pkl", "amends \"Grand.pkl\"\n"),
            ("child.pkl", "amends \"Base.pkl\"\ntarget = new C {}\n"),
        ],
    ) {
        Ok(value) => panic!("expected an error, got {value}"),
        Err(error) => error,
    };
    assert!(error.contains("Cannot find type `C`."), "{error}");
}

#[test]
fn a_local_class_is_no_member_of_its_own_module() {
    let value = eval(
        "own-member",
        &[("child.pkl", "local class C { a = 1 }\nt = module.C\n")],
    );
    let error = value.expect_err("module.C should not resolve");
    assert!(error.contains("Cannot find property `C`"), "{error}");
}

#[test]
fn base_members_keep_reading_their_locals() {
    let value = evals(
        "base-reads",
        "local x = 1\n\
         local function double(n) = n * 2\n\
         local class C { a = 1 }\n\
         local typealias Positive = Int(this > 0)\n\
         s = 5\n\
         sum = x + s\n\
         doubled = double(s)\n\
         obj: C = new C {}\n\
         checked: Positive = s\n",
        "amends \"Base.pkl\"\ns = 10\nobj { a = 2 }\n",
    );
    assert_eq!(
        value,
        serde_json::json!({
            "s": 10,
            "sum": 11,
            "doubled": 20,
            "obj": {"a": 2},
            "checked": 10,
        })
    );
}

#[test]
fn extended_base_members_keep_reading_their_locals() {
    let value = evals(
        "ext-base-reads",
        "open module Base\nlocal x = 1\ns = 2\nt = x + s\nlocal class C { a = 1 }\nobj: Any = new C {}\n",
        "extends \"Base.pkl\"\ns = 3\n",
    );
    assert_eq!(value, serde_json::json!({"s": 3, "t": 4, "obj": {"a": 1}}));
}

#[test]
fn inherited_class_and_method_keep_reading_base_locals() {
    let value = evals(
        "inherited-class",
        "local class A { v = 1 }\n\
         class B { a: A = new A {} }\n\
         local function f() = 1\n\
         function g() = f() + 1\n\
         t: Any = null\n\
         u: Any = null\n",
        "amends \"Base.pkl\"\nt = new B {}\nu = g()\n",
    );
    assert_eq!(value, serde_json::json!({"t": {"a": {"v": 1}}, "u": 2}));
}

#[test]
fn child_local_of_the_same_name_does_not_change_base_members() {
    let value = evals(
        "child-shadow",
        "local x = 1\nt = x\nu: Any = null\n",
        "amends \"Base.pkl\"\nlocal x = 2\nu = x\n",
    );
    assert_eq!(value, serde_json::json!({"t": 1, "u": 2}));
}

#[test]
fn new_of_an_unknown_type_fails() {
    let value = eval("new-unknown", &[("child.pkl", "t = new Nope {}\n")]);
    let error = value.expect_err("new Nope should fail");
    assert!(error.contains("Cannot find type `Nope`."), "{error}");
}

#[test]
fn an_override_is_checked_against_a_base_local_type_alias() {
    let error = fails(
        "override-alias",
        "local typealias A = Int\nx: A = 1\n",
        "amends \"Base.pkl\"\nx = \"wrong\"\n",
    );
    assert!(error.contains("but got type `String`"), "{error}");
    let error = fails(
        "override-alias-ext",
        "open module Base\nlocal typealias A = Int\nx: A = 1\n",
        "extends \"Base.pkl\"\nx = \"wrong\"\n",
    );
    assert!(error.contains("but got type `String`"), "{error}");
    let value = evals(
        "override-alias-ok",
        "local typealias A = Int\nx: A = 1\n",
        "amends \"Base.pkl\"\nx = 2\n",
    );
    assert_eq!(value, serde_json::json!({"x": 2}));
}

#[test]
fn an_override_two_modules_down_is_checked_against_a_local_type_alias() {
    let error = match eval(
        "override-alias-grand",
        &[
            ("Grand.pkl", "local typealias A = Int\nx: A = 1\n"),
            ("Base.pkl", "amends \"Grand.pkl\"\n"),
            ("child.pkl", "amends \"Base.pkl\"\nx = \"wrong\"\n"),
        ],
    ) {
        Ok(value) => panic!("expected an error, got {value}"),
        Err(error) => error,
    };
    assert!(error.contains("but got type `String`"), "{error}");
}

#[test]
fn a_nearer_public_alias_wins_over_a_farther_local_one() {
    let grand = "open module Grand\nlocal typealias A = String\n";
    let base = "open module Base\nextends \"Grand.pkl\"\ntypealias A = Int\nx: A = 1\n";
    let value = eval(
        "nearer-public-ok",
        &[
            ("Grand.pkl", grand),
            ("Base.pkl", base),
            ("child.pkl", "amends \"Base.pkl\"\nx = 2\n"),
        ],
    )
    .expect("evaluation failed");
    assert_eq!(value, serde_json::json!({"x": 2}));
    let error = match eval(
        "nearer-public-bad",
        &[
            ("Grand.pkl", grand),
            ("Base.pkl", base),
            ("child.pkl", "amends \"Base.pkl\"\nx = \"bad\"\n"),
        ],
    ) {
        Ok(value) => panic!("expected an error, got {value}"),
        Err(error) => error,
    };
    assert!(error.contains("but got type `String`"), "{error}");
}

#[test]
fn a_builtin_name_does_not_hide_a_farther_local_alias() {
    let value = eval(
        "builtin-name",
        &[
            (
                "Grand.pkl",
                "open module Grand\nlocal typealias Duration = Int\nx: Duration = 1\n",
            ),
            ("Base.pkl", "open module Base\nextends \"Grand.pkl\"\n"),
            ("child.pkl", "amends \"Base.pkl\"\nx = 2\n"),
        ],
    )
    .expect("evaluation failed");
    assert_eq!(value, serde_json::json!({"x": 2}));
}

#[test]
fn amended_base_local_property_with_default_reads_amended_value() {
    let value = evals(
        "local-prop-default",
        "name: String = \"default\"\n\
         local copy: String = name\n\
         result = new Dynamic { value = copy }\n",
        "amends \"Base.pkl\"\nname = \"set\"\n",
    );
    assert_eq!(
        value,
        serde_json::json!({"name": "set", "result": {"value": "set"}})
    );
}

#[test]
fn amended_base_local_function_reads_amended_value() {
    let value = evals(
        "local-fn-default",
        "name: String = \"default\"\n\
         local function copy(): String = name\n\
         result = new Dynamic { value = copy() }\n",
        "amends \"Base.pkl\"\nname = \"set\"\n",
    );
    assert_eq!(
        value,
        serde_json::json!({"name": "set", "result": {"value": "set"}})
    );
}

#[test]
fn amended_base_local_property_without_default_reads_amended_value() {
    let value = evals(
        "local-prop-no-default",
        "name: String\n\
         local copy: String = name\n\
         result = new Dynamic { value = copy }\n",
        "amends \"Base.pkl\"\nname = \"set\"\n",
    );
    assert_eq!(
        value,
        serde_json::json!({"name": "set", "result": {"value": "set"}})
    );
}

#[test]
fn amended_base_chained_and_forward_locals_read_amended_value() {
    let value = evals(
        "local-chained-forward",
        "name: String\n\
         local b = a + \"!\"\n\
         local a = name\n\
         result = b\n",
        "amends \"Base.pkl\"\nname = \"set\"\n",
    );
    assert_eq!(value, serde_json::json!({"name": "set", "result": "set!"}));
}

#[test]
fn child_local_same_name_does_not_shadow_base_late_local() {
    let value = evals(
        "local-same-name-late",
        "name: String = \"default\"\n\
         local prefix = \"B:\"\n\
         local x = prefix + name\n\
         base_res = x\n\
         child_res: String = \"\"\n",
        "amends \"Base.pkl\"\n\
         name = \"set\"\n\
         local prefix = \"C:\"\n\
         local x = \"child_local\"\n\
         child_res = x\n",
    );
    assert_eq!(
        value,
        serde_json::json!({
            "name": "set",
            "base_res": "B:set",
            "child_res": "child_local",
        })
    );
}

#[test]
fn three_level_amends_keeps_each_modules_late_locals() {
    let value = eval(
        "three-level-late-locals",
        &[
            (
                "Grand.pkl",
                "name: String\n\
                 local copy = name + \"_g\"\n\
                 grand_res = copy\n\
                 mid_res: String = \"\"\n",
            ),
            (
                "Mid.pkl",
                "amends \"Grand.pkl\"\n\
                 local copy = name + \"_m\"\n\
                 mid_res = copy\n",
            ),
            ("child.pkl", "amends \"Mid.pkl\"\nname = \"final\"\n"),
        ],
    )
    .expect("evaluation failed");
    assert_eq!(
        value,
        serde_json::json!({
            "name": "final",
            "grand_res": "final_g",
            "mid_res": "final_m",
        })
    );
}

#[test]
fn amended_base_public_method_calling_local_function_reads_amended_value() {
    let value = evals(
        "pub-fn-calls-local-fn",
        "name: String = \"default\"\n\
         local function f(s) = name + s\n\
         function g() = f(\"!\")\n\
         res: String = \"\"\n",
        "amends \"Base.pkl\"\nname = \"set\"\nres = g()\n",
    );
    assert_eq!(value, serde_json::json!({"name": "set", "res": "set!"}));
}

#[test]
fn amended_base_local_reads_this_and_module_and_local_class() {
    let value = evals(
        "local-this-module-class",
        "name: String = \"default\"\n\
         local class Box { v: String }\n\
         local a = this.name\n\
         local b = module.name\n\
         local boxed = new Box { v = name }\n\
         res = new Dynamic { x = a; y = b; z = boxed.v }\n",
        "amends \"Base.pkl\"\nname = \"set\"\n",
    );
    assert_eq!(
        value,
        serde_json::json!({
            "name": "set",
            "res": {"x": "set", "y": "set", "z": "set"},
        })
    );
}

#[test]
fn amended_base_constraint_reading_late_local_uses_amended_value() {
    let base = "name: String = \"default\"\n\
                local expected = name + \"!\"\n\
                checked: Dynamic(this.v == expected) = new { v = expected }\n";
    let value = evals(
        "constraint-late-local-ok",
        base,
        "amends \"Base.pkl\"\nname = \"set\"\n",
    );
    assert_eq!(
        value,
        serde_json::json!({"name": "set", "checked": {"v": "set!"}})
    );
    let error = fails(
        "constraint-late-local-fail",
        base,
        "amends \"Base.pkl\"\nname = \"set\"\nchecked = new { v = \"default!\" }\n",
    );
    assert!(error.contains("violated"), "{error}");
}

#[test]
fn amended_base_local_is_not_shadowed_by_inner_object_property() {
    let value = evals(
        "inner-obj-shadow",
        "name: String = \"default\"\n\
         local copy = name\n\
         result = new Dynamic {\n\
           name = \"inner\"\n\
           value = copy\n\
         }\n",
        "amends \"Base.pkl\"\nname = \"set\"\n",
    );
    assert_eq!(
        value,
        serde_json::json!({
            "name": "set",
            "result": {"name": "inner", "value": "set"},
        })
    );
}

#[test]
fn child_local_shadowing_public_property_does_not_affect_base_late_local() {
    let value = evals(
        "child-local-shadows-public",
        "name: String = \"default\"\n\
         local copy = name\n\
         res = copy\n",
        "amends \"Base.pkl\"\nlocal name = \"local_name\"\n",
    );
    assert_eq!(
        value,
        serde_json::json!({"name": "default", "res": "default"})
    );
}

#[test]
fn extended_base_local_reads_overridden_value() {
    let value = evals(
        "extends-late-local",
        "open module Base\n\
         name: String = \"default\"\n\
         local copy = name\n\
         res = copy\n",
        "extends \"Base.pkl\"\nname = \"set\"\n",
    );
    assert_eq!(value, serde_json::json!({"name": "set", "res": "set"}));
}

#[test]
fn unused_failing_base_local_does_not_fail_amending_module() {
    let value = evals(
        "unused-failing-local",
        "local bad: String = throw(\"boom\")\n\
         name: String = \"default\"\n\
         res = name\n",
        "amends \"Base.pkl\"\nname = \"set\"\n",
    );
    assert_eq!(value, serde_json::json!({"name": "set", "res": "set"}));
}

#[test]
fn narrowed_import_of_amended_module_evaluates_late_local_dependencies() {
    let value = eval(
        "narrowed-import-late-local",
        &[
            (
                "Base.pkl",
                "name: String = \"default\"\n\
                 local copy = name\n\
                 result = copy\n",
            ),
            ("Mid.pkl", "amends \"Base.pkl\"\nname = \"set\"\n"),
            ("child.pkl", "import \"Mid.pkl\"\nx = Mid.result\n"),
        ],
    )
    .expect("evaluation failed");
    assert_eq!(value, serde_json::json!({"x": "set"}));
}

#[test]
fn constraint_reading_late_local_with_this_uses_module_as_receiver() {
    let base = "name: String = \"default\"\n\
                local expected = this.name + \"!\"\n\
                checked: Dynamic(this.v == expected) = new { v = expected }\n";
    let value = evals(
        "constraint-this-local-ok",
        base,
        "amends \"Base.pkl\"\nname = \"set\"\nchecked = new { v = \"set!\" }\n",
    );
    assert_eq!(
        value,
        serde_json::json!({"name": "set", "checked": {"v": "set!"}})
    );
    let error = fails(
        "constraint-this-local-fail",
        base,
        "amends \"Base.pkl\"\nname = \"set\"\nchecked = new { v = \"default!\" }\n",
    );
    assert!(error.contains("violated"), "{error}");
}

#[test]
fn super_reading_local_function_captures_forward_late_local() {
    let value = eval(
        "super-local-fn-forward",
        &[
            (
                "Grand.pkl",
                "name: String = \"grand\"\nres: String = \"\"\n",
            ),
            (
                "Mid.pkl",
                "amends \"Grand.pkl\"\n\
                 local function combine() = super.name + \":\" + later\n\
                 local later = name\n\
                 res = combine()\n",
            ),
            ("child.pkl", "amends \"Mid.pkl\"\nname = \"final\"\n"),
        ],
    )
    .expect("evaluation failed");
    assert_eq!(
        value,
        serde_json::json!({"name": "final", "res": "grand:final"})
    );
}

#[test]
fn undefined_base_local_does_not_resolve_child_only_local() {
    let error = fails(
        "undef-base-local-no-child-leak",
        "name: String = \"default\"\n\
         local copy = bogus\n\
         res = copy\n",
        "amends \"Base.pkl\"\nlocal bogus = \"from_child\"\n",
    );
    assert!(error.contains("Cannot find property"), "{error}");
}

#[test]
fn bare_field_in_inherited_constraint_with_late_local_checks_receiver() {
    let base = "name: String = \"default\"\n\
                local expected = name\n\
                checked: Dynamic(v == expected) = new { v = name }\n";
    let value = evals(
        "bare-field-constraint-ok",
        base,
        "amends \"Base.pkl\"\nname = \"set\"\nchecked = new { v = \"set\" }\n",
    );
    assert_eq!(
        value,
        serde_json::json!({"name": "set", "checked": {"v": "set"}})
    );
    let error = fails(
        "bare-field-constraint-fail",
        base,
        "amends \"Base.pkl\"\nname = \"set\"\nchecked = new { v = \"wrong\" }\n",
    );
    assert!(error.contains("violated"), "{error}");
}

#[test]
fn aliased_and_recursive_late_local_functions_work() {
    let value = evals(
        "aliased-and-recursive-late-fn",
        "name: String\n\
         local function f() = suffix\n\
         local alias = () -> f()\n\
         local suffix = name\n\
         local function count(n) = if (n <= 0) name else count(n - 1) + \"!\"\n\
         local function even(n) = if (n == 0) name + \":even\" else odd(n - 1)\n\
         local function odd(n) = if (n == 0) name + \":odd\" else even(n - 1)\n\
         res = alias.apply()\n\
         rec = count(8)\n\
         par = even(8)\n",
        "amends \"Base.pkl\"\n\
         name = \"set\"\n\
         local function count(n) = \"child\"\n\
         local function odd(n) = \"child\"\n",
    );
    assert_eq!(
        value,
        serde_json::json!({
            "name": "set",
            "res": "set",
            "rec": "set!!!!!!!!",
            "par": "set:even",
        })
    );
}

#[test]
fn failed_static_base_local_still_shadows_child_local() {
    let error = fails(
        "failed-static-local-shadows-child",
        "flag = false\n\
         local bad = throw(\"boom\")\n\
         local copy = if (flag) bad else \"ok\"\n\
         result = copy\n",
        "amends \"Base.pkl\"\nflag = true\nlocal bad = \"child\"\n",
    );
    assert!(error.contains("boom"), "{error}");
}

#[test]
fn sibling_and_recursive_late_local_functions_do_not_capture_caller_params_or_peer_errors() {
    let value = evals(
        "late-fn-param-and-error-isolation",
        "name: String = \"default\"\n\
         local suffix = \"!\"\n\
         local bad = throw(\"boom\")\n\
         local function g() = name + suffix\n\
         local function f(suffix) = g()\n\
         local function even(n, suffix) = if (n == 0) name + suffix else odd(n - 1)\n\
         local function odd(n) = if (n == 0) name + suffix else even(n - 1, \"?\")\n\
         local function safe(n) = if (n == 0) name else unsafe(n - 1)\n\
         local function unsafe(n) = if (n == 0) bad else safe(n - 1)\n\
         sibling = f(\"?\")\n\
         cyclic = even(1, \"?\")\n\
         isolated = safe(0)\n",
        "amends \"Base.pkl\"\nname = \"set\"\n",
    );
    assert_eq!(
        value,
        serde_json::json!({
            "name": "set",
            "sibling": "set!",
            "cyclic": "set!",
            "isolated": "set",
        })
    );
}

#[test]
fn constraint_late_local_reads_module_length_not_checked_receiver_length() {
    let base = "length = 3\n\
                local expected = length\n\
                checked: Dynamic(this.v == expected) = new { v = length }\n";
    let value = evals(
        "constraint-module-length-ok",
        base,
        "amends \"Base.pkl\"\nchecked = new { v = 3 }\n",
    );
    assert_eq!(value, serde_json::json!({"length": 3, "checked": {"v": 3}}));
    let error = fails(
        "constraint-module-length-fail",
        base,
        "amends \"Base.pkl\"\nchecked = new { v = 1 }\n",
    );
    assert!(error.contains("violated"), "{error}");
}

#[test]
fn late_local_lambda_type_annotation_is_checked() {
    let value = evals(
        "late-local-lambda-type-check",
        "import \"pkl:test\"\n\
         name = \"base\"\n\
         local f: Int = () -> name\n\
         res = test.catchOrNull(() -> f)\n",
        "amends \"Base.pkl\"\nname = \"set\"\n",
    );
    let res = value.get("res").and_then(|v| v.as_str());
    assert!(
        res.is_some_and(|msg| msg.contains("Expected value of type `Int`")),
        "expected type error string, got {value}"
    );
}

#[test]
fn late_local_non_lambda_evaluates_in_dependency_order_for_catch_or_null() {
    let value = evals(
        "late-local-dep-order-catch",
        "import \"pkl:test\"\n\
         name = \"base\"\n\
         local a = test.catchOrNull(() -> b)\n\
         local b = name\n\
         result = a ?? \"ok\"\n",
        "amends \"Base.pkl\"\nname = \"set\"\n",
    );
    assert_eq!(value, serde_json::json!({"name": "set", "result": "ok"}));
}

#[test]
fn narrowed_import_tracks_dependency_through_local_module_alias() {
    let value = eval(
        "narrowed-local-module-alias",
        &[
            (
                "Base.pkl",
                "name: String = \"default\"\n\
                 local `module` = this\n\
                 result = `module`.name\n",
            ),
            ("Mid.pkl", "amends \"Base.pkl\"\nname = \"set\"\n"),
            ("child.pkl", "import \"Mid.pkl\"\nx = Mid.result\n"),
        ],
    )
    .expect("evaluation failed");
    assert_eq!(value, serde_json::json!({"x": "set"}));
}

#[test]
fn typed_body_amendment_in_mid_module_keeps_late_locals() {
    let value = eval(
        "typed-body-late-local",
        &[
            ("Grand.pkl", "name: String = \"base\"\nobj: Dynamic\n"),
            (
                "Mid.pkl",
                "amends \"Grand.pkl\"\nlocal copy = name\nobj { name = \"inner\"; v = copy }\n",
            ),
            ("child.pkl", "amends \"Mid.pkl\"\nname = \"set\"\n"),
        ],
    )
    .expect("evaluation failed");
    assert_eq!(
        value,
        serde_json::json!({"name": "set", "obj": {"name": "inner", "v": "set"}})
    );
}

#[test]
fn explicit_throw_in_late_local_type_annotation_is_reported() {
    let error = fails(
        "late-local-type-ann-throw",
        "flag = false\n\
         local expected: Int(if (flag) throw(\"boom\") else true) = if (flag) 2 else 1\n\
         checked: Dynamic(this.v == expected) = new { v = 1 }\n",
        "amends \"Base.pkl\"\nflag = true\nchecked = new { v = 2 }\n",
    );
    assert!(error.contains("boom"), "{error}");
}

#[test]
fn nullable_and_invalid_union_body_amendments_keep_union_semantics() {
    let value = eval(
        "nullable-union-body-late-local",
        &[
            (
                "Grand.pkl",
                "name: String = \"base\"\nobj: (Dynamic|Int)?\n",
            ),
            (
                "Mid.pkl",
                "amends \"Grand.pkl\"\nlocal copy = name\nobj { name = \"inner\"; v = copy }\n",
            ),
            ("child.pkl", "amends \"Mid.pkl\"\nname = \"set\"\n"),
        ],
    )
    .expect("evaluation failed");
    assert_eq!(
        value,
        serde_json::json!({"name": "set", "obj": {"name": "inner", "v": "set"}})
    );

    let error = eval(
        "invalid-union-body-late-local",
        &[
            (
                "Grand.pkl",
                "name: String = \"base\"\nobj: Dynamic|String\n",
            ),
            (
                "Mid.pkl",
                "amends \"Grand.pkl\"\nlocal copy = name\nobj { v = copy }\n",
            ),
            ("child.pkl", "amends \"Mid.pkl\"\nname = \"set\"\n"),
        ],
    )
    .expect_err("non-nullable union without default must fail");
    assert!(
        error.contains("no selected default")
            || error.contains("undefined")
            || error.contains("Cannot"),
        "{error}"
    );
}

#[test]
fn late_local_function_type_annotation_dependencies_and_sibling_poison() {
    let value = evals(
        "late-local-fn-ann-dep",
        "n = 3\n\
         local expected = n\n\
         local f: Function0<Int>(expected == 3) = () -> n\n\
         result = f.apply()\n",
        "amends \"Base.pkl\"\n",
    );
    assert_eq!(value, serde_json::json!({"n": 3, "result": 3}));

    let error = fails(
        "late-local-fn-sibling-poison",
        "name = \"base\"\n\
         local f: Int = () -> name\n\
         local function g() = f.apply()\n\
         res = g()\n",
        "amends \"Base.pkl\"\nlocal function f() = \"child\"\n",
    );
    assert!(error.contains("Expected value of type `Int`"), "{error}");
}

#[test]
fn catch_or_null_of_late_local_function_waits_for_lambda_binding() {
    let value = evals(
        "catch-or-null-waits-for-lambda",
        "import \"pkl:test\"\n\
         name = \"base\"\n\
         local y = name\n\
         local a = test.catchOrNull(() -> f())\n\
         local function f() = y\n\
         result = a ?? \"ok\"\n",
        "amends \"Base.pkl\"\nname = \"set\"\n",
    );
    assert_eq!(value, serde_json::json!({"name": "set", "result": "ok"}));
}

#[test]
fn union_body_amendment_with_nested_locals_and_later_layer_composes_without_duplication() {
    let value = eval(
        "union-body-multi-layer-compose",
        &[
            (
                "Grand.pkl",
                "name: String = \"base\"\nobj: (Dynamic|Int)?\n",
            ),
            (
                "Mid.pkl",
                "amends \"Grand.pkl\"\n\
                 local prefix = \"p:\"\n\
                 local copy = prefix + name\n\
                 obj { items { copy } }\n",
            ),
            (
                "Third.pkl",
                "amends \"Mid.pkl\"\n\
                 local prefix = \"child_p:\"\n\
                 obj { items { \"two\" } }\n",
            ),
            (
                "Fourth.pkl",
                "amends \"Third.pkl\"\n\
                 obj { items { \"three\" } }\n",
            ),
            ("child.pkl", "amends \"Fourth.pkl\"\nname = \"set\"\n"),
        ],
    )
    .expect("evaluation failed");
    assert_eq!(
        value,
        serde_json::json!({"name": "set", "obj": {"items": ["p:set", "two", "three"]}})
    );
}
