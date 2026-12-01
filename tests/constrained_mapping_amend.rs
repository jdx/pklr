//! Amending an inherited `Mapping<K, V>(constraint)` property builds its
//! entries as `V`, and the constraint is checked after the amendment.

#![cfg(feature = "native-io")]

fn eval(dir_name: &str, config: &str) -> Result<serde_json::Value, String> {
    let dir = std::env::temp_dir().join(format!(
        "pklr-constrained-mapping-{dir_name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("schema.pkl"),
        "module schema\n\nclass Item {\n  value: String\n}\n\nitems: Mapping<String, Item>(!isEmpty)\n",
    )
    .unwrap();
    std::fs::write(dir.join("config.pkl"), config).unwrap();
    let result = pklr::eval_to_json(&dir.join("config.pkl")).map_err(|error| error.to_string());
    let _ = std::fs::remove_dir_all(&dir);
    result
}

#[test]
fn amended_entries_are_typed_and_satisfy_the_constraint() {
    let value = eval(
        "ok",
        "amends \"schema.pkl\"\n\nitems {\n  [\"a\"] {\n    value = \"hello\"\n  }\n}\n",
    )
    .expect("evaluation failed");
    assert_eq!(
        value,
        serde_json::json!({"items": {"a": {"value": "hello"}}})
    );
}

#[test]
fn an_unamended_property_still_violates_the_constraint() {
    let error = eval("empty", "amends \"schema.pkl\"\n").unwrap_err();
    assert!(error.contains("!isEmpty"), "{error}");
}
