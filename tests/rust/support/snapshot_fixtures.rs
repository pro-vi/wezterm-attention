//! The lifecycle examples shared with the Lua and Python readers.
use std::sync::OnceLock;

use serde_json::Value;

pub(crate) fn all() -> &'static Value {
    static FIXTURES: OnceLock<Value> = OnceLock::new();
    FIXTURES.get_or_init(|| {
        let mut fixtures: Value =
            serde_json::from_str(include_str!("../../fixtures/lifecycle/observations.json"))
                .unwrap();
        let fields = fixtures["snapshot_fields"].take();
        let mut ids = std::collections::BTreeSet::new();
        for case in fixtures["cases"].as_array_mut().unwrap() {
            let id = case["id"].as_str().unwrap();
            assert!(
                ids.insert(id.to_owned()),
                "duplicate lifecycle fixture {id}"
            );
            let value = case["value"].as_object_mut().unwrap();
            for (key, field) in fields.as_object().unwrap() {
                assert!(
                    value.insert(key.clone(), field.clone()).is_none(),
                    "duplicate {key}"
                );
            }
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
