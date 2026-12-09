//! TEMPORARY probe: classify live captures saved under /tmp/terhub-probe.
use terhub::agent::{builtin_manifests, classify_screen_owned, compile_all, repeated_content};

#[test]
fn probe_live_captures() {
    let dir = std::env::var("PROBE_DIR").unwrap_or_else(|_| "/tmp/terhub-probe".into());
    let ms = compile_all(&builtin_manifests()).unwrap();
    for (file, cmd, visible) in [
        ("%2", "pi", 48usize),
        ("%6", "pi", 50),
        ("%7", "pi", 50),
        ("%9", "pi", 50),
        ("%10", "vibe", 48),
        ("%11", "opencode", 48),
        ("%12", "pi", 50),
        ("%14", "pi", 48),
        ("%17", "pi", 50),
        ("%19", "pi", 50),
        ("%30", "pi", 50),
        ("%4", "pi", 50),
    ] {
        let path = format!("{dir}/{file}.txt");
        let Ok(screen) = std::fs::read_to_string(&path) else {
            continue;
        };
        let hit = classify_screen_owned(&ms, cmd, &screen, false, false, visible);
        let hit_sys = classify_screen_owned(&ms, "systemd-inhibit", &screen, false, false, visible);
        eprintln!(
            "{file} cmd={cmd} visible={visible} lines={} repeat={:?}\n  pi-cmd -> {:?}\n  sys-cmd -> {:?}",
            screen.lines().count(),
            repeated_content(&screen, visible),
            hit.as_ref().map(|h| (h.state.label(), h.agent.clone(), h.summary.clone())),
            hit_sys.as_ref().map(|h| (h.state.label(), h.agent.clone(), h.summary.clone())),
        );
    }
}
