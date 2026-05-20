# Roadmap

A TUI multiplexer for orchestrating multiple Claude Code sessions, with surrounding context (git, worktrees, lazygit) at hand. The session needing attention surfaces itself.

## Goals
- Run real `claude` via PTY — full interactive CLI experience preserved.
- Route attention from Claude's hook events (idle / working / needs-input).
- Per-session worktree and git context.
- Composable layout — panes as building blocks.

## Non-goals
- Replace tmux or build a general-purpose terminal multiplexer.
- Drive Claude via SDK; we drive the CLI.
- Native GUI; TUI only.
- Cross-platform polish before WSL/Linux feels right.

## Milestones
- [x] **M0 — Day-1 PTY render.** One Claude session spawned, rendered, interactive. Ctrl-Q exits cleanly.
- [x] **M1 — Layout chrome.** Sidebar + status bar around the terminal pane. Still single-session.
- [x] **M2 — Hook receiver.** Local server consumes Claude hook payloads; session shows idle / working / needs-input.
- [x] **M3 — Multi-session.** N panes, focus switching, keystroke routing, "this one pinged" highlight.
- [x] **M4 — Auto-focus on idle.** When the user has been idle >300ms, focus jumps to the next session that needs attention. FIFO queue across multiple pings so no session is starved; never auto-jumps away from a session the user is already viewing.
- [x] **M5 — Worktree awareness.** Session knows cwd / branch / dirty state; lazygit popover (F3) scoped to the focused session's cwd.
- [x] **M6 — Lifecycle.** Create (F4) / kill (F2, with confirm) / resume sessions in-app; persist cwds + last focus + claude session ids across restarts at `~/.cache/oversaight/state.json`.
- [x] **M8 — Worktree spawn.** Second+ session at the same cwd spawns with `claude --worktree <name>` (sanitized from display name). First session per cwd stays bare so the trust dialog can run. Status bar shows the worktree dir + worktree branch; re-entering by name resumes dirty worktrees.
- [x] **M9 — Dev runner toggle.** F5 toggles `bin/dev` / `npm run dev` / `yarn dev` for the focused session, allocates the next free port from 3000, opens the URL in a browser, and tracks the pgid so a second F5 (or session kill / oversaight exit) takes down the whole Foreman process tree.
- [ ] **Sidebar redesign.** Two-or-three rows per session showing name + uuid, effective cwd, current branch + dirty, and dev runner port. Also fix the idle-grey dot being invisible on the focused-row background.
- [ ] **M7 — Polish.** Backlog of small UX & safety fixes:
  - [x] **F4 path prompt.** Modal input pre-filled with the focused session's cwd; full line-editor (Backspace/Del/arrows/Home/End/Ctrl-A/E/U/W); `Tab` autocompletes to longest common dir prefix; `Enter` validates (tilde-expand + canonicalize + is_dir) and spawns; `Esc` cancels. _(Match-list-on-ambiguity is still future polish.)_
  - **`Drop for App`.** Restore raw mode + alt screen on panic, not just on graceful `cleanup()` — fixes the "stuck terminal needs `reset` from another shell" rough edge flagged in HOOKS.md back in M2.
  - [x] **Mid-turn cyan.** `PreToolUse`/`PostToolUse` flip the dot back to cyan as soon as Claude resumes after a permission approval, so yellow doesn't linger through the rest of the turn.
  - **Dead-resume detection.** Shortly after spawn, check whether `claude --resume <id>` exited immediately (stale id); on failure, retry as a fresh spawn.
  - **Debounced focus persistence.** Save `last_focused` on change (debounced ~1s), not only on `cleanup()`, so SIGKILL still preserves where you were.
  - **Reader-thread cleanup.** When a session is killed, ensure its reader thread actually exits (currently relies on PTY EOF — usually fine, but a wedged child can leak it).
  - **Multi-session exit confirm.** Optionally prompt on `Ctrl-Q` if any session is mid-Working — easy to fat-finger right now and lose context.
