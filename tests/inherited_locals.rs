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
