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
- [x] **M10 — Windows toast on attention.** When a session transitions to NeedsInput and the user has been idle ≥5s, oversaight fires a native Windows toast via `powershell.exe` + the WinRT API directly. The PS script itself queries `GetForegroundWindow` and exits silently if the user is actually focused on WindowsTerminal/wt/cmd/powershell/pwsh/wsl/wslhost — accurate focus check on top of the cheap idle pre-filter. Per-session throttle prevents one chatty session from spamming toasts. Decision logic factored into `should_notify` for unit-testability (7 dedicated tests). Disable with `OVERSAIGHT_NOTIFY=0`; tune via `OVERSAIGHT_NOTIFY_IDLE_SECS` (default 5) and `OVERSAIGHT_NOTIFY_THROTTLE_SECS` (default 30).
- [x] **Sidebar redesign.** Three lines per session — name with status dot, branch + dirty + dev port, short cwd — with a cyan left-edge `▌` marking focus instead of a bg highlight that hid the idle dot.
- [ ] **M7 — Polish.** Backlog of small UX & safety fixes:
  - [x] **F4 path prompt.** Modal input pre-filled with the focused session's cwd; full line-editor (Backspace/Del/arrows/Home/End/Ctrl-A/E/U/W); `Tab` autocompletes to longest common dir prefix; `Enter` validates (tilde-expand + canonicalize + is_dir) and spawns; `Esc` cancels. _(Match-list-on-ambiguity is still future polish.)_
  - [x] **Mid-turn cyan.** `PreToolUse`/`PostToolUse` flip the dot back to cyan as soon as Claude resumes after a permission approval, so yellow doesn't linger through the rest of the turn.
  - [x] **`Drop for App`.** Restores raw mode + alt screen on every exit path (including panic). Also upgrades the per-session teardown from SIGKILL to SIGTERM-with-grace-period so Claude's auto-cleanup of clean worktrees actually runs.
  - [x] **Reader-thread cleanup.** _Investigated, no code change needed._ `Child::kill()` sends SIGKILL (uncatchable), so the child dies within the kernel's next scheduling cycle and the slave end of the PTY closes. The reader thread sees EOF on its master clone and exits naturally — typically within a few ms of the SIGKILL. The only path where it could "leak" is a process stuck in uninterruptible sleep (D state, kernel-driver bug); engineering for that is overkill. Documented in this list so future contributors don't re-explore the same dead end.
  - [x] **Multi-session exit confirm.** Ctrl-Q asks for confirmation when any session is mid-Working or NeedsInput (two-press, 3s window, any other key cancels). Idle-only setups still quit on the first press.
  - [x] **Match-list on ambiguous Tab.** When F4 Tab can't advance past the shared prefix, the modal expands to list the matching dirs (capped at 8, "…and N more" overflow). List clears on any subsequent edit since it'd otherwise show stale candidates.
  - [x] **Toast on env activation hiccup.** Bad tokens in `OVERSAIGHT_AUX_PORTS` now surface in an initial startup toast (`OVERSAIGHT_AUX_PORTS: ignored bad value(s): foo, 70000`) so a typo doesn't quietly turn off the probe.
  - [x] **Configurable timings.** `OVERSAIGHT_AUTO_FOCUS_MS` and `OVERSAIGHT_TICK_MS` read once at App::new with sensible defaults (150 / 25) and a 1ms floor. Parsing factored into a testable `parse_ms` helper.
  - [x] **Dev runner stdio via PTY.** Dev runners now spawn through a portable-pty PTY (200x24) so the child's stdio is line-buffered. A reader thread tees the master into the log file with `flush()` per chunk, so a fast-fail Foreman crash leaves usable diagnostic bytes on disk instead of a 0-byte log. portable-pty's `setsid` also gives us the pgid we need for the existing kill-tree logic.

### Obsolete (kept for trace-ability)
- ~~**Dead-resume detection.**~~ Was for stale `claude --resume <id>` at startup. Auto-restore was disabled (`M7: drop auto-restore of saved layout on startup`); we no longer pass `--resume` so a stale id can't fire.
- ~~**Debounced focus persistence.**~~ Same reason — `last_focused` only matters if we restore on startup, which we don't.

### Known external (not oversaight bugs)
- **Rails `bin/rails tailwindcss:watch`** (tailwindcss-rails 2.7.x) exits silently when launched via Ruby's `system(*cmd)` inside the rake task; the same command stays alive via `Open3.popen2e`. Reproduces outside any wrapper, in a plain shell via `bin/rails` — it's an interaction between tailwindcss-rails and Ruby's `system`, not something this project causes or can fix.
