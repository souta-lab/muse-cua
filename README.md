# muse-cua

A computer-use agent (CUA) for **Muse on Wayland/sway**: a small resident
broker daemon runs on the desktop machine and is the only process that talks
to the compositor. Agents drive it through a declarative TCP API —
`screenshot`, `click`, `type`, `key`, `scroll` — always naming the target
**output** (e.g. `HDMI-A-1`), with coordinates in that output's local space.

Built for multi-agent setups: many clients can be connected at once,
screenshots are served to everyone, and input is serialized inside the
broker instead of clients fighting over a single-viewer stream.

## Why a broker?

Single-shot remote-desktop style tools connect per command and compete for
one viewer slot; two agents driving at once corrupt each other's input, and
"the command said ok" often means nothing reached the focused window.
muse-cua instead:

- keeps **one resident broker** on the desktop; clients keep a persistent
  connection (no per-command connect/teardown),
- answers input ops when the **compositor accepts** them, not after a
  screenshot round trip (broker-side latency: ~0–2 ms per input op,
  ~40 ms per screenshot),
- **names outputs**: ops addressed to a missing output fail with
  `OUTPUT_NOT_FOUND` — input is never silently delivered to another screen,
- validates keyboard focus per output and reports the **actual target
  window** (`app_id`, title, id) in every input ack — no silent no-ops,
- serializes input so concurrent clients queue instead of colliding, and
- journals every op (client, output, target window, latency) as JSONL.

## Components

- `broker/` — `cu-broker`, a Rust daemon. Talks to sway over IPC and to the
  compositor over Wayland (wlr-screencopy, wlr-virtual-pointer,
  virtual-keyboard; the keyboard keymap model is built with xkbcommon).
- `client/cu` — a dependency-free Python 3 (stdlib only) CLI client.
- `deploy/` — example config + a systemd user service template.
- `PROTOCOL.md` — the wire protocol and API reference.
- `DESIGN.md` — design notes.

## Install

Requirements on the desktop machine: sway (or another wlroots compositor
with the wlr screencopy / virtual-pointer / virtual-keyboard protocols),
Rust (cargo), and `libxkbcommon` + `libwayland` development files.

```sh
cd broker
cargo build --release
install -m755 target/release/cu-broker ~/.local/bin/

mkdir -p ~/.config/muse-cua
head -c 32 /dev/urandom | base64 > ~/.config/muse-cua/token
chmod 600 ~/.config/muse-cua/token
cp ../deploy/broker.example.toml ~/.config/muse-cua/broker.toml
cp ../deploy/muse-cua-broker.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now muse-cua-broker.service
```

Edit `broker.toml` to taste. The default binds `127.0.0.1:8779` — reach it
from the agent machine through an SSH tunnel/forward rather than exposing
it on a network.

Install the client wherever your agent runs:

```sh
install -m755 client/cu ~/.local/bin/cu
export CU_BROKER_HOST=127.0.0.1 CU_BROKER_PORT=8779   # your tunnel endpoint
# token: CU_TOKEN, or CU_TOKEN_FILE (default ~/.config/muse-cua/token)
```

## Usage

```sh
cu status                              # outputs, leases, broker version
cu shot HDMI-A-1 -o screen.jpg         # screenshot one output
cu click HDMI-A-1 640 360              # output-local coordinates
cu type HEADLESS-3 'echo hello' --focus
cu key HDMI-A-1 ctrl+l
cu scroll HDMI-A-1 640 360 --dy -5
cu batch ops.json --pipeline           # scripted sequences, one round trip
```

`batch` takes a JSON list of op objects (see `PROTOCOL.md`); `--pipeline`
sends all requests first and then reads the responses in order.

Keyboard ops act on the focused window of the named output. If focus is
elsewhere they fail with `NOT_FOCUSED`; pass `--focus` to have the broker
focus the output first (a deliberate, journaled action). Every character of
a `type` text must exist in the broker's keymap, or the op fails with
`UNMAPPABLE_CHAR` and types nothing — partial, garbled input is worse than
a loud error.

## Configuration

`~/.config/muse-cua/broker.toml`:

```toml
[broker]
bind = "127.0.0.1"
port = 8779
token_file = "~/.config/muse-cua/token"
journal = "~/.local/state/muse-cua/journal.jsonl"

[capture]
jpeg_quality = 82
fresh_ms = 120
```

Outputs are discovered dynamically from the compositor — names like
`HDMI-A-1` (a physical monitor) or `HEADLESS-1` (a headless output) work
the same; nothing about the local setup is baked into the code.

## License

MIT. See `LICENSE`. The vendored
`broker/protocols/virtual-keyboard-unstable-v1.xml` carries its own
copyright header (the wayland-protocols crate does not ship that protocol,
so the bindings are generated from the XML at build time).
