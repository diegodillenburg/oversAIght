//! Persisted state: the minimum needed to restore your session layout
//! across oversaight restarts.
//!
//! Stored at `$XDG_CACHE_HOME/oversaight/state.json` (falls back to
//! `$HOME/.cache/...`). JSON for one reason only: it's painlessly
//! readable when you `cat` it during a debug session — a `serde`
//! "binary" alternative would be slightly smaller, never mattered.

use std::path::PathBuf;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};

/// Top-level persisted blob. `Default` gives us "nothing saved yet"
/// for the no-state case.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PersistedState {
    /// Index into `sessions` that was focused at last save. Restored on
    /// load so the user lands back where they left off.
    pub last_focused: usize,
    pub sessions: Vec<PersistedSession>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PersistedSession {
    pub cwd: PathBuf,
    /// Claude's own session id, learned from the first hook event we
    /// received for this session. `Option` because a freshly-spawned
    /// session won't have an id until Claude actually fires a hook.
    ///
    /// `#[serde(default)]` lets older state files without this field
    /// still parse — silent forward compat.
    #[serde(default)]
    pub claude_session_id: Option<String>,
    /// User-given session name (via F2 rename). `None` means "derive
    /// from cwd basename on load" — the original behavior.
    #[serde(default)]
    pub name: Option<String>,
    /// If this session was spawned with `--worktree <name>`, the
    /// (sanitized) handle. Persisted so a future "restore layout"
    /// flow can re-enter the same worktree by re-passing it.
    #[serde(default)]
    pub worktree_name: Option<String>,
}

/// Path to the state file. Returns None only if neither XDG_CACHE_HOME
/// nor HOME is set — true headless-edge territory.
pub fn state_path() -> Option<PathBuf> {
    let cache_dir = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(cache_dir.join("oversaight").join("state.json"))
}

/// Best-effort load. Any failure (missing file, invalid JSON, missing
/// fields) returns `None` — we treat it as "no prior state" rather
/// than erroring out and refusing to start.
///
/// Currently unused — startup deliberately ignores prior state so
/// `oversaight` in a random cwd doesn't pop unrelated sessions back
/// up. Kept around so the "restore layout" feature is a one-line
/// re-wire away.
#[allow(dead_code)]
pub fn load() -> Option<PersistedState> {
    let path = state_path()?;
    let bytes = std::fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Save atomically-ish: write the full blob (we don't expect big state).
/// Creates the parent directory on demand. Errors propagate — callers
/// can choose to ignore (e.g., during cleanup).
pub fn save(state: &PersistedState) -> Result<()> {
    let path = state_path().ok_or_else(|| anyhow!("no cache dir for state file"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec_pretty(state)?;
    std::fs::write(&path, json)?;
    Ok(())
}
