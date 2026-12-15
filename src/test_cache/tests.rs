use super::*;
use serde_json::json;
use std::fs;

fn fixture(root: &Path, env: &str, scheduling: &Value) -> ActionKey {
    let root = &root.canonicalize().unwrap();
    let unit: TestUnit = toml::from_str(
        r#"
id = "fixture"
runner = "command"
cacheable = true
inputs = ["data"]
build_inputs = ["generated"]
executables = ["source/runner"]
spawns = ["build/child"]
environment = ["ALLOWED"]
"#,
    )
    .unwrap();
    let build = root.join("build");
    let invocation = serde_json::from_value(json!({
        "id": "fixture", "argv": [root.join("runner"), format!("--build={}", build.display())],
        "working_directory": root, "timeout_seconds": 5, "fixtures": {"setup": ["prepare"]},
        "scheduling": scheduling
    }))
    .unwrap();
    let platform = PlatformKey::from_probe(
        br#"{
        "os":"macos","os_build":"24G84","arch":"arm64","toolchain":"llvm",
        "device":"vm","simulator":"device","gpu":"gpu","runner_image_digest":null,
        "properties":{"model":"example"}
    }"#,
        &unit,
    )
    .unwrap();
    let environment = BTreeMap::from([
        ("ALLOWED", env),
        ("OUTSIDE", if scheduling.is_null() { "one" } else { "two" }),
    ]);
    key_for_unit(
        root,
        &build,
        &unit,
        invocation,
        platform,
        &["data", "runner"],
        |name| environment.get(name).map(|value| (*value).into()),
    )
    .unwrap()
}

fn checkout() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("build")).unwrap();
    for path in ["data", "runner", "build/child", "build/generated"] {
        fs::write(dir.path().join(path), "old").unwrap();
    }
    dir
}

#[test]
fn every_action_field_changes_digest_and_explains_itself() {
    fn all_covered(value: &Value) -> bool {
        match value {
            Value::Object(fields) => fields.values().all(all_covered),
            _ => false,
        }
    }
    let dir = checkout();
    let key = fixture(dir.path(), "old", &Value::Null);
    let original = serde_json::to_value(&key).unwrap();
    let mut cases = vec![
        ("key_schema", json!("v2")),
        ("command.unit_id", json!("other")),
        ("command.runner", json!("ctest")),
        ("command.argv", json!(["other"])),
        ("command.environment.ALLOWED", json!("other")),
        ("command.working_directory", json!("build")),
        ("command.timeout_seconds", json!(10)),
        ("command.fixtures.setup", json!(["other"])),
        ("input_root.digest", json!("other")),
        ("platform.os", json!("linux")),
        ("platform.os_build", json!("24G90")),
        ("platform.arch", json!("x86_64")),
        ("platform.toolchain", json!("gcc")),
        ("platform.runner_image_digest", json!("other")),
        ("platform.device", Value::Null),
        ("platform.simulator", Value::Null),
        ("platform.gpu", Value::Null),
        ("platform.properties.model", json!("other")),
    ];
    for path in key.input_root.files.keys() {
        cases.push((path, json!("other")));
    }
    let mut covered = original.clone();
    for (field, replacement) in cases {
        let pointer = if field.contains('/') {
            format!("/input_root/files/{}", field.replace('/', "~1"))
        } else {
            format!("/{}", field.replace('.', "/"))
        };
        let mut mutated = original.clone();
        *mutated.pointer_mut(&pointer).unwrap() = replacement;
        let (parent, leaf) = pointer.rsplit_once('/').unwrap();
        covered
            .pointer_mut(parent)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(&leaf.replace("~1", "/"));
        let candidate: ActionKey = serde_json::from_value(mutated).unwrap();
        assert_ne!(
            candidate.digest(),
            key.digest(),
            "{field} missing from digest"
        );
        let expected = if field.contains('/') {
            format!("input_root: {field}")
        } else {
            field.to_owned()
        };
        assert_eq!(
            candidate
                .differences(&key)
                .into_iter()
                .map(|change| change.component)
                .collect::<Vec<_>>(),
            [expected]
        );
    }
    assert!(
        all_covered(&covered),
        "action field has no test case: {covered}"
    );
}

#[test]
fn declared_working_tree_bytes_change_the_key() {
    let dir = checkout();
    let root = dir.path();
    let before = fixture(root, "same", &Value::Null);
    for (path, name) in [
        ("data", "source/data"),
        ("runner", "source/runner"),
        ("build/child", "build/child"),
        ("build/generated", "build/generated"),
    ] {
        fs::write(root.join(path), "uncommitted edit").unwrap();
        let after = fixture(root, "same", &Value::Null);
        assert_ne!(before.digest(), after.digest());
        assert_eq!(
            after.differences(&before)[0].component,
            format!("input_root: {name}")
        );
        assert_eq!(after.differences(&before).len(), 1);
        fs::write(root.join(path), "old").unwrap();
    }
}

#[test]
fn renamed_checkout_undeclared_input_and_scheduling_have_the_same_key() {
    let one = checkout();
    let two = checkout();
    fs::write(two.path().join("undeclared"), "other").unwrap();
    let before = fixture(one.path(), "same", &Value::Null);
    let after = fixture(
        two.path(),
        "same",
        &json!({"resource_lock":["gpu"],"labels":["fast"],"cost":2,"processors":2}),
    );
    assert_eq!(before.digest(), after.digest());
    let changed = fixture(two.path(), "changed", &Value::Null);
    assert_eq!(
        changed.differences(&before)[0].component,
        "command.environment.ALLOWED"
    );
    assert_ne!(before.digest(), changed.digest());
}

#[test]
fn unknown_policy_field_names_the_error() {
    let error = TestConfig::parse(b"schema = 'shipyard-test-config/v1'\nunits = []\nextra = true")
        .unwrap_err();
    assert!(
        error.contains("unknown field") && error.contains("extra"),
        "{error}"
    );
}
