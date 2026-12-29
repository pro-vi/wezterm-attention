//! What every turn follower shares, whatever its provider: the turn ends it
//! records come from no hook, and each is a turn end the manifest declares.

use super::self_claim::{apply_as, install, start, stored_claim};
use super::*;
use std::path::Path;
use wezterm_attention::lifecycle::LifecycleResult;
use wezterm_attention::protocol::manifest;
use wezterm_attention::turn_follower::{
    FOLLOWER_SOURCES, FollowRequest, Followed, FollowedTurn, FollowerLock, TakenTurn, follow_turn,
    take_turn,
};

pub(super) const POLL: Duration = Duration::from_millis(10);

/// The follower reads the clock after the hooks that set up its turn.
pub(super) const FOLLOW_CLOCK: FixedClock = FixedClock {
    monotonic: "00000000000000000900",
    unix: "00000000099999999900",
};

pub(super) fn apply_named(
    setup: &Setup,
    event: &ProviderEvent,
    observation: &str,
) -> LifecycleResult {
    apply_as(setup, &setup.naming(AGENT_PID), event, observation)
}

pub(super) fn start_session(setup: &Setup, provider: &str, session: &str) -> LifecycleResult {
    setup.claim();
    apply_named(setup, &start(provider, session), "00000000000000000200")
}

/// Apply a hook from the named agent. A hook that repeats the standing badge
/// can be skipped.
pub(super) fn apply_hook(
    setup: &Setup,
    provider: &str,
    session: &str,
    name: &str,
    payload: Value,
    observation: &str,
) -> LifecycleResult {
    let result = apply_named(setup, &event(provider, name, session, payload), observation);
    assert!(
        ["applied", "skipped"].contains(&result.disposition.as_str()),
        "{name}: {result:?}"
    );
    result
}

/// Assemble the expected host and pane identity independently of the request
/// the hook produced.
pub(super) fn expected_request(setup: &Setup, session: &str, turn: FollowedTurn) -> FollowRequest {
    let agent = setup.processes.facts(AGENT_PID);
    FollowRequest {
        address: pane_address(&setup.env).expect("address").0,
        launch_id: setup.env["WEZTERM_ATTENTION_LAUNCH_ID"].clone(),
        session_id: session.to_owned(),
        host_pid: AGENT_PID,
        host_started_sec: agent.start.seconds,
        host_started_usec: agent.start.microseconds,
        host_boot_session_id: BOOT_SESSION.to_owned(),
        host_pid_namespace: None,
        turn,
    }
}

/// Observations of one kind in the lifecycle file, when the file is readable.
pub(super) fn observations_of_kind(binding: &Path, kind: &str) -> Vec<Value> {
    let Ok(bytes) = fs::read(binding.join("lifecycle.json")) else {
        return Vec::new();
    };
    let snapshot: Value = serde_json::from_slice(&bytes).expect("lifecycle JSON");
    snapshot["pools"]["general"]["observations"]
        .as_array()
        .expect("observations")
        .iter()
        .filter(|item| item["kind"] == kind)
        .cloned()
        .collect()
}

pub(super) fn reuse_host_pid(setup: &Setup) {
    setup
        .processes
        .change(AGENT_PID, |agent| agent.start.microseconds += 1);
}

pub(super) fn end_binding(setup: &Setup, provider: &str, session: &str) {
    let end = event(provider, "SessionEnd", session, json!({"reason":"other"}));
    apply_named(setup, &end, "00000000000000000500");
}

pub(super) fn replace_launch(setup: &Setup) {
    let mut claim = stored_claim(setup).expect("claim");
    claim["launch_id"] = json!("00000000-0000-4000-8000-000000000999");
    install(setup, &claim);
}

pub(super) fn follower_lock(setup: &Setup, provider: &str, session: &str) -> PathBuf {
    let launch = &setup.env["WEZTERM_ATTENTION_LAUNCH_ID"];
    wezterm_attention::records::turn_follower_lock(
        &state_root(&setup.env).expect("state root"),
        &pane_address(&setup.env).expect("address").0,
        launch,
        &binding_id(provider, session, launch),
    )
}

#[track_caller]
pub(super) fn hold_follower_lock(path: &Path, turn: &str) -> FollowerLock {
    let TakenTurn::Taken(held) = take_turn(path, turn, POLL).expect("lock") else {
        panic!("expected the follower lock to be free for {turn}");
    };
    held
}

/// The follower request the latest admitted hook made.
pub(super) fn last_request(setup: &Setup) -> FollowRequest {
    setup
        .followers
        .started
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("the hook asked for a follower")
}

/// Run the follower to its end, or to the first end it records.
pub(super) fn follow_every(setup: &Setup, request: &FollowRequest, poll: Duration) -> Followed {
    follow_through(setup, request, poll, 1)
}

/// Run the follower to its end, or to the `ends`th end it records. One that
/// would wait for ever, as a follower that misses an end does, is stopped by
/// its host exiting, and the test fails.
pub(super) fn follow_through(
    setup: &Setup,
    request: &FollowRequest,
    poll: Duration,
    ends: usize,
) -> Followed {
    let (sent, received) = std::sync::mpsc::channel();
    let mut left = ends;
    let mut recorded = || {
        left -= 1;
        if left == 0 {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    };
    thread::scope(|scope| {
        let recorded = &mut recorded;
        scope.spawn(move || {
            let ports = setup.ports();
            let _ = sent.send(follow_turn(request, &setup.env, &ports, poll, recorded));
        });
        match received.recv_timeout(Duration::from_secs(5)) {
            Ok(result) => result.expect("the follower runs"),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("the follower thread panicked");
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                setup.processes.set(AGENT_PID, ProcessRead::Gone);
                let _ = received.recv();
                panic!("the follower did not finish within 5 s");
            }
        }
    })
}

pub(super) fn recorded(followed: &Followed) -> &str {
    let Followed::Recorded(result) = followed else {
        panic!("the follower recorded nothing: {followed:?}");
    };
    result.disposition.as_str()
}

pub(super) mod real {
    use super::super::host_facet::real_processes::{Pane, followers};
    use super::*;

    /// Wait for the real prompt hook to close its pipe. The follower it
    /// starts must still run, in a process group of its own.
    pub(in super::super) fn start_follower(
        pane: &mut Pane,
        provider: &str,
        start_input: &str,
        prompt_input: &str,
        before_hooks: &str,
    ) -> i32 {
        fs::write(
            pane.dir().join("agent.sh"),
            format!(
                concat!(
                    "{before_hooks}",
                    "sh -c 'WEZTERM_ATTENTION_HOST_PID=$PPID exec \"$ATTENTION\" ",
                    "hooks event {provider} SessionStart --strict --debug' ",
                    "< \"$OUT/{start_input}\" > \"$OUT/start.out\" 2> \"$OUT/start.err\"\n",
                    "echo $? > \"$OUT/start.status\"\n",
                    "sh -c 'WEZTERM_ATTENTION_HOST_PID=$PPID exec \"$ATTENTION\" ",
                    "hooks event {provider} UserPromptSubmit --strict --debug' ",
                    "< \"$OUT/{prompt_input}\" 2>&1 | cat > \"$OUT/prompt.out\"\n",
                    "echo $$ > \"$OUT/agent.tmp\" && mv \"$OUT/agent.tmp\" \"$OUT/agent.pid\"\n",
                    "sleep 60\n",
                ),
                before_hooks = before_hooks,
                provider = provider,
                start_input = start_input,
                prompt_input = prompt_input,
            ),
        )
        .unwrap();
        pane.start_shell("sh \"$OUT/agent.sh\"", None);
        let agent = pane.agent();
        let directory = pane.dir();
        let running = followers(directory);
        assert_eq!(
            running.len(),
            1,
            "{running:?}; prompt hook: {}",
            fs::read_to_string(directory.join("prompt.out")).unwrap_or_default()
        );
        let (pid, group) = running[0];
        assert_eq!(pid, group, "the follower leads its own process group");
        agent
    }

    pub(in super::super) fn binding_in(pane: &Pane, provider: &str) -> PathBuf {
        let claim = pane.claim();
        let launch = claim["launch_id"].as_str().unwrap();
        let env: BTreeMap<String, String> = pane.env().into_iter().collect();
        wezterm_attention::records::binding_dir(
            &state_root(&env).unwrap(),
            &pane_address(&env).unwrap().0,
            launch,
            &binding_id(provider, "real", launch),
        )
    }
}

#[test]
fn follower_sources_are_not_native_hooks() {
    let protocol = manifest().expect("manifest");
    for (provider, source) in FOLLOWER_SOURCES {
        let name = provider.as_str();
        assert!(
            !protocol.native_hooks[name].contains_key(source),
            "{name} declares {source} as a hook"
        );
        let parsed = parse_provider_event(
            name,
            source,
            &payload(name, source, "s", json!({})),
            &BTreeMap::new(),
        );
        assert_eq!(parsed.action, ProviderAction::Ignored, "{name}: {parsed:?}");
        assert!(parsed.observation.is_none(), "{name}");
    }
}

#[test]
fn follower_sources_are_turn_end_sources() {
    let protocol = manifest().expect("manifest");
    for (provider, source) in FOLLOWER_SOURCES {
        let name = provider.as_str();
        for (table, sources) in [
            ("turn_end_sources", &protocol.turn_end_sources),
            ("lifecycle_sources", &protocol.lifecycle_sources),
        ] {
            assert!(
                sources[name].values().any(|events| events.contains(source)),
                "{table} has no {name} kind from {source}"
            );
        }
    }
}
