# muse-cua — design

A computer-use agent (CUA) for Muse on Wayland / sway. One resident broker
daemon on the desktop host owns the compositor; any number of agent clients
drive it through a small declarative API.

## Why (measured failures of the previous stack)

The previous stack (wayluse proxy + a batch executor on top of it) had four
structural defects, all reproduced by measurement on 2026-12-12:

1. **Proxy-seat only.** Only windows launched through the wayluse proxy could
   be operated. The real session (the user's actual desktop, its real
   outputs) was out of scope by construction.
2. **Hard refusal under concurrency.** The executor serialized everything
   behind one lock plus a session marker: a second simultaneous client got
   `executor busy` and was refused outright — no queue.
3. **Silent input failure.** `type`/`key`/`click` returned `ok` while the
   keystrokes never landed (the target window held no keyboard focus on the
   proxy seat, and the design forbade any focus primitive, so the state was
   unrecoverable through the API). Success was reported without evidence.
4. **Per-op process spawn + transport sprawl.** Every step spawned a CLI
   subprocess; a ping-only round trip cost 1.8–2.8 s wall, single ops
   0.8–4.3 s with wide variance.

## Architecture

```
 agent (VM / anywhere)                desktop host
 ┌──────────────┐   framed JSON/TCP   ┌───────────────────────────────┐
 │ cu (client)  │ ──────────────────▶ │ cu-broker (resident daemon)   │
 │ cu (client)  │ ──────────────────▶ │  ├ sway IPC (outputs, tree,   │
 │ browser/other│ ──────────────────▶ │  │   focus, events)           │
 └──────────────┘                     │  ├ Wayland: screencopy        │
                                      │  │   (continuous capture),    │
                                      │  │   virtual pointer/keyboard │
                                      │  ├ per-output input queues    │
                                      │  │   + leases                 │
                                      │  └ journal (JSONL)            │
                                      └───────────────────────────────┘
```

- **Only the broker touches the compositor.** sway IPC and the Wayland
  connection live in the broker for its whole lifetime. Clients never
  connect to sway/Wayland themselves, so there is no per-command compositor
  connection and no viewer-slot contention.
- **Outputs are addressed by name** (`HDMI-A-1`, `HEADLESS-3`, …), resolved
  against the live sway output tree at op time. Coordinates in ops are
  **output-local pixels**. An op naming a non-existent output fails with
  `OUTPUT_NOT_FOUND` and performs no input — never a silent fallback to
  another output.
- **Input is serialized per output, parallel across outputs.** Each output
  has its own queue and its own virtual pointer, so two clients driving two
  outputs genuinely proceed in parallel; ops on the same output execute in
  arrival order. The single virtual keyboard is serialized globally, and a
  keyboard op runs only after the broker has verified (or, with
  `focus: true`, established) that the focused window is on the named
  output.
- **No silent success.** An op is acked only after the Wayland requests are
  flushed and a compositor roundtrip completes. Input acks name the actual
  target window resolved from the sway tree at the op's coordinates (for
  pointer ops) or the verified focused window (for keyboard ops). Anything
  the broker cannot deliver is an explicit error (`OUTPUT_NOT_FOUND`,
  `NOT_FOCUSED`, `UNMAPPABLE_CHAR`, `LEASE_TIMEOUT`, …).
- **Frames are captured once, read by many.** The broker captures every
  output continuously (screencopy, shm) and keeps the newest frame as JPEG.
  A `screenshot` op waits for a frame newer than the op's arrival and
  returns it; any number of clients can read frames concurrently without
  touching the capture path.
- **Leases.** A client may hold a per-output lease (`acquire`/`release`,
  TTL-bound). Ops from other clients on a leased output wait in that
  output's queue up to their `wait_ms`, then fail with `LEASE_TIMEOUT`.
  Ops carry an implicit lease for their own execution duration.
- **Journal.** Every op is appended to a JSONL journal: timestamp, client
  id, op, output, target window, result, latency. The journal is the audit
  trail for "who clicked what, where".
- **Transport.** Length-prefixed JSON frames over TCP, with an optional
  raw binary payload per frame (used for JPEG). Token auth as the first
  frame. The broker binds where the config says (loopback by default);
  reaching it from another machine is the deployment's choice (SSH local
  forward, tailnet bind, …) and is not baked into the protocol.

## What the broker is not

- Not a remote-desktop streamer. Frames are for agent perception
  (screenshots on demand), not 60 fps human viewing; use SwayRTC for that.
- Not a focus guardian for the human user: ops act on the real session, so
  a click really focuses what it clicks. Ops are explicit and journaled;
  clients that must not disturb the user should say so by not calling.

## Components

- `broker/` — Rust daemon (`cu-broker`): config (TOML), sway IPC client,
  Wayland engine (screencopy / virtual pointer / virtual keyboard via
  xkbcommon), per-output queues + leases, TCP server, journal.
- `client/cu` — dependency-free Python 3 client (stdlib only): one-shot
  ops, `batch` (many ops over one connection), and `repl`.
- `deploy/` — systemd user unit template + example configs.
