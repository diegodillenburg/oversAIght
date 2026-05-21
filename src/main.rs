// oversaight: a TUI multiplexer for Claude Code sessions.
//
// The loop:
//   1. Open one PTY per session, spawn `claude` attached to each.
//   2. Feed each PTY's output bytes into its own vt100 parser.
//   3. Render the *focused* parser's screen via ratatui + tui-term.
//   4. Forward keystrokes to the focused PTY only.
//   5. Hook events route to the matching session by uuid — passed to
//      claude via OVERSAIGHT_SESSION env var, echoed back in the hook
//      URL's query string.
//
// CLI:
//   oversaight              → 1 session in current_dir
//   oversaight DIR1 DIR2…   → N sessions, one per directory
//
// Keys (everything else flows to the focused session):
//   Ctrl-Q          exit
//   Tab             cycle focus forward
//   Alt+Left        cycle focus backward
//   F1              maximize/restore the sidebar (hides the terminal pane)
//   F2              rename focused session (modal prompt)
//   F3              open lazygit scoped to the focused session's cwd
//   F4              open a path prompt to spawn a new session
//   F5              toggle the dev runner (`bin/dev` / `npm run dev`)
//                   for the focused session and open the URL in a browser
//   F6              kill focused session (press twice within 3s to confirm)
//
// Path-prompt keys (while prompt is open):
//   Esc             cancel
//   Enter           confirm + spawn
//   Tab             autocomplete (dirs only, longest common prefix)
//   Char            insert at cursor
//   Backspace/Del   delete
//   Left/Right      move cursor
//   Home/End        cursor to start/end
//   Ctrl-A/Ctrl-E   start/end (readline-style)
//   Ctrl-U          clear buffer
//   Ctrl-W          kill word (path segment back to last `/`)
//   Ctrl-Q          still exits oversaight (escape hatch)
// Shift+Tab is deliberately NOT intercepted — Claude uses it to cycle
// modes, so it passes through to the focused session as BackTab.
//
// While lazygit is up: every key (except Ctrl-Q) goes to lazygit;
// focus cycling and auto-focus are suppressed. Close lazygit with its
// own `q` to return to the normal pane.
//
// State persistence: `~/.cache/oversaight/state.json` stores cwds,
// last focus, and Claude session ids. On startup with no positional
// args, oversaight resumes from this. Pass cwds explicitly to bypass.

mod hook_server;
mod sidebar;
mod state;
mod status_bar;

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Position, Rect},
    style::{Color, Style},
    widgets::{Block, Borders, Clear, Paragraph},
    Terminal,
};
use tui_term::widget::PseudoTerminal;

// ============================================================
// Session
// ============================================================

/// One Claude process + its PTY + everything the UI needs to render and
/// interact with it. App holds a `Vec<Session>` with a `focused` index.
struct Session {
    /// Display name in the sidebar. Defaults to the cwd basename.
    name: String,
    cwd: PathBuf,
    branch: Option<String>,
    /// Our oversaight-side id. Passed to the child as `OVERSAIGHT_SESSION`,
    /// echoed back by the hook command in the URL query string, and used
    /// in `drain_events` to route inbound events to the right session.
    uuid: String,
    parser: Arc<Mutex<vt100::Parser>>,
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    status: sidebar::Status,
    /// `true` if an event landed for this session while it wasn't focused.
    /// Cleared the moment the user focuses it — see `App::cycle_focus`.
    pinged: bool,
    /// Working tree has uncommitted changes (per `git status --porcelain`).
    /// Refreshed on focus change and after lazygit exits.
    dirty: bool,
    /// Claude's internal session id, learned from the first hook event
    /// for this session. Persisted to state.json so a future oversaight
    /// run can `claude --resume <id>` to pick up where we left off.
    claude_session_id: Option<String>,
    /// When `Some`, this session was spawned with `claude --worktree <name>`.
    /// Claude created (or reused) `.claude/worktrees/<name>/` at the
    /// repo root and is operating there. The display path / git queries
    /// use `effective_cwd()` which folds this in.
    worktree_name: Option<String>,
    /// M9: when `Some`, a `bin/dev`-style runner is running for this
    /// session. Reset by `check_dev_exits` when the process tree dies
    /// (either user-triggered via F5 toggle, or because the dev server
    /// crashed on its own).
    dev: Option<DevRun>,
    /// M10: timestamp of the last Windows toast fired for this
    /// session. Used as a per-session throttle so a chatty session
    /// can't spam toasts (one toast per `OVERSAIGHT_NOTIFY_THROTTLE_SECS`
    /// window). Other sessions still notify independently.
    last_toast_at: Option<Instant>,
}

impl Session {
    /// Where Claude is actually running. For bare sessions = cwd; for
    /// worktree sessions = `cwd/.claude/worktrees/<name>`. Git queries
    /// and the status bar both want this, not the literal `cwd` we
    /// handed to CommandBuilder.
    fn effective_cwd(&self) -> PathBuf {
        match &self.worktree_name {
            Some(name) => self.cwd.join(".claude/worktrees").join(name),
            None => self.cwd.clone(),
        }
    }
}

impl Session {
    /// Spawn a single `claude` process attached to a fresh PTY. `inner`
    /// is the rect that the terminal pane will render into — the PTY
    /// and the parser are both sized to it so the first frame is correct.
    fn spawn(
        name: String,
        cwd: PathBuf,
        uuid: String,
        hook_port: u16,
        inner: Rect,
        resume_id: Option<&str>,
        worktree_name: Option<String>,
    ) -> Result<Self> {
        // Branch and dirty are queried from the *effective* cwd —
        // i.e., the worktree dir for worktree sessions. At spawn time
        // the worktree dir may not exist yet (Claude creates it after
        // the child starts), so these initial values can be wrong;
        // the focus-change refresh corrects them.
        let effective = match &worktree_name {
            Some(n) => cwd.join(".claude/worktrees").join(n),
            None => cwd.clone(),
        };
        let branch = current_branch(&effective);
        let dirty = is_dirty(&effective);

        let pty_size = PtySize {
            rows: inner.height,
            cols: inner.width,
            pixel_width: 0,
            pixel_height: 0,
        };
        let pty = native_pty_system().openpty(pty_size)?;

        let mut cmd = CommandBuilder::new("claude");
        cmd.cwd(&cwd);
        cmd.env("OVERSAIGHT_PORT", hook_port.to_string());
        cmd.env("OVERSAIGHT_SESSION", &uuid);
        // We inherit the parent env (portable-pty default), which means
        // when oversaight is launched from inside a tmux pane the child
        // also sees TMUX/TMUX_PANE set. Claude Code reads those and
        // prints a focus-events warning meant for *actual* tmux panes —
        // but we're a PTY, not tmux. Strip them so Claude doesn't get
        // confused.
        cmd.env_remove("TMUX");
        cmd.env_remove("TMUX_PANE");
        // Resume by Claude session id if we have one. If the id is
        // stale (e.g., transcript was deleted), claude prints an error
        // and exits — the user can F2 to kill the dead session.
        if let Some(id) = resume_id {
            cmd.arg("--resume");
            cmd.arg(id);
        }
        // Worktree mode: Claude handles creation, branch (`worktree-<name>`),
        // and auto-cleanup-on-clean. Dirty worktrees persist across runs
        // and reusing the same name re-enters them.
        if let Some(wt) = &worktree_name {
            cmd.arg("--worktree");
            cmd.arg(wt);
        }
        let child = pty.slave.spawn_command(cmd)?;
        drop(pty.slave);

        let parser = Arc::new(Mutex::new(vt100::Parser::new(
            inner.height,
            inner.width,
            0,
        )));

        // Per-PTY reader thread. One blocking OS thread per session is
        // fine at the scales we care about; M5+ may switch to tokio once
        // the session count or feature set demands it.
        let mut reader = pty.master.try_clone_reader()?;
        let parser_for_reader = Arc::clone(&parser);
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => parser_for_reader.lock().unwrap().process(&buf[..n]),
                    Err(_) => break,
                }
            }
        });

        let writer = pty.master.take_writer()?;

        Ok(Self {
            name,
            cwd,
            branch,
            uuid,
            parser,
            master: pty.master,
            writer,
            child,
            status: sidebar::Status::Idle,
            pinged: false,
            dirty,
            // We accept resume_id eagerly here so we know it from frame 1.
            // If it was None at spawn time, drain_events will fill it in
            // when the first hook event arrives.
            claude_session_id: resume_id.map(|s| s.to_string()),
            worktree_name,
            dev: None,
            last_toast_at: None,
        })
    }
}

// ============================================================
// DevRun (M9)
// ============================================================

/// A running dev stack (Foreman / `bin/dev` / `npm run dev` / etc.) for
/// one session. Spawned through a real PTY (via portable-pty) so the
/// runner's stdio is line-buffered — short-lived crashes flush their
/// output to the log immediately instead of getting eaten by libc's
/// 4KB block-buffered file mode. portable-pty uses setsid internally
/// so the child is its own session leader and `process_id()` doubles
/// as the pgid for our `kill(-pgid, SIGTERM)` shutdown.
struct DevRun {
    /// Owned child handle. `process_id()` is the pgid.
    child: Box<dyn portable_pty::Child + Send + Sync>,
    /// TCP port we allocated for this stack (passed as `PORT` env).
    port: u16,
    /// Display label for the status bar / log message — e.g. "bin/dev",
    /// "npm run dev". Not used for anything else.
    #[allow(dead_code)]
    label: String,
    /// Where the runner's stdout + stderr are tee'd to. Stored so a
    /// future sidebar redesign can surface it for `tail -f`; also
    /// surfaced in crash toasts.
    log_path: PathBuf,
    /// `true` after `kill_dev` so `check_dev_exits` can tell a
    /// user-triggered SIGTERM apart from a runner that crashed on its
    /// own. We only toast for the crash path.
    killed_by_user: bool,
    /// PTY master handle. We don't write to it (the dev runner has no
    /// stdin we care about), but holding it keeps the PTY alive while
    /// the reader thread is consuming output.
    #[allow(dead_code)]
    master: Box<dyn MasterPty + Send>,
}

impl DevRun {
    /// pgid for `libc::kill(-pgid, …)`. `None` if the OS lost track
    /// of the child (rare; defensive handling at the call site).
    fn pgid(&self) -> Option<i32> {
        self.child.process_id().map(|p| p as i32)
    }
}

// ============================================================
// LazygitPane
// ============================================================

/// A transient PTY pane that takes over the terminal area while open.
/// On EOF (the lazygit process exits), the reader thread sets `exited`
/// to true; the main loop notices and drops the pane on the next tick.
struct LazygitPane {
    parser: Arc<Mutex<vt100::Parser>>,
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    /// `Arc<AtomicBool>` is the canonical cross-thread "did this happen?"
    /// signaler in std-only Rust. The reader thread flips it with
    /// `Release` ordering on EOF; the main loop reads with `Acquire`.
    /// That pair guarantees any writes that *preceded* the store are
    /// visible after the load — overkill for a bool, but the right
    /// habit for memory-ordering with shared state.
    exited: Arc<AtomicBool>,
    /// Index of the session whose cwd this lazygit was opened for.
    /// Used to refresh that session's `dirty` flag on close — commits
    /// made inside lazygit would otherwise leave the marker stale.
    for_session: usize,
}

impl LazygitPane {
    fn spawn(cwd: &Path, inner: Rect, for_session: usize) -> Result<Self> {
        let pty_size = PtySize {
            rows: inner.height,
            cols: inner.width,
            pixel_width: 0,
            pixel_height: 0,
        };
        let pty = native_pty_system().openpty(pty_size)?;

        let mut cmd = CommandBuilder::new("lazygit");
        cmd.cwd(cwd);
        // Same TMUX-strip as Session::spawn — lazygit doesn't care, but
        // we want consistent child env across all spawns.
        cmd.env_remove("TMUX");
        cmd.env_remove("TMUX_PANE");
        let child = pty.slave.spawn_command(cmd)?;
        drop(pty.slave);

        let parser = Arc::new(Mutex::new(vt100::Parser::new(
            inner.height,
            inner.width,
            0,
        )));
        let exited = Arc::new(AtomicBool::new(false));

        let mut reader = pty.master.try_clone_reader()?;
        let parser_for_reader = Arc::clone(&parser);
        let exited_for_reader = Arc::clone(&exited);
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => parser_for_reader.lock().unwrap().process(&buf[..n]),
                    Err(_) => break,
                }
            }
            // EOF on master = child process closed. Signal main loop.
            exited_for_reader.store(true, Ordering::Release);
        });

        let writer = pty.master.take_writer()?;

        Ok(Self {
            parser,
            master: pty.master,
            writer,
            child,
            exited,
            for_session,
        })
    }
}

/// Generate a new session id. Stable within one oversaight process.
///
/// `static` + `AtomicU64` is the lockless-counter idiom in Rust:
///   - `static` items live for the program's lifetime, no per-call init.
///   - `AtomicU64` lets us increment from any thread without a Mutex.
///   - `Ordering::SeqCst` is the "just don't think about it" memory order;
///     plenty for a counter where we just need monotonicity.
fn next_session_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    format!("s{}", n + 1)
}

/// Derive a session name from its cwd. Falls back to "session" for
/// pathological cases (root, trailing slash with no basename).
fn name_from_cwd(cwd: &Path) -> String {
    cwd.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "session".to_string())
}

// ============================================================
// PromptState (M7)
// ============================================================

/// What this prompt is for. The buffer/cursor/error machinery is the
/// same in every case; only the *title*, *Tab behavior*, and *Enter
/// behavior* differ. We dropped `Copy` so variants can carry data
/// (NewSessionName needs a PathBuf for the previously-validated cwd).
#[derive(Clone)]
enum PromptKind {
    /// F4 step 1: validate buffer as a directory path and chain to
    /// NewSessionName. Tab autocompletes against the filesystem.
    NewSession,
    /// F4 step 2: optional name input. Blank → defaults to the auto-
    /// generated session uuid (`s1`, `s2`, …). Tab is a no-op.
    /// The cwd carries the canonicalized path from step 1.
    NewSessionName { cwd: PathBuf },
    /// F2: trim buffer and rename the focused session. Tab is a no-op.
    RenameSession,
}

impl PromptKind {
    fn title(&self) -> &'static str {
        match self {
            PromptKind::NewSession => " Spawn new session ",
            PromptKind::NewSessionName { .. } => " Name session ",
            PromptKind::RenameSession => " Rename session ",
        }
    }
}

/// State for an open modal prompt. While `App.prompt` is `Some`, every
/// key event is intercepted by `handle_prompt_key`; the prompt renders
/// as a centered floating modal; the hardware cursor is positioned at
/// `cursor`. Esc cancels, Enter confirms.
struct PromptState {
    kind: PromptKind,
    /// The text being edited. Owned so we can mutate freely.
    buffer: String,
    /// Byte offset of the cursor into `buffer`. We keep it on char
    /// boundaries — `prev_char_boundary` / `next_char_boundary` help
    /// arrow keys + Backspace handle multi-byte chars correctly even
    /// though our paths are typically ASCII.
    cursor: usize,
    /// Most recent validation error (e.g. "not a directory"). Cleared
    /// on the next edit so the user knows their fix took.
    error: Option<String>,
    /// Populated by Tab when autocomplete has multiple matches and
    /// the LCP can't advance past what the user typed. Rendered as a
    /// short candidate list below the input. Cleared on any subsequent
    /// edit because the list is tied to the buffer at completion time.
    matches: Vec<String>,
}

// ============================================================
// App
// ============================================================

struct App {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    sessions: Vec<Session>,
    /// Index into `sessions` for the currently visible/keystroke-receiving
    /// session. Invariant: `focused < sessions.len()`.
    focused: usize,
    event_rx: mpsc::Receiver<hook_server::InboundEvent>,

    // -- M4 auto-focus state --
    /// Monotonic timestamp of the last key event we processed. We compare
    /// `Instant::now() - last_input_at` against the idle threshold to
    /// decide whether to surface a pending session. `Instant` (as opposed
    /// to `SystemTime`) is guaranteed monotonic and immune to wall-clock
    /// jumps — the right primitive for "how long since X".
    last_input_at: Instant,

    /// FIFO of session indices that are awaiting attention. Pushed when a
    /// session transitions INTO `NeedsInput` while not focused; popped
    /// (or GC'd) when the session leaves `NeedsInput` or becomes focused.
    /// `VecDeque` gives O(1) push_back / pop_front; over the small N of
    /// sessions we run, the `contains()` dedupe check is also trivial.
    attention_queue: VecDeque<usize>,

    // -- M5 lazygit pane --
    /// When `Some`, a lazygit child process owns the terminal pane.
    /// Keystrokes (other than Ctrl-Q) go to it; sessions keep running
    /// in the background. Replaces normal session rendering until
    /// the user closes lazygit via its own `q`.
    lazygit: Option<LazygitPane>,

    // -- M6 lifecycle --
    /// Hook server port — stashed so F4 (spawn new session) can pass it
    /// to fresh Sessions without us having to rebind.
    hook_port: u16,
    /// `Some(when)` while a kill confirmation is armed. We compare
    /// `Instant::now() - when` against a 3s timeout: second F2 within
    /// the window confirms; anything else cancels.
    pending_kill: Option<Instant>,

    // -- M7 path prompt --
    /// `Some` while F4's modal path prompt is open. While Some, all
    /// keystrokes are routed to the prompt; maybe_auto_focus is
    /// suppressed; the status row renders the prompt instead.
    prompt: Option<PromptState>,

    // -- M9 transient feedback --
    /// Short-lived status-bar toast for actions that would otherwise
    /// silently no-op (no dev runner, can't kill last session, etc.).
    /// Expires ~3s after creation. pending_kill outranks it; modal
    /// prompts also override.
    toast: Option<(Instant, String)>,

    // -- F1 sidebar maximize --
    /// When `true`, the sidebar expands to fill the body and the
    /// terminal pane isn't rendered. PTYs keep running in the
    /// background; flipping back snaps to the live Claude state.
    sidebar_maximized: bool,

    // -- Ctrl-Q exit confirm --
    /// `Some(when)` while a Ctrl-Q quit-confirm is armed. Same
    /// 3s-or-cancel-on-other-key pattern as `pending_kill`. We only
    /// arm this when `should_confirm_quit` returns true — i.e. at
    /// least one session is Working or NeedsInput.
    pending_quit: Option<Instant>,

    // -- Tunable timings --
    /// How long the user must be idle (no keystrokes) before
    /// auto-focus kicks in. Default 150ms; override with
    /// `OVERSAIGHT_AUTO_FOCUS_MS`.
    auto_focus_ms: u64,
    /// Main-loop poll timeout — the upper bound on how long we wait
    /// for the next keystroke before redrawing / draining events.
    /// Default 25ms; override with `OVERSAIGHT_TICK_MS`.
    tick_ms: u64,
    /// Parsed `OVERSAIGHT_AUX_PORTS` bases. `find_free_port` probes
    /// `base + offset` for each entry alongside the web port so an
    /// external process holding e.g. log_agent's 9999 bumps us to
    /// the next clean offset.
    aux_ports: Vec<u16>,

    // -- M10 Windows toast on attention --
    /// Whether to fire Windows toasts when a session transitions to
    /// NeedsInput and the user has been idle. True on WSL by default;
    /// disable with `OVERSAIGHT_NOTIFY=0`.
    notify_enabled: bool,
    /// How long the user must be idle (no keystrokes) before a
    /// NeedsInput transition triggers a Windows toast. Default 5s;
    /// override with `OVERSAIGHT_NOTIFY_IDLE_SECS`. The PowerShell
    /// script's foreground-window check is the real "are they here?"
    /// gate; this just keeps us from spawning powershell while the
    /// user is actively typing.
    notify_idle_secs: u64,
    /// Per-session toast throttle in seconds. One toast per session
    /// per this window — even if the same session pings repeatedly.
    /// Other sessions still notify independently. Default 30s;
    /// override with `OVERSAIGHT_NOTIFY_THROTTLE_SECS`.
    notify_throttle_secs: u64,
    /// AppUserModelID for the toast notifier. Toasts only display
    /// when Windows recognizes the AUMID as registered. Default
    /// `Microsoft.WSL` — a stable system AUMID always present on a
    /// WSL host, branded "WSL" in the Action Center. Override with
    /// `OVERSAIGHT_NOTIFY_AUMID` (e.g. Windows Terminal's
    /// `Microsoft.WindowsTerminal_8wekyb3d8bbwe!App`). The full list
    /// is available via `powershell.exe -NoProfile -Command
    /// "Get-StartApps | ForEach-Object { $_.AppID }"`.
    ///
    /// Avoid the local `Microsoft.AutoGenerated.{GUID}` AUMIDs —
    /// those change per-install (and across distro reinstalls) so
    /// they make for a fragile config.
    notify_aumid: String,
}

impl App {
    /// `cwds`, `resume_ids`, and `names` are parallel slices. `names[i]`
    /// is a user-given name from state.json; `None` means "derive from
    /// cwd basename" (the default).
    fn new(
        cwds: Vec<PathBuf>,
        resume_ids: Vec<Option<String>>,
        names: Vec<Option<String>>,
        last_focused: usize,
    ) -> Result<Self> {
        if cwds.is_empty() {
            return Err(anyhow!("no session cwds provided"));
        }
        // We accept a mismatch in lengths defensively — if state.json
        // gets out of sync somehow, pad with None rather than panic.
        let resume_ids = if resume_ids.len() == cwds.len() {
            resume_ids
        } else {
            cwds.iter().map(|_| None).collect()
        };
        let names = if names.len() == cwds.len() {
            names
        } else {
            cwds.iter().map(|_| None).collect()
        };

        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let terminal = Terminal::new(CrosstermBackend::new(stdout))?;

        let size = terminal.size()?;
        // At startup sidebar is never maximized; pass false explicitly.
        let regions = compute_regions(Rect::new(0, 0, size.width, size.height), false);

        // Hook server first — we need its port for the child env vars.
        let (event_tx, event_rx) = mpsc::channel();
        let hook_port = hook_server::spawn(event_tx)?;

        let mut sessions = Vec::with_capacity(cwds.len());
        for ((cwd, resume_id), name_opt) in
            cwds.into_iter().zip(resume_ids).zip(names)
        {
            let name = name_opt.unwrap_or_else(|| name_from_cwd(&cwd));
            let uuid = next_session_id();
            sessions.push(Session::spawn(
                name,
                cwd,
                uuid,
                hook_port,
                regions.terminal_inner,
                resume_id.as_deref(),
                // Startup sessions are always bare — they're the first
                // session per cwd by definition.
                None,
            )?);
        }

        // Clamp last_focused to a valid index — stale state could point
        // past the current session count.
        let focused = last_focused.min(sessions.len().saturating_sub(1));

        // Parse OVERSAIGHT_AUX_PORTS once at boot. Bad tokens surface
        // as an initial toast so a typo doesn't quietly disable the
        // collision probing the user thought they had on.
        let aux_raw = std::env::var("OVERSAIGHT_AUX_PORTS").ok();
        let (aux_ports, bad_tokens) = parse_aux_ports(aux_raw.as_deref());
        let toast = if bad_tokens.is_empty() {
            None
        } else {
            Some((
                Instant::now(),
                format!(
                    "OVERSAIGHT_AUX_PORTS: ignored bad value(s): {}",
                    bad_tokens.join(", ")
                ),
            ))
        };

        Ok(Self {
            terminal,
            sessions,
            focused,
            event_rx,
            last_input_at: Instant::now(),
            attention_queue: VecDeque::new(),
            lazygit: None,
            hook_port,
            pending_kill: None,
            prompt: None,
            toast,
            sidebar_maximized: false,
            pending_quit: None,
            auto_focus_ms: parse_ms_env("OVERSAIGHT_AUTO_FOCUS_MS", 150),
            tick_ms: parse_ms_env("OVERSAIGHT_TICK_MS", 25),
            aux_ports,
            // Windows toasts: enabled if we look like we're on WSL
            // *and* the user didn't disable via OVERSAIGHT_NOTIFY.
            // `WSL_DISTRO_NAME` is set by WSL2 on every shell session.
            notify_enabled: std::env::var("WSL_DISTRO_NAME").is_ok()
                && !matches!(
                    std::env::var("OVERSAIGHT_NOTIFY").as_deref(),
                    Ok("0") | Ok("false") | Ok("no") | Ok("off")
                ),
            notify_idle_secs: std::env::var("OVERSAIGHT_NOTIFY_IDLE_SECS")
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(5),
            notify_throttle_secs: std::env::var("OVERSAIGHT_NOTIFY_THROTTLE_SECS")
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(30),
            notify_aumid: std::env::var("OVERSAIGHT_NOTIFY_AUMID")
                .unwrap_or_else(|_| "Microsoft.WSL".to_string()),
        })
    }

    /// Should Ctrl-Q ask for confirmation? Yes if any session is
    /// mid-Working or waiting on user input — fat-fingering Ctrl-Q
    /// there is how you lose context. Pure-Idle sessions exit
    /// immediately without prompting.
    fn should_confirm_quit(&self) -> bool {
        self.sessions.iter().any(|s| {
            matches!(
                s.status,
                sidebar::Status::Working | sidebar::Status::NeedsInput
            )
        })
    }

    /// Set a transient status-bar message. Expires on its own ~3s
    /// later (see the top of `run`). Use for "would have silently
    /// no-op'd" feedback — not the place for long-form errors.
    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((Instant::now(), msg.into()));
    }

    fn run(&mut self) -> Result<()> {
        loop {
            // Expire stale kill-confirm arms so the banner doesn't hang
            // around forever after the user wanders off mid-confirm.
            if let Some(when) = self.pending_kill {
                if when.elapsed() > Duration::from_secs(3) {
                    self.pending_kill = None;
                }
            }
            // Same for quit-confirm.
            if let Some(when) = self.pending_quit {
                if when.elapsed() > Duration::from_secs(3) {
                    self.pending_quit = None;
                }
            }
            // Expire stale toasts on the same 3s budget.
            if let Some((when, _)) = &self.toast {
                if when.elapsed() > Duration::from_secs(3) {
                    self.toast = None;
                }
            }
            self.drain_events();
            self.check_lazygit_exit();
            self.check_dev_exits();
            self.maybe_auto_focus();
            self.draw()?;
            self.sync_size()?;

            if event::poll(Duration::from_millis(self.tick_ms))? {
                match event::read()? {
                    Event::Key(key) => {
                        // Any key event counts as "user is actively here"
                        // — even modifier-only presses or focus shortcuts.
                        // We bump this before the quit check so that the
                        // last-input bookkeeping is consistent even on
                        // the exit path.
                        self.last_input_at = Instant::now();

                        if is_quit(&key) {
                            // Confirm if any session is mid-Working or
                            // awaiting input. Otherwise immediate exit.
                            if !self.should_confirm_quit() {
                                return Ok(());
                            }
                            let armed = self
                                .pending_quit
                                .map(|w| w.elapsed() <= Duration::from_secs(3))
                                .unwrap_or(false);
                            if armed {
                                return Ok(());
                            }
                            self.pending_quit = Some(Instant::now());
                            continue;
                        }
                        // Any non-Ctrl-Q key cancels the quit arm.
                        if self.pending_quit.is_some() {
                            self.pending_quit = None;
                        }

                        // Path-prompt takeover: when F4's prompt is open,
                        // every key (other than Ctrl-Q above) is consumed
                        // by the line editor. Order matters — this comes
                        // before the lazygit check since the prompt can't
                        // coexist with lazygit anyway.
                        if self.prompt.is_some() {
                            self.handle_prompt_key(&key)?;
                            continue;
                        }

                        // Lazygit takeover: while a lazygit pane is open,
                        // every other key flows to it. No focus cycling,
                        // no F3 (it's already open) — just keystrokes
                        // routed straight to lazygit's writer. The user
                        // exits via lazygit's own `q`.
                        if self.lazygit.is_some() {
                            let bytes = key_to_bytes(&key);
                            if !bytes.is_empty() {
                                // `as_mut().unwrap()` is justified by the
                                // is_some() check above; no race because
                                // we're on a single thread here.
                                let lg = self.lazygit.as_mut().unwrap();
                                lg.writer.write_all(&bytes)?;
                                lg.writer.flush()?;
                            }
                            continue;
                        }

                        if is_maximize_key(&key) {
                            // Toggle the sidebar's full-body mode.
                            self.sidebar_maximized = !self.sidebar_maximized;
                            continue;
                        }
                        if is_lazygit_key(&key) {
                            self.open_lazygit()?;
                            continue;
                        }
                        if is_new_session_key(&key) {
                            self.enter_new_session_prompt();
                            continue;
                        }
                        if is_rename_key(&key) {
                            self.enter_rename_prompt();
                            continue;
                        }
                        if is_dev_key(&key) {
                            // M9: toggle the dev runner for the focused
                            // session. Errors are swallowed for now —
                            // future polish surfaces them in a banner.
                            let _ = self.toggle_dev();
                            continue;
                        }
                        if is_kill_key(&key) {
                            // First press arms; second press within 3s
                            // confirms. Stale arms (> 3s) get cleared and
                            // this press re-arms fresh.
                            let stale = self
                                .pending_kill
                                .map(|when| when.elapsed() > Duration::from_secs(3))
                                .unwrap_or(true);
                            if !stale {
                                self.kill_focused_session()?;
                                self.pending_kill = None;
                            } else {
                                self.pending_kill = Some(Instant::now());
                            }
                            continue;
                        }
                        // Any non-kill key during arming cancels the arm
                        // (but the key still gets processed below).
                        if self.pending_kill.is_some() {
                            self.pending_kill = None;
                        }
                        // Check focus shortcuts BEFORE forwarding to the
                        // child. Tab would otherwise be encoded as `\t`
                        // and sent to Claude; Alt+Left as ESC[1;3D.
                        if is_focus_next(&key) {
                            self.cycle_focus(true);
                            continue;
                        }
                        if is_focus_prev(&key) {
                            self.cycle_focus(false);
                            continue;
                        }
                        let bytes = key_to_bytes(&key);
                        if !bytes.is_empty() {
                            // Route to the focused session only.
                            // `&mut self.sessions[self.focused]` panics if
                            // out of range — which is impossible given the
                            // invariant on `focused`.
                            let s = &mut self.sessions[self.focused];
                            s.writer.write_all(&bytes)?;
                            s.writer.flush()?;
                        }
                    }
                    Event::Resize(_, _) => { /* handled by sync_size */ }
                    _ => {}
                }
            }
        }
    }

    /// Move focus +/-1 with wrap-around. The modular arithmetic uses
    /// `(focused + n - 1) % n` for "previous" to avoid underflow on
    /// unsigned types — subtracting 1 from 0 would panic on debug.
    fn cycle_focus(&mut self, forward: bool) {
        let n = self.sessions.len();
        if n <= 1 {
            return;
        }
        self.focused = if forward {
            (self.focused + 1) % n
        } else {
            (self.focused + n - 1) % n
        };
        // Clear the ping marker on the now-focused session — the user
        // has acknowledged it by looking at it.
        self.sessions[self.focused].pinged = false;
        // Also drop it from the attention queue: a manual focus is the
        // user telling us "yes, I see this one; don't auto-yank me here
        // again next idle cycle."
        self.attention_queue.retain(|&idx| idx != self.focused);
        // Refresh dirty: the user may have made commits in another
        // terminal since the last time we focused this session.
        self.refresh_session_git(self.focused);
    }

    /// Refresh `branch` and `dirty` for one session by re-running git
    /// at the session's *effective* cwd (the worktree dir if this is a
    /// worktree session, else the plain cwd). Synchronous — fine for
    /// low-frequency triggers (focus change, lazygit close). Don't put
    /// this on the per-tick hot path.
    fn refresh_session_git(&mut self, idx: usize) {
        let effective = self.sessions[idx].effective_cwd();
        // Compute first (immutable borrow ends with the call return),
        // then store. Sequencing the borrows like this sidesteps E0502.
        let branch = current_branch(&effective);
        let dirty = is_dirty(&effective);
        self.sessions[idx].branch = branch;
        self.sessions[idx].dirty = dirty;
    }

    // ---- M9 dev runner ----

    /// F5: toggle the dev runner for the focused session. If already
    /// running, SIGTERM the process group (check_dev_exits will clear
    /// the field once it actually dies). If not, detect a runner,
    /// allocate a port, spawn, open the URL.
    fn toggle_dev(&mut self) -> Result<()> {
        let idx = self.focused;
        if self.sessions[idx].dev.is_some() {
            self.kill_dev(idx);
        } else {
            self.spawn_dev_for(idx)?;
        }
        Ok(())
    }

    /// Search ports 3000..=3999 for one that isn't already held by
    /// another session in this oversaight instance *and* can actually
    /// be bound right now.
    ///
    /// `OVERSAIGHT_AUX_PORTS` (comma-separated env var) lists *other*
    /// fixed ports the app uses in parallel — e.g. a log_agent on 9999.
    /// For each candidate offset (port - 3000) we also probe `base +
    /// offset` for every aux port; if any are already in use (say, by
    /// an external `bin/dev` running outside oversaight), we skip that
    /// offset entirely. Without this, oversaight would happily hand
    /// out offset 0 even when the surrounding ecosystem is using it.
    ///
    /// Probe-bind-then-drop has a tiny race window before the dev
    /// server claims the port — acceptable for a dev tool; worst case
    /// the runner fails to bind and `check_dev_exits` surfaces it.
    fn find_free_port(&self) -> Option<u16> {
        let used: std::collections::HashSet<u16> = self
            .sessions
            .iter()
            .filter_map(|s| s.dev.as_ref().map(|d| d.port))
            .collect();

        for port in 3000u16..=3999 {
            if used.contains(&port) {
                continue;
            }
            let offset = port - 3000;
            // Every aux port at this offset must also be free —
            // otherwise the app's secondary services would collide.
            // aux_ports was parsed once at App::new from
            // OVERSAIGHT_AUX_PORTS; bad tokens surfaced as a toast
            // then, so any entries here are valid u16s.
            let aux_clear = self.aux_ports.iter().all(|&base| {
                std::net::TcpListener::bind(("127.0.0.1", base + offset)).is_ok()
            });
            if !aux_clear {
                continue;
            }
            if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
                return Some(port);
            }
        }
        None
    }

    fn spawn_dev_for(&mut self, idx: usize) -> Result<()> {
        let cwd = self.sessions[idx].effective_cwd();
        let Some((argv, label)) = detect_runner(&cwd) else {
            self.set_toast("no dev runner: need bin/dev or package.json#scripts.dev");
            return Ok(());
        };
        let Some(port) = self.find_free_port() else {
            self.set_toast("no free port in 3000-3999");
            return Ok(());
        };

        let log_path = PathBuf::from(format!(
            "/tmp/oversaight-{}-dev.log",
            self.sessions[idx].uuid
        ));

        // Spawn through a PTY rather than redirecting stdout/stderr to
        // a file directly. The why: libc's stdio is fully buffered
        // (4KB blocks) when the FD isn't a TTY, so a runner that
        // crashes within ~50ms loses every byte of output it produced.
        // Wiring a PTY in flips the runner to line-buffered output;
        // we tee that into the log file with an explicit flush per
        // chunk so `tail -f` reflects reality.
        let pty_size = PtySize {
            rows: 24,
            cols: 200,
            pixel_width: 0,
            pixel_height: 0,
        };
        let pty = native_pty_system().openpty(pty_size)?;

        let mut cmd = CommandBuilder::new(&argv[0]);
        for arg in argv.iter().skip(1) {
            cmd.arg(arg);
        }
        cmd.cwd(&cwd);
        cmd.env("PORT", port.to_string());
        // Useful for apps with multiple ports in Procfile.dev (Sidekiq
        // dashboards, log agents, etc.) — define them as
        // `BASE_PORT + ${PORT_OFFSET:-0}` and parallel runs no longer
        // collide. PORT itself is also `3000 + offset`.
        cmd.env("PORT_OFFSET", port.saturating_sub(3000).to_string());
        // Same TMUX strip as Session::spawn — keep the runner unaware
        // of any tmux ancestor.
        cmd.env_remove("TMUX");
        cmd.env_remove("TMUX_PANE");

        let child = pty.slave.spawn_command(cmd)?;
        drop(pty.slave);

        // Tee PTY master → log file, flushing each chunk so a fast-fail
        // crash leaves usable bytes on disk.
        let mut reader = pty.master.try_clone_reader()?;
        let log_file = std::fs::File::create(&log_path)?;
        let mut writer = std::io::BufWriter::new(log_file);
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let _ = writer.write_all(&buf[..n]);
                        let _ = writer.flush();
                    }
                    Err(_) => break,
                }
            }
        });

        self.sessions[idx].dev = Some(DevRun {
            child,
            port,
            label: label.clone(),
            log_path,
            killed_by_user: false,
            master: pty.master,
        });

        // Fire-and-forget browser open. If it fails (e.g. headless WSL
        // without wslu), the user can still hit the URL manually.
        open_url(&format!("http://localhost:{}", port));
        self.set_toast(format!("dev: {} on :{}", label, port));
        Ok(())
    }

    /// SIGTERM the dev process group; do not clear the field. The
    /// next tick's `check_dev_exits` notices the exit and clears.
    fn kill_dev(&mut self, idx: usize) {
        if let Some(dev) = self.sessions[idx].dev.as_mut() {
            // Mark *before* the kill: `check_dev_exits` reads this
            // when it sees the child reaped, and we don't want a race
            // where the process is reaped between SIGTERM and our
            // setting the flag.
            dev.killed_by_user = true;
            if let Some(pgid) = dev.pgid() {
                // Negative pid = process group. `unsafe` because it's
                // an FFI call; semantically safe — kill with our own
                // child's pgid won't reach anyone else's process tree.
                unsafe {
                    libc::kill(-pgid, libc::SIGTERM);
                }
            }
        }
    }

    /// Each tick: drop any DevRun whose child has exited. Catches both
    /// user-triggered kills (kill_dev → SIGTERM → process exits) and
    /// crashes (server bailed on its own). For the crash path we set
    /// a toast pointing at the log file so the user can diagnose.
    fn check_dev_exits(&mut self) {
        // Collect crash messages outside the mutable borrow loop so
        // we can call `set_toast` (which also mutates `self`) after.
        let mut crash_msg: Option<String> = None;
        for session in &mut self.sessions {
            if let Some(dev) = session.dev.as_mut() {
                if matches!(dev.child.try_wait(), Ok(Some(_))) {
                    if !dev.killed_by_user {
                        crash_msg = Some(format!(
                            "{} exited — log: {}",
                            dev.label,
                            dev.log_path.display()
                        ));
                    }
                    session.dev = None;
                }
            }
        }
        if let Some(msg) = crash_msg {
            self.set_toast(msg);
        }
    }

    /// Spawn a lazygit child scoped to the focused session's cwd. No-op
    /// if a lazygit pane is already open.
    fn open_lazygit(&mut self) -> Result<()> {
        if self.lazygit.is_some() {
            return Ok(());
        }
        // Auto-restore the terminal pane if the sidebar is maximized —
        // lazygit needs the terminal area to render into.
        self.sidebar_maximized = false;
        let size = self.terminal.size()?;
        // Use the un-maximized layout (false) so lazygit gets the real
        // terminal_inner regardless of the previous max state.
        let regions = compute_regions(Rect::new(0, 0, size.width, size.height), false);
        let focused = self.focused;
        let cwd = self.sessions[focused].cwd.clone();
        self.lazygit = Some(LazygitPane::spawn(&cwd, regions.terminal_inner, focused)?);
        Ok(())
    }

    /// Spawn a new Claude session at the given cwd, using `name_opt`
    /// (trimmed) or the auto-generated uuid as the display name.
    /// Becomes focused immediately and clears any pending kill arm.
    ///
    /// Worktree decision: if the cwd is already in use by a live
    /// session AND the cwd is a git repo, spawn with `--worktree`.
    /// Otherwise bare. The first session in any given cwd is always
    /// bare (Claude requires the trust dialog before --worktree works).
    fn open_new_session_at(&mut self, cwd: PathBuf, name_opt: Option<String>) -> Result<()> {
        let size = self.terminal.size()?;
        // PTY sizing always uses the un-maximized layout — the PTY
        // tracks its real eventual rect.
        let regions = compute_regions(Rect::new(0, 0, size.width, size.height), false);
        let uuid = next_session_id();
        // `name_opt.unwrap_or_else(|| uuid.clone())` is the canonical
        // way to "use this value, or compute a default lazily". The
        // closure form (`unwrap_or_else`) skips the clone when the
        // user actually supplied a name.
        let name = name_opt.unwrap_or_else(|| uuid.clone());

        let cwd_collides = self.sessions.iter().any(|s| s.cwd == cwd);
        let worktree_name = if cwd_collides && is_git_repo(&cwd) {
            // Sanitize the display name into a git-branch-safe handle.
            // Deterministic — same input → same worktree, which is how
            // re-entering a dirty worktree works across runs.
            Some(sanitize_worktree_name(&name))
        } else {
            None
        };

        let session = Session::spawn(
            name,
            cwd,
            uuid,
            self.hook_port,
            regions.terminal_inner,
            None,
            worktree_name,
        )?;
        self.sessions.push(session);
        self.focused = self.sessions.len() - 1;
        self.pending_kill = None;
        self.save_state();
        Ok(())
    }

    /// Open the F4 path prompt. Pre-fills with the focused session's
    /// cwd — shortened to `~/...` if it's inside $HOME — cursor at the
    /// end. The user can immediately Enter to spawn there, edit, or
    /// autocomplete. `expand_tilde` resolves `~` at confirm/autocomplete
    /// time, so the short display doesn't break anything.
    fn enter_new_session_prompt(&mut self) {
        let cwd = shorten_home(&self.sessions[self.focused].cwd);
        // Ensure trailing slash so Tab autocompletes inside the dir
        // immediately, not against sibling names.
        let buffer = if cwd.ends_with('/') {
            cwd
        } else {
            format!("{}/", cwd)
        };
        let cursor = buffer.len();
        self.prompt = Some(PromptState {
            kind: PromptKind::NewSession,
            buffer,
            cursor,
            error: None,
            matches: Vec::new(),
        });
    }

    /// Open the F2 rename prompt. Pre-fills with the focused session's
    /// current name; cursor at the end.
    fn enter_rename_prompt(&mut self) {
        let buffer = self.sessions[self.focused].name.clone();
        let cursor = buffer.len();
        self.prompt = Some(PromptState {
            kind: PromptKind::RenameSession,
            buffer,
            cursor,
            error: None,
            matches: Vec::new(),
        });
    }

    /// Validate the prompt's buffer and perform the kind-specific
    /// action. On failure: keep the prompt open and stash an error;
    /// on success: either drop the prompt, or chain into the next
    /// prompt step (NewSession → NewSessionName).
    fn confirm_prompt(&mut self) -> Result<()> {
        // Take the prompt out so we can fully consume the buffer without
        // borrow gymnastics; if validation fails we put it back.
        let Some(mut prompt) = self.prompt.take() else {
            return Ok(());
        };
        // Match by reference so `prompt.buffer`/`prompt.error` remain
        // accessible — moving out of `prompt.kind` would partially
        // move the struct and complicate putting it back.
        match &prompt.kind {
            PromptKind::NewSession => {
                let expanded = expand_tilde(&prompt.buffer);
                match expanded.canonicalize() {
                    Ok(canonical) if canonical.is_dir() => {
                        // Chain into the optional-name prompt instead
                        // of spawning yet. Carry the validated cwd.
                        self.prompt = Some(PromptState {
                            kind: PromptKind::NewSessionName { cwd: canonical },
                            buffer: String::new(),
                            cursor: 0,
                            error: None,
                            matches: Vec::new(),
                        });
                    }
                    Ok(_) => {
                        prompt.error = Some(String::from("not a directory"));
                        self.prompt = Some(prompt);
                    }
                    Err(e) => {
                        prompt.error = Some(format!("{}", e));
                        self.prompt = Some(prompt);
                    }
                }
            }
            PromptKind::NewSessionName { cwd } => {
                // Blank → use the auto uuid; otherwise the user's
                // trimmed input. No validation can fail here — a
                // blank input is the documented default.
                let cwd = cwd.clone();
                let trimmed = prompt.buffer.trim();
                let name_opt = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
                self.open_new_session_at(cwd, name_opt)?;
            }
            PromptKind::RenameSession => {
                let new_name = prompt.buffer.trim().to_string();
                if new_name.is_empty() {
                    prompt.error = Some(String::from("name cannot be empty"));
                    self.prompt = Some(prompt);
                } else {
                    self.sessions[self.focused].name = new_name;
                    self.save_state();
                }
            }
        }
        Ok(())
    }

    /// Dispatch a key event to the path prompt's mini line-editor.
    /// Every key in this handler is *consumed* — nothing here flows
    /// through to the focused session.
    fn handle_prompt_key(&mut self, key: &KeyEvent) -> Result<()> {
        // Clear any sticky error on the next edit-like input.
        let edits = matches!(
            key.code,
            KeyCode::Char(_)
                | KeyCode::Backspace
                | KeyCode::Delete
                | KeyCode::Tab
        );
        if edits {
            if let Some(p) = self.prompt.as_mut() {
                p.error = None;
            }
        }
        // Buffer-mutating keys also invalidate any cached match list
        // (Tab populates the list; the next edit makes it stale).
        let buffer_mutates = matches!(
            key.code,
            KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete
        );
        if buffer_mutates {
            if let Some(p) = self.prompt.as_mut() {
                p.matches.clear();
            }
        }

        match key.code {
            KeyCode::Esc => {
                self.prompt = None;
            }
            KeyCode::Enter => {
                self.confirm_prompt()?;
            }
            KeyCode::Tab => {
                if let Some(p) = self.prompt.as_mut() {
                    // Tab only autocompletes for path-style prompts.
                    // Rename has no FS to complete against — silent no-op.
                    if matches!(p.kind, PromptKind::NewSession) {
                        match autocomplete_path(&p.buffer) {
                            AutocompleteResult::Completed(s) => {
                                p.buffer = s;
                                p.cursor = p.buffer.len();
                                p.matches.clear();
                            }
                            AutocompleteResult::Ambiguous(m) => {
                                p.matches = m;
                            }
                            AutocompleteResult::None => {
                                p.matches.clear();
                            }
                        }
                    }
                }
            }
            KeyCode::Backspace => {
                if let Some(p) = self.prompt.as_mut() {
                    if p.cursor > 0 {
                        let prev = prev_char_boundary(&p.buffer, p.cursor);
                        p.buffer.replace_range(prev..p.cursor, "");
                        p.cursor = prev;
                    }
                }
            }
            KeyCode::Delete => {
                if let Some(p) = self.prompt.as_mut() {
                    if p.cursor < p.buffer.len() {
                        let next = next_char_boundary(&p.buffer, p.cursor);
                        p.buffer.replace_range(p.cursor..next, "");
                    }
                }
            }
            KeyCode::Left => {
                if let Some(p) = self.prompt.as_mut() {
                    if p.cursor > 0 {
                        p.cursor = prev_char_boundary(&p.buffer, p.cursor);
                    }
                }
            }
            KeyCode::Right => {
                if let Some(p) = self.prompt.as_mut() {
                    if p.cursor < p.buffer.len() {
                        p.cursor = next_char_boundary(&p.buffer, p.cursor);
                    }
                }
            }
            KeyCode::Home => {
                if let Some(p) = self.prompt.as_mut() {
                    p.cursor = 0;
                }
            }
            KeyCode::End => {
                if let Some(p) = self.prompt.as_mut() {
                    p.cursor = p.buffer.len();
                }
            }
            KeyCode::Char(c) => {
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    if let Some(p) = self.prompt.as_mut() {
                        match c {
                            'a' => p.cursor = 0,
                            'e' => p.cursor = p.buffer.len(),
                            'u' => {
                                p.buffer.clear();
                                p.cursor = 0;
                            }
                            'w' => {
                                // Path-segment kill-word: back to last `/`.
                                // Familiar shell muscle-memory.
                                let new_cursor = prev_word_boundary(&p.buffer, p.cursor);
                                p.buffer.replace_range(new_cursor..p.cursor, "");
                                p.cursor = new_cursor;
                            }
                            _ => {}
                        }
                    }
                } else if let Some(p) = self.prompt.as_mut() {
                    p.buffer.insert(p.cursor, c);
                    p.cursor += c.len_utf8();
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Kill the focused session. Refuses if it's the only one (would
    /// leave the UI empty — better to Ctrl-Q out). Remaps the attention
    /// queue and lazygit pane's `for_session` to account for the
    /// shifted indices.
    fn kill_focused_session(&mut self) -> Result<()> {
        if self.sessions.len() <= 1 {
            self.set_toast("can't kill the only session — Ctrl-Q to quit");
            return Ok(());
        }
        let removed = self.focused;
        let mut s = self.sessions.remove(removed);
        // Kill any dev runner attached to the session being removed —
        // otherwise it'd outlive its owner. The session is fully owned
        // here so we touch s.dev directly rather than going through
        // kill_dev (which expects a session index).
        if let Some(dev) = s.dev.as_ref() {
            if let Some(pgid) = dev.pgid() {
                unsafe {
                    libc::kill(-pgid, libc::SIGTERM);
                }
            }
        }
        let _ = s.child.kill();

        // After removing `removed`:
        //   - any index > removed shifts down by 1
        //   - any index == removed becomes invalid (must drop)
        let remap = |idx: usize| -> Option<usize> {
            use std::cmp::Ordering;
            match idx.cmp(&removed) {
                Ordering::Less => Some(idx),
                Ordering::Equal => None,
                Ordering::Greater => Some(idx - 1),
            }
        };

        // Remap attention queue. `mem::take` + collect is a common
        // pattern when you need to transform a collection while
        // borrowing self mutably — avoids the "can't borrow twice" trap.
        let old_queue: VecDeque<usize> = std::mem::take(&mut self.attention_queue);
        self.attention_queue = old_queue.into_iter().filter_map(remap).collect();

        // Remap lazygit's for_session if it pointed past the removal.
        // (It can't equal `removed` here: while lazygit is up the user
        // can't even hit F2 in this code path — we route everything to
        // lazygit. But defensive remap is cheap.)
        if let Some(lg) = self.lazygit.as_mut() {
            if let Some(new_idx) = remap(lg.for_session) {
                lg.for_session = new_idx;
            }
        }

        // Adjust focused: prefer staying at the same slot (now showing
        // the next session) unless we were at the end.
        if self.focused >= self.sessions.len() {
            self.focused = self.sessions.len() - 1;
        }

        self.save_state();
        Ok(())
    }

    /// Build the persisted snapshot and write it. Best-effort —
    /// failures here are logged into oblivion (no log infra yet) and
    /// shouldn't block the user.
    fn save_state(&self) {
        let snapshot = state::PersistedState {
            last_focused: self.focused,
            sessions: self
                .sessions
                .iter()
                .map(|s| state::PersistedSession {
                    cwd: s.cwd.clone(),
                    claude_session_id: s.claude_session_id.clone(),
                    // Persist names only if they diverge from the
                    // derived-from-cwd default. Keeps state.json clean
                    // for the common case where nobody renamed.
                    name: {
                        let derived = name_from_cwd(&s.cwd);
                        if s.name == derived {
                            None
                        } else {
                            Some(s.name.clone())
                        }
                    },
                    worktree_name: s.worktree_name.clone(),
                })
                .collect(),
        };
        let _ = state::save(&snapshot);
    }

    /// If the lazygit pane's reader thread signaled exit, drop the pane
    /// and refresh the underlying session's dirty flag (commits made
    /// inside lazygit would otherwise leave the marker stale).
    fn check_lazygit_exit(&mut self) {
        let should_close = self
            .lazygit
            .as_ref()
            .map(|lg| lg.exited.load(Ordering::Acquire))
            .unwrap_or(false);
        if !should_close {
            return;
        }
        // `Option::take` consumes the inner value, leaving None behind.
        // Doing this in a `if let Some(...) = take()` block bundles the
        // ownership transfer with the conditional cleanly.
        if let Some(mut lg) = self.lazygit.take() {
            // Belt-and-suspenders: the child should already be dead
            // (that's how we got the EOF signal), but call kill anyway
            // in case the reader thread saw a non-EOF error.
            let _ = lg.child.kill();
            let session_idx = lg.for_session;
            if session_idx < self.sessions.len() {
                self.refresh_session_git(session_idx);
            }
        }
    }

    /// Drain all pending hook events and fold them into per-session state.
    /// Events without a `session` query value (older settings.json) are
    /// dropped — we have no way to route them.
    fn drain_events(&mut self) {
        while let Ok(inbound) = self.event_rx.try_recv() {
            // `let Some(...) else { continue }` is "let-else" — bind or
            // diverge, no nested match arms. Reads top-to-bottom and
            // keeps the happy path unindented.
            let Some(our_id) = inbound.our_session.as_deref() else {
                continue;
            };
            // `Iterator::position` returns the first index matching the
            // predicate, or None. We use it for the uuid lookup; with
            // session counts in the small N this is dramatically simpler
            // than a HashMap.
            let Some(idx) = self.sessions.iter().position(|s| s.uuid == our_id) else {
                continue;
            };

            let prev = self.sessions[idx].status;
            let new_status = match inbound.event.hook_event_name.as_str() {
                "Notification" => sidebar::Status::NeedsInput,
                "Stop" => sidebar::Status::Idle,
                "UserPromptSubmit" => sidebar::Status::Working,
                // PreToolUse fires before each tool call, PostToolUse
                // after it completes. Both flip back to Working so a
                // permission Notification doesn't leave us yellow for
                // the rest of the turn — once Claude resumes after
                // user approval, the next tool's PreToolUse pulls us
                // back to cyan within a single tick.
                "PreToolUse" | "PostToolUse" => sidebar::Status::Working,
                _ => prev,
            };
            self.sessions[idx].status = new_status;

            // M6: learn Claude's own session id the first time we hear
            // about it. We save state immediately so a crash between
            // now and graceful shutdown still preserves resumability.
            if self.sessions[idx].claude_session_id.is_none() {
                let claude_id = inbound.event.session_id.clone();
                if !claude_id.is_empty() {
                    self.sessions[idx].claude_session_id = Some(claude_id);
                    self.save_state();
                }
            }

            // M10: Windows toast on TRANSITION to NeedsInput. The
            // transition guard means a session that's already
            // NeedsInput and gets another Notification (rare but
            // possible) doesn't re-fire the toast — one toast per
            // pause cycle.
            let entered_needs_input = matches!(new_status, sidebar::Status::NeedsInput)
                && !matches!(prev, sidebar::Status::NeedsInput);
            if entered_needs_input {
                self.maybe_notify_windows(idx);
            }
            // Only flag a ping if the user *isn't* already looking at
            // this session — otherwise the marker would be visual noise.
            if idx != self.focused {
                self.sessions[idx].pinged = true;

                // Auto-focus queue: only push on a *transition into*
                // NeedsInput, not every Notification arriving while
                // already in NeedsInput (would duplicate the queue
                // entry on repeated permission prompts). `matches!` is
                // the idiomatic enum-equality without deriving PartialEq.
                let entering_needs_input =
                    matches!(new_status, sidebar::Status::NeedsInput)
                        && !matches!(prev, sidebar::Status::NeedsInput);
                if entering_needs_input && !self.attention_queue.contains(&idx) {
                    self.attention_queue.push_back(idx);
                }
            }
        }
    }

    /// M10: fire a Windows toast for `idx` if every gate passes:
    ///   1. Feature enabled (WSL + not env-disabled).
    ///   2. User idle past `notify_idle_secs` (cheap pre-filter).
    ///   3. This session hasn't toasted in the last
    ///      `notify_throttle_secs` (prevents spam from a chatty session
    ///      without affecting other sessions).
    ///   4. PowerShell's own foreground-window check confirms the
    ///      user isn't actively in a terminal (see `windows_toast`).
    ///
    /// The decision logic for gates 1-3 is factored into the pure
    /// `should_notify` so it's unit-testable; gate 4 is inside the
    /// PS script we spawn.
    ///
    /// The throttle timestamp updates optimistically — we set it even
    /// when the PS-side foreground check ends up suppressing the toast.
    /// That's a tolerable false-throttle: the user still sees the
    /// in-app sidebar ping.
    fn maybe_notify_windows(&mut self, idx: usize) {
        let now = Instant::now();
        if !should_notify(
            self.notify_enabled,
            self.last_input_at,
            self.notify_idle_secs,
            self.sessions[idx].last_toast_at,
            self.notify_throttle_secs,
            now,
        ) {
            return;
        }
        let name = self.sessions[idx].name.clone();
        self.sessions[idx].last_toast_at = Some(now);
        windows_toast(
            &self.notify_aumid,
            "oversaight",
            &format!("{} needs your attention", name),
        );
    }

    /// M4 core: if the user has been idle for >300ms and there's a
    /// session waiting for attention, shift focus to it. Crucial
    /// constraint — never auto-jump *away* from a session that already
    /// needs the user's input. That would yank them off something they
    /// were about to respond to.
    fn maybe_auto_focus(&mut self) {
        // Suppressed while lazygit OR the path prompt is up — we never
        // want to yank the user out of a modal they intentionally opened.
        if self.lazygit.is_some() || self.prompt.is_some() {
            return;
        }
        // Threshold gate (configurable via OVERSAIGHT_AUTO_FOCUS_MS).
        if self.last_input_at.elapsed() < Duration::from_millis(self.auto_focus_ms) {
            return;
        }
        // If the focused session already needs the user, leave it be —
        // they're about to act on it.
        if matches!(
            self.sessions[self.focused].status,
            sidebar::Status::NeedsInput
        ) {
            return;
        }
        // GC stale entries: sessions that no longer need attention (Claude
        // moved on to Working, or finished with Stop). Keeps the queue
        // honest without us having to remove on every status transition.
        self.attention_queue.retain(|&idx| {
            idx < self.sessions.len()
                && matches!(
                    self.sessions[idx].status,
                    sidebar::Status::NeedsInput
                )
        });
        // Pop the front; if it's somehow the focused session, skip and
        // keep popping until we find a different one or exhaust the queue.
        while let Some(idx) = self.attention_queue.pop_front() {
            if idx == self.focused {
                continue;
            }
            self.focused = idx;
            self.sessions[idx].pinged = false;
            self.refresh_session_git(idx);
            return;
        }
    }

    fn draw(&mut self) -> Result<()> {
        // Build the borrowed views we'll hand to the draw closure. We do
        // this *outside* `terminal.draw(...)` because that call mutably
        // borrows `self.terminal` — we can't also borrow `self.sessions`
        // through `&self` during the same call.
        // Build the sidebar rows. We pass owned strings now so the
        // widget doesn't have to deal with lifetimes; allocations per
        // frame are negligible for the small N of sessions.
        let rows: Vec<sidebar::SessionRow> = self
            .sessions
            .iter()
            .enumerate()
            .map(|(i, s)| sidebar::SessionRow {
                name: s.name.clone(),
                status: s.status,
                focused: i == self.focused,
                pinged: s.pinged,
                branch: s.branch.clone(),
                dirty: s.dirty,
                cwd_short: short_cwd(&s.effective_cwd()),
                dev_port: s.dev.as_ref().map(|d| d.port),
            })
            .collect();

        let focused = &self.sessions[self.focused];
        // Status bar displays the effective cwd — worktree dir for
        // worktree sessions, plain cwd otherwise. Home-shortened for
        // readability.
        let cwd_str = shorten_home(&focused.effective_cwd());
        let branch = focused.branch.as_deref();
        let dirty = focused.dirty;
        let dev_port = focused.dev.as_ref().map(|d| d.port);
        // Kill-confirm banner. Owned String here; we hand a borrowed
        // &str to the widget via `as_deref()` after the closure
        // captures it.
        // Banner priority: quit-confirm > kill-confirm > toast.
        // Quit outranks because it affects every session, not just
        // the focused one. All render in the same yellow-on-black
        // slot in StatusBar.
        let banner: Option<String> = if self.pending_quit.is_some() {
            let active = self
                .sessions
                .iter()
                .filter(|s| {
                    matches!(
                        s.status,
                        sidebar::Status::Working | sidebar::Status::NeedsInput
                    )
                })
                .count();
            Some(format!(
                " quit oversaight? Ctrl-Q again to confirm  ({} session{} mid-task)  any other key cancels ",
                active,
                if active == 1 { "" } else { "s" }
            ))
        } else if self.pending_kill.is_some() {
            Some(format!(
                " kill {}? F6 to confirm  (any other key cancels) ",
                focused.name
            ))
        } else {
            self.toast.as_ref().map(|(_, msg)| format!(" {} ", msg))
        };
        // M7 prompt state — when Some, we render a centered modal over
        // the rest of the UI. Snapshot here so the draw closure doesn't
        // need to re-borrow self while it already borrows terminal mutably.
        let prompt_snapshot: Option<(
            PromptKind,
            String,
            usize,
            Option<String>,
            Vec<String>,
        )> = self.prompt.as_ref().map(|p| {
            (
                p.kind.clone(),
                p.buffer.clone(),
                p.cursor,
                p.error.clone(),
                p.matches.clone(),
            )
        });
        // When lazygit is up, it owns the terminal pane: render its
        // parser with a " lazygit " title instead of the session's.
        let (title, parser) = if let Some(lg) = &self.lazygit {
            (String::from(" lazygit "), Arc::clone(&lg.parser))
        } else {
            (format!(" {} ", focused.name), Arc::clone(&focused.parser))
        };
        // Capture before the draw closure so we can branch on it
        // without borrowing self mutably twice.
        let sidebar_maximized = self.sidebar_maximized;

        self.terminal.draw(|frame| {
            let regions = compute_regions(frame.area(), sidebar_maximized);

            // --- Sidebar ---
            frame.render_widget(
                sidebar::Sidebar { sessions: &rows },
                regions.sidebar,
            );

            // --- Terminal pane chrome + content (skipped when the
            // sidebar is maximized; PTY keeps running in the bg) ---
            if !sidebar_maximized {
                frame.render_widget(
                    Block::default()
                        .title(title.as_str())
                        .borders(Borders::ALL),
                    regions.terminal_outer,
                );
                let parser = parser.lock().unwrap();
                frame.render_widget(
                    PseudoTerminal::new(parser.screen()),
                    regions.terminal_inner,
                );
            }

            // --- Status bar ---
            // --- Status row (always the normal status bar; modal
            // overlays on top of everything else further down) ---
            frame.render_widget(
                status_bar::StatusBar {
                    cwd: &cwd_str,
                    branch,
                    dirty,
                    banner: banner.as_deref(),
                    dev_port,
                },
                regions.status,
            );

            // --- F-keys cheatsheet (one row below the status row) ---
            frame.render_widget(
                Paragraph::new(key_hints_line())
                    .style(Style::default().fg(Color::DarkGray)),
                regions.keys,
            );

            // --- Centered modal overlay (M7 v2) ---
            // Rendered last so it covers the underlying widgets. `Clear`
            // wipes the cells underneath first so the modal looks solid.
            //
            // Sizing: 60% of frame width capped at 100 cols. Height is
            // dynamic: 3 base (borders + buffer) + 1 if there's an
            // error + N for the match list (capped at 8 rows + an
            // "...and more" line). Keeps short prompts cmdline-tight
            // and only expands when there's something to show.
            if let Some((kind, buffer, cursor, error, matches)) = prompt_snapshot {
                let frame_area = frame.area();
                let modal_w =
                    (((frame_area.width as u32) * 60 / 100) as u16).min(100);

                const MAX_MATCH_ROWS: usize = 8;
                let shown = matches.len().min(MAX_MATCH_ROWS);
                let overflow_row = if matches.len() > shown { 1 } else { 0 };
                let err_row = if error.is_some() { 1 } else { 0 };
                let modal_h =
                    (3 + err_row + shown + overflow_row) as u16;

                let modal = centered_rect(frame_area, modal_w, modal_h);
                frame.render_widget(Clear, modal);

                let block = Block::default()
                    .title(kind.title())
                    .borders(Borders::ALL)
                    .style(Style::default().fg(Color::Yellow));
                let inner = block.inner(modal);
                frame.render_widget(block, modal);

                // Track which inner row we're rendering next. Buffer is
                // always at offset 0; error (if any) follows; then matches.
                let mut row: u16 = 0;

                // Buffer line.
                let buffer_line_rect = Rect {
                    x: inner.x,
                    y: inner.y,
                    width: inner.width,
                    height: 1,
                };
                frame.render_widget(
                    Paragraph::new(format!(" ▸ {}", buffer)),
                    buffer_line_rect,
                );
                row += 1;

                // Error line (if any).
                if let Some(err) = &error {
                    if inner.height > row {
                        let err_rect = Rect {
                            x: inner.x,
                            y: inner.y.saturating_add(row),
                            width: inner.width,
                            height: 1,
                        };
                        frame.render_widget(
                            Paragraph::new(format!("   {}", err))
                                .style(Style::default().fg(Color::Red)),
                            err_rect,
                        );
                        row += 1;
                    }
                }

                // Match list. Each row is "   <name>/" in dim color so
                // it reads as a hint rather than competing with the
                // input.
                for m in matches.iter().take(shown) {
                    if row >= inner.height {
                        break;
                    }
                    let r = Rect {
                        x: inner.x,
                        y: inner.y.saturating_add(row),
                        width: inner.width,
                        height: 1,
                    };
                    frame.render_widget(
                        Paragraph::new(format!("   {}/", m))
                            .style(Style::default().fg(Color::DarkGray)),
                        r,
                    );
                    row += 1;
                }
                if overflow_row == 1 && row < inner.height {
                    let r = Rect {
                        x: inner.x,
                        y: inner.y.saturating_add(row),
                        width: inner.width,
                        height: 1,
                    };
                    frame.render_widget(
                        Paragraph::new(format!(
                            "   …and {} more",
                            matches.len() - shown
                        ))
                        .style(Style::default().fg(Color::DarkGray)),
                        r,
                    );
                }

                // Hardware cursor on the buffer row.
                let chars_before = buffer[..cursor].chars().count();
                let cursor_x = inner.x.saturating_add(3 + chars_before as u16);
                frame.set_cursor_position(Position {
                    x: cursor_x,
                    y: inner.y,
                });

                let _ = kind;
            }
        })?;
        Ok(())
    }

    /// Resize every session's PTY + parser to match the inner terminal
    /// rect. We resize *all* sessions, not just the focused one, so any
    /// background session looks correct the instant the user focuses it.
    fn sync_size(&mut self) -> Result<()> {
        let size = self.terminal.size()?;
        // PTYs track the *un-maximized* terminal_inner so a host
        // resize while the sidebar is maximized doesn't desync them.
        let regions = compute_regions(Rect::new(0, 0, size.width, size.height), false);
        let inner = regions.terminal_inner;
        for s in &mut self.sessions {
            let mut parser = s.parser.lock().unwrap();
            let (rows, cols) = parser.screen().size();
            if rows != inner.height || cols != inner.width {
                parser.set_size(inner.height, inner.width);
                s.master.resize(PtySize {
                    rows: inner.height,
                    cols: inner.width,
                    pixel_width: 0,
                    pixel_height: 0,
                })?;
            }
        }
        // Resize the lazygit pane too, if any — it draws into the same
        // inner rect so a host resize while lazygit is open must propagate.
        if let Some(lg) = self.lazygit.as_mut() {
            let mut parser = lg.parser.lock().unwrap();
            let (rows, cols) = parser.screen().size();
            if rows != inner.height || cols != inner.width {
                parser.set_size(inner.height, inner.width);
                lg.master.resize(PtySize {
                    rows: inner.height,
                    cols: inner.width,
                    pixel_width: 0,
                    pixel_height: 0,
                })?;
            }
        }
        Ok(())
    }

}

/// Teardown runs on every drop — including when the stack unwinds
/// because of a panic. That's the whole point of moving this out of
/// the previous explicit `cleanup()` method: if `run` panicked we used
/// to leave the host terminal in raw mode + alt screen, requiring a
/// `reset` from another shell. Now the same Drop path runs whether
/// `run` returned cleanly or unwound.
///
/// Drop can't return errors — we deliberately swallow them (`let _`).
/// All ops here are idempotent and benign on failure: `kill` on a
/// zombie pid is harmless, `disable_raw_mode` on an already-disabled
/// terminal is a no-op, etc.
impl Drop for App {
    fn drop(&mut self) {
        // Persist before killing — last_focused is the most useful
        // thing we can hand to the next launch.
        self.save_state();

        // Dev runners go down via SIGTERM-to-pgid (Foreman propagates
        // to its children). They don't need a grace period.
        for s in &mut self.sessions {
            if let Some(dev) = s.dev.as_ref() {
                if let Some(pgid) = dev.pgid() {
                    unsafe {
                        libc::kill(-pgid, libc::SIGTERM);
                    }
                }
            }
        }

        // Lazygit gets SIGKILL — it has no shutdown work worth waiting
        // for, and a wedged lazygit would otherwise hold the terminal.
        if let Some(mut lg) = self.lazygit.take() {
            let _ = lg.child.kill();
        }

        // Claude sessions: SIGTERM first so each instance can run its
        // own teardown — notably the worktree auto-cleanup that
        // removes clean worktrees and their `worktree-<name>` branch.
        // `Child::kill()` (which we use as a fallback below) sends
        // SIGKILL and skips that cleanup entirely.
        for s in &mut self.sessions {
            if let Some(pid) = s.child.process_id() {
                unsafe {
                    libc::kill(pid as i32, libc::SIGTERM);
                }
            }
        }

        // Wait up to ~500ms for all Claude children to exit
        // gracefully. Claude's cleanup is fast for clean worktrees
        // (`git worktree remove` + `git branch -D`); dirty worktrees
        // would normally prompt the user, but on SIGTERM Claude bails
        // out of the prompt and *preserves* the dirty state — which
        // is exactly the safe default we want.
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(500);
        loop {
            let any_alive = self
                .sessions
                .iter_mut()
                .any(|s| matches!(s.child.try_wait(), Ok(None)));
            if !any_alive || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        // SIGKILL stragglers — anyone that hadn't finished by the
        // deadline gets the hard exit.
        for s in &mut self.sessions {
            let _ = s.child.kill();
        }

        // Restore terminal *last*. Doing it earlier would dump the
        // user back to their shell with a frozen-looking process for
        // up to 500ms; restoring after the wait means the moment the
        // shell prompt comes back, oversaight is fully gone.
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

// ============================================================
// Keybinds + key encoding
// ============================================================

fn is_quit(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('q')
}

fn is_focus_next(key: &KeyEvent) -> bool {
    // Plain Tab. We require empty modifiers so Ctrl+Tab / Alt+Tab don't
    // accidentally trigger focus cycling — and Shift+Tab surfaces as
    // `KeyCode::BackTab` in crossterm, not Tab+Shift, so it never matches
    // here and keeps flowing through to Claude for its mode cycle.
    key.code == KeyCode::Tab && key.modifiers.is_empty()
}

fn is_focus_prev(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::ALT) && key.code == KeyCode::Left
}

fn is_lazygit_key(key: &KeyEvent) -> bool {
    key.code == KeyCode::F(3)
}

fn is_maximize_key(key: &KeyEvent) -> bool {
    key.code == KeyCode::F(1)
}

fn is_rename_key(key: &KeyEvent) -> bool {
    key.code == KeyCode::F(2)
}

fn is_new_session_key(key: &KeyEvent) -> bool {
    key.code == KeyCode::F(4)
}

fn is_dev_key(key: &KeyEvent) -> bool {
    key.code == KeyCode::F(5)
}

fn is_kill_key(key: &KeyEvent) -> bool {
    key.code == KeyCode::F(6)
}

/// Translate a crossterm `KeyEvent` into the byte sequence a terminal
/// would have sent. Shift+Tab → `\x1b[Z` is critical: Claude uses it to
/// cycle modes, and we MUST preserve that mapping.
fn key_to_bytes(key: &KeyEvent) -> Vec<u8> {
    use KeyCode::*;
    match key.code {
        Char(c) => {
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                let lc = c.to_ascii_lowercase();
                if ('a'..='z').contains(&lc) {
                    return vec![(lc as u8) - b'a' + 1];
                }
            }
            c.to_string().into_bytes()
        }
        Enter => vec![b'\r'],
        Backspace => vec![0x7f],
        Tab => vec![b'\t'],
        BackTab => b"\x1b[Z".to_vec(),
        Esc => vec![0x1b],
        Up => b"\x1b[A".to_vec(),
        Down => b"\x1b[B".to_vec(),
        Right => b"\x1b[C".to_vec(),
        Left => b"\x1b[D".to_vec(),
        Home => b"\x1b[H".to_vec(),
        End => b"\x1b[F".to_vec(),
        PageUp => b"\x1b[5~".to_vec(),
        PageDown => b"\x1b[6~".to_vec(),
        Delete => b"\x1b[3~".to_vec(),
        _ => vec![],
    }
}

// ============================================================
// Layout
// ============================================================

struct Regions {
    sidebar: Rect,
    terminal_outer: Rect,
    terminal_inner: Rect,
    status: Rect,
    /// One-row F-key cheatsheet across the bottom, below the status row.
    keys: Rect,
}

fn compute_regions(area: Rect, sidebar_maximized: bool) -> Regions {
    // Three vertical rows: body (top, takes the slack), status (1),
    // keys (1). Adding the keys row shrinks body by 1, terminal_inner
    // inherits that automatically.
    let vert = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(area);
    let body = vert[0];
    let status = vert[1];
    let keys = vert[2];

    // Always compute the un-maximized horizontal split so the PTY can
    // track its eventual size even while we're not drawing the pane.
    let horiz = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(30), Constraint::Min(20)])
        .split(body);

    let terminal_outer = horiz[1];
    let terminal_inner = Rect {
        x: terminal_outer.x.saturating_add(1),
        y: terminal_outer.y.saturating_add(1),
        width: terminal_outer.width.saturating_sub(2),
        height: terminal_outer.height.saturating_sub(2),
    };

    // When the sidebar is maximized, the sidebar consumes the full
    // body; terminal rects are still returned with their would-be
    // size so sync_size can keep PTYs sized correctly in the
    // background (avoids a snap-resize on un-maximize).
    let sidebar = if sidebar_maximized { body } else { horiz[0] };

    Regions {
        sidebar,
        terminal_outer,
        terminal_inner,
        status,
        keys,
    }
}

/// Build the bottom-row keybind cheatsheet. Each key is cyan, the
/// label is default fg. Static contents — no allocations per frame.
fn key_hints_line() -> ratatui::text::Line<'static> {
    use ratatui::text::{Line, Span};
    let key = Style::default().fg(Color::Cyan);
    let sep = " · ";
    Line::from(vec![
        Span::raw(" "),
        Span::styled("F1", key),
        Span::raw(" max"),
        Span::raw(sep),
        Span::styled("F2", key),
        Span::raw(" rename"),
        Span::raw(sep),
        Span::styled("F3", key),
        Span::raw(" lazygit"),
        Span::raw(sep),
        Span::styled("F4", key),
        Span::raw(" new"),
        Span::raw(sep),
        Span::styled("F5", key),
        Span::raw(" dev"),
        Span::raw(sep),
        Span::styled("F6", key),
        Span::raw(" kill"),
        Span::raw(sep),
        Span::styled("Tab", key),
        Span::raw(" next"),
        Span::raw(sep),
        Span::styled("Alt+←", key),
        Span::raw(" prev"),
        Span::raw(sep),
        Span::styled("Ctrl+Q", key),
        Span::raw(" quit "),
    ])
}

/// Return a Rect of explicit `width` × `height`, centered inside `parent`.
/// Caps each dimension at the parent's size (handles tiny terminals).
fn centered_rect(parent: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(parent.width);
    let height = height.min(parent.height);
    let x = parent.x + (parent.width.saturating_sub(width)) / 2;
    let y = parent.y + (parent.height.saturating_sub(height)) / 2;
    Rect {
        x,
        y,
        width,
        height,
    }
}

// ============================================================
// Helpers: git, args, main
// ============================================================

/// Is `path` inside a git working tree? Used to gate `--worktree` —
/// no point trying to spawn a worktree session on a non-git directory.
fn is_git_repo(path: &Path) -> bool {
    std::process::Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(path)
        .output()
        .map(|o| o.status.success() && o.stdout.starts_with(b"true"))
        .unwrap_or(false)
}

/// Sanitize a display name into a git-branch-safe worktree handle.
/// Letters/digits/`_`/`.` survive; anything else collapses into a
/// single `-`; leading/trailing dashes are stripped; pure-empty input
/// falls back to "session". Deterministic — same input → same output,
/// which lets users re-enter a dirty worktree by reusing the name.
fn sanitize_worktree_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut last_dash = false;
    for c in name.chars() {
        if c.is_alphanumeric() || c == '_' || c == '.' {
            out.push(c);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "session".to_string()
    } else {
        trimmed
    }
}

/// Quick dirty check: `git status --porcelain` prints one line per
/// changed file. Empty stdout ⇒ clean. We don't distinguish staged vs.
/// unstaged here — the marker is just a "there's work here" signal.
fn is_dirty(cwd: &Path) -> bool {
    std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(cwd)
        .output()
        .map(|o| o.status.success() && !o.stdout.is_empty())
        .unwrap_or(false)
}

fn current_branch(cwd: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if name.is_empty() || name == "HEAD" {
        None
    } else {
        Some(name)
    }
}

// ============================================================
// M7 path-prompt helpers
// ============================================================

/// Tab autocomplete result. The caller (the F4 prompt handler) reacts
/// differently to each case — completing the buffer for `Completed`,
/// stashing the candidate list for `Ambiguous`, leaving the buffer
/// untouched and the list empty for `None`.
enum AutocompleteResult {
    /// Either exactly one match (full descend with trailing `/`) or
    /// multiple matches whose LCP advanced past the user's prefix.
    Completed(String),
    /// Multiple matches but the LCP is already what the user typed —
    /// we can't progress without more characters. The names are
    /// sorted for stable display.
    Ambiguous(Vec<String>),
    /// Zero matches, unreadable directory, etc. No state change.
    None,
}

/// Tab autocomplete for the F4 path prompt. Treats the buffer as a
/// path; splits at the last `/` into a dir-part and a name-prefix;
/// lists directories inside the dir-part that start with the prefix.
/// We only consider *directories*; files aren't valid cwds.
fn autocomplete_path(buffer: &str) -> AutocompleteResult {
    // Split at the last slash. If there's no slash, treat the whole
    // buffer as a name-prefix against the current dir.
    let (dir_str, prefix) = match buffer.rfind('/') {
        None => (".".to_string(), buffer.to_string()),
        Some(idx) => (buffer[..=idx].to_string(), buffer[idx + 1..].to_string()),
    };

    // Tilde-expand before hitting the filesystem.
    let dir_path = expand_tilde(&dir_str);

    // Collect matching directory names. `flatten` drops Err entries
    // (unreadable dirs); we treat those as "skip" rather than fail.
    let entries: Vec<String> = match std::fs::read_dir(&dir_path) {
        Ok(it) => it
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if !name.starts_with(&prefix) {
                    return None;
                }
                let is_dir = e
                    .metadata()
                    .ok()
                    .map(|m| m.is_dir())
                    .unwrap_or(false);
                is_dir.then_some(name)
            })
            .collect(),
        Err(_) => return AutocompleteResult::None,
    };

    match entries.len() {
        0 => AutocompleteResult::None,
        1 => AutocompleteResult::Completed(format!("{}{}/", dir_str, entries[0])),
        _ => {
            let lcp = longest_common_prefix(&entries);
            if lcp.len() > prefix.len() {
                AutocompleteResult::Completed(format!("{}{}", dir_str, lcp))
            } else {
                // No progress possible — surface the candidate list so
                // the user can see what they could type next instead
                // of staring at an apparently-broken Tab.
                let mut sorted = entries;
                sorted.sort();
                AutocompleteResult::Ambiguous(sorted)
            }
        }
    }
}

/// Char-wise longest common prefix. Used by `autocomplete_path` when
/// multiple completions exist. Walks the first string, popping its
/// tail until it's a prefix of every other string. O(n·m) but n and
/// m are both small (≤ a few hundred dir entries × short names).
fn longest_common_prefix(strings: &[String]) -> String {
    if strings.is_empty() {
        return String::new();
    }
    let mut prefix = strings[0].clone();
    for s in &strings[1..] {
        while !s.starts_with(&prefix) {
            prefix.pop();
            if prefix.is_empty() {
                return prefix;
            }
        }
    }
    prefix
}

/// Sidebar-friendly cwd: collapses the middle of the path. For a
/// plain project dir this is `~/.../<basename>`. For a worktree we
/// keep both the project name and the worktree name so you can tell
/// which repo + which worktree at a glance — e.g.
/// `~/.../escolita/test`.
fn short_cwd(path: &Path) -> String {
    let s = path.to_string_lossy();
    let prefix = match std::env::var_os("HOME") {
        Some(home) if path.starts_with(&PathBuf::from(&home)) => "~/...",
        _ => "...",
    };

    // Worktree pattern: ".../<project>/.claude/worktrees/<wt>". Pull
    // out both pieces so the row reads "<prefix>/<project>/<wt>".
    if let Some(idx) = s.find("/.claude/worktrees/") {
        let project = s[..idx].rsplit('/').next().unwrap_or("");
        let wt = s[idx + "/.claude/worktrees/".len()..]
            .split('/')
            .next()
            .unwrap_or("");
        if !project.is_empty() && !wt.is_empty() {
            return format!("{}/{}/{}", prefix, project, wt);
        }
    }

    // Plain dir: just the basename.
    if let Some(name) = path.file_name() {
        return format!("{}/{}", prefix, name.to_string_lossy());
    }
    s.into_owned()
}

/// Inverse of `expand_tilde`: if `path` is inside `$HOME`, return
/// `~/relative/rest`; otherwise return the path as a string. Used to
/// pre-fill the F4 prompt with a short, readable path rather than
/// the full canonical one.
fn shorten_home(path: &Path) -> String {
    if let Some(home) = std::env::var_os("HOME") {
        let home_pb = PathBuf::from(home);
        if let Ok(rest) = path.strip_prefix(&home_pb) {
            if rest.as_os_str().is_empty() {
                return String::from("~");
            }
            // `Path::display` is for human-readable formatting; it's
            // lossy on non-UTF-8 paths but those are vanishingly rare
            // on Linux dev machines.
            return format!("~/{}", rest.display());
        }
    }
    path.display().to_string()
}

/// Expand a leading `~` or `~/` to the user's home directory. Anything
/// else is returned as-is. We only do this at the boundary (prompt
/// confirm + autocomplete dir lookup) so the user's literal `~` shows
/// in the prompt while they're editing.
fn expand_tilde(s: &str) -> PathBuf {
    if s == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    }
    if let Some(rest) = s.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(s)
}

/// Step `cursor` back to the previous char boundary in `s`. Returns
/// 0 if already at the start. Lets Backspace/Left work on multi-byte
/// UTF-8 chars without slicing into the middle of one (which would
/// panic in `String::remove`).
fn prev_char_boundary(s: &str, cursor: usize) -> usize {
    if cursor == 0 {
        return 0;
    }
    let mut i = cursor - 1;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Step `cursor` forward to the next char boundary in `s`. Returns
/// `s.len()` if already at the end.
fn next_char_boundary(s: &str, cursor: usize) -> usize {
    let len = s.len();
    if cursor >= len {
        return len;
    }
    let mut i = cursor + 1;
    while i < len && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

// ============================================================
// M9 dev-runner helpers
// ============================================================

/// Detect what to run as the "dev stack" in `cwd`. Returns the argv
/// vector and a short human label. We check, in priority order:
///   1. `./bin/dev` (Rails Foreman convention).
///   2. `package.json` with a `scripts.dev` entry → `yarn dev` if
///      `yarn.lock` is present, else `npm run dev`.
/// `None` means we didn't find anything; the F5 toggle becomes a no-op.
fn detect_runner(cwd: &Path) -> Option<(Vec<String>, String)> {
    let bin_dev = cwd.join("bin/dev");
    if let Ok(meta) = std::fs::metadata(&bin_dev) {
        // Executable bit on any of u/g/o is enough — Rails projects
        // always set 0755 on bin/* so this matches.
        use std::os::unix::fs::PermissionsExt;
        if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
            return Some((
                vec![bin_dev.to_string_lossy().into_owned()],
                "bin/dev".to_string(),
            ));
        }
    }

    let pkg = cwd.join("package.json");
    if pkg.exists() {
        if let Ok(text) = std::fs::read_to_string(&pkg) {
            // Use the JSON parser we already pull in for hooks rather
            // than a brittle substring search — avoids false positives
            // from "dev" appearing inside a comment or unrelated field.
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                if val
                    .get("scripts")
                    .and_then(|s| s.get("dev"))
                    .is_some()
                {
                    let runner = if cwd.join("yarn.lock").exists() {
                        "yarn"
                    } else {
                        "npm"
                    };
                    let label = if runner == "yarn" {
                        "yarn dev".to_string()
                    } else {
                        "npm run dev".to_string()
                    };
                    let argv = if runner == "yarn" {
                        vec!["yarn".to_string(), "dev".to_string()]
                    } else {
                        vec!["npm".to_string(), "run".to_string(), "dev".to_string()]
                    };
                    return Some((argv, label));
                }
            }
        }
    }
    None
}

/// Pure decision: should we fire a Windows toast right now? Takes
/// `now` as a parameter (vs `Instant::now()`-ing inside) so tests
/// can drive specific scenarios deterministically. Returns true only
/// when *every* gate passes:
///
///   - `enabled`        — notify_enabled (WSL + not env-disabled).
///   - idle-gate        — `now - last_input_at >= idle_secs`.
///   - throttle-gate    — `last_toast_at` is None, or
///                        `now - last_toast_at >= throttle_secs`.
///
/// Caller still has to gate on the PS-side foreground-window check
/// (which lives inside the toast script itself).
fn should_notify(
    enabled: bool,
    last_input_at: Instant,
    idle_secs: u64,
    last_toast_at: Option<Instant>,
    throttle_secs: u64,
    now: Instant,
) -> bool {
    if !enabled {
        return false;
    }
    if now.duration_since(last_input_at) < Duration::from_secs(idle_secs) {
        return false;
    }
    if let Some(prev) = last_toast_at {
        if now.duration_since(prev) < Duration::from_secs(throttle_secs) {
            return false;
        }
    }
    true
}

/// Double single quotes for safe interpolation into a PowerShell
/// single-quoted string literal — PS's only escape rule for them.
fn ps_escape_single_quoted(s: &str) -> String {
    s.replace('\'', "''")
}

/// Fire a native Windows toast notification by shelling out to
/// `powershell.exe`. Fire-and-forget — spawned detached with all
/// stdio to /dev/null, never waited on. Three improvements over the
/// naive version we shipped first:
///
///   1. **Use `GetTemplateContent`** for the toast XML. The previous
///      version did `New-Object Windows.Data.Xml.Dom.XmlDocument`
///      after loading only the `ToastNotificationManager` assembly —
///      `XmlDocument` lives in a *different* WinRT assembly, so the
///      type wasn't visible to PS and `$xml` came back null. Cascading
///      "you cannot call a method on a null-valued expression" errors
///      meant the toast never actually displayed. `GetTemplateContent`
///      returns a pre-loaded XmlDocument; no extra assembly load
///      needed, no manual `LoadXml` parsing, no XML escaping.
///
///   2. **`Microsoft.Windows.Explorer` AUMID.** Windows requires the
///      AppUserModelID to be *registered* (via a Start Menu shortcut
///      with `System.AppUserModel.ID`) for `ToastNotifier.Show()` to
///      actually render. Our previous `'oversaight'` was made up
///      and silently dropped. Using Explorer's well-known registered
///      AUMID guarantees the toast displays. It does mean the toast
///      is attributed to "File Explorer" in the Action Center — a
///      future polish could install a shortcut to register our own.
///
///   3. **Foreground-window guard.** A P/Invoke to
///      `GetForegroundWindow` + `GetWindowThreadProcessId` lets the
///      script bail silently when the user is already in a terminal
///      (WindowsTerminal/wt/cmd/powershell/pwsh/wsl/wslhost). The
///      caller's idle gate is a cheap pre-filter; this is the
///      accurate "are they at the terminal?" check.
fn windows_toast(aumid: &str, title: &str, body: &str) {
    let title_esc = ps_escape_single_quoted(title);
    let body_esc = ps_escape_single_quoted(body);
    let aumid_esc = ps_escape_single_quoted(aumid);
    // One PS line. `{{`/`}}` are format!'s escapes for literal braces
    // — the C# class body and the `if (…) {{ exit }}` use them; the
    // three `{}` are the PS-string-escaped title, body, and AUMID.
    let ps = format!(
        "Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public class W {{ [DllImport(\"user32.dll\")] public static extern IntPtr GetForegroundWindow(); [DllImport(\"user32.dll\")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid); }}'; \
         $fgPid = 0; \
         [W]::GetWindowThreadProcessId([W]::GetForegroundWindow(), [ref]$fgPid) | Out-Null; \
         $proc = Get-Process -Id $fgPid -ErrorAction SilentlyContinue; \
         $terms = @('WindowsTerminal','wt','cmd','powershell','pwsh','wsl','wslhost'); \
         if ($proc -and ($terms -contains $proc.ProcessName)) {{ exit }}; \
         [Windows.UI.Notifications.ToastNotificationManager,Windows.UI.Notifications,ContentType=WindowsRuntime] | Out-Null; \
         $tmpl = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); \
         $texts = $tmpl.GetElementsByTagName('text'); \
         $texts.Item(0).InnerText = '{}'; \
         $texts.Item(1).InnerText = '{}'; \
         $t = [Windows.UI.Notifications.ToastNotification]::new($tmpl); \
         [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('{}').Show($t)",
        title_esc,
        body_esc,
        aumid_esc
    );
    let _ = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Best-effort "open this URL in the user's browser" — tries `wslview`
/// (WSL via the wslu package) then `xdg-open`. Spawned detached; if
/// neither exists we silently do nothing and the user can still copy
/// the URL out of the status bar.
fn open_url(url: &str) {
    for cmd in ["wslview", "xdg-open"] {
        let attempt = std::process::Command::new(cmd)
            .arg(url)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if attempt.is_ok() {
            return;
        }
    }
}

/// Find the start of the "word" preceding `cursor` for Ctrl-W. For
/// our purposes (path editing), a word is a path segment: we step
/// back past any trailing `/` and then to the previous `/`.
///
/// Examples:
///   "/home/foo/bar"  cursor=13 → 10  ("bar" deleted, leaves "/home/foo/")
///   "/home/foo/"     cursor=10 →  6  ("foo/" deleted, leaves "/home/")
///   "foo"            cursor=3  →  0  ("foo" deleted, leaves "")
fn prev_word_boundary(s: &str, cursor: usize) -> usize {
    let head = &s[..cursor];
    let trimmed = head.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(idx) => idx + 1,
        None => 0,
    }
}

/// Parse the comma-separated `OVERSAIGHT_AUX_PORTS` value into the
/// list of u16 bases. Returns (ports, bad_tokens) — bad tokens get
/// surfaced in a startup toast rather than swallowed silently so a
/// typo in the env doesn't quietly disable port-collision probing.
fn parse_aux_ports(raw: Option<&str>) -> (Vec<u16>, Vec<String>) {
    let mut ports = Vec::new();
    let mut bad = Vec::new();
    if let Some(s) = raw {
        for token in s.split(',') {
            let t = token.trim();
            if t.is_empty() {
                continue;
            }
            match t.parse::<u16>() {
                Ok(p) => ports.push(p),
                Err(_) => bad.push(t.to_string()),
            }
        }
    }
    (ports, bad)
}

/// Parse a millisecond count from an optional string. Empty / garbage /
/// `None` falls back to `default`. Floor at 1ms — a 0-timeout poll
/// would peg CPU and a 0ms idle gate would auto-focus on every event.
fn parse_ms(value: Option<&str>, default: u64) -> u64 {
    let parsed = value
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(default);
    parsed.max(1)
}

/// Convenience wrapper: read `name` from the env and pass through
/// `parse_ms`. Kept separate from `parse_ms` so tests don't have to
/// touch the process env.
fn parse_ms_env(name: &str, default: u64) -> u64 {
    let raw = std::env::var(name).ok();
    parse_ms(raw.as_deref(), default)
}

/// What we figured out at boot — parallel `cwds`/`resume_ids`/`names`
/// plus the last focused index to restore.
struct Startup {
    cwds: Vec<PathBuf>,
    resume_ids: Vec<Option<String>>,
    names: Vec<Option<String>>,
    last_focused: usize,
}

/// Resolution priority:
///   1. Positional CLI args (explicit override).
///   2. Single session at `current_dir()` (the default).
///
/// State.json is still *written* on changes so a future "restore last
/// layout" flag is one branch away — but it's no longer auto-loaded.
/// The user asked for plain "spawn here" behavior to avoid surprise on
/// `oversaight` invoked from unrelated cwds.
fn parse_startup() -> Result<Startup> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.is_empty() {
        let mut cwds = Vec::with_capacity(args.len());
        for s in args {
            let p = PathBuf::from(&s);
            if !p.is_dir() {
                anyhow::bail!("not a directory: {}", p.display());
            }
            cwds.push(p.canonicalize()?);
        }
        let n = cwds.len();
        return Ok(Startup {
            cwds,
            resume_ids: vec![None; n],
            names: vec![None; n],
            last_focused: 0,
        });
    }

    Ok(Startup {
        cwds: vec![std::env::current_dir()?],
        resume_ids: vec![None],
        names: vec![None],
        last_focused: 0,
    })
}

fn main() -> Result<()> {
    let startup = parse_startup()?;
    let mut app = App::new(
        startup.cwds,
        startup.resume_ids,
        startup.names,
        startup.last_focused,
    )?;
    // App's Drop impl restores the terminal and saves state on every
    // exit path — including panics. No explicit cleanup() needed.
    app.run()
}

// ============================================================
// Tests
// ============================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    // ---- sanitize_worktree_name ----

    #[test]
    fn sanitize_passthrough_for_clean_names() {
        assert_eq!(sanitize_worktree_name("feature-x"), "feature-x");
        assert_eq!(sanitize_worktree_name("v1.2.3"), "v1.2.3");
        assert_eq!(sanitize_worktree_name("snake_case"), "snake_case");
        assert_eq!(sanitize_worktree_name("ABC123"), "ABC123");
    }

    #[test]
    fn sanitize_replaces_unsafe_with_dash() {
        assert_eq!(sanitize_worktree_name("foo bar"), "foo-bar");
        assert_eq!(sanitize_worktree_name("foo/bar"), "foo-bar");
        assert_eq!(sanitize_worktree_name("foo@bar!baz"), "foo-bar-baz");
    }

    #[test]
    fn sanitize_collapses_runs_and_trims() {
        // Consecutive unsafe chars compress to one dash.
        assert_eq!(sanitize_worktree_name("foo   bar"), "foo-bar");
        // Leading/trailing dashes are stripped.
        assert_eq!(sanitize_worktree_name("---abc---"), "abc");
        assert_eq!(sanitize_worktree_name("///x///"), "x");
    }

    #[test]
    fn sanitize_empty_falls_back_to_session() {
        assert_eq!(sanitize_worktree_name(""), "session");
        // Pure unsafe input also collapses to nothing → fallback.
        assert_eq!(sanitize_worktree_name("///"), "session");
        assert_eq!(sanitize_worktree_name("   "), "session");
    }

    // ---- longest_common_prefix ----

    #[test]
    fn lcp_basic() {
        let a = vec!["foo".to_string(), "foobar".to_string()];
        assert_eq!(longest_common_prefix(&a), "foo");
        let b = vec!["abc".to_string(), "abd".to_string()];
        assert_eq!(longest_common_prefix(&b), "ab");
    }

    #[test]
    fn lcp_no_common_returns_empty() {
        let v = vec!["foo".to_string(), "bar".to_string()];
        assert_eq!(longest_common_prefix(&v), "");
    }

    #[test]
    fn lcp_empty_slice_returns_empty() {
        let v: Vec<String> = vec![];
        assert_eq!(longest_common_prefix(&v), "");
    }

    #[test]
    fn lcp_single_returns_self() {
        let v = vec!["only".to_string()];
        assert_eq!(longest_common_prefix(&v), "only");
    }

    // ---- prev_char_boundary / next_char_boundary ----

    #[test]
    fn char_boundary_ascii() {
        assert_eq!(prev_char_boundary("hello", 3), 2);
        assert_eq!(next_char_boundary("hello", 2), 3);
    }

    #[test]
    fn char_boundary_edges() {
        // At-or-past either end clamps.
        assert_eq!(prev_char_boundary("abc", 0), 0);
        assert_eq!(next_char_boundary("abc", 3), 3);
        assert_eq!(next_char_boundary("abc", 99), 3);
    }

    #[test]
    fn char_boundary_utf8() {
        // 'é' is 2 bytes in UTF-8 (0xC3 0xA9). "héllo" = h(1) é(2) l l o.
        let s = "héllo";
        // From position 1 (start of 'é'), next boundary should jump past
        // the 2-byte char to position 3 (start of first 'l').
        assert_eq!(next_char_boundary(s, 1), 3);
        // Going back from position 3 lands at the start of 'é'.
        assert_eq!(prev_char_boundary(s, 3), 1);
    }

    // ---- prev_word_boundary ----

    #[test]
    fn prev_word_boundary_path_segment() {
        // Stepping back past one segment.
        assert_eq!(prev_word_boundary("/home/foo/bar", 13), 10);
        // Trailing slash: word-kill removes the segment including
        // the slash, landing at the start of "foo/".
        assert_eq!(prev_word_boundary("/home/foo/", 10), 6);
    }

    #[test]
    fn prev_word_boundary_no_slash() {
        assert_eq!(prev_word_boundary("foo", 3), 0);
        assert_eq!(prev_word_boundary("", 0), 0);
    }

    // ---- key_to_bytes ----

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn k_mod(code: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, m)
    }

    #[test]
    fn key_to_bytes_enter_and_tab() {
        assert_eq!(key_to_bytes(&k(KeyCode::Enter)), vec![b'\r']);
        assert_eq!(key_to_bytes(&k(KeyCode::Tab)), vec![b'\t']);
        assert_eq!(key_to_bytes(&k(KeyCode::BackTab)), b"\x1b[Z".to_vec());
    }

    #[test]
    fn key_to_bytes_arrows() {
        assert_eq!(key_to_bytes(&k(KeyCode::Up)), b"\x1b[A".to_vec());
        assert_eq!(key_to_bytes(&k(KeyCode::Down)), b"\x1b[B".to_vec());
        assert_eq!(key_to_bytes(&k(KeyCode::Right)), b"\x1b[C".to_vec());
        assert_eq!(key_to_bytes(&k(KeyCode::Left)), b"\x1b[D".to_vec());
    }

    #[test]
    fn key_to_bytes_plain_char() {
        assert_eq!(key_to_bytes(&k(KeyCode::Char('a'))), vec![b'a']);
        assert_eq!(key_to_bytes(&k(KeyCode::Char('Z'))), vec![b'Z']);
    }

    #[test]
    fn key_to_bytes_ctrl_letter() {
        // Ctrl-A → 0x01, Ctrl-Z → 0x1A.
        assert_eq!(
            key_to_bytes(&k_mod(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            vec![0x01]
        );
        assert_eq!(
            key_to_bytes(&k_mod(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            vec![0x1A]
        );
        // Case shouldn't matter — Ctrl-A == Ctrl-a.
        assert_eq!(
            key_to_bytes(&k_mod(KeyCode::Char('A'), KeyModifiers::CONTROL)),
            vec![0x01]
        );
    }

    #[test]
    fn key_to_bytes_unhandled_returns_empty() {
        // F-keys aren't forwarded — empty bytes means "no-op forward".
        assert_eq!(key_to_bytes(&k(KeyCode::F(1))), Vec::<u8>::new());
        assert_eq!(key_to_bytes(&k(KeyCode::F(12))), Vec::<u8>::new());
    }

    // ---- parse_aux_ports ----

    #[test]
    fn aux_ports_none_or_empty() {
        let (p, b) = parse_aux_ports(None);
        assert!(p.is_empty() && b.is_empty());
        let (p, b) = parse_aux_ports(Some(""));
        assert!(p.is_empty() && b.is_empty());
        // All-whitespace tokens are skipped.
        let (p, b) = parse_aux_ports(Some(" , , "));
        assert!(p.is_empty() && b.is_empty());
    }

    #[test]
    fn aux_ports_valid() {
        let (p, b) = parse_aux_ports(Some("9999"));
        assert_eq!(p, vec![9999]);
        assert!(b.is_empty());
        let (p, b) = parse_aux_ports(Some(" 9999, 8888 ,7777"));
        assert_eq!(p, vec![9999, 8888, 7777]);
        assert!(b.is_empty());
    }

    #[test]
    fn aux_ports_bad_tokens_surface() {
        let (p, b) = parse_aux_ports(Some("9999,not-a-port,8888"));
        assert_eq!(p, vec![9999, 8888]);
        assert_eq!(b, vec!["not-a-port"]);
        // Out-of-u16 range is also "bad".
        let (p, b) = parse_aux_ports(Some("70000"));
        assert!(p.is_empty());
        assert_eq!(b, vec!["70000"]);
    }

    // ---- parse_ms ----

    #[test]
    fn parse_ms_basic() {
        assert_eq!(parse_ms(Some("150"), 25), 150);
        assert_eq!(parse_ms(Some("300"), 25), 300);
    }

    #[test]
    fn parse_ms_trims_whitespace() {
        assert_eq!(parse_ms(Some(" 200 "), 25), 200);
        assert_eq!(parse_ms(Some("\t75\n"), 25), 75);
    }

    #[test]
    fn parse_ms_falls_back_to_default() {
        assert_eq!(parse_ms(None, 25), 25);
        assert_eq!(parse_ms(Some(""), 25), 25);
        assert_eq!(parse_ms(Some("abc"), 25), 25);
        assert_eq!(parse_ms(Some("-1"), 25), 25); // negatives don't parse as u64
    }

    #[test]
    fn parse_ms_floors_at_one() {
        // 0 would peg CPU on the poll loop / auto-focus every event.
        assert_eq!(parse_ms(Some("0"), 25), 1);
    }

    // ---- ps_escape_single_quoted ----

    #[test]
    fn ps_escape_passes_through_safe() {
        assert_eq!(ps_escape_single_quoted("hello world"), "hello world");
        assert_eq!(ps_escape_single_quoted("session-1"), "session-1");
        // XML specials are safe in PS single-quoted context — no escaping.
        assert_eq!(ps_escape_single_quoted("<a & b>"), "<a & b>");
    }

    #[test]
    fn ps_escape_doubles_single_quotes() {
        assert_eq!(ps_escape_single_quoted("it's"), "it''s");
        assert_eq!(ps_escape_single_quoted("'wrap'"), "''wrap''");
        assert_eq!(ps_escape_single_quoted("''"), "''''");
    }

    // ---- should_notify ----

    fn t_secs_ago(now: Instant, n: u64) -> Instant {
        now - Duration::from_secs(n)
    }

    #[test]
    fn should_notify_all_gates_open() {
        let now = Instant::now();
        // 60s of idle, no prior toast, 30s idle threshold, 30s throttle.
        assert!(should_notify(true, t_secs_ago(now, 60), 30, None, 30, now));
    }

    #[test]
    fn should_notify_blocked_when_disabled() {
        let now = Instant::now();
        assert!(!should_notify(
            false,
            t_secs_ago(now, 60),
            30,
            None,
            30,
            now
        ));
    }

    #[test]
    fn should_notify_blocked_by_idle_gate() {
        let now = Instant::now();
        // Idle 10s < threshold 30s.
        assert!(!should_notify(
            true,
            t_secs_ago(now, 10),
            30,
            None,
            30,
            now
        ));
    }

    #[test]
    fn should_notify_blocked_by_throttle() {
        let now = Instant::now();
        // Idle ok, but last toast was 5s ago and throttle is 30s.
        assert!(!should_notify(
            true,
            t_secs_ago(now, 60),
            30,
            Some(t_secs_ago(now, 5)),
            30,
            now
        ));
    }

    #[test]
    fn should_notify_passes_after_throttle_window() {
        let now = Instant::now();
        // Last toast 60s ago > 30s throttle.
        assert!(should_notify(
            true,
            t_secs_ago(now, 120),
            30,
            Some(t_secs_ago(now, 60)),
            30,
            now
        ));
    }

    #[test]
    fn should_notify_no_prior_toast_bypasses_throttle() {
        let now = Instant::now();
        // last_toast_at = None means no throttle to enforce.
        assert!(should_notify(
            true,
            t_secs_ago(now, 60),
            30,
            None,
            // Even with a comically large throttle, None bypasses.
            3600,
            now
        ));
    }

}
