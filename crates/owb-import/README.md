# owb-import

file -> Geo: text/Hershey, SVG, DXF, mesh (STL/OBJ/GLB), G-code, raster trace, parametric, CSV; asset cache.

`parametric` (Lissajous, harmonograph, superformula) is the only importer with no file format of
its own: `parametric::from_spec` evaluates a one-line text spec (`lissajous a=2 b=3 phase=0 n=720`,
`key=value` pairs, defaults from the module docs), which is what the `import-parametric` graph node
carries on its text channel and what an `owb convert` `.param` file holds.

- Milestone: **M2-M5**
- Planned modules: registry.rs, cache.rs, text.rs, svg.rs, dxf.rs, mesh.rs, gcode.rs, raster.rs, parametric.rs, waypoints.rs
- Status: scaffold
