//! A mark with a time limit, sent again with the same content while it is
//! still shown, renews it: the stored event stays and the limit starts again.
//! Sent again after the limit ran out, it is a new event.

use super::*;
use crate::mark_clear::{launch_activity_path, rust_activity};
use wezterm_attention::query::RecordAvailability;

const FIRST_WRITTEN: &str = "00000000012345678900";
const TEN_SECONDS_LATER: &str = "00000000022345678900";
const TWENTY_SECONDS_LATER: &str = "00000000032345678900";
const THIRTY_ONE_SECONDS_LATER: &str = "00000000043345678900";
const FORTY_SECONDS_LATER: &str = "00000000052345678900";

fn mark(
    setup: &Setup,
    state: &str,
    ttl_ms: Option<u64>,
    observation: &str,
    written_at: &str,
) -> wezterm_attention::lifecycle::LifecycleResult {
    apply_mark_activity(
        &setup.env,
        state,
        "manual",
        None,
        None,
        ttl_ms,
        observation,
        written_at,
    )
    .expect("mark applies")
}

fn activity(setup: &Setup) -> Value {
    serde_json::from_slice(&fs::read(launch_activity_path(setup)).expect("activity record"))
        .expect("activity json")
}

const FIRST_OBS: &str = "00000000000000000200";
const SECOND_OBS: &str = "00000000000000000300";

#[test]
fn marks_with_and_without_a_time_limit_renew_replace_or_skip() {
    let (ttl, ten_s, after_ttl) = (Some(30_000), TEN_SECONDS_LATER, THIRTY_ONE_SECONDS_LATER);
    // (name, state, ttl_ms, second_written_at, expected_disposition)
    let cases = [
        ("thinking renews", "thinking", ttl, ten_s, "renewed"),
        ("thinking expires", "thinking", ttl, after_ttl, "applied"),
        ("thinking no ttl", "thinking", None, ten_s, "skipped"),
        ("stop renews", "stop", ttl, ten_s, "renewed"),
        ("stop expires", "stop", ttl, after_ttl, "applied"),
    ];
    for (name, state, ttl_ms, written_at, expected) in cases {
        let setup = Setup::claimed();
        let first = mark(&setup, state, ttl_ms, FIRST_OBS, FIRST_WRITTEN);
        assert_eq!(first.disposition, "applied", "{name}");
        let before = activity(&setup);
        let second = mark(&setup, state, ttl_ms, SECOND_OBS, written_at);
        assert_eq!(second.disposition, expected, "{name}");
        let stored = activity(&setup);
        if expected == "skipped" {
            assert_eq!(stored, before, "{name}");
            continue;
        }
        let renewed = expected == "renewed";
        assert_eq!(second.event_id == first.event_id, renewed, "{name}");
        let want_id = if renewed { &first } else { &second }
            .event_id
            .as_deref()
            .unwrap();
        let want_obs = if renewed { FIRST_OBS } else { SECOND_OBS };
        assert_eq!(stored["event_id"], want_id, "{name}");
        assert_eq!(stored["observed_mono_ns"], want_obs, "{name}");
        assert_eq!(stored["written_at_unix_ns"], written_at, "{name}");
    }
}

#[test]
fn a_renewed_mark_is_still_present_after_the_first_limit() {
    let mut setup = Setup::claimed();
    let ttl = Some(30_000);
    mark(&setup, "thinking", ttl, FIRST_OBS, FIRST_WRITTEN);
    let renewed = mark(&setup, "thinking", ttl, SECOND_OBS, TWENTY_SECONDS_LATER);
    assert_eq!(renewed.disposition, "renewed");
    setup.clock = FixedClock {
        monotonic: "00000000000000000400",
        unix: FORTY_SECONDS_LATER,
    };
    assert_eq!(rust_activity(&setup).0, RecordAvailability::Present);
}
