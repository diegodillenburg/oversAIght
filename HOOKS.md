# Configuring Claude Code hooks for oversaight

oversaight reflects each session's state (idle / working / needs-input) by listening for Claude Code's hook events. You wire this up *once* in your global Claude settings; sessions spawned outside oversaight are unaffected because the hook command is gated on the `OVERSAIGHT_PORT` env var, which only oversaight sets.

## What gets injected

When oversaight spawns `claude`, it:

1. Binds a TCP listener on a random free localhost port.
2. Passes `OVERSAIGHT_PORT=<port>` as an env var to the child.
3. Passes `OVERSAIGHT_SESSION=<our-uuid>` as an env var (used by the hook command to tell oversaight which session pinged — required once you run more than one session).
4. Listens for hook POSTs at `http://127.0.0.1:$OVERSAIGHT_PORT/event?session=<uuid>`.

## Add this to `~/.claude/settings.json`

```json
{
  "hooks": {
    "Notification": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "if [ -n \"$OVERSAIGHT_PORT\" ]; then curl -s -X POST --data-binary @- \"http://127.0.0.1:$OVERSAIGHT_PORT/event?session=$OVERSAIGHT_SESSION\"; fi"
          }
        ]
      }
    ],
    "Stop": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "if [ -n \"$OVERSAIGHT_PORT\" ]; then curl -s -X POST --data-binary @- \"http://127.0.0.1:$OVERSAIGHT_PORT/event?session=$OVERSAIGHT_SESSION\"; fi"
          }
        ]
      }
    ],
    "UserPromptSubmit": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "if [ -n \"$OVERSAIGHT_PORT\" ]; then curl -s -X POST --data-binary @- \"http://127.0.0.1:$OVERSAIGHT_PORT/event?session=$OVERSAIGHT_SESSION\"; fi"
          }
        ]
      }
    ]
  }
}
```

## How the state machine works

| Hook | Status after |
|---|---|
| `UserPromptSubmit` | Working (cyan dot) |
| `Notification` | Needs input (yellow dot) |
| `Stop` | Idle (gray dot) |

`Notification` fires both for permission prompts and end-of-turn idle waits — both are surfaced the same way for now.

## Sanity check

With oversaight running, in another terminal:

```bash
curl -s -v -X POST --data-binary '{"session_id":"x","hook_event_name":"Notification"}' \
  http://127.0.0.1:$(pgrep -f oversaight | head -1 | xargs -I{} ss -ltnp | grep {} | awk '{print $4}' | cut -d: -f2)/event
```

…or just look at oversaight's sidebar dot after triggering a real Claude hook.

## Caveats

- Requires `curl` on PATH (every standard distro ships it).
- The hook command runs under `sh -c`, so `$OVERSAIGHT_PORT` expands at exec time.
- Sessions started *outside* oversaight have no `OVERSAIGHT_PORT` set, so the hook becomes a no-op.
- No auth — the server only binds to `127.0.0.1`, so only processes on the same machine can hit it.

## Known limitations of the current state machine

These are intentional rough edges for the M2 minimum. Each has a clear polish path; none of them block daily use.

### Yellow dot persists after permission approval

When Claude pauses for a permission prompt, `Notification` fires and the dot goes yellow. When you approve, Claude resumes work — but no hook fires for "permission granted," so the dot stays yellow until the final `Stop` arrives at end-of-turn.

*Polish path:* hook `PreToolUse` (flip back to Working before each tool call) and/or `PostToolUse` (back to Working between tool calls). This gives a proper mid-turn cyan/yellow/cyan rhythm.

### ~50–300ms perceived lag on state changes

The main loop's input poll has a 50ms timeout, so the worst-case dot-update delay from event-arrival is 50ms. On top of that, the upstream chain — Claude deciding it needs permission, the hook command spawning, curl connecting — adds 100–250ms that's not ours to optimize.

*Polish path:* replace the timer-driven redraw with an mpsc "redraw needed" signal driven by the PTY reader thread and the hook server, so the loop only wakes when there's actually something to do. Snappier *and* lower idle CPU.

### No `Drop` on App; panics leave the host terminal in raw mode

If something panics before `cleanup()` runs, the host terminal stays in raw mode + alt screen. `reset` from another shell fixes it.

*Polish path:* implement `Drop for App` that calls the cleanup steps, so they run on both normal exit and unwind.
