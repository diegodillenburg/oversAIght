// oversaight: a TUI multiplexer for Claude Code sessions.
//
// The loop:
//   1. Open a PTY pair, spawn `claude` attached to it.
//   2. Feed the PTY's output bytes into a vt100 parser.
//   3. Render the parser's screen with ratatui + tui-term every tick.
//   4. Forward our terminal's keystrokes back into the PTY.
//
// M1 (current) adds chrome around the terminal pane: a sidebar listing
// sessions and a status bar showing cwd + git branch. Still one session.
//
// Exit with Ctrl-Q.

// Sibling-file modules. `mod foo;` tells the compiler to look for either
// `foo.rs` or `foo/mod.rs` in the same directory and pull it in as a child
// module of this crate. Without the declaration, the file is invisible to
// the rest of the crate.
mod hook_server;
mod sidebar;
mod status_bar;

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::Result;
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

// Why a struct instead of just inlining everything in `main`?
//   Lifetimes and cleanup. We want the PTY, the child process, the parser,
//   and the terminal handles to live for the duration of the run, and we
//   want a single place that owns them — so panics or early returns can be
//   wrapped in a `Drop` later if we want guaranteed terminal restoration.
struct App {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,

    // Arc<Mutex<...>> because two threads touch the parser:
    //   - the PTY reader thread pushes bytes in,
    //   - the main thread reads the screen out to draw.
    // For a single-producer/single-consumer byte stream we *could* use a
    // channel of buffers instead and keep the parser thread-local on the
    // draw side — that's a refactor for later. Mutex is the obvious start.
    parser: Arc<Mutex<vt100::Parser>>,

    // We hold the master end so we can call `.resize()` when our window
    // changes size. The slave end is dropped after spawn — the kernel
    // keeps it open via the child process.
    master: Box<dyn MasterPty + Send>,

    // Separate writer handle for sending keystrokes into the child.
    // `take_writer` gives us a `Box<dyn Write + Send>` that's safe to
    // hold alongside the reader (the master multiplexes them).
    writer: Box<dyn Write + Send>,

    // Child handle so we can kill the process on exit. Without this,
    // `claude` would keep running detached after our TUI quits.
    child: Box<dyn portable_pty::Child + Send + Sync>,

    // App-owned strings the status bar borrows from each frame. Keeping
    // them on App (rather than recomputing inside draw) means a future
    // refresh path has one canonical place to update.
    cwd: PathBuf,
    branch: Option<String>,

    // Current Claude state, driven by hook events. Reads happen in draw;
    // writes happen in the main loop after draining `event_rx`.
    status: sidebar::Status,

    // The hook server publishes parsed events on this channel. We `try_recv`
    // each tick. Receiver is !Sync but that's fine — only the main thread
    // ever reads it.
    event_rx: mpsc::Receiver<hook_server::HookEvent>,
}

impl App {
    fn new() -> Result<Self> {
        // Enter raw mode + alternate screen FIRST so our PTY size matches
        // what the user actually sees. If we read terminal size before the
        // alt screen swap, we might get the wrong dimensions on some terms.
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let terminal = Terminal::new(CrosstermBackend::new(stdout))?;

        // The PTY must be sized to the *inner-of-border* terminal pane —
        // not the whole frame, and not even the bordered rect — otherwise
        // Claude renders into a grid that's wider/taller than the area we
        // draw it into, clipping or overflowing.
        //
        // `terminal.size()` returns `Size` (just w×h); `compute_regions`
        // wants a `Rect` (position + size). We wrap manually with origin
        // at (0,0) since the host terminal's frame *is* (0,0)-anchored.
        let size = terminal.size()?;
        let regions = compute_regions(Rect::new(0, 0, size.width, size.height));
        let pty_size = PtySize {
            rows: regions.terminal_inner.height,
            cols: regions.terminal_inner.width,
            pixel_width: 0,
            pixel_height: 0,
        };

        // openpty returns a `PtyPair { master, slave }`. The slave is what
        // the child treats as its terminal; the master is what we read/write.
        let pty = native_pty_system().openpty(pty_size)?;

        // Capture cwd once, here. `current_dir()` returns Result<PathBuf>;
        // we propagate the error with `?`. We then borrow this PathBuf
        // both for the child's cwd and to stash on App for the status bar.
        let cwd = std::env::current_dir()?;
        let branch = current_branch(&cwd);

        // Start the hook server BEFORE spawning claude so we have a port
        // to advertise. The server runs in its own thread and publishes
        // parsed events on `event_rx`.
        let (event_tx, event_rx) = mpsc::channel();
        let hook_port = hook_server::spawn(event_tx)?;

        // `CommandBuilder` is portable-pty's std::process::Command analogue.
        // For day 1 we hardcode `claude` with no args; later we'll pass
        // --resume, --cwd, env vars, etc., per-session.
        //
        // Footgun: unlike `std::process::Command`, CommandBuilder does NOT
        // inherit cwd from the parent. Without this, the child spawns in
        // whatever `claude`'s default cwd is (usually $HOME), which is
        // confusing when you launch it from a project directory. Env vars
        // *are* inherited by default, so we don't have to plumb those.
        //
        // `OVERSAIGHT_PORT` is read by the hook command the user adds to
        // `~/.claude/settings.json` — see HOOKS.md.
        let mut cmd = CommandBuilder::new("claude");
        cmd.cwd(&cwd);
        cmd.env("OVERSAIGHT_PORT", hook_port.to_string());
        let child = pty.slave.spawn_command(cmd)?;

        // Drop the slave handle in *our* process — the child still has it.
        // Keeping it open here would prevent the master from seeing EOF
        // when the child exits.
        drop(pty.slave);

        // The parser owns the virtual screen state. `0` is the scrollback
        // size; we'll plumb scrollback later when we add a "history" view.
        // Same inner-rect dimensions as the PTY — these MUST agree.
        let parser = Arc::new(Mutex::new(vt100::Parser::new(
            regions.terminal_inner.height,
            regions.terminal_inner.width,
            0,
        )));

        // Reader thread.
        //
        // Why a dedicated OS thread (not tokio)? For day 1 we're avoiding
        // an async runtime entirely. `read()` on a PTY is a blocking syscall
        // and a single dedicated thread is the simplest correct shape. When
        // we have N sessions we'll likely switch to tokio + AsyncRead, but
        // for now: one thread per PTY is fine.
        //
        // The `move` closure transfers ownership of `reader` and the cloned
        // Arc into the thread. Without `move`, the closure would try to
        // borrow them — and they'd outlive `new()`'s stack frame.
        let mut reader = pty.master.try_clone_reader()?;
        let parser_for_reader = Arc::clone(&parser);
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break, // EOF — child exited
                    Ok(n) => {
                        // `.lock().unwrap()` panics if the mutex is poisoned
                        // (held during another thread's panic). For now we
                        // accept the panic; later we may want graceful
                        // recovery.
                        parser_for_reader.lock().unwrap().process(&buf[..n]);
                    }
                    Err(_) => break,
                }
            }
        });

        let writer = pty.master.take_writer()?;

        Ok(Self {
            terminal,
            parser,
            master: pty.master,
            writer,
            child,
            cwd,
            branch,
            // Initial status: claude has just spawned but hasn't done
            // anything yet, so "Idle" is the honest default. The first
            // UserPromptSubmit will flip us to Working.
            status: sidebar::Status::Idle,
            event_rx,
        })
    }

    fn run(&mut self) -> Result<()> {
        loop {
            self.drain_events();
            self.draw()?;
            self.sync_size()?;

            // `poll` with a timeout gives us a redraw cadence even when
            // there's no input — needed because PTY output arrives on
            // another thread and we wouldn't otherwise know to redraw.
            // 50ms = ~20fps, fine for a TUI. For lower CPU when idle, the
            // next iteration adds a "redraw signal" channel from the reader.
            if event::poll(Duration::from_millis(50))? {
                match event::read()? {
                    Event::Key(key) => {
                        if is_quit(&key) {
                            return Ok(());
                        }
                        let bytes = key_to_bytes(&key);
                        if !bytes.is_empty() {
                            self.writer.write_all(&bytes)?;
                            self.writer.flush()?;
                        }
                    }
                    // Resize is handled implicitly on the next loop via
                    // `sync_size`. Listing the arm here is documentation.
                    Event::Resize(_, _) => {}
                    _ => {}
                }
            }
        }
    }

    /// Drain all pending hook events and fold them into `self.status`.
    /// `try_recv` returns immediately whether or not events are queued,
    /// so this is cheap to call every tick. We process events in order;
    /// if multiple events arrive between draws, the last one wins.
    fn drain_events(&mut self) {
        while let Ok(event) = self.event_rx.try_recv() {
            self.status = match event.hook_event_name.as_str() {
                // Notification fires both for permission prompts and
                // end-of-turn idle waits. Both demand the user's
                // attention; one status is fine for M2.
                "Notification" => sidebar::Status::NeedsInput,
                // Stop = Claude finished its turn. Anything queued after
                // this becomes Working again on the next UserPromptSubmit.
                "Stop" => sidebar::Status::Idle,
                // UserPromptSubmit = user just sent a prompt; Claude is
                // about to process it.
                "UserPromptSubmit" => sidebar::Status::Working,
                _ => self.status,
            };
        }
    }

    fn draw(&mut self) -> Result<()> {
        // Same borrow-checker dance as before: clone the Arc, clone/borrow
        // anything else the draw closure needs, then move into the closure.
        // We cannot borrow `&self` inside `terminal.draw(...)` because the
        // closure already holds `&mut self.terminal` for the call.
        let parser = Arc::clone(&self.parser);
        let cwd_str = self.cwd.display().to_string();
        // `as_deref()` is the idiomatic way to turn `&Option<String>` into
        // `Option<&str>` — handy when a downstream API wants `Option<&str>`
        // but we own the String.
        let branch = self.branch.as_deref();
        // Status is Copy, so we just copy it into the closure. No clone(),
        // no lock.
        let status = self.status;

        self.terminal.draw(|frame| {
            let regions = compute_regions(frame.area());

            // --- Sidebar ---
            // One placeholder row for now. In M3 this becomes a slice of
            // entries pulled from a SessionRegistry on App.
            let sessions = [sidebar::SessionRow {
                name: "claude",
                status,
            }];
            frame.render_widget(
                sidebar::Sidebar { sessions: &sessions },
                regions.sidebar,
            );

            // --- Terminal pane ---
            // Border chrome first, mirroring the sidebar. Render order
            // matters: the block paints the border + clears the inner
            // area, then the PseudoTerminal paints into the inner rect
            // that compute_regions pre-computed for us.
            frame.render_widget(
                Block::default()
                    .title(" claude ")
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

    /// Resize the PTY and parser to match the *inner* terminal pane rect,
    /// not the whole frame. Cheap to call every tick — the comparison is
    /// the hot path; the layout calc is O(few rects).
    fn sync_size(&mut self) -> Result<()> {
        let size = self.terminal.size()?;
        let regions = compute_regions(Rect::new(0, 0, size.width, size.height));
        let inner = regions.terminal_inner;
        let mut parser = self.parser.lock().unwrap();
        let (rows, cols) = parser.screen().size();
        if rows != inner.height || cols != inner.width {
            parser.set_size(inner.height, inner.width);
            self.master.resize(PtySize {
                rows: inner.height,
                cols: inner.width,
                pixel_width: 0,
                pixel_height: 0,
            })?;
        }
        Ok(())
    }

    fn cleanup(&mut self) -> Result<()> {
        let _ = self.child.kill();
        disable_raw_mode()?;
        execute!(io::stdout(), LeaveAlternateScreen)?;
        Ok(())
    }
}

fn is_quit(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('q')
}

/// Translate a crossterm `KeyEvent` into the byte sequence a terminal
/// would have sent. This is the boring-but-unavoidable glue: arrow keys
/// become CSI escapes, Ctrl-letters become 0x01..0x1A, etc.
///
/// We'll grow this as we hit missing keys. Common gaps to fill later:
/// Shift+Tab, F1..F12, modified arrows (Ctrl+Right etc.), mouse events.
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
            // UTF-8 encode whatever char arrived. `to_string` allocates;
            // for hot-path input this is fine — keyboards are slow.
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

/// The rectangles the UI lives in. We track two rects for the terminal pane:
///   - `terminal_outer`: where the bordered `Block` chrome is drawn.
///   - `terminal_inner`: where the actual Claude output renders.
///
/// Keeping both here means draw() and sync_size() share one source of truth
/// for which rect is which — drift between them would mean a PTY sized
/// differently than the widget that renders it (clipping / overflow).
struct Regions {
    sidebar: Rect,
    terminal_outer: Rect,
    terminal_inner: Rect,
    status: Rect,
}

/// Split a frame into sidebar | terminal pane / status bar.
///
/// Two passes: vertical first (body + status row), then horizontal inside
/// the body (sidebar + terminal). `Constraint::Length(N)` is a hard size,
/// `Constraint::Min(N)` says "take everything left, at least N."
///
/// `Layout::split` returns `Rc<[Rect]>` in current ratatui — we index into
/// it directly. A newer `.areas()` API destructures into a fixed-size
/// array, but `.split()` is the broader-compat option for now.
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
    // A `Borders::ALL` block consumes 1 cell on each side. `saturating_sub`
    // guards the (very rare) case where the host terminal is smaller than
    // the border itself — better to render a degenerate 0×0 pane than panic.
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

/// Best-effort current git branch for `cwd`. Returns None if `cwd` isn't
/// inside a git repo, git isn't installed, or we're on a detached HEAD
/// that `rev-parse --abbrev-ref` reports as "HEAD" (we treat that as
/// unknown to keep the status bar honest — a follow-up can switch to
/// `git symbolic-ref` or report the short SHA instead).
fn current_branch(cwd: &Path) -> Option<String> {
    // `Command::output()` returns Result; `.ok()?` turns Err into None and
    // short-circuits. The whole function reads as "every step that can fail
    // bails out cleanly to None" — a tidy use of `?` on an `Option`.
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    // `from_utf8_lossy` substitutes U+FFFD for invalid bytes rather than
    // erroring — git output is normally UTF-8, but lossy is the safer
    // default for subprocess stdout we don't fully control.
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if name.is_empty() || name == "HEAD" {
        None
    } else {
        Some(name)
    }
}

fn main() -> Result<()> {
    let mut app = App::new()?;
    // Run, then cleanup unconditionally. If `run` errors, we still restore
    // the terminal before propagating. A `Drop` impl on App would be more
    // robust against panics — worth doing once the shape stabilizes.
    let result = app.run();
    app.cleanup()?;
    result
}
