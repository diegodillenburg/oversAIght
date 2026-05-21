//! Tiny localhost HTTP server that receives Claude Code hook payloads.
//!
//! Claude's hooks (Notification, Stop, UserPromptSubmit, …) can be
//! configured in `~/.claude/settings.json` to run any shell command on
//! the corresponding event. We give the user a one-line `curl` command
//! that POSTs the hook's stdin JSON to us. This module is the receiver.
//!
//! M3 change: the hook command now includes `?session=$OVERSAIGHT_SESSION`
//! in the URL. We parse that out of the request line and bundle it with
//! the parsed JSON event into an `InboundEvent`, so App can route the
//! status update to the right Session.
//!
//! Why hand-roll HTTP instead of pulling in axum/hyper/tiny_http? For one
//! endpoint with no auth, no TLS, and a known content-type, parsing fits
//! in ~60 lines and we avoid introducing an async runtime.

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
    /// Claude's own session id. We don't use it for routing (we use our
    /// own `OVERSAIGHT_SESSION` instead), but it's handy for logs and
    /// future correlation if we ever need to cross-reference Claude's
    /// transcripts.
    #[allow(dead_code)]
    pub session_id: String,

    /// One of "Notification", "Stop", "UserPromptSubmit", etc.
    pub hook_event_name: String,
}

/// What App actually consumes: the parsed JSON event plus our own
/// session id pulled from the URL's query string.
#[derive(Debug)]
pub struct InboundEvent {
    /// `None` means the hook didn't include `?session=...` — usually
    /// because the settings.json hook command is from before M3 and
    /// hasn't been updated. App drops these.
    pub our_session: Option<String>,
    pub event: HookEvent,
}

/// Bind a TCP listener on a random localhost port and spawn the accept
/// loop on its own OS thread. Returns the bound port so the caller can
/// plumb it into the spawned `claude` process's env, letting hooks know
/// where to POST.
pub fn spawn(sender: Sender<InboundEvent>) -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();

    thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(stream) = conn else { continue };
            let tx = sender.clone();
            thread::spawn(move || {
                let _ = handle(stream, tx);
            });
        }
    });

    Ok(port)
}

fn handle(mut stream: TcpStream, sender: Sender<InboundEvent>) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);

    // --- Request line ---
    // Looks like: `POST /event?session=s1 HTTP/1.1\r\n`.
    // We don't validate the method or path; we just lift the `session`
    // query value if present.
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let our_session = parse_session_query(&request_line);

    // --- Headers: we only care about Content-Length ---
    let mut content_length: usize = 0;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some(value) = strip_header(&line, "content-length") {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }

    // --- Body ---
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body)?;

    // --- Parse + publish ---
    let event: HookEvent = serde_json::from_slice(&body)
        .map_err(|e| anyhow!("invalid hook JSON: {e}"))?;
    let _ = sender.send(InboundEvent {
        our_session,
        event,
    });

    let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
    Ok(())
}

fn strip_header<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let (k, v) = line.split_once(':')?;
    if k.trim().eq_ignore_ascii_case(name) {
        Some(v)
    } else {
        None
    }
}

/// Parse `session` from the URL query string of an HTTP request line.
/// Request line looks like: `POST /event?session=s1 HTTP/1.1`.
///
/// We grab the second whitespace-delimited token (the path), split off
/// the query, and look for a `session=` key. Anything malformed returns
/// `None` — hooks without the query (pre-M3 settings.json) still parse
/// fine; their events just become unrouteable and App drops them.
///
/// We don't URL-decode here: our session ids are ASCII (`s1`, `s2`, …).
/// If the format ever grows, swap in `percent-encoding` or `url`.
fn parse_session_query(request_line: &str) -> Option<String> {
    let path = request_line.split_whitespace().nth(1)?;
    let (_path, query) = path.split_once('?')?;
    for kv in query.split('&') {
        if let Some(v) = kv.strip_prefix("session=") {
            return Some(v.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_session_query_extracts_id() {
        assert_eq!(
            parse_session_query("POST /event?session=s1 HTTP/1.1\r\n"),
            Some("s1".to_string())
        );
    }

    #[test]
    fn parse_session_query_handles_extra_params() {
        // Multiple kvs; session may not be first.
        assert_eq!(
            parse_session_query("POST /event?foo=1&session=s2&bar=baz HTTP/1.1"),
            Some("s2".to_string())
        );
    }

    #[test]
    fn parse_session_query_missing_returns_none() {
        // No query string at all.
        assert_eq!(parse_session_query("POST /event HTTP/1.1"), None);
        // Query present but no session= key.
        assert_eq!(parse_session_query("POST /event?foo=bar HTTP/1.1"), None);
        // Garbage line.
        assert_eq!(parse_session_query(""), None);
        assert_eq!(parse_session_query("not-a-real-request-line"), None);
    }

    #[test]
    fn strip_header_is_case_insensitive() {
        assert_eq!(strip_header("Content-Length: 42\r\n", "content-length"), Some(" 42\r\n"));
        assert_eq!(strip_header("content-length: 42", "content-length"), Some(" 42"));
        assert_eq!(strip_header("X-Other: 1", "content-length"), None);
        assert_eq!(strip_header("malformed", "content-length"), None);
    }
}
