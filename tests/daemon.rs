//! End-to-end daemon test: spawn terhubd on a temp socket, push a hook event,
//! read it back, watch the poll expire a dead pane, shut down.
//!
//! Single test function: it owns TERHUB_RUNTIME_DIR for this test binary.
use std::process::{Child, Command};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use terhub::agent::{AgentState, HookEvent, Source};
use terhub::daemon::{self, Request};

/// Both tests in this binary own the same process-wide environment
/// (`TERHUB_RUNTIME_DIR` and friends), so they must never overlap. A
/// poisoned lock is reused on purpose: a panicking test must not wedge
/// the other one behind a lock nobody can take.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn env_guard() -> MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn wait_for(cond: impl Fn() -> bool, tries: u32) -> bool {
    for _ in 0..tries {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    cond()
}

struct TestDaemon {
    child: Child,
}

impl TestDaemon {
    fn start() -> Self {
        Self::start_with_stderr(std::process::Stdio::null())
    }

    fn start_with_stderr(stderr: std::process::Stdio) -> Self {
        let bin = env!("CARGO_BIN_EXE_terhubd");
        let child = Command::new(bin)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(stderr)
            .spawn()
            .expect("spawn terhubd");
        assert!(
            wait_for(daemon::daemon_alive, 100),
            "daemon did not come up"
        );
        TestDaemon { child }
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        let _ = daemon::send_request(&Request::Shutdown, Duration::from_secs(1));
        for _ in 0..50 {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                _ => std::thread::sleep(Duration::from_millis(100)),
            }
        }
        let _ = self.child.kill();
    }
}

#[test]
fn daemon_hook_snapshot_expire_shutdown() {
    let _env = env_guard();
    // Fail loudly without tmux (the backend.rs house rule): a silent
    // early return reports "passed" with zero assertions executed.
    // CI installs tmux; see .github/workflows/ci.yml.
    assert!(
        terhub::tmux::Tmux::available(),
        "tmux is required for this suite (CI installs it)"
    );
    let runtime = std::env::temp_dir().join(format!("terhubd-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&runtime);
    std::fs::create_dir_all(&runtime).unwrap();
    let data = std::env::temp_dir().join(format!("terhubd-data-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    // Point at a missing config so the daemon runs on defaults no matter
    // what the developer tuned locally (a custom poll_secs would skew the
    // expiry waits below).
    let config = std::env::temp_dir().join(format!("terhubd-cfg-{}.toml", std::process::id()));
    let _ = std::fs::remove_file(&config);
    // SAFETY: this test binary runs this single test; nothing else reads the vars.
    unsafe {
        std::env::set_var("TERHUB_RUNTIME_DIR", &runtime);
        std::env::set_var("TERHUB_DATA_DIR", &data);
        std::env::set_var("TERHUB_CONFIG", &config);
        // Hermetic tmux server for this binary, regardless of the
        // runner's environment. CI does not pre-set this, and a
        // developer's active `wez` server used to be touched by
        // these tests (the 2026-10-08/09 residual gap).
        std::env::set_var(
            terhub::tmux::SOCKET_ENV,
            format!("terhub-daemon-{}", std::process::id()),
        );
    }
    let _daemon = TestDaemon::start();

    // Bootstrap a real tmux server on this client's socket: the poll can
    // only expire stale records when `list-panes` answers, and the test
    // must never depend on the operator's ambient sessions. With
    // `TERHUB_TMUX_SOCKET` unset this is a throwaway session on the
    // default server (the backend tests already create those); set, the
    // whole run is isolated on a private socket.
    let boot = terhub::tmux::Tmux::new().unwrap();
    let boot_name = format!("terhub-daemon-{}", std::process::id());
    if boot.session_exists(&boot_name) {
        boot.kill_session(&boot_name).unwrap();
    }
    boot.new_session(&boot_name, None, None).unwrap();

    // Hook event round-trips into the snapshot.
    //
    // The pane has to be one tmux lists. A hook record for a pane the
    // poll never saw is a ghost -- a dead pane's last event, or a
    // forged one -- and the poll drops it on sight (that is the
    // documented behaviour, and `mid_poll_hook_for_unlisted_pane_is_a_ghost`
    // covers it). A fake pane id here would therefore be a race
    // against the next poll, not a deterministic round trip: the
    // ghost case below is the one that belongs in this test.
    let tmux = terhub::tmux::Tmux::new().unwrap();
    let live = tmux
        .list_all_panes()
        .unwrap_or_default()
        .into_iter()
        .find(|p| p.session == boot_name)
        .map(|p| p.id)
        .expect("the bootstrapped session has a pane");
    let ev = HookEvent {
        pane: live.clone(),
        agent: "claude".to_string(),
        state: AgentState::Waiting,
        summary: "needs input".to_string(),
        prompt: "do the thing".to_string(),
        model: String::new(),
        ctx: None,
        wake: None,
    };
    daemon::send_event(&ev, Duration::from_secs(2)).unwrap();
    let snap = daemon::fetch_snapshot(Duration::from_secs(2)).unwrap();
    let rec = snap
        .agents
        .iter()
        .find(|a| a.pane == live)
        .expect("hook record present");
    assert_eq!(rec.agent, "claude");
    assert_eq!(rec.state, AgentState::Waiting);
    assert_eq!(rec.source, Source::Hook);
    assert_eq!(rec.summary, "needs input");
    assert_eq!(rec.last_prompt, "do the thing");
    assert!(rec.last_prompt_at > 0);
    // Session-less hook records mint the bare agent handle.
    assert_eq!(rec.handle, "@claude");
    assert!(runtime.join("registry.json").is_file());
    // The transition was appended to the ledger.
    let ledger = data.join("activity.jsonl");
    assert!(ledger.is_file(), "ledger missing");
    let text = std::fs::read_to_string(&ledger).unwrap();
    assert!(text.contains(&live), "ledger lacks hook:\n{text}");
    assert!(
        text.contains("\"to\":\"waiting\""),
        "ledger lacks state:\n{text}"
    );
    // So was the prompt, as its own entry kind.
    assert!(
        text.contains("\"kind\":\"prompt\""),
        "ledger lacks prompt:\n{text}"
    );
    assert!(text.contains("do the thing"), "prompt text lost:\n{text}");

    // Manual pins round-trip on a real pane (skipped when tmux has
    // no panes at all — the daemon unit tests cover the logic).
    let pinned: Option<String> = tmux
        .list_all_panes()
        .unwrap_or_default()
        .first()
        .map(|p| p.id.clone());
    if let Some(target) = pinned.clone() {
        let me = std::process::id();
        daemon::send_request(
            &Request::Register {
                pane: target.clone(),
                agent: "myagent".to_string(),
                pid: me,
                state: AgentState::Working,
            },
            Duration::from_secs(2),
        )
        .unwrap();
        let snap = daemon::fetch_snapshot(Duration::from_secs(2)).unwrap();
        let rec = snap
            .agents
            .iter()
            .find(|a| a.pane == target)
            .expect("manual pin present");
        assert_eq!(rec.source, Source::Manual);
        assert_eq!(rec.reg_pid, me);
        assert_eq!(rec.handle, "@myagent");
    }

    // A hook event for a pane that does not exist is a ghost, and the
    // poll drops it: the daemon must not keep a dead pane's last
    // event (or a forged one) alive for the whole stale window.
    let ghost = HookEvent {
        pane: "%999999".to_string(),
        agent: "claude".to_string(),
        state: AgentState::Waiting,
        summary: "needs input".to_string(),
        prompt: String::new(),
        model: String::new(),
        ctx: None,
        wake: None,
    };
    daemon::send_event(&ghost, Duration::from_secs(2)).unwrap();
    // The poll notices %999999 is not a real pane and expires it.
    assert!(
        wait_for(
            || {
                daemon::fetch_snapshot(Duration::from_secs(2))
                    .map(|s| s.agents.iter().all(|a| a.pane != "%999999"))
                    .unwrap_or(false)
            },
            60,
        ),
        "dead pane was not expired by the poll"
    );

    // A poll ran (the expiry above proves it): the manual pin on the
    // live pane survived it, and unregister drops it.
    if let Some(target) = pinned {
        let snap = daemon::fetch_snapshot(Duration::from_secs(2)).unwrap();
        assert!(
            snap.agents.iter().any(|a| a.pane == target),
            "manual pin did not survive the poll"
        );
        let resp = daemon::send_request(
            &Request::Unregister {
                pane: target.clone(),
            },
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(resp.ok, "unregister failed: {resp:?}");
        let snap = daemon::fetch_snapshot(Duration::from_secs(2)).unwrap();
        assert!(
            snap.agents.iter().all(|a| a.pane != target),
            "unregister did not drop the pin"
        );
    }

    // Clean shutdown removes the socket. The daemon can go unresponsive
    // a moment before the file is unlinked: a ping is a 300ms request,
    // so under load it can time out while the daemon is still draining
    // the poll. Wait for the socket to actually go instead of asserting
    // on the first unresponsive answer — otherwise this asserts on a
    // race and fails for the wrong reason.
    daemon::send_request(&Request::Shutdown, Duration::from_secs(2)).unwrap();
    assert!(
        wait_for(|| !daemon::daemon_alive(), 50),
        "daemon did not stop"
    );
    assert!(
        wait_for(|| !daemon::socket_path().exists(), 50),
        "stale socket left behind"
    );

    // A hook record older than the staleness window lapses on restart: the
    // poll must not treat it as authoritative forever.
    let tmux = terhub::tmux::Tmux::new().unwrap();
    let name = format!("terhub-lapse-{}", std::process::id());
    if tmux.session_exists(&name) {
        tmux.kill_session(&name).unwrap();
    }
    tmux.new_session(&name, None, None).unwrap();
    tmux.split_window(&name).unwrap();
    let mut panes = tmux.list_panes(&name).unwrap();
    assert_eq!(panes.len(), 2);
    let pane_b = panes.pop().unwrap().id;
    let pane_a = panes.pop().unwrap().id;
    let old = terhub::agent::now_unix() - daemon::HOOK_STALE_SECS - 60;
    let mk = |pane: &str, source| terhub::agent::AgentRecord {
        pane: pane.to_string(),
        agent: "claude".to_string(),
        state: AgentState::Waiting,
        source,
        summary: "rotten".to_string(),
        session: name.clone(),
        window: "w".to_string(),
        command: "zsh".to_string(),
        updated_at: old,
        state_since: old,
        cpu_ticks: 0,
        cpu_still_since: 0,
        agent_start: 0,
        last_turn_secs: 0,
        screen_hash: 0,
        quiet_since: 0,
        last_prompt_at: 0,
        last_prompt: String::new(),
        handle: String::new(),
        model: String::new(),
        ctx_pct: None,
        reg_pid: 0,
        bell: false,
        bell_reason: String::new(),
        stuck_base: None,
        promo_base: None,
        wake: None,
    };
    std::fs::write(
        runtime.join("registry.json"),
        serde_json::to_string(&[mk(&pane_a, Source::Hook), mk(&pane_b, Source::Screen)]).unwrap(),
    )
    .unwrap();
    let _daemon2 = TestDaemon::start();
    // Idle shells, no screen match: the stale hook lapses and the stale
    // screen record decays instead of showing rotten states forever.
    assert!(
        wait_for(
            || {
                daemon::fetch_snapshot(Duration::from_secs(2))
                    .map(|s| {
                        s.agents
                            .iter()
                            .all(|a| a.pane != pane_a && a.pane != pane_b)
                    })
                    .unwrap_or(false)
            },
            80,
        ),
        "stale records did not lapse"
    );
    tmux.kill_session(&name).unwrap();
    let _ = boot.kill_session(&boot_name);

    let _ = std::fs::remove_dir_all(&runtime);
    let _ = std::fs::remove_dir_all(&data);
}

/// A live agent process is an identity, not a work verdict.
///
/// End to end through the real daemon and a real tmux server: a pane
/// running a process genuinely named `pi` must appear in the snapshot
/// as that agent with unknown activity, because nothing on the screen
/// says it is doing anything. The same pane with a recognized active
/// turn must read `working`. This is the daemon-to-snapshot half of the
/// state-accuracy contract; the merge-level unit test is
/// `daemon::tests::state_accuracy_process_identity_is_not_activity`.
#[test]
fn state_accuracy_live_agent_without_work_evidence() {
    let _env = env_guard();
    // Fail loudly without tmux (the backend.rs house rule).
    assert!(
        terhub::tmux::Tmux::available(),
        "tmux is required for this suite (CI installs it)"
    );
    let stamp = std::process::id();
    let runtime = std::env::temp_dir().join(format!("terhubd-sa-{stamp}"));
    let _ = std::fs::remove_dir_all(&runtime);
    std::fs::create_dir_all(&runtime).unwrap();
    let data = std::env::temp_dir().join(format!("terhubd-sa-data-{stamp}"));
    let _ = std::fs::remove_dir_all(&data);
    let config = std::env::temp_dir().join(format!("terhubd-sa-cfg-{stamp}.toml"));
    let _ = std::fs::remove_file(&config);
    // SAFETY: this test holds ENV_LOCK, and the only other test in this
    // binary takes it before touching the same variables.
    unsafe {
        std::env::set_var("TERHUB_RUNTIME_DIR", &runtime);
        std::env::set_var("TERHUB_DATA_DIR", &data);
        std::env::set_var("TERHUB_CONFIG", &config);
        std::env::set_var(
            terhub::tmux::SOCKET_ENV,
            format!("terhub-daemon-sa-{stamp}"),
        );
    }
    let _daemon = TestDaemon::start();

    let tmux = terhub::tmux::Tmux::new().unwrap();
    let name = format!("terhub-sa-{stamp}");
    if tmux.session_exists(&name) {
        tmux.kill_session(&name).unwrap();
    }
    tmux.new_session(&name, None, None).unwrap();
    let pane = tmux.list_panes(&name).unwrap().pop().unwrap().id;

    // A process really named `pi`: copy a shell to that name so the
    // process-tree matcher identifies an agent exactly as it would for
    // the real binary. The command keeps the shell alive as the pane's
    // foreground process (`sleep & wait` is not exec-optimized away).
    let shell = std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join("bash"))
                .find(|candidate| candidate.is_file())
        })
        .expect("bash on PATH is required for this suite");
    let fake = runtime.join("pi");
    std::fs::copy(&shell, &fake).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let record = |pane: &str| {
        daemon::fetch_snapshot(Duration::from_secs(2))
            .ok()
            .and_then(|snap| snap.agents.into_iter().find(|a| a.pane == pane))
    };

    // Identity without activity: listed, named, and *not* working.
    tmux.send_keys(
        &pane,
        &format!("{} -c 'sleep 120 & wait'", fake.display()),
        true,
    )
    .unwrap();
    assert!(
        wait_for(
            || record(&pane).is_some_and(|r| r.agent == "pi"
                && r.source == Source::Proc
                && r.state == AgentState::Unknown),
            150
        ),
        "a bare process was not kept visible as unknown: {:?}",
        record(&pane)
    );

    // A recognized active turn is working evidence, and it still wins.
    tmux.interrupt(&pane).unwrap();
    tmux.send_keys(
        &pane,
        &format!(
            "{} -c 'printf \"── ⠦ Working ──\\n\"; sleep 120 & wait'",
            fake.display()
        ),
        true,
    )
    .unwrap();
    assert!(
        wait_for(
            || record(&pane).is_some_and(|r| r.state == AgentState::Working),
            150
        ),
        "a recognized active turn did not read as working: {:?}",
        record(&pane)
    );

    tmux.kill_session(&name).unwrap();
    daemon::send_request(&Request::Shutdown, Duration::from_secs(2)).unwrap();
    assert!(wait_for(|| !daemon::daemon_alive(), 50));
    let _ = std::fs::remove_dir_all(&runtime);
    let _ = std::fs::remove_dir_all(&data);
}

/// A daemon that cannot write its log must keep polling.
///
/// The runtime dir is a tmpfs; when it filled up, the "registry save
/// failed" warning could not be written either, `eprintln!` panicked, and
/// the poll loop was gone. The daemon went on answering with rows frozen
/// at their last hook event, so finished agents read `working` for hours.
#[test]
fn unwritable_log_does_not_stop_polling() {
    let _env = env_guard();
    assert!(
        terhub::tmux::Tmux::available(),
        "tmux is required for this suite (CI installs it)"
    );
    let stamp = std::process::id();
    let runtime = std::env::temp_dir().join(format!("terhubd-full-{stamp}"));
    let _ = std::fs::remove_dir_all(&runtime);
    // A directory where the registry file belongs: every save fails, so
    // every poll has something to log.
    std::fs::create_dir_all(runtime.join("registry.json")).unwrap();
    let data = std::env::temp_dir().join(format!("terhubd-full-data-{stamp}"));
    let _ = std::fs::remove_dir_all(&data);
    let config = std::env::temp_dir().join(format!("terhubd-full-cfg-{stamp}.toml"));
    let _ = std::fs::remove_file(&config);
    // SAFETY: this test holds ENV_LOCK, like every other test here.
    unsafe {
        std::env::set_var("TERHUB_RUNTIME_DIR", &runtime);
        std::env::set_var("TERHUB_DATA_DIR", &data);
        std::env::set_var("TERHUB_CONFIG", &config);
        std::env::set_var(
            terhub::tmux::SOCKET_ENV,
            format!("terhub-daemon-full-{stamp}"),
        );
    }
    let tmux = terhub::tmux::Tmux::new().unwrap();
    let name = format!("terhub-full-{stamp}");
    tmux.new_session(&name, None, None).unwrap();

    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let _daemon = TestDaemon::start_with_stderr(full.into());
    // Let the first poll hit the failing save.
    std::thread::sleep(Duration::from_secs(3));

    // Only a live poll loop drops a record for a pane tmux doesn't list.
    let ghost = "%999999";
    let ev = HookEvent {
        pane: ghost.to_string(),
        agent: "claude".to_string(),
        state: AgentState::Working,
        summary: "prompt submitted".to_string(),
        prompt: String::new(),
        model: String::new(),
        ctx: None,
        wake: None,
    };
    daemon::send_event(&ev, Duration::from_secs(2)).unwrap();
    let dropped = wait_for(
        || {
            daemon::fetch_snapshot(Duration::from_secs(2))
                .is_ok_and(|s| s.agents.iter().all(|a| a.pane != ghost))
        },
        100,
    );
    let _ = tmux.kill_session(&name);
    let _ = std::fs::remove_dir_all(&runtime);
    let _ = std::fs::remove_dir_all(&data);
    assert!(dropped, "the poll loop died with the log");
}
