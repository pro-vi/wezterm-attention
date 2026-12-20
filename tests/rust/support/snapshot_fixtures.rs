//! The lifecycle examples shared with the Lua and Python readers.
use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde_json::{Map, Value};

fn step_mut<'a>(value: &'a mut Value, part: &str) -> &'a mut Value {
    if value.is_array() {
        let index: usize = part.parse().expect("array path step must be an index");
        &mut value.as_array_mut().unwrap()[index]
    } else {
        value
            .as_object_mut()
            .expect("path parent must be an object or array")
            .entry(part)
            .or_insert_with(|| Value::Object(Map::new()))
    }
}

fn set_path(root: &mut Value, dotted: &str, replacement: Value) {
    let mut parts = dotted.split('.');
    let last = parts.next_back().expect("empty path");
    let mut cursor = root;
    for part in parts {
        cursor = step_mut(cursor, part);
    }
    if cursor.is_array() {
        let index: usize = last.parse().expect("array path step must be an index");
        cursor.as_array_mut().unwrap()[index] = replacement;
    } else {
        cursor
            .as_object_mut()
            .expect("assign target must be an object or array")
            .insert(last.to_owned(), replacement);
    }
}

fn remove_path(root: &mut Value, dotted: &str) {
    let mut parts = dotted.split('.');
    let last = parts.next_back().expect("empty path");
    let mut cursor = root;
    for part in parts {
        cursor = if cursor.is_array() {
            let index: usize = part.parse().expect("array path step must be an index");
            &mut cursor.as_array_mut().unwrap()[index]
        } else {
            cursor
                .as_object_mut()
                .expect("remove parent must be an object or array")
                .get_mut(part)
                .expect("missing parent in remove path")
        };
    }
    assert!(
        cursor
            .as_object_mut()
            .expect("remove target must be an object")
            .remove(last)
            .is_some(),
        "missing field {dotted} to remove"
    );
}

fn expand_case(
    case: &Value,
    snapshot_defaults: &Value,
    observation_defaults: &Map<String, Value>,
    by_id: &BTreeMap<String, Value>,
) -> Value {
    let mut value = if let Some(base) = case.get("base").and_then(Value::as_str) {
        assert!(
            case.get("kind").is_none()
                && case.get("schema").is_none()
                && case.get("provider").is_none()
                && case.get("requests").is_none()
                && case.get("general").is_none(),
            "derived case {} must not mix base with fresh snapshot fields",
            case["id"]
        );
        by_id
            .get(base)
            .unwrap_or_else(|| panic!("missing base lifecycle fixture {base}"))
            .clone()
    } else {
        let mut snapshot = snapshot_defaults.clone();
        for field in ["kind", "schema", "provider"] {
            if let Some(field_value) = case.get(field) {
                snapshot[field] = field_value.clone();
            }
        }
        for pool in ["requests", "general"] {
            if let Some(observations) = case.get(pool).and_then(Value::as_array) {
                let expanded: Vec<Value> = observations
                    .iter()
                    .map(|obs| {
                        let mut merged = observation_defaults.clone();
                        for (key, field) in obs.as_object().expect("observation must be an object")
                        {
                            merged.insert(key.clone(), field.clone());
                        }
                        Value::Object(merged)
                    })
                    .collect();
                snapshot["pools"][pool]["observations"] = Value::Array(expanded);
            }
        }
        snapshot
    };
    if let Some(patches) = case.get("patch").and_then(Value::as_object) {
        for (dotted, replacement) in patches {
            assert!(
                !replacement.is_null(),
                "use set_null instead of null patch at {dotted}"
            );
            set_path(&mut value, dotted, replacement.clone());
        }
    }
    if let Some(removals) = case.get("remove").and_then(Value::as_array) {
        for dotted in removals {
            remove_path(
                &mut value,
                dotted.as_str().expect("remove path must be a string"),
            );
        }
    }
    if let Some(nulls) = case.get("set_null").and_then(Value::as_array) {
        for dotted in nulls {
            set_path(
                &mut value,
                dotted.as_str().expect("set_null path must be a string"),
                Value::Null,
            );
        }
    }
    value
}

pub(crate) fn all() -> &'static Value {
    static FIXTURES: OnceLock<Value> = OnceLock::new();
    FIXTURES.get_or_init(|| {
        let mut fixtures: Value =
            serde_json::from_str(include_str!("../../fixtures/lifecycle/observations.json"))
                .unwrap();
        let snapshot_defaults = fixtures["snapshot_defaults"].take();
        let Value::Object(observation_defaults) = fixtures["observation_defaults"].take() else {
            panic!("observation_defaults must be an object");
        };
        let mut by_id = BTreeMap::new();
        for case in fixtures["cases"].as_array_mut().unwrap() {
            let id = case["id"].as_str().unwrap().to_owned();
            assert!(!by_id.contains_key(&id), "duplicate lifecycle fixture {id}");
            let value = expand_case(case, &snapshot_defaults, &observation_defaults, &by_id);
            assert!(
                case.as_object_mut()
                    .unwrap()
                    .insert("value".to_owned(), value.clone())
                    .is_none(),
                "duplicate value on {id}"
            );
            by_id.insert(id, value);
        }
        fixtures
    })
}

pub(crate) fn sample(id: &str) -> &'static Value {
    let case = all()["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == id)
        .unwrap_or_else(|| panic!("missing lifecycle fixture {id}"));
    &case["value"]
}
