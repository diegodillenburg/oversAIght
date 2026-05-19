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
- [ ] **M5 — Worktree awareness.** Session knows cwd / branch / dirty state; lazygit popover (F3) scoped to the focused session's cwd.
- [ ] **M6 — Lifecycle.** Create (F4) / kill (F2, with confirm) / resume sessions in-app; persist cwds + last focus + claude session ids across restarts at `~/.cache/oversaight/state.json`.
