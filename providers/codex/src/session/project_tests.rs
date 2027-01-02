use super::*;

fn layer(name: Value, off: Value) -> Value {
    json!({ "name": name, "config": {}, "version": "1", "disabledReason": off })
}

fn flags() -> Value {
    layer(json!({ "type": "sessionFlags" }), Value::Null)
}

fn judged(layers: Value) -> Result<(), Doubt> {
    no_settings_count(&json!({ "config": {}, "origins": {}, "layers": layers }))
}

#[test]
fn every_known_kind_passes_and_a_project_only_when_it_is_untrusted() {
    let folder = json!({ "type": "project", "dotCodexFolder": "/p/.codex" });
    let off = json!("/p is marked as untrusted in the effective configuration.");
    let known = json!([
        flags(),
        layer(
            json!({ "type": "packagedDefaults", "file": "/d" }),
            Value::Null
        ),
        layer(
            json!({ "type": "mdm", "domain": "d", "key": "k" }),
            Value::Null
        ),
        layer(json!({ "type": "system", "file": "/s" }), Value::Null),
        layer(
            json!({ "type": "enterpriseManaged", "id": "i", "name": "n" }),
            Value::Null
        ),
        layer(json!({ "type": "user", "file": "/u" }), Value::Null),
        layer(
            json!({ "type": "legacyManagedConfigTomlFromFile", "file": "/l" }),
            Value::Null
        ),
        layer(
            json!({ "type": "legacyManagedConfigTomlFromMdm" }),
            Value::Null
        ),
        layer(folder.clone(), off.clone()),
    ]);
    assert_eq!(judged(known), Ok(()));
    let later = json!("To load project-local config, add /p as a trusted project.");
    for doubtful in [
        layer(folder.clone(), Value::Null),
        layer(folder.clone(), later),
        layer(folder, json!({ "text": "marked as untrusted" })),
        layer(json!({ "type": "project" }), off),
    ] {
        let why = format!("{doubtful}");
        assert_eq!(
            judged(json!([flags(), doubtful])),
            Err(Doubt::Counts),
            "{why}"
        );
    }
}

#[test]
fn an_answer_that_akort_does_not_understand_is_refused() {
    for damaged in [
        json!([]),
        json!(null),
        json!({}),
        json!([layer(json!({ "type": "user", "file": "/u" }), Value::Null)]),
        json!([flags(), "project"]),
        json!([flags(), null]),
        json!([flags(), layer(json!("project"), Value::Null)]),
        json!([flags(), layer(json!({ "type": 7 }), Value::Null)]),
    ] {
        let why = damaged.to_string();
        assert_eq!(judged(damaged), Err(Doubt::Counts), "{why}");
    }
    assert_eq!(no_settings_count(&Value::Null), Err(Doubt::Counts));
    let renamed = layer(
        json!({ "type": "project\nFolder", "file": "/p" }),
        Value::Null,
    );
    assert_eq!(
        judged(json!([flags(), renamed])),
        Err(Doubt::Unknown("projectFolder".into())),
        "named for the person, without anything that could pass for a line of its own"
    );
}
