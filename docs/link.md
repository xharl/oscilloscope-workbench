# Ableton Link — the `link` feature (issue #40)

`owb-control` carries an optional Ableton Link backend behind the `link` cargo feature:
[`LinkPeer`] in `crates/owb-control/src/transport.rs`. The default build does not include it and
its dependency set is unchanged.

```sh
cargo test -p owb-control --features link                          # unit tests (incl. one LinkPeer)
cargo test -p owb-control --features link -- --ignored --nocapture # two peers over UDP multicast
```

## Backend and licence

| candidate | licence | verdict |
|---|---|---|
| **`ablink` 0.1.0** | **MIT** | **adopted**: unofficial, independent pure-Rust implementation of the Link protocol (peer discovery, clock-offset measurement, shared tempo/beat grid, start/stop; IPv4); two small deps (`if-addrs`, `socket2`); no C++ SDK, no bindgen, builds on every target the workspace supports |
| `ableton-link-rs` 0.1.2 | GPL-3.0 | rejected: unconditional ALSA stack (`rodio`/`alsa-sys`), GPL |
| `rusty_link` 0.4.9 | GPL-2.0-or-later | rejected: official C++ SDK through bindgen (needs libclang), GPL |

`ablink` is MIT, compatible with the workspace's MIT OR Apache-2.0, so a binary built with
`--features link` stays under the workspace licence. The only manifest change is
`link = ["dep:ablink"]` + `ablink = { version = "0.1.0", optional = true }` in
`crates/owb-control/Cargo.toml`. CI runs the `--features link` tests in the `test` job.

## API — `LinkPeer` (only with `--features link`)

| item | behaviour |
|---|---|
| `LinkPeer::open(bpm) -> Result<Self, String>` | creates an `ablink::Link`, enables it (UDP multicast `224.76.78.75:20808`, ablink's own threads), waits briefly for a gateway; `Err` only when no IPv4 interface could join. Dropping the peer leaves the session (`BYEBYE`). |
| `open_with_quantum(bpm, quantum)` | same with an explicit quantum in beats (default `DEFAULT_QUANTUM = 4.0`, one 4/4 bar). |
| `quantum()` | the quantum (beats) the beat/phase are measured in. |
| `tempo()` | the session tempo, in bpm — whatever the session last set (ours or a peer's). |
| `beat()` | the session beat at this instant inside the current quantum: `[0, quantum)`, phase-encoded as in Link; **wraps at the quantum** (not monotonic like `LocalTransport::beat`). |
| `phase()` | the same value, in beats (named for the `SharedClock` surface). |
| `is_playing()` / `set_playing(bool)` | the shared transport state (a peer's start/stop is the session's). |
| `num_peers()` | other peers in the session. |
| `set_tempo(bpm)` | asks the session for a new tempo; garbage falls back to 120 bpm; the change is anchored at the current beat (beat timeline stays continuous). |
| `advance(dt_s)` | **no-op**: the Link clock runs on the host clock and moves on its own; `beat()` reads the session at `now`. |
| `impl SharedClock for LinkPeer` | forwards `tempo`/`beat`/`set_tempo`/`advance`. |

## Measured (2026-12-26, Windows 11, two `LinkPeer`s on one host, real UDP multicast)

`cargo test -p owb-control --features link -- --ignored --nocapture` →
`transport_link_peer_two_instances_follow_tempo_and_alignment`:

- discovery: both peers see each other (`num_peers == 1`), one session tempo;
- **tempo 120 → 130 bpm** set on peer *a* is followed by *b* in **0.062 s** (0.13 beat at 130 bpm);
- a transport *start* on *b* reaches *a* in **0.062 s**;
- beat rate: 1.0848 beats in 0.501 s at 130 bpm (expected 1.0848);
- **phase gap** over 191 samples (2 s, every ~10 ms): mean **0.0001 beat (0.03 ms)**, max
  **0.0002 beat (0.10 ms)** at 130 bpm, quantum 4.

Caveat: the two peers share the host clock, so this measures the protocol's session alignment
(ghost-time mapping, measurement round-trip), not the clock skew between two machines. A
cross-host measurement needs a second machine running a Link peer (any DAW with Link enabled
will do).

## Not wired yet

The CLI and GUI transports (internal clock, MIDI clock, `LocalTransport`) do not switch to a Link
clock: `LinkPeer` is the backend and its `SharedClock` implementation. Wiring it into
`Session`/`owb project play` and the workbench's *Go live* clock selector is the follow-up.
