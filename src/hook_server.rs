//! Tiny localhost HTTP server that receives Claude Code hook payloads.
//!
//! Claude's hooks (Notification, Stop, UserPromptSubmit, …) can be
//! configured in `~/.claude/settings.json` to run any shell command on
//! the corresponding event. We give the user a one-line `curl` command
//! that POSTs the hook's stdin JSON to us. This module is the receiver.
//!
//! Why hand-roll HTTP instead of pulling in axum/hyper/tiny_http? For one
//! endpoint with no auth, no TLS, and a known content-type, parsing fits
//! in ~50 lines and we avoid introducing an async runtime. M5+ may swap
//! this out — keep the surface small now so the swap is cheap.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::Sender;
use std::thread;

use anyhow::{anyhow, Result};
use serde::Deserialize;

/// One inbound hook event. Claude's actual payload has many more fields
/// (cwd, transcript_path, tool_use info, the `message` for Notifications,
/// etc.) — we only deserialize what we use today. `serde` silently
/// ignores unknown fields by default, which is exactly what we want.
#[derive(Debug, Deserialize)]
pub struct HookEvent {
    /// Identifies the Claude session that fired the hook. Unused in M2
    /// (we only track one session) but plumbed through so M3 can route.
    #[allow(dead_code)]
    pub session_id: String,

    /// One of "Notification", "Stop", "UserPromptSubmit", etc. We treat
    /// it as a free-form string and match in the main loop — cheaper
    /// than maintaining an exhaustive enum that has to keep up with
    /// Claude Code's hook taxonomy.
    pub hook_event_name: String,
}

/// Bind a TCP listener on a random localhost port and spawn the accept
/// loop on its own OS thread. Returns the bound port so the caller can
/// plumb it into the spawned `claude` process's env, letting hooks know
/// where to POST.
///
/// Why `127.0.0.1:0`? The kernel picks a free ephemeral port for us, so
/// running two oversaights side-by-side doesn't collide. Why TCP over a
/// Unix socket? `curl` speaks TCP/HTTP out of the box on every platform
/// we'd care about — no `nc`/`socat` dependency in the hook command.
pub fn spawn(sender: Sender<HookEvent>) -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();

    thread::spawn(move || {
        // `listener.incoming()` is an iterator that blocks until the
        // next connection. The accept loop runs forever — there's no
        // graceful shutdown path yet; when the process exits the OS
        // reclaims the socket.
        for conn in listener.incoming() {
            // `let Ok(...) else { continue }` is the idiomatic way to
            // skip Errs without unwrapping. Equivalent to a `match` with
            // `Err(_) => continue`, but reads top-to-bottom.
            let Ok(stream) = conn else { continue };

            // One thread per connection. Hook posts are rare and tiny;
            // we don't need a pool or async I/O here.
            let tx = sender.clone();
            thread::spawn(move || {
                let _ = handle(stream, tx);
            });
        }
    });

    Ok(port)
}

fn handle(mut stream: TcpStream, sender: Sender<HookEvent>) -> Result<()> {
    // `try_clone` duplicates the underlying file descriptor so the
    // BufReader (read side) and the response `write_all` (write side)
    // can both hold the stream without lifetime gymnastics.
    let mut reader = BufReader::new(stream.try_clone()?);

    // --- Request line (we don't validate it) ---
    // We accept any method, any path. This server is localhost-only
    // and exists to receive Claude's hook posts — not a public HTTP
    // surface. Strict parsing here would be pure ceremony.
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;

    // --- Headers: we only care about Content-Length ---
    let mut content_length: usize = 0;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        // Empty line (just CRLF / LF) marks the end of headers. n==0
        // means EOF before headers ended — malformed; bail.
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some(value) = strip_header(&line, "content-length") {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }

    // --- Body ---
    // Pre-allocate exactly content_length bytes and `read_exact` so a
    // truncated body produces an error rather than a half-parsed JSON.
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body)?;

    // --- Parse + publish ---
    let event: HookEvent = serde_json::from_slice(&body)
        .map_err(|e| anyhow!("invalid hook JSON: {e}"))?;
    // `send` errors if the receiver was dropped — meaning the main loop
    // has already exited and we're racing shutdown. Ignore it.
    let _ = sender.send(event);

    // Minimal response so `curl` exits 0. 204 = No Content, which is
    // semantically accurate (we have nothing to say back).
    let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
    Ok(())
}

/// Case-insensitive header lookup. Returns the value side of `Name: value`
/// only if `name` matches (ASCII case-insensitive).
fn strip_header<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let (k, v) = line.split_once(':')?;
    if k.trim().eq_ignore_ascii_case(name) {
        Some(v)
    } else {
        None
    }
}
