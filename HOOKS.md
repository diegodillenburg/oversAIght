# Configuring Claude Code hooks for oversaight

oversaight reflects each session's state (idle / working / needs-input) by listening for Claude Code's hook events. You wire this up *once* in your global Claude settings; sessions spawned outside oversaight are unaffected because the hook command is gated on the `OVERSAIGHT_PORT` env var, which only oversaight sets.

## What gets injected

When oversaight spawns `claude`, it:

1. Binds a TCP listener on a random free localhost port.
2. Passes `OVERSAIGHT_PORT=<port>` as an env var to the child.
3. Listens for hook POSTs at `http://127.0.0.1:$OVERSAIGHT_PORT/event`.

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
            "command": "if [ -n \"$OVERSAIGHT_PORT\" ]; then curl -s -X POST --data-binary @- http://127.0.0.1:$OVERSAIGHT_PORT/event; fi"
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
            "command": "if [ -n \"$OVERSAIGHT_PORT\" ]; then curl -s -X POST --data-binary @- http://127.0.0.1:$OVERSAIGHT_PORT/event; fi"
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
            "command": "if [ -n \"$OVERSAIGHT_PORT\" ]; then curl -s -X POST --data-binary @- http://127.0.0.1:$OVERSAIGHT_PORT/event; fi"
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
