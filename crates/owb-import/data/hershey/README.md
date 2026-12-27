# Vendored Hershey data

`futural.json` — Hershey Sans 1-stroke (a.k.a. Hershey *futural*), 95 glyphs
(printable ASCII 32…126), converted to a glyph → advance + polylines JSON.

## Provenance

- **Source:** <https://raw.githubusercontent.com/techninja/hersheytextjs/master/svg_fonts/HersheySans1.svg>
  (repository: <https://github.com/techninja/hersheytextjs>).
- **Upstream:** Hershey Sans 1-stroke SVG font, prepared in 2011 and converted to
  SVG fonts in 2019 by Windell H. Oskay (<https://www.evilmadscientist.com>),
  adapted from `emergent.unpythonic.net/software/hershey` by way of
  "Hershey Fonts in SVG" by Marty McGuire.
- **Authors:** the Hershey Fonts were originally created by Dr. A. V. Hershey
  while working at the U. S. National Bureau of Standards. The format of the
  font data in the USENIX distribution was created by James Hurt,
  Cognition, Inc.
- **Public domain:** the Hershey font glyph data is in the public domain. The
  USENIX redistribution (`hershey.txt`) permits use for any purpose, commercial
  or otherwise, provided the acknowledgements above are distributed with the
  font data. This file is not in the NTIS format, so the NTIS restriction does
  not apply.

## Conversion

Mechanical, one-off (the data is vendored, no network at build time):

- each SVG glyph path (`M`/`L` commands only) → one flat `[x0,y0,x1,y1,…]`
  array of integer coordinates per polyline;
- `horiz-adv-x` → `advance`;
- coordinates divided by 31.5 and rounded, which recovers the classic Hershey
  integer grid exactly (SVG font `units-per-em` is 1000).

## Schema

```json
{
  "name": "futural",
  "cap_height": 21,      // baseline -> cap top, glyph units
  "ascender": 25,        // tallest ink ('#', '$', brackets); informational
  "descender": -7,       // lowest ink ('g', 'p', ','); informational
  "line_height": 34,     // baseline-to-baseline distance for a new line
  "provenance": { "...": "attribution; ignored by the loader" },
  "glyphs": { "A": { "advance": 18, "strokes": [[12,21,4,0],[12,21,20,0],[7,7,17,7]] } }
}
```

Coordinates are `y`-up from the baseline, `x` from the glyph origin. A glyph
with `"strokes": []` (space) only advances the pen. The loader lives in
`crates/owb-import/src/text.rs` (`hershey`, `parse_font`).
