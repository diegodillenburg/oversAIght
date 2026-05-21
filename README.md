# oversAIght

This is a mistake. What came before was a mistake, what follows most likely will remain a mistake.

A terminal multiplexer purpose-built for orchestrating multiple Claude Code sessions in parallel. The session needing attention surfaces itself — no more Alt-Tab roulette across worktrees.

```
┌─ Sessions ────────────────┐┌─ main-feature ─────────────────────────────────┐
│▌ ●  main                  ││                                                │
│▌    main • dev:3000       ││   ● Claude session here, fully interactive     │
│▌    ~/.../my-app          ││                                                │
│                           ││                                                │
│  ●  experiment *          ││                                                │
│     worktree-experiment • ││                                                │
│     ~/../my-app/experiment││                                                │
└───────────────────────────┘└────────────────────────────────────────────────┘
 /home/user/code/my-app  ·  main  •
 F1 max · F2 rename · F3 lazygit · F4 new · F5 dev · F6 kill · Tab next · …
```

**Status**: Primary target is WSL2 on Windows; works on native Linux with minor caveats (the M10 Windows toast is a no-op there); macOS support pending one-line tweaks (browser open command). The TUI itself, PTY orchestration, worktree spawning, dev-runner toggle, hook routing, and all in-app UX work cross-platform on any Unix.

## What it does

- **Spawn N real `claude` instances** in real PTYs — full interactive CLI experience preserved, including mode toggle, command palette, ANSI rendering.
- **Route attention via Claude Code hooks** — a session that needs input pulses yellow in the sidebar; idle is gray; mid-task is cyan.
- **Auto-focus the session needing attention** when you pause typing for >150ms, with a FIFO queue so multiple pings don't starve each other.
- **Worktree-aware spawning**: the first session in a cwd is bare; subsequent same-cwd sessions automatically get `claude --worktree <name>`, so they edit in isolation and share nothing but the git object database.
- **F5 toggle for `bin/dev` / `npm run dev`** — finds the next free port, opens the URL in your browser, kills the whole process tree on second F5 (Foreman-safe via SIGTERM-to-pgid).
- **F3 lazygit** scoped to the focused session's worktree.
- **F4 new session with FS-aware tab-complete** path prompt + optional named worktree.
- **Native Windows toast notifications** (WSL only) when a session needs attention and you're not currently focused on a terminal window. Uses `powershell.exe` + WinRT directly; no third-party dependency.

## Install

```bash
git clone <repo-url> oversaight
cd oversaight
cargo install --path . --root ~      # → ~/bin/oversaight on PATH
```

Or build without installing:

```bash
cargo build --release
./target/release/oversaight
```

**Requires**: Rust 2021 edition (any recent stable), and at runtime the dependencies below.

## Runtime requirements

| Required | Why |
|---|---|
| [`claude`](https://claude.ai/code) on PATH | The whole reason this exists. |
| `curl` | The Claude Code hooks shell out to this to talk to oversaight. |
| `git` ≥ 2.x | Worktree spawn (M8) relies on `git worktree add`. |

| Optional | Why |
|---|---|
| `lazygit` | F3 in-session git UI. |
| `wslview` (from the `wslu` package) | Browser auto-open for F5 dev runner on WSL. `xdg-open` is the fallback. |
| `bin/dev` / `package.json` with `scripts.dev` | F5 dev runner detection. |

## Claude Code configuration

oversaight talks to your Claude sessions via [Claude Code hooks](https://code.claude.com/docs/en/hooks). One-time setup in `~/.claude/settings.json`:

```json
{
  "hooks": {
    "Notification":     [{"matcher":"","hooks":[{"type":"command","command":"if [ -n \"$OVERSAIGHT_PORT\" ]; then curl -s -X POST --data-binary @- \"http://127.0.0.1:$OVERSAIGHT_PORT/event?session=$OVERSAIGHT_SESSION\"; fi"}]}],
    "Stop":             [{"matcher":"","hooks":[{"type":"command","command":"if [ -n \"$OVERSAIGHT_PORT\" ]; then curl -s -X POST --data-binary @- \"http://127.0.0.1:$OVERSAIGHT_PORT/event?session=$OVERSAIGHT_SESSION\"; fi"}]}],
    "UserPromptSubmit": [{"matcher":"","hooks":[{"type":"command","command":"if [ -n \"$OVERSAIGHT_PORT\" ]; then curl -s -X POST --data-binary @- \"http://127.0.0.1:$OVERSAIGHT_PORT/event?session=$OVERSAIGHT_SESSION\"; fi"}]}],
    "PreToolUse":       [{"matcher":"","hooks":[{"type":"command","command":"if [ -n \"$OVERSAIGHT_PORT\" ]; then curl -s -X POST --data-binary @- \"http://127.0.0.1:$OVERSAIGHT_PORT/event?session=$OVERSAIGHT_SESSION\"; fi"}]}],
    "PostToolUse":      [{"matcher":"","hooks":[{"type":"command","command":"if [ -n \"$OVERSAIGHT_PORT\" ]; then curl -s -X POST --data-binary @- \"http://127.0.0.1:$OVERSAIGHT_PORT/event?session=$OVERSAIGHT_SESSION\"; fi"}]}]
  },
  "worktree": {
    "baseRef": "head"
  }
}
```

The hook is gated by `OVERSAIGHT_PORT` so sessions started outside oversaight are unaffected. `worktree.baseRef: "head"` makes Claude branch worktrees from your local HEAD rather than `origin/HEAD` — important if your workflow is "edit, then spawn worktree to verify in parallel" before pushing.

See [HOOKS.md](HOOKS.md) for the full hook-state-machine and verification steps.

## Usage

```bash
oversaight                   # spawn one session in $PWD
oversaight DIR1 DIR2         # spawn N sessions, one per directory
```

## Key bindings

| Key | Action |
|---|---|
| `F1` | Maximize / restore the sidebar |
| `F2` | Rename focused session (modal) |
| `F3` | Open lazygit scoped to the focused session's cwd |
| `F4` | Spawn new session (path prompt, then optional name) |
| `F5` | Toggle dev runner (auto-detects `bin/dev` / `npm run dev` / `yarn dev`); opens the URL in your browser |
| `F6` | Kill focused session — press twice within 3s to confirm |
| `Tab` | Cycle focus forward |
| `Alt+←` | Cycle focus backward |
| `Ctrl-Q` | Exit (asks for confirmation if any session is mid-task) |

`Shift+Tab` is *not* intercepted — Claude uses it for mode cycling, so it passes straight through.

## Environment variables

| Var | Default | Effect |
|---|---|---|
| `OVERSAIGHT_AUX_PORTS` | (unset) | Comma-separated list of ports to probe alongside the web port for the dev runner. Example: `9999` if your `bin/dev` runs a log agent on a fixed port. |
| `OVERSAIGHT_AUTO_FOCUS_MS` | `150` | Idle threshold before auto-focus jumps to the next pinged session. |
| `OVERSAIGHT_TICK_MS` | `25` | Main-loop poll timeout — lower = snappier, higher = lower idle CPU. |
| `OVERSAIGHT_NOTIFY` | (unset, = on) | Set to `0` / `false` / `off` to disable Windows toast notifications entirely. |
| `OVERSAIGHT_NOTIFY_AUMID` | `Microsoft.WSL` | Toast AppUserModelID. Discover yours via `powershell.exe -NoProfile -Command "Get-StartApps"`. |
| `OVERSAIGHT_NOTIFY_IDLE_SECS` | `5` | Idle threshold before a NeedsInput transition can fire a toast. |
| `OVERSAIGHT_NOTIFY_THROTTLE_SECS` | `30` | Per-session minimum gap between toasts. |

## Worktree workflow

oversaight is designed around the [Claude Code worktree feature](https://code.claude.com/docs/en/worktrees) but adds the policy layer Claude doesn't ship with:

1. **First session in a cwd → bare.** Claude needs the trust dialog to complete before `--worktree` works.
2. **Second+ session in the same cwd → worktree.** Each gets `claude --worktree <name>` where `<name>` is a sanitized form of the display name. They live under `<repo>/.claude/worktrees/<name>/` on branch `worktree-<name>`.
3. **Reusing a name re-enters an existing dirty worktree** (Claude's behavior, preserved). So if you leave work-in-progress in a worktree and `F4 → name it the same thing` later, you're right back where you left off.
4. Clean worktrees get auto-removed by Claude on exit; dirty worktrees are preserved.

Recommended addition to your repo: a `.worktreeinclude` file with patterns for gitignored files Claude should copy into new worktrees (e.g., `.env`, Rails `config/master.key`). See the Claude Code docs.

## Building from source

```bash
git clone <repo-url> oversaight
cd oversaight
cargo build --release           # binary at target/release/oversaight
cargo test                      # 37 unit tests
cargo install --path . --root ~ # install to ~/bin
```

There's no separate build process — pure `cargo`. The only OS-specific code is gated by env detection (`WSL_DISTRO_NAME`) so the same binary runs on Linux without firing WSL-only paths.

## Architecture

A short tour for would-be contributors:

- `src/main.rs` — `App`, the main loop, key handling, layout. Most of the surface area lives here.
- `src/hook_server.rs` — minimal hand-rolled HTTP server consuming Claude hook payloads.
- `src/sidebar.rs` — the per-session sidebar widget.
- `src/status_bar.rs` — the bottom status row.
- `src/state.rs` — persisted-state schema (`~/.cache/oversaight/state.json`).

The codebase intentionally leans on inline comments to explain *why* non-obvious Rust patterns were chosen. See [CLAUDE.md](CLAUDE.md) for the contributor style guide.

## Roadmap & status

See [ROADMAP.md](ROADMAP.md) for the milestone list and what's shipped vs. pending.

## Contributing

Bug reports, design pushback, and PRs all welcome. The test suite (`cargo test`) is the safety net for refactors; please keep it green.

## License

[MIT](LICENSE).
