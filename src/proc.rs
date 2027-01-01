//! Process-tree agent detection. Screen patterns guess; the process tree
//! knows: walk from the pane's root pid and match descendants against the
//! agent catalog. Anything unreadable degrades to "no agent" — never an
//! invented one.
use std::collections::HashMap;
use std::path::Path;

/// Exact binary names (lowercase). Matched against the process comm, its
/// argv[0] basename, and the basename of any path-like argv token, so
/// `node /bin/pi` and `python -m aider` resolve through their wrappers.
/// Session harnesses (muxa, tmux, …) are deliberately NOT listed: they are
/// transparent, so detection descends through them to the real agent — or
/// reports nothing when the harness holds no agent.
const AGENT_BINS: &[&str] = &[
    "claude",
    "codex",
    "gemini",
    "pi",
    "muse",
    "aider",
    "crush",
    "opencode",
    "droid",
    "cursor-agent",
    "cody",
    "goose",
    "aichat",
    "sgpt",
    "kilo",
    "qwen",
    "llm",
    "continue",
    "tabnine",
    "copilot",
    "minimax-code",
    "vibe",
    "grok",
];

/// The bundled terminal binary shares the launcher's agent identity.
const AGENT_BIN_ALIASES: &[(&str, &str)] = &[("vibe-rs", "vibe")];

/// Versioned wrapper stems (lowercase). Match a program basename that is
/// exactly the stem or the stem plus a version suffix (digit-first, or a
/// separator run containing a digit): `muse-bin-1.4.2` resolves,
/// `muse-bin-notes` (no digit) does not. A filename merely mentioning
/// the stem is not the program.
const VERSIONED_BINS: &[(&str, &str)] = &[("muse-bin", "muse"), ("codex-bin", "codex")];

/// Path-anchored needles (lowercase). Match inside a token when followed by
/// a boundary (end, `/`, or a non-name char): `/bin/pi` resolves,
/// `/bin/pip` and `/usr/bin/pi-hole` do not.
const PATH_NEEDLES: &[(&str, &str)] = &[("/.pi/agent", "pi"), ("/bin/pi", "pi")];

/// Bare-name needles (lowercase). Match a program identity (comm, argv[0],
/// or a path token's basename) exactly or as a separator-led prefix:
/// `claude-code` and `pi-agent-core-…` resolve, while bare argument
/// tokens and URLs never match — so `ssh claude-code` and
/// `curl …/claude-code` are not agents. `agy` is a Gemini-frontend CLI
/// (its screens footer "Gemini X Flash"); it resolves to gemini so
/// process detection names the agent even though no `gemini` binary
/// exists in the tree.
const NAME_NEEDLES: &[(&str, &str)] = &[
    ("pi-agent", "pi"),
    ("claude-code", "claude"),
    ("agy", "gemini"),
];

/// Lowercased basename for agent matching.
fn proc_base(s: &str) -> String {
    s.rsplit('/').next().unwrap_or("").trim().to_lowercase()
}

/// True when `rest` (a stem remainder) looks like a version suffix rather
/// than a different name: empty, digit-first, or a separator run holding
/// a digit.
fn is_version_suffix(rest: &str) -> bool {
    if rest.is_empty() {
        return true;
    }
    match rest.chars().next() {
        Some(c) if c.is_ascii_digit() => true,
        Some('-') | Some('.') | Some('_') => rest.contains(|c: char| c.is_ascii_digit()),
        _ => false,
    }
}

/// Substring-stage match on a program basename (comm, argv[0], or a path
/// token's basename).
fn match_substr_name(base: &str) -> Option<&'static str> {
    for (stem, agent) in VERSIONED_BINS {
        if base == *stem {
            return Some(agent);
        }
        if let Some(rest) = base.strip_prefix(stem)
            && is_version_suffix(rest)
        {
            return Some(agent);
        }
    }
    for (needle, agent) in NAME_NEEDLES {
        if base == *needle {
            return Some(agent);
        }
        if let Some(rest) = base.strip_prefix(needle)
            && matches!(rest.chars().next(), Some('-') | Some('.') | Some('_'))
        {
            return Some(agent);
        }
    }
    None
}

/// Substring-stage match on one full token: path needles with a trailing
/// boundary, plus basename matching for path-like tokens only (a bare
/// `muse-bin-notes.txt` argument is a filename, not a program).
fn match_substr_token(tok: &str) -> Option<&'static str> {
    for (needle, agent) in PATH_NEEDLES {
        let mut start = 0;
        while let Some(i) = tok[start..].find(needle) {
            let after = &tok[start + i + needle.len()..];
            let boundary = after.is_empty()
                || after.starts_with('/')
                || after.chars().next().is_some_and(|c| {
                    !(c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
                });
            if boundary {
                return Some(agent);
            }
            start += i + 1;
        }
    }
    if tok.contains('/') {
        return match_substr_name(&proc_base(tok));
    }
    None
}

/// Launcher wrappers that spawn (not exec) their payload, so tmux reports
/// the wrapper — not the program — as the pane's foreground command.
/// Shells are deliberately absent: diving into a foreground shell's
/// children would surface background jobs, not the foreground program.
const CMD_WRAPPERS: &[&str] = &[
    "systemd-inhibit",
    "systemd-run",
    "timeout",
    "sudo",
    "doas",
    "rlwrap",
    "unbuffer",
    "expect",
    "script",
    "sg",
    "chrt",
    "ionice",
    "taskset",
    "numactl",
    "setarch",
    "nsenter",
];

/// True when `name` (a tmux-reported foreground command) is a launcher
/// wrapper worth unwrapping. Lets callers skip the /proc snapshot when
/// nothing on screen can benefit from it.
pub fn is_launcher_wrapper(name: &str) -> bool {
    CMD_WRAPPERS.contains(&name)
}

/// Auth-prompt companions (polkit, askpass) that ride along as extra
/// children of a wrapper: never the payload, ignored when descending.
const HELPER_PROCS: &[&str] = &["pkttyagent", "ssh-askpass", "systemd-ask-password"];

/// Terminal editors an agent summons via $EDITOR. Matched case-insensitively
/// against comm or argv[0]; plain user editing never matches without agent
/// context around it.
const EDITOR_NAMES: &[&str] = &["micro", "vim", "nvim", "vi", "nano", "emacs", "helix", "hx"];

pub fn is_editor_name(name: &str) -> bool {
    EDITOR_NAMES.contains(&name.to_lowercase().as_str())
}

/// argv[0] basename of a raw cmdline (`\0`- or space-separated).
fn argv0_base(cmdline: &str) -> &str {
    cmdline
        .split([' ', '\0', '\t'])
        .find(|t| !t.is_empty())
        .map(|a| a.rsplit('/').next().unwrap_or(""))
        .unwrap_or("")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcInfo {
    pid: u32,
    ppid: u32,
    /// stat state letter (`R`, `S`, `Z`, …): zombies keep their comm
    /// but are not live processes and must never match as agents.
    state: char,
    comm: String,
    cmdline: String,
    /// utime + stime in clock ticks.
    ticks: u64,
    /// starttime in clock ticks since boot (stat field 22): pid identity
    /// across reuse — same pid with a different start is a new process.
    start: u64,
}

/// An agent process found under a pane root: the nearest match, whose
/// subtree CPU is tracked for stuck detection. Wrappers match too (their
/// cmdline embeds the child command), which is fine — the subtree sum
/// still captures the real agent's CPU.
///
/// Detection answers presence only (is an agent descended from this pane?),
/// never foreground intent; classification decides what it means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentHit {
    pub agent: String,
    pub pid: u32,
    /// starttime of the matched process: continuity checks compare this so
    /// a recycled pid never inherits the previous owner's still-clock.
    pub start: u64,
    /// The process is stopped (`SIGSTOP`): the state letter in
    /// `/proc/<pid>/stat` is `T`. A stopped agent burns no CPU, so
    /// without this the stuck gate would report a deliberately
    /// frozen agent as hung.
    pub stopped: bool,
}

/// One point-in-time view of the process table, shared across all panes of
/// a daemon poll so /proc is walked once, not once per pane.
#[derive(Debug, Default)]
pub struct Snapshot {
    procs: HashMap<u32, ProcInfo>,
    kids: HashMap<u32, Vec<u32>>,
}

impl Snapshot {
    pub fn capture() -> Self {
        Self::capture_from(Path::new("/proc"))
    }

    fn capture_from(root: &Path) -> Self {
        let mut snap = Snapshot::default();
        let entries = match std::fs::read_dir(root) {
            Ok(e) => e,
            Err(_) => return snap,
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let pid: u32 = match name.to_string_lossy().parse() {
                Ok(p) => p,
                Err(_) => continue,
            };
            if let Some(info) = read_proc(&entry.path(), pid) {
                snap.kids.entry(info.ppid).or_default().push(pid);
                snap.procs.insert(pid, info);
            }
        }
        for kids in snap.kids.values_mut() {
            kids.sort_unstable();
        }
        snap
    }

    /// Nearest agent process at or below `root` (breadth-first, lowest pid
    /// wins ties). Wrappers (shells, systemd-inhibit, node) are transparent:
    /// every descendant is matched, not just direct children.
    pub fn detect_agent(&self, root: u32) -> Option<AgentHit> {
        let (pid, agent) = self.nearest_agent(root)?;
        let info = &self.procs[&pid];
        // The stopped question is about the agent itself, not about the
        // wrapper that mentions it: `systemd-inhibit pi` is the launcher,
        // `pi` underneath it is the agent. The search is scoped to the
        // *named* agent's own subtree, so a sibling agent in the same
        // pane (a live one next to a stopped one) cannot answer for it.
        let real = self.agent_proc(pid).unwrap_or(pid);
        Some(AgentHit {
            agent: agent.to_string(),
            pid,
            start: info.start,
            stopped: self.is_stopped(real),
        })
    }

    /// The nearest agent match at or below `root`: the pid and the
    /// agent name detection gives it.
    ///
    /// Wrappers match on purpose — a pane whose command line merely
    /// names the agent still counts, and the usual launchers are
    /// transparent. The *wrapper* is what detection reports; the agent
    /// binary underneath it is what actually runs.
    fn nearest_agent(&self, root: u32) -> Option<(u32, &'static str)> {
        if root == 0 || !self.procs.contains_key(&root) {
            return None;
        }
        let mut queue = std::collections::VecDeque::from([root]);
        let mut seen = std::collections::HashSet::from([root]);
        while let Some(pid) = queue.pop_front() {
            let info = &self.procs[&pid];
            // A zombie is a corpse, not a live agent: skip the match
            // (its comm/cmdline would otherwise claim the pane) but
            // still walk through it to any live descendants.
            if !matches!(info.state, 'Z' | 'X' | 'x')
                && let Some(agent) = match_proc(&info.comm, &info.cmdline)
            {
                return Some((pid, agent));
            }
            if let Some(kids) = self.kids.get(&pid) {
                for kid in kids {
                    if seen.insert(*kid) {
                        queue.push_back(*kid);
                    }
                }
            }
        }
        None
    }

    /// The real agent binary at or below `start`: the nearest process
    /// whose *own* name is an agent binary.
    ///
    /// This is the strict test: a process called `pi` is the agent,
    /// while a process that merely mentions `pi` on its command line is
    /// a wrapper around it. The distinction matters when asking "is the
    /// agent stopped?" — a frozen wrapper says nothing about the agent
    /// under it, and a *sibling* agent says nothing either.
    ///
    /// Scoped to `start` on purpose: searching from the pane root would
    /// find whichever agent happens to be nearest, which is the wrong
    /// one whenever a pane runs more than one.
    fn agent_proc(&self, start: u32) -> Option<u32> {
        if start == 0 || !self.procs.contains_key(&start) {
            return None;
        }
        let mut queue = std::collections::VecDeque::from([start]);
        let mut seen = std::collections::HashSet::from([start]);
        while let Some(pid) = queue.pop_front() {
            let info = &self.procs[&pid];
            if !matches!(info.state, 'Z' | 'X' | 'x') && is_agent_bin(&info.comm) {
                return Some(pid);
            }
            if let Some(kids) = self.kids.get(&pid) {
                for kid in kids {
                    if seen.insert(*kid) {
                        queue.push_back(*kid);
                    }
                }
            }
        }
        None
    }

    /// The process a freeze should target for a pane: the agent
    /// itself when one runs there, else the pane root.
    ///
    /// A tmux pane root sits in its own process group, and an
    /// interactive shell gives its foreground job another one. So
    /// signalling the pane root's group never reaches the agent at
    /// all — and tmux resumes a pane whose root stopped, so the freeze
    /// would not hold even for the part it did reach. The agent's own
    /// group is the right target: it holds the agent and everything it
    /// spawned, and leaving the pane's shell running keeps tmux out of
    /// it.
    ///
    /// Returns the pid to signal. The caller supplies the starttime
    /// it wants checked, so the pane-root path can keep the guard it
    /// had before (the starttime stamped when the pane was listed).
    pub fn freeze_target(&self, pane_pid: u32) -> Option<u32> {
        // The agent the pane is known by: the same one detection
        // names, so a pane running two agents freezes the one terhub
        // is tracking, not whichever binary happens to be nearest.
        if let Some((pid, _)) = self.nearest_agent(pane_pid) {
            // The agent binary under the wrapper, when there is one.
            return Some(self.agent_proc(pid).unwrap_or(pid));
        }
        // No agent in the pane: the pane root is all there is to freeze.
        if pane_pid != 0 && self.procs.contains_key(&pane_pid) {
            return Some(pane_pid);
        }
        None
    }

    /// True when `pid`'s subtree contains a terminal editor: the agent
    /// summoned its $EDITOR and is Waiting on the user. Scoped to this
    /// subtree only, so a background agent never claims a sibling editor.
    pub fn subtree_has_editor(&self, pid: u32) -> bool {
        if !self.procs.contains_key(&pid) {
            return false;
        }
        let mut queue = std::collections::VecDeque::from([pid]);
        let mut seen = std::collections::HashSet::from([pid]);
        while let Some(p) = queue.pop_front() {
            if is_editor_name(&self.procs[&p].comm) {
                return true;
            }
            if let Some(kids) = self.kids.get(&p) {
                for kid in kids {
                    if seen.insert(*kid) {
                        queue.push_back(*kid);
                    }
                }
            }
        }
        false
    }

    /// Display command for a pane: tmux's reported foreground command
    /// with launcher wrappers unwrapped to their payload. Descent starts
    /// at the reported process (found at or below `root`) and continues
    /// only through single-child wrappers, so ambiguity keeps tmux's word
    /// and foreground shells are never dived into. The payload names its
    /// agent when one matches down the chain, else its own argv[0].
    /// Anything unreadable keeps `reported` — never an invented command.
    pub fn display_command(&self, root: u32, reported: &str) -> String {
        if root == 0 || !self.procs.contains_key(&root) {
            return reported.to_string();
        }
        let mut queue = std::collections::VecDeque::from([root]);
        let mut seen = std::collections::HashSet::from([root]);
        let mut start = None;
        while let Some(pid) = queue.pop_front() {
            let info = &self.procs[&pid];
            if info.comm == reported || argv0_base(&info.cmdline) == reported {
                start = Some(pid);
                break;
            }
            if let Some(kids) = self.kids.get(&pid) {
                for kid in kids {
                    if seen.insert(*kid) {
                        queue.push_back(*kid);
                    }
                }
            }
        }
        let mut pid = match start {
            Some(p) => p,
            None => return reported.to_string(),
        };
        // Only a wrapper licenses the descent: anything else is already
        // the true foreground program.
        if !self.is_wrapper(pid) {
            return reported.to_string();
        }
        let mut chain = vec![pid];
        while chain.len() < 9 {
            // Exactly one real child: helpers (polkit, askpass) don't count.
            let kid = match self.kids.get(&pid) {
                Some(k) => {
                    let mut live = k
                        .iter()
                        .filter(|k| !chain.contains(*k) && !self.is_helper(**k));
                    match (live.next(), live.next()) {
                        (Some(&kid), None) => kid,
                        _ => break,
                    }
                }
                None => break,
            };
            chain.push(kid);
            pid = kid;
            if !self.is_wrapper(pid) {
                break;
            }
        }
        if chain.len() == 1 {
            // Childless or ambiguous wrapper: keep tmux's word.
            return reported.to_string();
        }
        for pid in &chain {
            if let Some(info) = self.procs.get(pid)
                && let Some(agent) = match_proc(&info.comm, &info.cmdline)
            {
                return agent.to_string();
            }
        }
        match self.procs.get(&pid) {
            Some(info) => {
                let base = argv0_base(&info.cmdline);
                if base.is_empty() {
                    info.comm.clone()
                } else {
                    base.to_string()
                }
            }
            None => reported.to_string(),
        }
    }

    fn is_wrapper(&self, pid: u32) -> bool {
        self.procs.get(&pid).is_some_and(|info| {
            CMD_WRAPPERS.contains(&info.comm.as_str())
                || CMD_WRAPPERS.contains(&argv0_base(&info.cmdline))
        })
    }

    fn is_helper(&self, pid: u32) -> bool {
        self.procs.get(&pid).is_some_and(|info| {
            HELPER_PROCS.contains(&info.comm.as_str())
                || HELPER_PROCS.contains(&argv0_base(&info.cmdline))
        })
    }

    /// Total CPU ticks of `pid` and all its descendants (0 when unknown).
    /// Compared across polls: an unchanged sum means nothing in the agent's
    /// tree did any work. Immune to pid reuse — the tree is re-walked from
    /// the pane root every poll, and a shrunk sum (restarted agent) resets
    /// the still-clock rather than tripping stuck.
    /// starttime (stat field 22) of a captured pid: the poll's
    /// liveness + identity check for `register --pid` pins (None = the
    /// process is gone from this snapshot).
    pub fn proc_start(&self, pid: u32) -> Option<u64> {
        self.procs.get(&pid).map(|info| info.start)
    }

    pub fn subtree_ticks(&self, pid: u32) -> u64 {
        let mut total = 0;
        let mut queue = vec![pid];
        let mut seen = std::collections::HashSet::from([pid]);
        while let Some(p) = queue.pop() {
            if let Some(info) = self.procs.get(&p) {
                total += info.ticks;
            }
            if let Some(kids) = self.kids.get(&p) {
                for kid in kids {
                    if seen.insert(*kid) {
                        queue.push(*kid);
                    }
                }
            }
        }
        total
    }

    /// True when `pid` is a stopped process (`SIGSTOP`): the state
    /// letter in `/proc/<pid>/stat` is `T`.
    ///
    /// A stopped process burns no CPU, so every consumer that infers
    /// "hung" from CPU stillness has to ask this first — otherwise a
    /// deliberately frozen agent reads as a dead one.
    pub fn is_stopped(&self, pid: u32) -> bool {
        self.procs
            .get(&pid)
            .is_some_and(|info| matches!(info.state, 'T' | 't'))
    }
}

/// Canonical agent name for a process, or None. Exact stages first (comm,
/// argv[0], path-token basenames), then per-token substring needles with
/// boundaries — never a flat whole-cmdline contains, which cried agent
/// at `pip`, filenames, and URLs.
/// Canonical agent name for a hook-provided label: resolve through the
/// same pipeline as process matching (`claude-code` → `claude`,
/// `muse-bin-1.4.2` → `muse`), lowercasing anything unrecognized, so hook
/// records compare equal to proc/screen records downstream.
/// True while `/proc/<pid>` exists. `register --pid` validation.
pub fn pid_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// starttime (stat field 22) from live `/proc/<pid>/stat` (None when
/// unreadable/gone). The pid-identity anchor for signalling: callers
/// pass a previously observed value and `signal_tree` refuses when the
/// current one differs, so a recycled pid never inherits signals meant
/// for its predecessor.
pub fn proc_starttime(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let tail = stat.rsplit_once(')')?.1;
    // Same layout as `read_proc`: starttime is index 19 after comm.
    tail.split_whitespace().nth(19)?.parse().ok()
}

/// State letter from `/proc/<pid>/stat` (None when unreadable/gone).
pub fn proc_state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let tail = stat.rsplit_once(')')?.1;
    tail.split_whitespace().next()?.chars().next()
}

/// Wait-channel name from `/proc/<pid>/wchan` (None when unreadable
/// or when the kernel writes `0` for "no wait"). Trimmed of the
/// leading `0` placeholder the kernel emits for runnable processes.
///
/// The wait channel reveals *what* the process is blocked on:
/// `n_tty_read` = the TTY line discipline (interactive stdin), the
/// most precise signal that a CLI is parked on user input. `pipe_read`
/// = a pipe (less specific — could be a data feed or stdin). Anything
/// else (e.g. `futex_wait_queue_me`) means the process is not waiting
/// on the human.
pub fn proc_wchan(pid: u32) -> Option<String> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/wchan"))
        .ok()?
        .trim()
        .to_string();
    if s.is_empty() || s == "0" || s == "running" {
        None
    } else {
        Some(s)
    }
}

/// True when the process is parked in the kernel waiting on stdin
/// (TTY read) — the OS-level signal that an interactive CLI is
/// blocked on user input.
pub fn parked_in_tty_read(pid: u32) -> bool {
    // State must be S (interruptible sleep) — the only state in
    // which a process is genuinely blocked on a wait channel.
    match proc_state(pid) {
        Some('S') => {}
        _ => return false,
    }
    matches!(proc_wchan(pid).as_deref(), Some("n_tty_read"))
}

/// True when the process is currently job-stopped (T) or traced-stop (t).
pub fn is_stopped(pid: u32) -> bool {
    matches!(proc_state(pid), Some('T') | Some('t'))
}

/// Process group id from `/proc/<pid>/stat` (field 5).
fn proc_pgrp(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let tail = stat.rsplit_once(')')?.1;
    tail.split_whitespace().nth(2)?.parse().ok()
}

fn signal_tree(
    pid: u32,
    sig: libc::c_int,
    name: &str,
    expected_start: Option<u64>,
) -> anyhow::Result<()> {
    if pid <= 1 {
        anyhow::bail!("refusing to signal pid {pid}");
    }
    // Identity before signal: the pane pid may be a poll stale, and a
    // recycled pid that is now an unrelated group leader must not take
    // a kill(-pid) meant for its predecessor. `expected_start` is the
    // starttime observed when the pid was listed; a mismatch (or a
    // vanished /proc) refuses the signal outright. The residual window
    // between this check and kill() is microseconds, down from an
    // entire poll cycle — and only a same-starttime collision, which
    // the kernel makes a fresh boot, could slip it.
    if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
        anyhow::bail!("{name} {pid}: process gone");
    }
    if let Some(expected) = expected_start {
        match proc_starttime(pid) {
            Some(actual) if actual == expected => {}
            Some(actual) => anyhow::bail!(
                "{name} {pid}: refusing to signal recycled process (starttime {actual} != listed {expected})"
            ),
            None => anyhow::bail!("{name} {pid}: process gone"),
        }
    }
    // tmux puts each pane root in its own process group, so a negative
    // pid stops the whole tree; a non-leader falls back to the lone pid
    // rather than spraying a foreign group.
    let target = if proc_pgrp(pid) == Some(pid) {
        -(pid as libc::pid_t)
    } else {
        pid as libc::pid_t
    };
    // SAFETY: kill() with a plain signal number has no memory effects.
    if unsafe { libc::kill(target, sig) } == 0 {
        return Ok(());
    }
    anyhow::bail!("{name} {pid}: {}", std::io::Error::last_os_error())
}

/// Freeze a pane's process tree (SIGSTOP); reversible via resume_group.
/// `expected_start` is the pane-root starttime from when the pid was
/// listed (`None` skips the identity check); a recycled pid is refused.
pub fn pause_group(pid: u32, expected_start: Option<u64>) -> anyhow::Result<()> {
    signal_tree(pid, libc::SIGSTOP, "pause", expected_start)
}

/// Thaw a tree frozen by pause_group (SIGCONT).
pub fn resume_group(pid: u32, expected_start: Option<u64>) -> anyhow::Result<()> {
    signal_tree(pid, libc::SIGCONT, "resume", expected_start)
}

pub fn canonical_agent(name: &str) -> String {
    match_proc("", name)
        .map(str::to_string)
        .unwrap_or_else(|| name.trim().to_lowercase())
}

/// argv0 names a Python interpreter (`python`, `python3`, `python3.11`):
/// only then does `-m <module>` name the program. Anything else is
/// matched by its own binary name, never by a `-m` flag it happens
/// to carry.
fn is_python_argv0(argv0: &str) -> bool {
    let base = proc_base(argv0);
    base == "python"
        || base
            .strip_prefix("python")
            .is_some_and(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

/// True when the process's *own* name is an agent binary.
///
/// This is the strict test: a process called `pi` is the agent, while a
/// process that merely mentions `pi` on its command line is a wrapper
/// around it. The distinction matters when asking "is the agent
/// stopped?" — a frozen wrapper says nothing about the agent under it.
fn is_agent_bin(comm: &str) -> bool {
    agent_bin(&proc_base(comm)).is_some()
}

fn agent_bin(name: &str) -> Option<&'static str> {
    AGENT_BINS
        .iter()
        .find(|b| **b == name)
        .copied()
        .or_else(|| {
            AGENT_BIN_ALIASES
                .iter()
                .find_map(|(bin, agent)| (*bin == name).then_some(*agent))
        })
}

fn match_proc(comm: &str, cmdline: &str) -> Option<&'static str> {
    if let Some(agent) = agent_bin(&proc_base(comm)) {
        return Some(agent);
    }
    let mut tokens = cmdline.split([' ', '\0', '\t']).filter(|t| !t.is_empty());
    let argv0 = tokens.next().unwrap_or("");
    if let Some(agent) = agent_bin(&proc_base(argv0)) {
        return Some(agent);
    }
    let rest: Vec<&str> = tokens.collect();
    // `python -m aider`: the token after `-m` is the program identity
    // (a module path like `aider.chat` names the same program) — but
    // ONLY under a Python interpreter. Any other program's `-m` is its
    // own flag (`--model`, grep's max-count, …), never a module, so an
    // interpreter-agnostic scan would revive bare-word matching through
    // the back door (`grep -m aider file` is not aider).
    if is_python_argv0(argv0) {
        for (i, tok) in rest.iter().enumerate() {
            if *tok == "-m"
                && let Some(next) = rest.get(i + 1)
            {
                let module = proc_base(next);
                let stem = module.split('.').next().unwrap_or(&module);
                if let Some(agent) = agent_bin(stem).or_else(|| agent_bin(&module)) {
                    return Some(agent);
                }
            }
        }
    }
    for tok in &rest {
        if !tok.contains('/') {
            continue;
        }
        if let Some(agent) = agent_bin(&proc_base(tok)) {
            return Some(agent);
        }
    }
    if let Some(agent) = match_substr_name(&proc_base(comm)) {
        return Some(agent);
    }
    if let Some(agent) = match_substr_name(&proc_base(argv0)) {
        return Some(agent);
    }
    if !argv0.contains("://")
        && let Some(agent) = match_substr_token(argv0)
    {
        return Some(agent);
    }
    for tok in rest {
        // Remote identifiers aren't local programs.
        if tok.contains("://") {
            continue;
        }
        if let Some(agent) = match_substr_token(tok) {
            return Some(agent);
        }
    }
    None
}

fn read_proc(dir: &Path, pid: u32) -> Option<ProcInfo> {
    let comm = std::fs::read_to_string(dir.join("comm"))
        .ok()?
        .trim()
        .to_string();
    let raw = std::fs::read(dir.join("cmdline")).ok()?;
    let cmdline = String::from_utf8_lossy(&raw).into_owned();
    let stat = std::fs::read_to_string(dir.join("stat")).ok()?;
    // comm lives in parens and may itself contain parens: split at the last.
    let tail = stat.rsplit_once(')')?.1;
    let f: Vec<&str> = tail.split_whitespace().collect();
    // After comm: state(0) ppid(1) ... utime(11) stime(12) ... starttime(19).
    if f.len() < 20 {
        return None;
    }
    let num = |i: usize| f.get(i).and_then(|s| s.parse().ok()).unwrap_or(0);
    let ticks: u64 = num(11) + num(12);
    Some(ProcInfo {
        pid,
        ppid: num(1) as u32,
        state: f.first().and_then(|s| s.chars().next()).unwrap_or('?'),
        comm,
        cmdline,
        ticks,
        start: num(19),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    /// Minimal /proc stand-in: (pid, ppid, comm, cmdline, utime, stime, start).
    /// `tag` keeps parallel tests out of each other's fixture dir.
    fn fake_proc(tag: &str, entries: &[(&str, &str, &str, &str, u64, u64, u64)]) -> PathBuf {
        let states: Vec<(&str, char)> = entries.iter().map(|(pid, ..)| (*pid, 'S')).collect();
        fake_proc_states(tag, entries, &states)
    }

    /// The same stand-in, with an explicit stat state per pid: `T` is a
    /// stopped process, which is what a paused agent looks like.
    fn fake_proc_states(
        tag: &str,
        entries: &[(&str, &str, &str, &str, u64, u64, u64)],
        states: &[(&str, char)],
    ) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("terhub-proc-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for (pid, ppid, comm, cmdline, utime, stime, start) in entries {
            let d = dir.join(pid);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
            fs::write(d.join("cmdline"), cmdline.replace(' ', "\0")).unwrap();
            let state = states
                .iter()
                .find(|(p, _)| p == pid)
                .map(|(_, s)| *s)
                .unwrap_or('S');
            // state ppid pgrp session tty tpgid flags minflt cminflt majflt
            // cmajflt utime stime cutime cstime pri nice threads itreal starttime
            fs::write(
                d.join("stat"),
                format!(
                    "{pid} ({comm}) {state} {ppid} 0 0 0 0 0 0 0 0 0 {utime} {stime} 0 0 0 0 0 0 {start}"
                ),
            )
            .unwrap();
        }
        dir
    }

    /// A stopped agent is detected as stopped: the state letter in
    /// /proc is `T`, and that is what tells the daemon "paused, not
    /// hung" (a stopped process burns no CPU).
    #[test]
    fn a_stopped_agent_is_reported_as_stopped() {
        let dir = fake_proc_states(
            "stopped",
            &[("100", "1", "pi", "/bin/pi", 10, 5, 1000)],
            &[("100", 'T')],
        );
        let snap = Snapshot::capture_from(&dir);
        let hit = snap.detect_agent(100).expect("pi detected");
        assert!(hit.stopped, "a SIGSTOPped agent must read as stopped");
        assert!(snap.is_stopped(100));
        // A running one does not.
        let dir2 = fake_proc("running", &[("100", "1", "pi", "/bin/pi", 10, 5, 1000)]);
        let snap2 = Snapshot::capture_from(&dir2);
        let hit2 = snap2.detect_agent(100).expect("pi detected");
        assert!(!hit2.stopped);
        assert!(!snap2.is_stopped(100));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    /// The agent stopped under a wrapper: the wrapper's command line
    /// names the agent, so the *wrapper* is what the detector matches
    /// first — but the wrapper is not what was frozen. The real agent
    /// under it is, and that is what has to be read.
    #[test]
    fn a_stopped_agent_under_a_wrapper_is_reported_as_stopped() {
        // `sh -c '/bin/muse …'`: the shell's command line names the
        // agent, so the detector matches the shell. Stopping the agent
        // underneath it must still read as stopped.
        let dir = fake_proc_states(
            "wrapper-stopped",
            &[
                ("100", "1", "sh", "sh -c /bin/muse", 10, 5, 1000),
                ("101", "100", "muse", "/bin/muse", 10, 5, 1001),
            ],
            &[("101", 'T')],
        );
        let snap = Snapshot::capture_from(&dir);
        let hit = snap.detect_agent(100).expect("muse detected");
        assert_eq!(hit.agent, "muse");
        // The matched process is the wrapper (the pane root)...
        assert_eq!(hit.pid, 100);
        assert!(!snap.is_stopped(100), "the wrapper itself is running");
        // ...but the agent under it is frozen, and that is the truth.
        assert!(
            hit.stopped,
            "the frozen agent under the wrapper must read as stopped"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The wrapper is running and the agent under it is running too:
    /// nothing is paused.
    #[test]
    fn a_running_agent_under_a_wrapper_is_not_stopped() {
        let dir = fake_proc(
            "wrapper-running",
            &[
                ("100", "1", "sh", "sh -c /bin/muse", 10, 5, 1000),
                ("101", "100", "muse", "/bin/muse", 10, 5, 1001),
            ],
        );
        let snap = Snapshot::capture_from(&dir);
        let hit = snap.detect_agent(100).expect("muse detected");
        assert!(!hit.stopped);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The freeze target is the *agent*, not the pane root.
    ///
    /// tmux puts each pane root in its own process group, and an
    /// interactive shell gives its foreground job another one, so
    /// signalling the pane root's group never reaches the agent.
    #[test]
    fn the_freeze_target_is_the_agent_not_the_pane_root() {
        let dir = fake_proc(
            "freeze-target",
            &[
                ("100", "1", "bash", "-bash", 10, 5, 1000),
                ("101", "100", "muse", "/bin/muse", 10, 5, 1001),
            ],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(
            snap.freeze_target(100),
            Some(101),
            "the agent is the freeze target, not the pane root"
        );
        // A pane with no agent freezes its own root.
        let dir2 = fake_proc("freeze-none", &[("100", "1", "bash", "-bash", 10, 5, 1000)]);
        let snap2 = Snapshot::capture_from(&dir2);
        assert_eq!(snap2.freeze_target(100), Some(100));
        // A pane that does not exist freezes nothing.
        assert_eq!(snap2.freeze_target(999), None);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    /// A pane running two agents: a stopped one and a live one.
    ///
    /// The stopped answer must come from the agent the pane is *named*
    /// by — the one detection reports — and not from a sibling that
    /// happens to be nearer. A live sibling must never mask a frozen
    /// agent, and a frozen sibling must never condemn a live one.
    #[test]
    fn a_sibling_agent_does_not_answer_the_stopped_question() {
        // The real shape of a busy pane: a `pi` that was suspended
        // (under a launcher) sitting next to a live `minimax-code`.
        let dir = fake_proc_states(
            "sibling",
            &[
                ("100", "1", "zsh", "-zsh", 10, 5, 1000),
                (
                    "101",
                    "100",
                    "systemd-inhibit",
                    "systemd-inhibit --who=pi --mode=block node /home/dracon/.npm-global/bin/pi --approve",
                    10,
                    5,
                    1001,
                ),
                ("102", "101", "pi", "/bin/pi", 10, 5, 1002),
                ("103", "100", "minimax-code", "minimax-code", 10, 5, 1003),
            ],
            &[("101", 'T'), ("102", 'T')],
        );
        let snap = Snapshot::capture_from(&dir);
        let hit = snap.detect_agent(100).expect("pi detected");
        assert_eq!(hit.agent, "pi", "the pane is named by the nearest match");
        assert_eq!(hit.pid, 101, "which is the launcher");
        assert!(
            hit.stopped,
            "the pi under the launcher is frozen; the live sibling must not answer for it"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The mirror image: the named agent runs, a sibling is stopped.
    /// The live agent must not be reported as paused.
    #[test]
    fn a_stopped_sibling_does_not_condemn_a_live_agent() {
        let dir = fake_proc_states(
            "sibling-live",
            &[
                ("100", "1", "zsh", "-zsh", 10, 5, 1000),
                ("101", "100", "minimax-code", "minimax-code", 10, 5, 1001),
                ("102", "100", "pi", "/bin/pi", 10, 5, 1002),
            ],
            &[("102", 'T')],
        );
        let snap = Snapshot::capture_from(&dir);
        let hit = snap.detect_agent(100).expect("an agent detected");
        assert_eq!(hit.agent, "minimax-code");
        assert!(
            !hit.stopped,
            "the named agent is live; a stopped sibling must not pause it"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_pi_through_wrappers() {
        // The %192 shape: zsh → systemd-inhibit → node /bin/pi.
        let dir = fake_proc(
            "wrappers",
            &[
                ("100", "1", "zsh", "-zsh", 10, 5, 1000),
                (
                    "101",
                    "100",
                    "systemd-inhibit",
                    "systemd-inhibit --who=pi --mode=block node /bin/pi --approve",
                    0,
                    0,
                    1001,
                ),
                (
                    "102",
                    "101",
                    "node",
                    "node --import /home/u/.pi/agent/patches/x.mjs /home/u/.npm-global/bin/pi --approve",
                    400,
                    60,
                    1002,
                ),
            ],
        );
        let snap = Snapshot::capture_from(&dir);
        // Nearest match is the wrapper (its cmdline embeds /bin/pi); the
        // subtree sum still captures the real agent's CPU through it.
        let hit = snap.detect_agent(100).expect("no hit");
        assert_eq!((hit.agent.as_str(), hit.pid), ("pi", 101));
        assert_eq!(snap.subtree_ticks(hit.pid), 460);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pid_liveness_and_starttime() {
        // Own pid is alive with a nonzero start; an impossible pid is
        // neither (register pins and the poll's liveness check).
        let me = std::process::id();
        assert!(pid_alive(me));
        assert!(!pid_alive(999_999_999));
        let snap = Snapshot::capture();
        assert!(snap.proc_start(me).is_some_and(|s| s > 0));
        assert_eq!(snap.proc_start(999_999_999), None);
    }

    #[test]
    fn live_starttime_matches_snapshot() {
        // The signalling identity anchor must agree with the poll's
        // snapshot for the same process; an impossible pid has none.
        let me = std::process::id();
        let live = proc_starttime(me);
        assert!(live.is_some_and(|s| s > 0));
        assert_eq!(live, Snapshot::capture().proc_start(me));
        assert_eq!(proc_starttime(999_999_999), None);
    }

    #[test]
    fn signal_tree_refuses_stale_identity() {
        // SIGCONT on self is a harmless no-op, which makes it the safe
        // probe: matching identity passes, a stale starttime is refused
        // before kill() is reached, and None keeps the legacy path.
        let me = std::process::id();
        let start = proc_starttime(me).expect("own starttime");
        signal_tree(me, libc::SIGCONT, "probe", Some(start)).unwrap();
        signal_tree(me, libc::SIGCONT, "probe", None).unwrap();
        let err = signal_tree(me, libc::SIGCONT, "probe", Some(start.wrapping_add(1))).unwrap_err();
        assert!(err.to_string().contains("recycled"), "unexpected: {err:#}");
        assert!(signal_tree(0, libc::SIGCONT, "probe", None).is_err());
        assert!(signal_tree(1, libc::SIGCONT, "probe", None).is_err());
    }

    #[test]
    fn direct_binary_matches() {
        let dir = fake_proc(
            "direct",
            &[
                ("200", "1", "zsh", "-zsh", 0, 0, 2000),
                ("201", "200", "claude", "claude chat", 7, 3, 2001),
            ],
        );
        let snap = Snapshot::capture_from(&dir);
        let hit = snap.detect_agent(200).expect("no hit");
        assert_eq!((hit.agent.as_str(), hit.pid), ("claude", 201));
        assert_eq!(snap.subtree_ticks(201), 10);
        assert_eq!(snap.subtree_ticks(999), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn versioned_muse_wrapper_maps_to_muse() {
        // Muse Code's versioned binary is its own agent, not claude.
        let dir = fake_proc(
            "substr",
            &[(
                "300",
                "1",
                "muse-bin-1.4.2-R4684.1",
                "/home/u/.local/bin/muse-bin-1.4.2-R4684.1 --resume",
                1,
                1,
                3000,
            )],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(
            snap.detect_agent(300).map(|h| h.agent),
            Some("muse".to_string())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bare_words_are_not_agents() {
        // `grep pi file`: "pi" is a bare token, not a path — must not match.
        let dir = fake_proc(
            "barewords",
            &[
                ("400", "1", "zsh", "-zsh", 0, 0, 4000),
                ("401", "400", "grep", "grep pi file", 0, 0, 4001),
                ("402", "400", "micro", "micro note.md", 0, 0, 4002),
            ],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(snap.detect_agent(400), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn python_dash_m_module_matches_agent() {
        // Documented contract (module header): `python -m aider`
        // resolves through its interpreter wrapper.
        assert_eq!(match_proc("python", "python -m aider"), Some("aider"));
        assert_eq!(
            match_proc("python3", "/usr/bin/python3 -m aider.chat"),
            Some("aider")
        );
        // A non-agent module still matches nothing.
        assert_eq!(match_proc("python", "python -m http.server 8000"), None);
        // A versioned interpreter is still an interpreter.
        assert_eq!(
            match_proc("python3.11", "/usr/bin/python3.11 -m aider"),
            Some("aider")
        );
    }

    #[test]
    fn dash_m_is_python_only() {
        // `-m <agent>` on a non-Python argv is that program's own flag
        // (`--model`, grep's max-count, …), never a module identity.
        assert_eq!(match_proc("grep", "grep -m aider pattern"), None);
        assert_eq!(match_proc("mytool", "mytool -m claude --fast"), None);
        assert_eq!(match_proc("node", "node -m pi"), None);
    }

    #[test]
    fn zombie_process_is_not_a_live_agent() {
        // A defunct agent whose parent never reaps it keeps its comm
        // but must not claim the pane (it would read Working → Stuck
        // forever, and could mask a live replacement agent).
        let dir = fake_proc(
            "zombie",
            &[
                ("500", "1", "zsh", "-zsh", 0, 0, 5000),
                ("501", "500", "pi", "pi --approve", 10, 5, 5001),
            ],
        );
        // Rewrite pid 501's stat with state Z (same field layout).
        fs::write(
            dir.join("501/stat"),
            "501 (pi) Z 500 0 0 0 0 0 0 0 0 0 10 5 0 0 0 0 0 0 5001",
        )
        .unwrap();
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(snap.detect_agent(500), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_binary_detects_as_gemini() {
        // Live: six panes run `agy --dangerously-skip-permissions`, a
        // Gemini-frontend CLI (every screen footers "Gemini 3.8 Flash").
        // `agy` is not a shell word, so it must resolve through the
        // process tree even though no `gemini` binary exists.
        let dir = fake_proc(
            "agy",
            &[(
                "900",
                "1",
                "agy",
                "agy --dangerously-skip-permissions",
                0,
                0,
                9000,
            )],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(
            snap.detect_agent(900).map(|h| h.agent),
            Some("gemini".to_string())
        );
        assert_eq!(canonical_agent("agy"), "gemini");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn minimax_code_detects_as_agent() {
        let dir = fake_proc(
            "minimax",
            &[(
                "810",
                "1",
                "minimax-code",
                "minimax-code --yolo",
                0,
                0,
                8010,
            )],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(
            snap.detect_agent(810).map(|h| h.agent),
            Some("minimax-code".to_string())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn substr_needles_need_token_boundaries() {
        // /bin/pip is not /bin/pi.
        let dir = fake_proc(
            "notpip",
            &[("800", "1", "pip", "/bin/pip install foo", 0, 0, 8000)],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(snap.detect_agent(800), None);
        let _ = fs::remove_dir_all(&dir);
        // A filename merely mentioning an agent binary is not the agent.
        let dir = fake_proc(
            "notnotes",
            &[("801", "1", "nvim", "nvim muse-bin-notes.txt", 0, 0, 8001)],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(snap.detect_agent(801), None);
        let _ = fs::remove_dir_all(&dir);
        // A URL path segment is not a local program.
        let dir = fake_proc(
            "noturl",
            &[(
                "802",
                "1",
                "curl",
                "curl https://example.com/claude-code",
                0,
                0,
                8002,
            )],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(snap.detect_agent(802), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn substr_needles_keep_true_wrappers() {
        // Versioned wrapper binaries still resolve.
        let dir = fake_proc(
            "stillver",
            &[(
                "803",
                "1",
                "muse-bin-1.4.2-R4684.1",
                "/home/u/.local/bin/muse-bin-1.4.2-R4684.1 --resume",
                1,
                1,
                8003,
            )],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(
            snap.detect_agent(803).map(|h| h.agent),
            Some("muse".to_string())
        );
        let _ = fs::remove_dir_all(&dir);
        // pi patch-loader paths still resolve.
        let dir = fake_proc(
            "stillpatch",
            &[(
                "804",
                "1",
                "node",
                "node --import /home/u/.pi/agent/patches/x.mjs script.js",
                1,
                1,
                8004,
            )],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(
            snap.detect_agent(804).map(|h| h.agent),
            Some("pi".to_string())
        );
        let _ = fs::remove_dir_all(&dir);
        // The claude-code binary itself still resolves.
        let dir = fake_proc(
            "stillcc",
            &[(
                "805",
                "1",
                "claude-code",
                "claude-code --resume",
                1,
                1,
                8005,
            )],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(
            snap.detect_agent(805).map(|h| h.agent),
            Some("claude".to_string())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn subtree_editor_distinguishes_child_from_sibling() {
        let dir = fake_proc(
            "edown",
            &[
                ("900", "1", "zsh", "-zsh", 0, 0, 9000),
                // Background agent with a sibling editor: not its $EDITOR.
                ("901", "900", "pi", "pi", 0, 0, 9001),
                ("902", "900", "micro", "micro notes.md", 0, 0, 9002),
                ("910", "1", "zsh", "-zsh", 0, 0, 9010),
                // Agent with its own $EDITOR child.
                ("911", "910", "pi", "pi", 0, 0, 9011),
                ("912", "911", "micro", "micro msg.md", 0, 0, 9012),
            ],
        );
        let snap = Snapshot::capture_from(&dir);
        assert!(!snap.subtree_has_editor(901));
        assert!(snap.subtree_has_editor(911));
        assert!(!snap.subtree_has_editor(999));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hit_carries_process_starttime() {
        // Distinct starttimes so a pid-reuse mixup is observable.
        let dir = fake_proc(
            "start",
            &[
                ("920", "1", "zsh", "-zsh", 0, 0, 9200),
                ("921", "920", "pi", "pi", 30, 20, 9210),
            ],
        );
        let snap = Snapshot::capture_from(&dir);
        let hit = snap.detect_agent(920).expect("no hit");
        assert_eq!(hit.agent, "pi");
        assert_eq!(hit.pid, 921);
        assert_eq!(hit.start, 9210);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn canonical_agent_resolves_aliases() {
        assert_eq!(canonical_agent("claude-code"), "claude");
        assert_eq!(canonical_agent("muse-bin-1.4.2"), "muse");
        assert_eq!(canonical_agent("pi-agent-core-x"), "pi");
        assert_eq!(canonical_agent("Claude"), "claude");
        assert_eq!(canonical_agent("myagent"), "myagent");
        assert_eq!(canonical_agent(""), "");
    }

    #[test]
    fn grok_binary_detects_as_grok() {
        assert_eq!(match_proc("grok", "grok"), Some("grok"));
        assert!(is_agent_bin("grok"));
    }

    #[test]
    fn vibe_launcher_and_terminal_binary_share_the_agent_identity() {
        assert_eq!(match_proc("vibe", ""), Some("vibe"));
        assert_eq!(match_proc("vibe-rs", ""), Some("vibe"));
        assert_eq!(
            match_proc("python", "python /opt/mistral-vibe/bin/vibe"),
            Some("vibe")
        );
        assert!(is_agent_bin("vibe-rs"));
        assert_eq!(canonical_agent("/opt/vibe-rs"), "vibe");
        assert_eq!(match_proc("vibe-rs-helper", ""), None);
    }

    #[test]
    fn nearest_agent_wins() {
        // Deep codex under the first child, shallow pi under the second:
        // breadth-first finds pi despite the higher pid.
        let dir = fake_proc(
            "nearest",
            &[
                ("600", "1", "zsh", "-zsh", 0, 0, 6000),
                ("601", "600", "zsh", "zsh", 0, 0, 6001),
                ("602", "601", "codex", "codex", 0, 0, 6002),
                ("603", "600", "pi", "pi", 0, 0, 6003),
            ],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(
            snap.detect_agent(600).map(|h| (h.agent, h.pid)),
            Some(("pi".to_string(), 603))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn harness_is_transparent() {
        // zsh → muxa watch → claude: the harness is not the agent.
        let dir = fake_proc(
            "harness",
            &[
                ("700", "1", "zsh", "-zsh", 0, 0, 7000),
                ("701", "700", "muxa", "muxa watch", 5, 5, 7001),
                ("702", "701", "claude", "claude", 3, 3, 7002),
            ],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(
            snap.detect_agent(700).map(|h| (h.agent, h.pid)),
            Some(("claude".to_string(), 702))
        );
        let _ = fs::remove_dir_all(&dir);
        // Lone harness with no agent inside: nothing, not "muxa".
        let dir = fake_proc(
            "harness-lone",
            &[
                ("710", "1", "zsh", "-zsh", 0, 0, 7100),
                ("711", "710", "muxa", "muxa watch", 5, 5, 7101),
            ],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(snap.detect_agent(710), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_or_missing_pids_match_nothing() {
        let dir = fake_proc("missing", &[("500", "1", "zsh", "-zsh", 0, 0, 5000)]);
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(snap.detect_agent(0), None);
        assert_eq!(snap.detect_agent(999), None);
        assert_eq!(snap.detect_agent(500), None);
        let empty = Snapshot::capture_from(&dir.join("nope-missing"));
        assert_eq!(empty.detect_agent(500), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unwraps_inhibit_chain_to_agent() {
        // The screenshot shape: zsh → systemd-inhibit → node /bin/pi.
        let dir = fake_proc(
            "unwrap",
            &[
                ("100", "1", "zsh", "-zsh", 10, 5, 1000),
                (
                    "101",
                    "100",
                    "systemd-inhibit",
                    "systemd-inhibit --who=pi --mode=block node /bin/pi --approve",
                    0,
                    0,
                    1001,
                ),
                (
                    "102",
                    "101",
                    "node",
                    "node /home/u/.npm-global/bin/pi --approve",
                    400,
                    60,
                    1002,
                ),
            ],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(snap.display_command(100, "systemd-inhibit"), "pi");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn display_command_keeps_shells_and_ambiguity() {
        let dir = fake_proc(
            "keep",
            &[
                // Foreground shell with a background job: never dive in.
                ("200", "1", "zsh", "-zsh", 0, 0, 2000),
                ("201", "200", "sleep", "sleep 100", 0, 0, 2001),
                // Wrapper with two children: ambiguous, keep tmux's word.
                ("300", "1", "systemd-inhibit", "systemd-inhibit", 0, 0, 3000),
                ("301", "300", "pi", "pi", 0, 0, 3001),
                ("302", "300", "codex", "codex", 0, 0, 3002),
            ],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(snap.display_command(200, "zsh"), "zsh");
        assert_eq!(
            snap.display_command(300, "systemd-inhibit"),
            "systemd-inhibit"
        );
        assert_eq!(snap.display_command(999, "whatever"), "whatever");
        assert_eq!(snap.display_command(0, "zsh"), "zsh");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn display_command_shows_non_agent_payload() {
        // sudo → micro: no agent anywhere, argv[0] of the payload wins.
        let dir = fake_proc(
            "payload",
            &[
                ("400", "1", "zsh", "-zsh", 0, 0, 4000),
                ("401", "400", "sudo", "sudo micro note.md", 0, 0, 4001),
                ("402", "401", "micro", "micro note.md", 0, 0, 4002),
                ("500", "1", "timeout", "timeout 3600 pi", 0, 0, 5000),
                ("501", "500", "pi", "pi", 0, 0, 5001),
            ],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(snap.display_command(400, "sudo"), "micro");
        assert_eq!(snap.display_command(500, "timeout"), "pi");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn helper_companions_do_not_block_descent() {
        // The live %77 shape: systemd-inhibit with a pkttyagent companion
        // next to the real payload. The auth prompt is never the payload.
        let dir = fake_proc(
            "helper",
            &[
                ("700", "1", "zsh", "-zsh", 0, 0, 7000),
                (
                    "701",
                    "700",
                    "systemd-inhibit",
                    "systemd-inhibit --mode=block pi",
                    0,
                    0,
                    7001,
                ),
                (
                    "702",
                    "701",
                    "pkttyagent",
                    "/run/current-system/sw/bin/pkttyagent --notify-fd 6 --fallback",
                    0,
                    0,
                    7002,
                ),
                ("703", "701", "pi", "pi", 0, 0, 7003),
            ],
        );
        let snap = Snapshot::capture_from(&dir);
        assert_eq!(snap.display_command(700, "systemd-inhibit"), "pi");
        let _ = fs::remove_dir_all(&dir);
    }
}
