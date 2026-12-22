use super::*;
use wezterm_attention::identity::PaneAddress;
use wezterm_attention::lifecycle::{clear_user_review, set_user_review};
use wezterm_attention::records::session_index_path;

const SESSION: &str = "resumed-review";

fn start(provider: &str, source: &str) -> ProviderEvent {
    if provider == "pi" {
        event(
            provider,
            "session_start",
            SESSION,
            json!({"start_source": source}),
        )
    } else {
        event(provider, "SessionStart", SESSION, json!({"source": source}))
    }
}

fn agy_first_prompt() -> ProviderEvent {
    event("agy", "PreInvocation", SESSION, json!({"invocationNum": 0}))
}

fn review_for(root: &Path, address: &PaneAddress, owner: &str) -> PathBuf {
    let hash = wezterm_attention::protocol::sha256_hex(owner.as_bytes());
    pane_dir(root, address)
        .join("reviews")
        .join(format!("{hash}.json"))
}

fn user_review(root: &Path, address: &PaneAddress) -> PathBuf {
    review_for(root, address, "user")
}

fn pane_review(root: &Path, setup: &Setup) -> PathBuf {
    user_review(root, &pane_address(&setup.env).unwrap().0)
}

fn bound_source(provider: &str) -> (Setup, PaneAddress) {
    let source = Setup::claimed();
    source.apply(&start(provider, "startup"), &mono_ns(200));
    let address = pane_address(&source.env).unwrap().0;
    let root = state_root(&source.env).unwrap();
    let launch = &source.env["WEZTERM_ATTENTION_LAUNCH_ID"];
    set_user_review(&root, &address, launch).unwrap();
    (source, address)
}

fn destination(source: &Setup) -> Setup {
    let mut dst = Setup::new();
    dst.env.insert(
        "WEZTERM_ATTENTION_DIR".into(),
        source.env["WEZTERM_ATTENTION_DIR"].clone(),
    );
    dst.clock.unix = "00000000022345678900";
    dst.claim();
    dst
}

fn end_server(source: &mut Setup) {
    source._socket.take();
    fs::remove_file(&source.env["WEZTERM_UNIX_SOCKET"]).unwrap();
}

#[test]
fn a_resumed_session_carries_only_the_user_review_after_server_loss() {
    let cases = [
        ("claude", "claude", start("claude", "resume")),
        ("codex", "codex", start("codex", "resume")),
        ("pi resume", "pi", start("pi", "resume")),
        ("pi startup", "pi", start("pi", "startup")),
        ("agy", "agy", agy_first_prompt()),
    ];
    for (name, provider, resume) in cases {
        let (mut source, old_address) = bound_source(provider);
        apply_mark_review(&source.env, "another-owner").unwrap();
        let dst = destination(&source);
        let root = state_root(&source.env).unwrap();
        end_server(&mut source);
        let resumed = dst.apply(&resume, &mono_ns(300));
        assert_eq!(resumed.disposition, "applied", "{name}");
        let new_address = pane_address(&dst.env).unwrap().0;
        assert!(!user_review(&root, &old_address).exists(), "{name}");
        assert!(user_review(&root, &new_address).is_file(), "{name}");
        assert!(
            review_for(&root, &old_address, "another-owner").is_file(),
            "{name}"
        );
        let answer = mark_clear::plugin_reader_answer(&dst, "user_review");
        assert_eq!(answer, "user_review=true", "{name}");
        clear_user_review(&root, &new_address).unwrap();
        dst.apply(&resume, &mono_ns(400));
        assert!(
            !user_review(&root, &new_address).exists(),
            "{name}: clear must survive retry"
        );
    }
}

#[test]
fn resume_does_not_carry_user_review_when_preconditions_fail() {
    use std::os::unix::fs::PermissionsExt;
    type Prep = fn(&mut Setup, &PaneAddress, &Path);
    let noop: Prep = |_, _, _| {};
    let resume = || start("claude", "resume");
    let other_session = event(
        "claude",
        "SessionStart",
        "another-session",
        json!({"source": "startup"}),
    );
    let cases: [(&str, ProviderEvent, bool, Prep); _] = [
        ("live server", resume(), false, noop),
        ("same address", resume(), false, noop),
        ("another session", other_session, true, noop),
        (
            "startup without a complete index",
            start("claude", "startup"),
            true,
            |_, _, root| fs::remove_file(session_index_path(root)).unwrap(),
        ),
        ("missing history", resume(), true, |_, old, root| {
            fs::remove_dir_all(pane_dir(root, old)).unwrap();
        }),
        ("changed selection", resume(), true, |s, _, _| {
            let ev = event(
                "claude",
                "SessionStart",
                "replacement-session",
                json!({"source":"clear"}),
            );
            s.apply(&ev, &mono_ns(300));
        }),
        ("future schema", resume(), true, |_, old, root| {
            patch_raw_json_file(&user_review(root, old), |v| v["schema"] = json!(999));
        }),
        ("live socket chmod", resume(), false, |s, _, _| {
            let sock = &s.env["WEZTERM_UNIX_SOCKET"];
            fs::set_permissions(sock, fs::Permissions::from_mode(0o600)).unwrap();
        }),
        ("newer unflagged", resume(), true, |s, _, _| {
            let mut mid = destination(s);
            mid.apply(&start("claude", "startup"), &mono_ns(300));
            end_server(&mut mid);
        }),
        ("source cleared", resume(), true, |_, old, root| {
            clear_user_review(root, old).unwrap();
        }),
    ];
    for (name, ev, end_src, prep) in cases {
        let (mut source, old_address) = bound_source("claude");
        let root = state_root(&source.env).unwrap();
        let src_path = user_review(&root, &old_address);
        prep(&mut source, &old_address, &root);
        let before = src_path.exists().then(|| fs::read(&src_path).unwrap());
        let mut dst = (name != "same address").then(|| destination(&source));
        if name == "newer unflagged" {
            dst.as_mut().unwrap().clock.unix = "00000000032345678900";
        }
        if end_src {
            end_server(&mut source);
        }
        if let Some(dst) = dst {
            dst.apply(&ev, &mono_ns(400));
            assert!(!pane_review(&root, &dst).exists(), "{name}");
        } else {
            source.apply(&ev, &mono_ns(400));
        }
        match before {
            Some(bytes) => assert_eq!(fs::read(&src_path).unwrap(), bytes, "{name}"),
            None => assert!(!src_path.exists(), "{name}"),
        }
    }
}

#[test]
fn an_agy_first_prompt_reports_a_carry_that_could_not_be_read() {
    let (mut source, old_address) = bound_source("agy");
    let dst = destination(&source);
    let root = state_root(&source.env).unwrap();
    let flag = user_review(&root, &old_address);
    patch_raw_json_file(&flag, |v| v["schema"] = json!(999));
    end_server(&mut source);
    let result = dst.apply(&agy_first_prompt(), &mono_ns(300));
    assert_eq!(result.disposition, "applied");
    let diagnostic = result.diagnostic.expect("the carry's diagnostic");
    assert_eq!(
        diagnostic.context.get("facet"),
        Some(&json!("review_carry")),
        "{diagnostic:?}"
    );
    assert!(flag.is_file());
    assert!(!pane_review(&root, &dst).exists());
}

#[test]
fn an_unreadable_index_entry_still_finds_the_flag() {
    let (mut source, old_address) = bound_source("pi");
    let dst = destination(&source);
    let root = state_root(&source.env).unwrap();
    let sessions = session_index_path(&root).parent().unwrap().to_owned();
    let mut broken = 0;
    for dir in fs::read_dir(&sessions).unwrap().map(|e| e.unwrap().path()) {
        if !dir.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()) {
            if entry.extension().is_some_and(|ext| ext == "json") {
                fs::write(&entry, b"{").unwrap();
                broken += 1;
            }
        }
    }
    assert_eq!(broken, 1);
    end_server(&mut source);
    dst.apply(&start("pi", "startup"), &mono_ns(300));
    assert!(!user_review(&root, &old_address).exists());
    assert!(pane_review(&root, &dst).is_file());
}

#[test]
fn a_dead_pane_without_a_flag_is_not_waited_on() {
    let (mut source, old_address) = bound_source("pi");
    let dst = destination(&source);
    let root = state_root(&source.env).unwrap();
    clear_user_review(&root, &old_address).unwrap();
    end_server(&mut source);
    let claim_lock = pane_dir(&root, &old_address).join(".claim.lock");
    let applied = with_lock(&claim_lock, Duration::from_secs(1), || {
        Ok(dst.apply(&start("pi", "startup"), &mono_ns(300)))
    })
    .unwrap();
    assert_eq!(applied.disposition, "applied");
}

#[test]
fn competing_resumes_receive_one_user_flag() {
    let (mut source, old_address) = bound_source("claude");
    let (first, second) = (destination(&source), destination(&source));
    let root = state_root(&source.env).unwrap();
    end_server(&mut source);
    let barrier = std::sync::Barrier::new(2);
    let b = &barrier;
    std::thread::scope(|scope| {
        for dst in [&first, &second] {
            scope.spawn(move || {
                b.wait();
                dst.apply(&start("claude", "resume"), &mono_ns(300));
            });
        }
    });
    let count = [&first, &second]
        .iter()
        .filter(|s| pane_review(&root, s).exists())
        .count();
    assert_eq!(count, 1);
    assert!(!user_review(&root, &old_address).exists());
}

#[test]
fn replacing_a_server_at_the_same_socket_path_carries_review() {
    let (mut source, old_address) = bound_source("claude");
    let old_listener = source._socket.take().unwrap();
    let socket = source.env["WEZTERM_UNIX_SOCKET"].clone();
    fs::remove_file(&socket).unwrap();
    let mut dst = Setup::new();
    dst._socket = Some(UnixListener::bind(&socket).unwrap());
    dst.env.insert("WEZTERM_UNIX_SOCKET".into(), socket);
    dst.env.insert(
        "WEZTERM_ATTENTION_DIR".into(),
        source.env["WEZTERM_ATTENTION_DIR"].clone(),
    );
    dst.clock.unix = "00000000022345678900";
    dst.claim();
    let new_address = pane_address(&dst.env).unwrap().0;
    assert_eq!(old_address.realm_id, new_address.realm_id);
    assert_ne!(old_address.incarnation_id, new_address.incarnation_id);
    drop(old_listener);
    dst.apply(&start("claude", "resume"), &mono_ns(300));
    let root = state_root(&source.env).unwrap();
    assert!(!user_review(&root, &old_address).exists());
    assert!(user_review(&root, &new_address).is_file());
}
