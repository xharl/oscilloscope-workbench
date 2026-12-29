# tests

- `data/numbers.json` — copy of the research bundle's numeric table (the oracle for `owb selftest`).
- `golden/sim/` — simulator golden PNGs (M1), 1024x1024, `ideal-dc`, written by
  `owb selftest --golden tests/golden/sim`.
- `golden/frames/` — generator/scanner golden PNGs (M2+), none committed yet.

A golden change is a reviewed diff: regenerate with `owb selftest --golden <dir>` and compare by
hand. There is no automated comparison gate today and no `make_goldens` script; the intended
compare rule is mean |diff| <= 0.5/255, max |diff| <= 8/255, thresholded IoU >= 0.99, and the
gate plus the look version the goldens belong to are tracked in #53.
