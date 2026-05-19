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
// Shift+Tab is deliberately NOT intercepted — Claude uses it to cycle
// modes, so it passes through to the focused session as BackTab.

mod hook_server;
mod sidebar;
mod status_bar;

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, Result};
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    widgets::{Block, Borders},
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
    ) -> Result<Self> {
        let branch = current_branch(&cwd);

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
// App
// ============================================================

struct App {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    sessions: Vec<Session>,
    /// Index into `sessions` for the currently visible/keystroke-receiving
    /// session. Invariant: `focused < sessions.len()`.
    focused: usize,
    event_rx: mpsc::Receiver<hook_server::InboundEvent>,
}

impl App {
    fn new(cwds: Vec<PathBuf>) -> Result<Self> {
        if cwds.is_empty() {
            return Err(anyhow!("no session cwds provided"));
        }

        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let terminal = Terminal::new(CrosstermBackend::new(stdout))?;

        let size = terminal.size()?;
        let regions = compute_regions(Rect::new(0, 0, size.width, size.height));

        // Hook server first — we need its port for the child env vars.
        let (event_tx, event_rx) = mpsc::channel();
        let hook_port = hook_server::spawn(event_tx)?;

        let mut sessions = Vec::with_capacity(cwds.len());
        for cwd in cwds {
            let name = name_from_cwd(&cwd);
            let uuid = next_session_id();
            sessions.push(Session::spawn(
                name,
                cwd,
                uuid,
                hook_port,
                regions.terminal_inner,
            )?);
        }

        Ok(Self {
            terminal,
            sessions,
            focused: 0,
            event_rx,
        })
    }

    fn run(&mut self) -> Result<()> {
        loop {
            self.drain_events();
            self.draw()?;
            self.sync_size()?;

            if event::poll(Duration::from_millis(50))? {
                match event::read()? {
                    Event::Key(key) => {
                        if is_quit(&key) {
                            return Ok(());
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

            let cur = self.sessions[idx].status;
            let new_status = match inbound.event.hook_event_name.as_str() {
                "Notification" => sidebar::Status::NeedsInput,
                "Stop" => sidebar::Status::Idle,
                "UserPromptSubmit" => sidebar::Status::Working,
                _ => cur,
            };
            self.sessions[idx].status = new_status;
            // Only flag a ping if the user *isn't* already looking at
            // this session — otherwise the marker would be visual noise.
            if idx != self.focused {
                self.sessions[idx].pinged = true;
            }
        }
    }

    fn draw(&mut self) -> Result<()> {
        // Build the borrowed views we'll hand to the draw closure. We do
        // this *outside* `terminal.draw(...)` because that call mutably
        // borrows `self.terminal` — we can't also borrow `self.sessions`
        // through `&self` during the same call.
        let rows: Vec<sidebar::SessionRow> = self
            .sessions
            .iter()
            .enumerate()
            .map(|(i, s)| sidebar::SessionRow {
                name: &s.name,
                status: s.status,
                focused: i == self.focused,
                pinged: s.pinged,
            })
            .collect();

        let focused = &self.sessions[self.focused];
        let cwd_str = focused.cwd.display().to_string();
        let branch = focused.branch.as_deref();
        let title = format!(" {} ", focused.name);
        let parser = Arc::clone(&focused.parser);

        self.terminal.draw(|frame| {
            let regions = compute_regions(frame.area());

            // --- Sidebar ---
            frame.render_widget(
                sidebar::Sidebar { sessions: &rows },
                regions.sidebar,
            );

            // --- Terminal pane chrome + content ---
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

            // --- Status bar ---
            frame.render_widget(
                status_bar::StatusBar {
                    cwd: &cwd_str,
                    branch,
                },
                regions.status,
            );
        })?;
        Ok(())
    }

    /// Resize every session's PTY + parser to match the inner terminal
    /// rect. We resize *all* sessions, not just the focused one, so any
    /// background session looks correct the instant the user focuses it.
    fn sync_size(&mut self) -> Result<()> {
        let size = self.terminal.size()?;
        let regions = compute_regions(Rect::new(0, 0, size.width, size.height));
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
        Ok(())
    }

    fn cleanup(&mut self) -> Result<()> {
        for s in &mut self.sessions {
            let _ = s.child.kill();
        }
        disable_raw_mode()?;
        execute!(io::stdout(), LeaveAlternateScreen)?;
        Ok(())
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
}

fn compute_regions(area: Rect) -> Regions {
    let vert = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(area);
    let body = vert[0];
    let status = vert[1];

    let horiz = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(24), Constraint::Min(20)])
        .split(body);

    let terminal_outer = horiz[1];
    let terminal_inner = Rect {
        x: terminal_outer.x.saturating_add(1),
        y: terminal_outer.y.saturating_add(1),
        width: terminal_outer.width.saturating_sub(2),
        height: terminal_outer.height.saturating_sub(2),
    };

    Regions {
        sidebar: horiz[0],
        terminal_outer,
        terminal_inner,
        status,
    }
}

// ============================================================
// Helpers: git, args, main
// ============================================================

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

/// Positional args = session cwds. No args → single session in
/// `current_dir()`. Each arg must be a directory; non-dirs are a hard
/// error rather than a silent skip — better to fail loudly than to
/// start with fewer sessions than the user asked for.
fn parse_session_cwds() -> Result<Vec<PathBuf>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        return Ok(vec![std::env::current_dir()?]);
    }
    let mut cwds = Vec::with_capacity(args.len());
    for s in args {
        let p = PathBuf::from(&s);
        if !p.is_dir() {
            anyhow::bail!("not a directory: {}", p.display());
        }
        cwds.push(p.canonicalize()?);
    }
    Ok(cwds)
}

fn main() -> Result<()> {
    let cwds = parse_session_cwds()?;
    let mut app = App::new(cwds)?;
    let result = app.run();
    app.cleanup()?;
    result
}
