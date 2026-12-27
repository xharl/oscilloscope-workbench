# tests

- `data/numbers.json` — copy of the research bundle's numeric table (the oracle for `owb selftest`).
- `golden/sim/` — simulator golden PNGs (M1), 1024x1024, `ideal-dc`.
- `golden/frames/` — generator/scanner golden PNGs (M2+).

Golden compare rule: mean |diff| <= 0.5/255, max |diff| <= 8/255, thresholded IoU >= 0.99.
Goldens are regenerated only via `tools/make_goldens.sh` with a reviewed diff.
