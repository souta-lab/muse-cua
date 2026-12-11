# muse-cua protocol (v1)

Transport: TCP. Every message is one frame:

```
[u32 big-endian: JSON length][JSON bytes][u32 big-endian: binary length][binary bytes]
```

Requests carry an empty binary part. A `screenshot` response carries the JPEG
in the binary part. Limits: JSON ≤ 1 MiB, binary ≤ 64 MiB.

## Handshake

If the broker has a token configured, the first frame on a connection must be

```json
{"op": "auth", "token": "<token>", "client": "<client id>"}
```

`client` is a free-form id used in leases and the journal. The broker replies
`{"ok": true, ...}` or `{"ok": false, "error": {"code": "AUTH_FAILED", ...}}`
and closes. If no token is configured, auth is skipped (bind the broker to
loopback or a tunnel in that case).

## Requests and responses

Request: `{"id": <any>, "op": "<op>", ...params}` — `id` is echoed back.
Response: `{"id": ..., "ok": true, "result": {...}}` or
`{"id": ..., "ok": false, "error": {"code": "...", "message": "..."}}`.

Coordinates are **output-local logical pixels** (the compositor's layout
space — the same space as sway's `rect` for the output). Screenshots are
physical pixels; `status` reports both sizes plus `scale` so clients can
convert when scale ≠ 1.

## Ops

| op | params | result |
| --- | --- | --- |
| `ping` | — | `{pong, broker}` |
| `status` | — | `{broker, version, outputs[], leases[]}` — outputs carry sway geometry + Wayland info + `frame_age_ms` |
| `screenshot` | `output` | binary JPEG + `{output, format, width, height, frame_age_ms}`. Waits for a frame fresher than `fresh_ms` (broker config). |
| `click` | `output, x, y, button?, double?` | `{output, x, y, window}` — `window` is the sway window under the point (`{app_id, name, id}` or null) |
| `move` | `output, x, y` | same |
| `button` | `output, x, y, button?, down` | same (for drags) |
| `scroll` | `output, x, y, dx, dy` | same. Positive `dy` scrolls down, `dx` right (wl_pointer axis convention) |
| `key` | `output, key, focus?` | `{output, window, events}` — `key` is a chord: modifiers (`ctrl`, `shift`, `alt`, `super`, `level3`) joined with `+` and a main key: a single character, an X keysym name (`Return`, `F5`, `Tab`, …), or an alias (`enter`, `esc`, `backspace`, `pageup`, …) |
| `type` | `output, text, focus?` | `{output, window, events}` — every character must exist in the host keymap, else `UNMAPPABLE_CHAR` and nothing is typed |
| `acquire` | `output, ttl_ms?` | `{output, lease_ms}` — exclusive lease on the output |
| `release` | `output` | `{output, released}` |

Any output op accepts `wait_ms` (default 5000): how long to wait for the
output's turn when another client holds it or its lease.

Keyboard ops (`key`, `type`) act on the focused window of the named output.
If focus is elsewhere they fail with `NOT_FOCUSED` — unless `focus: true` is
passed, in which case the broker focuses the output via sway first
(a deliberate, journaled action). Input is never delivered to a different
output than the one named.

## Errors

| code | meaning |
| --- | --- |
| `AUTH_FAILED` | missing/wrong token |
| `BAD_REQUEST` | missing or malformed params |
| `UNKNOWN_OP` | no such op |
| `OUTPUT_NOT_FOUND` | no active output with that name — no input was performed |
| `BAD_COORDS` | coordinates outside the output |
| `NOT_FOCUSED` | keyboard op but the focused window is not on the named output |
| `UNMAPPABLE_CHAR` | a `type` character is not in the host keymap |
| `BAD_KEY` | unknown modifier / keysym in a `key` chord |
| `LEASE_TIMEOUT` | output held by another client beyond `wait_ms` |
| `CAPTURE_FAILED` | screencopy failed or timed out |
| `INPUT_FAILED` | the compositor rejected/failed the input request |
| `SWAY_ERROR` / `ENGINE_*` | internal broker failures |

## Leases and ordering

Ops on the same output execute one at a time, in arrival order (per-output
gate). All *input* ops (pointer and keyboard) additionally hold one global
input lock for their whole validate-and-inject sequence: sway seat focus is
global, so a focus change for one output must never land between another
op's focus check and its key events. Screenshots and `status` take no lock —
any number of viewers can read frames concurrently, which is the structural
difference from single-viewer streaming designs: viewing never blocks or
evicts anyone.

An `acquire` lease makes other clients' ops on that output wait (then fail
with `LEASE_TIMEOUT`); the lease owner's ops pass. Leases expire by TTL.

Clients may pipeline: send several request frames on one connection and
read the responses in order. The broker processes a connection's requests
sequentially, so scripted sequences do not need a round trip per step
(`cu batch --pipeline` does this).

## Implementation notes (sway/wlroots)

- The virtual-keyboard protocol takes **evdev keycodes**; xkb keymap
  keycodes are evdev + 8. The broker's keymap model works in xkb keycodes
  and subtracts 8 when sending. (Verified empirically: sending xkb codes
  unshifted delivers the key 8 positions higher.)
- `zwlr_virtual_pointer_v1.motion_absolute` takes uint coordinates inside a
  client-declared extent — for an output-bound pointer (manager v2,
  `create_virtual_pointer_with_output`) the extent is the output's logical
  size and coordinates are output-local.
- The broker uploads its own xkb keymap (compiled from the default RMLVO
  names) to the virtual keyboard; the compositor interprets the virtual
  keyboard with that keymap, independent of the physical keyboards' layout.
