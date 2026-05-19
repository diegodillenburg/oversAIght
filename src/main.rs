// Day-1 milestone for oversaight:
//   1. Open a PTY pair.
//   2. Spawn `claude` attached to it.
//   3. Feed the PTY's output bytes into a vt100 parser.
//   4. Render that parser's screen with ratatui + tui-term every loop tick.
//   5. Forward our terminal's keystrokes back into the PTY.
//
// Exit with Ctrl-Q. Once this runs, we have a fully interactive Claude
// session living inside our own TUI. Next milestones bolt sidebar/status
// bar around it, then multiple sessions, then the hook receiver.

use std::io::{self, Read, Write};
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
use ratatui::{backend::CrosstermBackend, Terminal};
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

        let size = terminal.size()?;
        let pty_size = PtySize {
            rows: size.height,
            cols: size.width,
            pixel_width: 0,
            pixel_height: 0,
        };

        // openpty returns a `PtyPair { master, slave }`. The slave is what
        // the child treats as its terminal; the master is what we read/write.
        let pty = native_pty_system().openpty(pty_size)?;

        // `CommandBuilder` is portable-pty's std::process::Command analogue.
        // For day 1 we hardcode `claude` with no args; later we'll pass
        // --resume, --cwd, env vars, etc., per-session.
        //
        // Footgun: unlike `std::process::Command`, CommandBuilder does NOT
        // inherit cwd from the parent. Without this, the child spawns in
        // whatever `claude`'s default cwd is (usually $HOME), which is
        // confusing when you launch it from a project directory. Env vars
        // *are* inherited by default, so we don't have to plumb those.
        let mut cmd = CommandBuilder::new("claude");
        cmd.cwd(std::env::current_dir()?);
        let child = pty.slave.spawn_command(cmd)?;

        // Drop the slave handle in *our* process — the child still has it.
        // Keeping it open here would prevent the master from seeing EOF
        // when the child exits.
        drop(pty.slave);

        // The parser owns the virtual screen state. `0` is the scrollback
        // size; we'll plumb scrollback later when we add a "history" view.
        let parser = Arc::new(Mutex::new(vt100::Parser::new(
            size.height,
            size.width,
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
        })
    }

    fn run(&mut self) -> Result<()> {
        loop {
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

    fn draw(&mut self) -> Result<()> {
        // Clone the Arc, not the parser. The closure passed to `terminal.draw`
        // is `FnOnce`, and Rust's borrow checker won't let it capture `&self`
        // mutably and the parser by reference at the same time. Cloning the
        // Arc (cheap — it's a refcount bump) sidesteps the conflict.
        let parser = Arc::clone(&self.parser);
        self.terminal.draw(|frame| {
            let area = frame.area();
            let parser = parser.lock().unwrap();
            let widget = PseudoTerminal::new(parser.screen());
            frame.render_widget(widget, area);
        })?;
        Ok(())
    }

    /// Resize the PTY and parser if the host terminal changed size.
    /// Cheap to call every tick — the comparison is the hot path.
    fn sync_size(&mut self) -> Result<()> {
        let area = self.terminal.size()?;
        let mut parser = self.parser.lock().unwrap();
        let (rows, cols) = parser.screen().size();
        if rows != area.height || cols != area.width {
            parser.set_size(area.height, area.width);
            self.master.resize(PtySize {
                rows: area.height,
                cols: area.width,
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

fn main() -> Result<()> {
    let mut app = App::new()?;
    // Run, then cleanup unconditionally. If `run` errors, we still restore
    // the terminal before propagating. A `Drop` impl on App would be more
    // robust against panics — worth doing once the shape stabilizes.
    let result = app.run();
    app.cleanup()?;
    result
}
