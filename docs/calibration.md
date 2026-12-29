# Calibration — protocol and simulator self-tests

Two uses:

1. **Simulator self-test.** `owb selftest` checks `owb-sim` against `tests/data/numbers.json`.
   Pass/fail is numeric, not visual.
2. **Real-chain calibration.** Run the same patterns on the real scope/interface, re-fit the
   `ScopeProfile`, and diff against the simulator.

Source: the project's research notes on the oscilloscope imaging protocol (note 05 §2) and
error budget (note 04 §10).

## 1. Protocol (both hardware and simulator)

| # | Pattern | What it reveals | Expected on a correct chain |
|---|---|---|---|
| 1 | 1 kHz sine on X, cosine on Y | gain / phase match | a circle; ellipse ⇒ gain (axis-aligned) or phase (rotated) |
| 2 | Lissajous ratios 1:2, 2:3, 3:4 | clock integrity | figures close; precession ⇒ clock mismatch / one channel resampled |
| 3 | Circle at 100 Hz, 1 k, 5 k, 10 k | skew + anti-imaging phase | minor/major stays ≈ 1 |
| 4 | Square / step | bandwidth, damping | rounded, no overshoot |
| 5 | Horizontal + vertical lines, then frame-rate sawtooth | DC coupling | no sag, no tilt |
| 6 | Slow ramp / staircase | DAC linearity | straight; no steps (16-bit or better) |
| 7 | Steady 1 kHz circle | noise / jitter | no fixed wobble (periodic source) |
| 8 | Calibrated Lissajous phase read | independent phase check | agrees with #1 |

## 2. Simulator self-test mapping (`owb-sim/src/selftest.rs`)

Run: `cargo run --release -p owb-cli -- selftest --golden tests/golden/sim` — **9/9 PASS (2026-12-24)**.

| Case | Protocol # | Expected (numbers.json) | Tolerance | Measured |
|---|---|---|---|---|
| 1 kHz circle, 1-sample skew @ 48 kHz | 1, 3 | minor/major 0.877, phase 7.5° | ±0.02, ±0.5° | 0.8771, 7.49° |
| ZOH droop at 20 kHz, 48 vs 96 kHz | 3 | −2.64 dB vs −0.63 dB | ±0.1 dB | −2.637, −0.629 dB |
| 15.9 Hz AC corner, 60 Hz frame | 5 | 14.8° phase, −0.295 dB | ±1°, ±0.1 dB | 14.84°, −0.286 dB |
| 16-bit quantized ramp | 6 | step 0.0015 % of full scale | exact LSB | 3.051758e-5 (exact) |
| Step through 20 kHz amp LP | 4 | rounded, overshoot ≤ 8 % | qualitative | 0.071, max step 1.02 |
| Static line, DC profile | 5 | no sag | qualitative | 0.500000 |
| Static line, 15.9 Hz AC corner | 5 | collapses | | 1.35e-12 after 0.27 s |
| Closed-frame seam probe | — | ≈ 0 (≤ 1.2 × median step) | numeric | 0.00393 = median |

Notes
- Skew is error-budget #1: one sample at 48 kHz is 7.5° at 1 kHz (numbers.json `skew_1sample`).
- AC coupling is #2: a 15.9 Hz corner rotates a 60 Hz frame by ~15° and removes any DC (numbers.json `ac_coupling`).
- The static-frame collapse is the sharpest AC test: with a DC-coupled profile the line must stay; with the 15.9 Hz corner it must fade with τ = 1/(2π·15.9) ≈ 10 ms.
- The step's 7.1 % overshoot is the digital Butterworth's own (analog prototype 4.3 % at fc/fs = 0.21); the check is "rounded with one small overshoot", not the analog constant.
- ZOH is modelled by real zero-order hold: the chain runs at `fs × zoh_os`; the droop is emergent, not a formula.

## 3. Pass/fail rule

`owb selftest` prints one line per case (expected, measured, tolerance) and exits non-zero on any
failure. Golden PNGs of each case are written to `tests/golden/sim/`. Changing a tolerance requires
an explicit line in the commit message.

The CRT look is versioned (`docs/crt-display.md` §Look version): a change to the model or to the
scan allocation bumps the look version recorded with the goldens, regenerates them in the same
reviewed diff, and re-states this file where a source number moved.
