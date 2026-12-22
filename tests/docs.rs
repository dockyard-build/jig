//! docs/config.md must mention every key the config schema defines.

use serde_json::Value;

fn keys(prefix: &str, node: &Value, out: &mut Vec<String>) {
    if let Some(props) = node["properties"].as_object() {
        for (k, v) in props {
            keys(&format!("{prefix}{k}."), v, out);
        }
    }
    // `agent.<name>.…`: named entries share one schema
    if node["additionalProperties"]["properties"].is_object() {
        keys(
            &format!("{prefix}<name>."),
            &node["additionalProperties"],
            out,
        );
    }
    let leaf = node["properties"].is_null() && node["additionalProperties"].is_null();
    if leaf && !prefix.is_empty() {
        out.push(prefix.trim_end_matches('.').to_string());
    }
}

#[test]
fn every_schema_key_is_documented() {
    let schema: Value = serde_json::from_str(include_str!("../schema/config.schema.json")).unwrap();
    let docs = include_str!("../docs/config.md");
    let mut all = vec![];
    keys("", &schema, &mut all);
    assert!(all.len() > 10, "schema walk found too little: {all:?}");
    let missing: Vec<_> = all
        .iter()
        .filter(|k| !docs.contains(&format!("`{k}`")))
        .collect();
    assert!(
        missing.is_empty(),
        "undocumented in docs/config.md: {missing:?}"
    );
}

#[test]
fn guard_doc_covers_every_guard_key_and_is_linked() {
    let schema: Value = serde_json::from_str(include_str!("../schema/config.schema.json")).unwrap();
    let guard = include_str!("../docs/guard.md");
    let props = schema["properties"]["guard"]["properties"]
        .as_object()
        .unwrap();
    assert!(props.len() >= 10, "guard schema keys: {:?}", props.keys());
    for k in props.keys() {
        assert!(
            guard.contains(&format!("`guard.{k}`")),
            "guard.md lacks guard.{k}"
        );
    }
    assert!(include_str!("../README.md").contains("docs/guard.md"));
}

#[test]
fn profiles_doc_covers_the_manifest_and_the_example_parses() {
    let schema: Value =
        serde_json::from_str(include_str!("../schema/template.schema.json")).unwrap();
    let doc = include_str!("../docs/profiles.md");
    for k in schema["properties"].as_object().unwrap().keys() {
        assert!(doc.contains(&format!("`{k}`")), "profiles.md lacks `{k}`");
    }
    let example = include_str!("fixtures/profile-example/jig-template.toml");
    let m = jig::scaffold::parse(example).unwrap();
    assert!(!m.questions.is_empty() && !m.steps.is_empty() && !m.files.is_empty());
    assert!(include_str!("../README.md").contains("docs/profiles.md"));
}

#[test]
fn profiles_doc_covers_the_registry_index() {
    let schema: Value =
        serde_json::from_str(include_str!("../schema/registry.schema.json")).unwrap();
    let doc = include_str!("../docs/profiles.md");
    let item = &schema["properties"]["items"]["items"]["properties"];
    for k in item.as_object().unwrap().keys() {
        assert!(
            doc.contains(&format!("`{k}`")),
            "profiles.md lacks item key `{k}`"
        );
    }
    for cmd in [
        "profile add",
        "profile ls",
        "profile show",
        "profile update",
        "profile rm",
    ] {
        assert!(doc.contains(cmd), "profiles.md lacks `{cmd}`");
    }
}

#[test]
fn providers_doc_covers_shared_providers() {
    let doc = include_str!("../docs/providers.md");
    for cmd in ["provider add", "provider update", "provider rm", "shared"] {
        assert!(doc.contains(cmd), "providers.md lacks `{cmd}`");
    }
    assert!(include_str!("../docs/trust.md").contains("provider:<kind>.<name>"));
}
