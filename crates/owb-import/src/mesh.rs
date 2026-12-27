//! Mesh importer: STL / OBJ / GLB -> feature-edge wireframe.
//!
//! Pipeline: file -> triangle soup -> vertices welded by quantised position
//! (`1e-9`) -> undirected edge -> adjacent faces -> kept edges -> chained
//! strokes.
//!
//! # Kept edges
//!
//! A welded edge survives to the wireframe when
//!
//! * it has exactly **one** adjacent face (a surface boundary), or
//! * it has two adjacent faces whose normals differ by **more than**
//! [`ImportOptions::feature_angle_deg`] degrees (the dihedral crease), or
//! * it has **more than two** adjacent faces (non-manifold: the dihedral angle
//! is undefined, so the edge is kept as a feature).
//!
//! `feature_angle_deg >= 180` (or `+inf`) keeps every edge — the wireframe is
//! then the full mesh topology, face diagonals included. A NaN threshold falls
//! back to 30°. Coplanar neighbours differ by 0°, so face diagonals stay
//! invisible at any threshold above 0.
//!
//! # Strokes
//!
//! Kept edges are chained by a greedy walk over shared vertices: start at a
//! vertex of odd degree where possible (an end of an Eulerian trail), follow
//! unused kept edges until the walk gets stuck, then restart on the next vertex
//! that still has one. A walk that comes back to its start becomes a `closed`
//! stroke and the repeated end point is dropped from `pts` (the closing segment
//! is implied). Every stroke has `weight = 1.0` and `group = 0`; points are in
//! mesh units with `z` kept (`geom::fit` normalises later).
//!
//! # Formats
//!
//! * **STL** — binary (80-byte header, `u32` count, 50-byte records) and ASCII
//! (`solid` / `facet normal` / `outer loop` / `vertex` / `endloop` /
//! `endfacet`). A file whose declared triangle count exactly fills the byte
//! length is treated as binary even when its header text starts with `solid`.
//! * **OBJ** — `v` and `f` only. Faces may be polygons (fan-triangulated) and
//! may use `v`, `v/vt`, `v//vn` or negative (relative) indices; everything
//! else (`vt`, `vn`, `o`, `g`, `s`, `usemtl`, `l`, `p`, comments) is ignored.
//! * **GLB / glTF** — parsed with the `gltf` crate. Triangle lists, strips and
//! fans are collected; node transforms are composed down the node hierarchy of
//! the first scene (nodes outside that scene fall back to identity); buffers
//! must be embedded in the file or in `data:` URIs — an external `.bin`
//! reference is an error, never a file-system read.
//!
//! Malformed input is an [`ImportError`]; an empty file, or a valid file that
//! carries no triangles, is an empty [`Geo`]. Nothing here panics on parsed
//! data: out-of-range indices and non-finite coordinates are dropped.

use std::collections::HashMap;

use owb_core::geo::{Geo, GeoBuilder, P3};

use crate::{ImportError, ImportOptions, ImportResult};

/// Vertex weld tolerance in mesh units: the quantisation step of the weld grid.
const WELD_EPS: f64 = 1e-9;

/// Largest quantised coordinate that still fits an `i64` weld key.
const QUANT_LIMIT: f64 = 9.0e15;

/// Feature angle used when `opts.feature_angle_deg` is NaN.
const DEFAULT_FEATURE_ANGLE_DEG: f64 = 30.0;

/// Binary STL header: 80-byte comment field plus the `u32` triangle count.
const STL_BINARY_HEADER: usize = 84;

/// Binary STL triangle record: normal, three vertices, attribute word.
const STL_BINARY_TRI: usize = 50;

/// Parse a mesh file into its feature-edge wireframe.
///
/// `ext` is the file extension without the dot (case and a leading dot are
/// tolerated); it selects the format: `stl`, `obj`, `glb` / `gltf`.
pub fn import(bytes: &[u8], ext: &str, opts: &ImportOptions) -> ImportResult {
    if bytes.is_empty() {
        return Ok(Geo::new());
    }
    let ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    let mut soup = Soup::default();
    match ext.as_str() {
        "stl" => parse_stl(bytes, &mut soup)?,
        "obj" => parse_obj(bytes, &mut soup)?,
        "glb" | "gltf" => parse_gltf(bytes, &mut soup)?,
        "" => return Err(ImportError("mesh: missing file extension".into())),
        other => {
            return Err(ImportError(format!(
                "mesh: unsupported mesh format '{other}'"
            )))
        }
    }
    Ok(feature_edges(&soup, opts))
}

//------------------------------------------------------------------------------
// Triangle soup
//------------------------------------------------------------------------------

/// Triangle soup with position-welded vertices.
///
/// Every triangle is stored as three indices into `verts`; two vertices that
/// quantise to the same `1e-9` grid cell are the same vertex, which is what
/// turns the per-facet duplication of STL into a connected surface.
#[derive(Debug, Default)]
struct Soup {
    verts: Vec<P3>,
    tris: Vec<[u32; 3]>,
    welded: HashMap<[i64; 3], u32>,
}

impl Soup {
    /// Index of `p`, welding it onto an existing vertex when close enough.
    /// `None` for non-finite coordinates.
    fn vertex(&mut self, p: P3) -> Option<u32> {
        if !p.iter().all(|v| v.is_finite()) {
            return None;
        }
        let index = u32::try_from(self.verts.len()).ok()?;
        match quantise(p) {
            Some(key) => {
                if let Some(&existing) = self.welded.get(&key) {
                    return Some(existing);
                }
                self.verts.push(p);
                self.welded.insert(key, index);
            }
            // Coordinates too large for the weld grid: keep un-welded rather
            // than merge distinct corners.
            None => self.verts.push(p),
        }
        Some(index)
    }

    /// Add one triangle, welding its corners and dropping degenerate ones.
    fn tri(&mut self, a: P3, b: P3, c: P3) {
        let (ia, ib, ic) = match (self.vertex(a), self.vertex(b), self.vertex(c)) {
            (Some(ia), Some(ib), Some(ic)) => (ia, ib, ic),
            _ => return,
        };
        if ia == ib || ib == ic || ia == ic {
            return;
        }
        let (pa, pb, pc) = (
            self.verts[ia as usize],
            self.verts[ib as usize],
            self.verts[ic as usize],
        );
        let n = cross3(sub(pb, pa), sub(pc, pa));
        if !n.iter().all(|v| v.is_finite()) || n == [0.0; 3] {
            return; // zero-area or unusable: no face, no normal
        }
        self.tris.push([ia, ib, ic]);
    }
}

/// `1e-9` grid key for a position; `None` when a coordinate is too large to
/// quantise safely.
fn quantise(p: P3) -> Option<[i64; 3]> {
    let mut key = [0i64; 3];
    for k in 0..3 {
        let q = (p[k] / WELD_EPS).round();
        if !q.is_finite() || q.abs() > QUANT_LIMIT {
            return None;
        }
        key[k] = q as i64;
    }
    Some(key)
}

fn sub(a: P3, b: P3) -> P3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross3(u: P3, v: P3) -> P3 {
    [
        u[1] * v[2] - u[2] * v[1],
        u[2] * v[0] - u[0] * v[2],
        u[0] * v[1] - u[1] * v[0],
    ]
}

fn dot3(u: P3, v: P3) -> f64 {
    u[0] * v[0] + u[1] * v[1] + u[2] * v[2]
}

/// Unit normal of a triangle (counter-clockwise winding).
fn face_normal(a: P3, b: P3, c: P3) -> P3 {
    let n = cross3(sub(b, a), sub(c, a));
    let len = dot3(n, n).sqrt();
    if len > 0.0 && len.is_finite() {
        [n[0] / len, n[1] / len, n[2] / len]
    } else {
        [0.0; 3]
    }
}

//------------------------------------------------------------------------------
// Edge topology
//------------------------------------------------------------------------------

/// An undirected welded edge and the faces that use it.
#[derive(Debug, Clone)]
struct Edge {
    a: u32,
    b: u32,
    faces: Vec<u32>,
}

impl Edge {
    fn other(&self, v: u32) -> u32 {
        if self.a == v {
            self.b
        } else {
            self.a
        }
    }
}

/// All unique undirected edges of the soup, in first-use order, each with its
/// adjacent face indices.
fn unique_edges(soup: &Soup) -> Vec<Edge> {
    let mut index: HashMap<(u32, u32), usize> = HashMap::new();
    let mut edges: Vec<Edge> = Vec::new();
    for (fi, tri) in soup.tris.iter().enumerate() {
        for k in 0..3 {
            let (u, v) = (tri[k], tri[(k + 1) % 3]);
            let key = if u < v { (u, v) } else { (v, u) };
            match index.get(&key).copied() {
                Some(ei) => edges[ei].faces.push(fi as u32),
                None => {
                    index.insert(key, edges.len());
                    edges.push(Edge {
                        a: key.0,
                        b: key.1,
                        faces: vec![fi as u32],
                    });
                }
            }
        }
    }
    edges
}

/// Effective feature threshold, in degrees.
fn feature_angle(opts: &ImportOptions) -> f64 {
    let a = opts.feature_angle_deg;
    if a.is_nan() {
        DEFAULT_FEATURE_ANGLE_DEG
    } else {
        a
    }
}

/// Boundary, creased or non-manifold edges survive; smooth interior edges do
/// not.
fn keep_edge(edge: &Edge, normals: &[P3], threshold_deg: f64, keep_all: bool) -> bool {
    if keep_all {
        return true;
    }
    match edge.faces.as_slice() {
        [_] => true,
        [f0, f1] => {
            let (Some(n0), Some(n1)) = (normals.get(*f0 as usize), normals.get(*f1 as usize))
            else {
                return true;
            };
            dot3(*n0, *n1).clamp(-1.0, 1.0).acos().to_degrees() > threshold_deg
        }
        // Non-manifold (3+ faces) or no face at all: cannot measure a dihedral.
        _ => true,
    }
}

/// Chained strokes: vertex indices plus the closed flag.
fn chain_edges(nverts: usize, edges: &[Edge], kept: &[bool]) -> Vec<(Vec<u32>, bool)> {
    let mut incident: Vec<Vec<usize>> = vec![Vec::new(); nverts];
    for (i, e) in edges.iter().enumerate() {
        if !kept.get(i).copied().unwrap_or(false) {
            continue;
        }
        for v in [e.a, e.b] {
            if let Some(list) = incident.get_mut(v as usize) {
                list.push(i);
            }
        }
    }

    // Odd-degree vertices first: they are the ends of Eulerian trails, so
    // starting there keeps the stroke count down.
    let mut starts: Vec<u32> = (0..nverts as u32).collect();
    starts.sort_by_key(|&v| {
        let degree = incident.get(v as usize).map_or(0, Vec::len);
        (degree % 2 == 0, v)
    });

    let mut used = vec![false; edges.len()];
    let mut cursor = vec![0usize; nverts];
    let mut chains: Vec<(Vec<u32>, bool)> = Vec::new();
    for start in starts {
        loop {
            let first = match next_unused(start, &incident, &mut cursor, &used) {
                Some(e) => e,
                None => break,
            };
            used[first] = true;
            let mut chain = vec![start];
            let mut cur = edges[first].other(start);
            chain.push(cur);
            loop {
                match next_unused(cur, &incident, &mut cursor, &used) {
                    Some(e) => {
                        used[e] = true;
                        cur = edges[e].other(cur);
                        chain.push(cur);
                    }
                    None => break,
                }
            }
            let closed = chain.len() > 3 && chain.first() == chain.last();
            if closed {
                chain.pop(); // the closing segment is implied
            }
            chains.push((chain, closed));
        }
    }
    chains
}

/// Lowest-index unused kept edge incident to `v`, advancing a per-vertex scan
/// cursor so repeated visits stay linear.
fn next_unused(
    v: u32,
    incident: &[Vec<usize>],
    cursor: &mut [usize],
    used: &[bool],
) -> Option<usize> {
    let list = incident.get(v as usize)?;
    let at = cursor.get_mut(v as usize)?;
    while *at < list.len() {
        let e = list[*at];
        *at += 1;
        if !used.get(e).copied().unwrap_or(true) {
            return Some(e);
        }
    }
    None
}

/// Soup -> feature-edge `Geo`.
fn feature_edges(soup: &Soup, opts: &ImportOptions) -> Geo {
    let mut out = GeoBuilder::new();
    if soup.tris.is_empty() {
        return out.build();
    }
    let normals: Vec<P3> = soup
        .tris
        .iter()
        .map(|t| {
            face_normal(
                soup.verts[t[0] as usize],
                soup.verts[t[1] as usize],
                soup.verts[t[2] as usize],
            )
        })
        .collect();
    let edges = unique_edges(soup);
    let threshold = feature_angle(opts);
    let keep_all = !(threshold < 180.0);
    let kept: Vec<bool> = edges
        .iter()
        .map(|e| keep_edge(e, &normals, threshold, keep_all))
        .collect();

    for (chain, closed) in chain_edges(soup.verts.len(), &edges, &kept) {
        let pts: Vec<P3> = chain
            .iter()
            .filter_map(|&i| soup.verts.get(i as usize).copied())
            .collect();
        if pts.len() < 2 {
            continue;
        }
        if closed && pts.len() > 2 {
            out.stroke_closed(pts, 1.0, 0);
        } else {
            out.stroke(pts, 1.0, 0);
        }
    }
    out.build()
}

//------------------------------------------------------------------------------
// STL
//------------------------------------------------------------------------------

fn parse_stl(bytes: &[u8], soup: &mut Soup) -> Result<(), ImportError> {
    if is_binary_stl(bytes) {
        parse_stl_binary(bytes, soup)
    } else {
        parse_stl_ascii(bytes, soup)
    }
}

/// Binary STL iff the `u32` at offset 80 declares exactly the remaining bytes.
fn is_binary_stl(bytes: &[u8]) -> bool {
    if bytes.len() < STL_BINARY_HEADER {
        return false;
    }
    let count = u32::from_le_bytes([bytes[80], bytes[81], bytes[82], bytes[83]]) as usize;
    match count
        .checked_mul(STL_BINARY_TRI)
        .and_then(|body| body.checked_add(STL_BINARY_HEADER))
    {
        Some(exact) => exact == bytes.len(),
        None => false,
    }
}

fn parse_stl_binary(bytes: &[u8], soup: &mut Soup) -> Result<(), ImportError> {
    let count = u32::from_le_bytes([bytes[80], bytes[81], bytes[82], bytes[83]]) as usize;
    for i in 0..count {
        let base = STL_BINARY_HEADER + i * STL_BINARY_TRI;
        // The 12-byte facet normal is recomputed from the winding.
        let a = stl_vertex(bytes, base + 12)?;
        let b = stl_vertex(bytes, base + 24)?;
        let c = stl_vertex(bytes, base + 36)?;
        soup.tri(a, b, c);
    }
    Ok(())
}

fn stl_vertex(bytes: &[u8], at: usize) -> Result<P3, ImportError> {
    let mut p = [0.0; 3];
    for (k, slot) in p.iter_mut().enumerate() {
        let start = at + k * 4;
        let chunk = bytes
            .get(start..start + 4)
            .ok_or_else(|| ImportError("stl: truncated binary triangle".into()))?;
        *slot = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f64;
    }
    Ok(p)
}

fn parse_stl_ascii(bytes: &[u8], soup: &mut Soup) -> Result<(), ImportError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| ImportError("stl: not a binary STL and not UTF-8 text".into()))?;
    let mut pending: Vec<P3> = Vec::with_capacity(3);
    let mut saw_keyword = false;
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let mut it = line.split_whitespace();
        let keyword = it.next().unwrap_or_default().to_ascii_lowercase();
        match keyword.as_str() {
            "solid" | "facet" | "endfacet" | "outer" | "endloop" => saw_keyword = true,
            "vertex" => {
                saw_keyword = true;
                let x = stl_number(it.next(), "vertex x", n)?;
                let y = stl_number(it.next(), "vertex y", n)?;
                let z = stl_number(it.next(), "vertex z", n)?;
                pending.push([x, y, z]);
                if pending.len() == 3 {
                    soup.tri(pending[0], pending[1], pending[2]);
                    pending.clear();
                }
            }
            _ => {} // attribute/colour lines and vendor junk
        }
    }
    if !pending.is_empty() {
        return Err(ImportError(
            "stl: ascii facet with a vertex count that is not a multiple of three".into(),
        ));
    }
    if !saw_keyword {
        return Err(ImportError("stl: neither a binary nor an ASCII STL".into()));
    }
    Ok(())
}

fn stl_number(token: Option<&str>, what: &str, line: usize) -> Result<f64, ImportError> {
    let token =
        token.ok_or_else(|| ImportError(format!("stl: line {}: missing {what}", line + 1)))?;
    token.parse::<f64>().map_err(|_| {
        ImportError(format!(
            "stl: line {}: {what} is not a number: '{token}'",
            line + 1
        ))
    })
}

//------------------------------------------------------------------------------
// OBJ
//------------------------------------------------------------------------------

fn parse_obj(bytes: &[u8], soup: &mut Soup) -> Result<(), ImportError> {
    let text = std::str::from_utf8(bytes).map_err(|_| ImportError("obj: not UTF-8 text".into()))?;
    let mut positions: Vec<P3> = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let mut it = line.split_whitespace();
        match it.next().unwrap_or_default() {
            "v" => {
                let x = obj_number(it.next(), "vertex x", n)?;
                let y = obj_number(it.next(), "vertex y", n)?;
                let z = obj_number(it.next(), "vertex z", n)?;
                positions.push([x, y, z]);
            }
            "f" => {
                let mut face: Vec<u32> = Vec::new();
                for token in it {
                    face.push(obj_index(token, positions.len(), n)?);
                }
                if face.len() < 3 {
                    return Err(ImportError(format!(
                        "obj: line {}: face with fewer than three vertices",
                        n + 1
                    )));
                }
                for k in 1..face.len() - 1 {
                    let (a, b, c) = (face[0], face[k], face[k + 1]);
                    // Indices were range-checked against `positions` above.
                    if let (Some(pa), Some(pb), Some(pc)) = (
                        positions.get(a as usize).copied(),
                        positions.get(b as usize).copied(),
                        positions.get(c as usize).copied(),
                    ) {
                        soup.tri(pa, pb, pc);
                    }
                }
            }
            _ => {} // vt, vn, o, g, s, usemtl, mtllib, l, p, ...
        }
    }
    Ok(())
}

fn obj_number(token: Option<&str>, what: &str, line: usize) -> Result<f64, ImportError> {
    let token =
        token.ok_or_else(|| ImportError(format!("obj: line {}: missing {what}", line + 1)))?;
    token.parse::<f64>().map_err(|_| {
        ImportError(format!(
            "obj: line {}: {what} is not a number: '{token}'",
            line + 1
        ))
    })
}

/// Resolve one `f` vertex token (`v`, `v/vt`, `v//vn`) to a 0-based index.
/// Positive indices are 1-based; negative indices count back from the vertices
/// defined so far, as the OBJ format specifies.
fn obj_index(token: &str, count: usize, line: usize) -> Result<u32, ImportError> {
    let first = token.split('/').next().unwrap_or_default();
    let raw: i64 = first
        .parse()
        .map_err(|_| ImportError(format!("obj: line {}: bad face index '{token}'", line + 1)))?;
    let resolved = if raw > 0 { raw - 1 } else { count as i64 + raw };
    if raw == 0 || resolved < 0 || resolved >= count as i64 {
        return Err(ImportError(format!(
            "obj: line {}: face index '{token}' is out of range",
            line + 1
        )));
    }
    u32::try_from(resolved).map_err(|_| {
        ImportError(format!(
            "obj: line {}: face index '{token}' is too large",
            line + 1
        ))
    })
}

//------------------------------------------------------------------------------
// GLB/glTF
//------------------------------------------------------------------------------

/// Bytes in a GLB container header: magic, version, total length.
const GLB_HEADER: usize = 12;

/// The bytes `gltf` may read: the whole buffer, or a `.glb` whose header has been checked
/// against the buffer first (issue #65).
///
/// `gltf::Gltf::from_slice` trusts the 12-byte GLB header: it computes `length - 12` in
/// `u32` *before* comparing the result with the buffer, so a header whose length word is
/// smaller than the header itself (a byte-flipped header, a file cut down inside its own
/// length field) subtracts with overflow and **panics on a debug build** — the build
/// `cargo test` and CI run. Release builds wrap the subtraction, fail the read and report
/// the intended `glb: could not completely read the object`, so the two builds disagreed
/// about the same user file.
///
/// A length word that disagrees with the bytes on disk is refused here as well: a doubled
/// or zero-padded `.glb` is not a container this importer reads, and handing the tail to
/// `gltf` as if it were part of the buffer only produces a stranger error later.
///
/// A buffer without the `glTF` magic is passed through untouched — `gltf` also parses plain
/// `.gltf` JSON, and its own errors are the ones that name the problem there.
fn glb_body(bytes: &[u8]) -> Result<&[u8], ImportError> {
    if !bytes.starts_with(b"glTF") {
        return Ok(bytes);
    }
    if bytes.len() < GLB_HEADER {
        return Err(ImportError(format!(
            "glb: header is {} bytes, shorter than the {GLB_HEADER}-byte GLB header",
            bytes.len()
        )));
    }
    let declared = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    if declared < GLB_HEADER {
        return Err(ImportError(format!(
            "glb: header says the file is {declared} bytes, shorter than its own \
             {GLB_HEADER}-byte header"
        )));
    }
    if declared != bytes.len() {
        return Err(ImportError(format!(
            "glb: header says the file is {declared} bytes, {} were read (truncated, doubled \
             or padded .glb)",
            bytes.len()
        )));
    }
    Ok(bytes)
}

fn parse_gltf(bytes: &[u8], soup: &mut Soup) -> Result<(), ImportError> {
    let body = glb_body(bytes)?;
    let gltf::Gltf { document, blob } =
        gltf::Gltf::from_slice(body).map_err(|e| ImportError(format!("glb: {e}")))?;
    let buffers = gltf::import_buffers(&document, None, blob)
        .map_err(|e| ImportError(format!("glb: cannot read buffers: {e}")))?;

    let mut seen = vec![false; document.nodes().len()];
    let roots: Vec<gltf::Node> = match document.scenes().next() {
        Some(scene) => scene.nodes().collect(),
        None => document.nodes().collect(),
    };
    let mut stack: Vec<(gltf::Node, M4)> = roots.into_iter().map(|n| (n, IDENTITY)).collect();
    while let Some((node, parent)) = stack.pop() {
        if seen.get(node.index()).copied().unwrap_or(true) {
            continue;
        }
        seen[node.index()] = true;
        let world = mul4(&parent, &m4_f64(node.transform().matrix()));
        if let Some(mesh) = node.mesh() {
            emit_gltf_mesh(&mesh, &buffers, &world, soup)?;
        }
        for child in node.children() {
            stack.push((child, world));
        }
    }
    // Meshes outside the first scene still contribute geometry.
    for (i, node) in document.nodes().enumerate() {
        if seen.get(i).copied().unwrap_or(false) {
            continue;
        }
        if let Some(mesh) = node.mesh() {
            emit_gltf_mesh(&mesh, &buffers, &IDENTITY, soup)?;
        }
    }
    Ok(())
}

fn emit_gltf_mesh(
    mesh: &gltf::Mesh,
    buffers: &[gltf::buffer::Data],
    world: &M4,
    soup: &mut Soup,
) -> Result<(), ImportError> {
    for prim in mesh.primitives() {
        let reader = prim.reader(|b| buffers.get(b.index()).map(|d| d.0.as_slice()));
        let positions: Vec<P3> = match reader.read_positions() {
            Some(iter) => iter
                .map(|p| apply4(world, [p[0] as f64, p[1] as f64, p[2] as f64]))
                .collect(),
            None => continue,
        };
        if positions.is_empty() {
            continue;
        }
        let indices: Vec<u32> = match reader.read_indices() {
            Some(iter) => iter.into_u32().collect(),
            None => (0..positions.len() as u32).collect(),
        };
        let at = |i: u32| positions.get(i as usize).copied();
        match prim.mode() {
            gltf::mesh::Mode::Triangles => {
                for t in indices.chunks_exact(3) {
                    push_gltf_tri(&at, [t[0], t[1], t[2]], soup);
                }
            }
            gltf::mesh::Mode::TriangleStrip => {
                for i in 0..indices.len().saturating_sub(2) {
                    let (a, b, c) = if i % 2 == 0 {
                        (indices[i], indices[i + 1], indices[i + 2])
                    } else {
                        (indices[i + 1], indices[i], indices[i + 2])
                    };
                    push_gltf_tri(&at, [a, b, c], soup);
                }
            }
            gltf::mesh::Mode::TriangleFan => {
                for i in 1..indices.len().saturating_sub(1) {
                    push_gltf_tri(&at, [indices[0], indices[i], indices[i + 1]], soup);
                }
            }
            // Points/lines carry no faces, so they cannot bound a surface.
            _ => {}
        }
    }
    Ok(())
}

fn push_gltf_tri(at: &impl Fn(u32) -> Option<P3>, tri: [u32; 3], soup: &mut Soup) {
    if let (Some(a), Some(b), Some(c)) = (at(tri[0]), at(tri[1]), at(tri[2])) {
        soup.tri(a, b, c);
    }
}

/// 4x4 matrix in column-major order (the glTF convention).
type M4 = [[f64; 4]; 4];

const IDENTITY: M4 = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

fn m4_f64(m: [[f32; 4]; 4]) -> M4 {
    let mut out = [[0.0; 4]; 4];
    for (c, col) in m.iter().enumerate() {
        for (r, v) in col.iter().enumerate() {
            out[c][r] = *v as f64;
        }
    }
    out
}

/// `a * b` in column-major order.
fn mul4(a: &M4, b: &M4) -> M4 {
    let mut out = [[0.0; 4]; 4];
    for (c, column) in out.iter_mut().enumerate() {
        for (r, slot) in column.iter_mut().enumerate() {
            let mut sum = 0.0;
            for k in 0..4 {
                sum += a[k][r] * b[c][k];
            }
            *slot = sum;
        }
    }
    out
}

/// `m * p` with `p` as a column vector.
fn apply4(m: &M4, p: P3) -> P3 {
    [
        m[0][0] * p[0] + m[1][0] * p[1] + m[2][0] * p[2] + m[3][0],
        m[0][1] * p[0] + m[1][1] * p[1] + m[2][1] * p[2] + m[3][1],
        m[0][2] * p[0] + m[1][2] * p[1] + m[2][2] * p[2] + m[3][2],
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    //--- shared cube fixture ------------------------------------------------

    /// Unit cube corners in the order the OBJ fixture declares them.
    const CUBE_VERTS: [[f64; 3]; 8] = [
        [0.0, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        [1.0, 1.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, 0.0, 1.0],
        [1.0, 0.0, 1.0],
        [1.0, 1.0, 1.0],
        [0.0, 1.0, 1.0],
    ];

    /// 12 triangles, 0-based: two per face, each face split by a diagonal.
    const CUBE_TRIS: [[u32; 3]; 12] = [
        [0, 2, 1],
        [0, 3, 2], // z = 0
        [4, 5, 6],
        [4, 6, 7], // z = 1
        [0, 1, 5],
        [0, 5, 4], // y = 0
        [1, 2, 6],
        [1, 6, 5], // x = 1
        [2, 3, 7],
        [2, 7, 6], // y = 1
        [3, 0, 4],
        [3, 4, 7], // x = 0
    ];

    /// The 12 cube edges as sorted 0-based index pairs.
    const CUBE_EDGES: [(u32, u32); 12] = [
        (0, 1),
        (1, 2),
        (2, 3),
        (0, 3),
        (4, 5),
        (5, 6),
        (6, 7),
        (4, 7),
        (0, 4),
        (1, 5),
        (2, 6),
        (3, 7),
    ];

    /// The 6 face diagonals: interior edges with a 0° dihedral.
    const CUBE_DIAGONALS: [(u32, u32); 6] = [(0, 2), (4, 6), (0, 5), (1, 6), (2, 7), (3, 4)];

    fn cube_obj() -> Vec<u8> {
        let mut s = String::from("# unit cube, 12 triangles\n");
        for p in CUBE_VERTS {
            s.push_str(&format!("v {} {} {}\n", p[0], p[1], p[2]));
        }
        for t in CUBE_TRIS {
            s.push_str(&format!("f {} {} {}\n", t[0] + 1, t[1] + 1, t[2] + 1));
        }
        s.into_bytes()
    }

    fn cube_triangles() -> Vec<[[f32; 3]; 3]> {
        CUBE_TRIS
            .iter()
            .map(|t| {
                let mut out = [[0.0f32; 3]; 3];
                for (k, &vi) in t.iter().enumerate() {
                    for (c, v) in CUBE_VERTS[vi as usize].iter().enumerate() {
                        out[k][c] = *v as f32;
                    }
                }
                out
            })
            .collect()
    }

    fn cube_stl_binary() -> Vec<u8> {
        let tris = cube_triangles();
        let mut out = vec![0u8; 80];
        out.extend_from_slice(&(tris.len() as u32).to_le_bytes());
        for t in &tris {
            out.extend_from_slice(&[0u8; 12]); // facet normal, recomputed on import
            for v in t {
                for c in v {
                    out.extend_from_slice(&c.to_le_bytes());
                }
            }
            out.extend_from_slice(&0u16.to_le_bytes()); // attribute word
        }
        out
    }

    fn cube_stl_ascii() -> Vec<u8> {
        let mut s = String::from("solid cube\n");
        for t in cube_triangles() {
            s.push_str("  facet normal 0 0 0\n    outer loop\n");
            for v in t {
                s.push_str(&format!("      vertex {} {} {}\n", v[0], v[1], v[2]));
            }
            s.push_str("    endloop\n  endfacet\n");
        }
        s.push_str("endsolid cube\n");
        s.into_bytes()
    }

    /// Minimal GLB: one mesh, one triangle-list primitive, one node.
    fn cube_glb() -> Vec<u8> {
        let mut bin = Vec::new();
        for p in CUBE_VERTS {
            for c in p {
                bin.extend_from_slice(&(c as f32).to_le_bytes());
            }
        }
        let index_offset = bin.len();
        for t in CUBE_TRIS {
            for vi in t {
                bin.extend_from_slice(&(vi as u16).to_le_bytes());
            }
        }
        let json = format!(
            concat!(
                r#"{{"asset":{{"version":"2.0"}},"#,
                r#""buffers":[{{"byteLength":{len}}}],"#,
                r#""bufferViews":["#,
                r#"{{"buffer":0,"byteOffset":0,"byteLength":{pos_len},"target":34962}},"#,
                r#"{{"buffer":0,"byteOffset":{idx_off},"byteLength":{idx_len},"target":34963}}"#,
                r#"],"#,
                r#""accessors":["#,
                r#"{{"bufferView":0,"componentType":5126,"count":8,"type":"VEC3","#,
                r#""min":[0,0,0],"max":[1,1,1]}},"#,
                r#"{{"bufferView":1,"componentType":5123,"count":36,"type":"SCALAR"}}"#,
                r#"],"#,
                r#""meshes":[{{"primitives":[{{"attributes":{{"POSITION":0}},"indices":1,"mode":4}}]}}],"#,
                r#""nodes":[{{"mesh":0}}],"#,
                r#""scenes":[{{"nodes":[0]}}],"#,
                r#""scene":0}}"#
            ),
            len = bin.len(),
            pos_len = index_offset,
            idx_off = index_offset,
            idx_len = bin.len() - index_offset,
        );
        glb_container(&json, &bin)
    }

    fn glb_container(json: &str, bin: &[u8]) -> Vec<u8> {
        let mut json_bytes = json.as_bytes().to_vec();
        while json_bytes.len() % 4 != 0 {
            json_bytes.push(b' ');
        }
        let mut bin_bytes = bin.to_vec();
        while bin_bytes.len() % 4 != 0 {
            bin_bytes.push(0);
        }
        let total = 12 + 8 + json_bytes.len() + 8 + bin_bytes.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(b"glTF");
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(b"JSON");
        out.extend_from_slice(&json_bytes);
        out.extend_from_slice(&(bin_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(b"BIN\0");
        out.extend_from_slice(&bin_bytes);
        out
    }

    //--- geometry helpers ---------------------------------------------------

    type Key = [(i64, i64, i64); 2];

    fn point_key(p: P3) -> (i64, i64, i64) {
        (
            (p[0] * 1e6).round() as i64,
            (p[1] * 1e6).round() as i64,
            (p[2] * 1e6).round() as i64,
        )
    }

    fn pair(a: (i64, i64, i64), b: (i64, i64, i64)) -> Key {
        if a <= b {
            [a, b]
        } else {
            [b, a]
        }
    }

    /// Every segment the strokes draw, including implied closing segments,
    /// sorted — so the test compares the exact edge *set*.
    fn segments(geo: &Geo) -> Vec<Key> {
        let mut out = Vec::new();
        for s in &geo.strokes {
            for w in s.pts.windows(2) {
                out.push(pair(point_key(w[0]), point_key(w[1])));
            }
            if s.closed && s.pts.len() > 2 {
                out.push(pair(point_key(s.pts[s.pts.len() - 1]), point_key(s.pts[0])));
            }
        }
        out.sort();
        out
    }

    fn expected_edges(pairs: &[(u32, u32)]) -> Vec<Key> {
        let mut out: Vec<Key> = pairs
            .iter()
            .map(|&(a, b)| {
                pair(
                    point_key(CUBE_VERTS[a as usize]),
                    point_key(CUBE_VERTS[b as usize]),
                )
            })
            .collect();
        out.sort();
        out
    }

    fn opts(angle_deg: f64) -> ImportOptions {
        ImportOptions {
            feature_angle_deg: angle_deg,
            ..ImportOptions::default()
        }
    }

    //--- acceptance ---------------------------------------------------------

    /// Unit-cube OBJ (12 triangles) at the default 30° threshold: the 12 real
    /// cube edges are features, the 6 face diagonals are coplanar and drop out.
    #[test]
    fn mesh_obj_cube_has_twelve_feature_edges() {
        let geo = import(&cube_obj(), "obj", &ImportOptions::default()).expect("cube obj parses");
        let segs = segments(&geo);
        assert_eq!(segs.len(), 12, "cube wireframe edges: {segs:?}");
        assert_eq!(segs, expected_edges(&CUBE_EDGES));
        assert!(
            !geo.strokes.is_empty() && geo.strokes.len() <= 12,
            "12 edges chained into {} strokes",
            geo.strokes.len()
        );
        // wireframe stays in mesh units and keeps z
        let (lo, hi) = geo.bbox().expect("non-empty");
        assert_eq!(lo, [0.0, 0.0, 0.0]);
        assert_eq!(hi, [1.0, 1.0, 1.0]);
    }

    /// A lone triangle is all boundary: 3 edges, drawn as one closed loop.
    #[test]
    fn mesh_single_triangle_has_three_boundary_edges() {
        let obj = b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n";
        let geo = import(obj, "obj", &ImportOptions::default()).expect("parses");
        assert_eq!(segments(&geo).len(), 3);
        assert_eq!(geo.strokes.len(), 1);
        assert!(geo.strokes[0].closed, "a 3-cycle closes into a loop");
        assert_eq!(geo.strokes[0].pts.len(), 3);
        assert!((geo.stroke_length(0) - (2.0 + 2.0f64.sqrt())).abs() < 1e-12);
    }

    /// A flat quad: 4 boundary edges, and the shared diagonal differs by 0°, so
    /// no interior feature edge survives.
    #[test]
    fn mesh_flat_quad_has_four_boundary_edges_and_no_interior_feature() {
        let obj = b"v 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\nf 1 2 3\nf 1 3 4\n";
        let geo = import(obj, "obj", &ImportOptions::default()).expect("parses");
        let segs = segments(&geo);
        assert_eq!(segs.len(), 4, "flat quad edges: {segs:?}");
        assert_eq!(geo.strokes.len(), 1);
        assert!(geo.strokes[0].closed);
        assert_eq!(geo.strokes[0].pts.len(), 4);
        assert!((geo.stroke_length(0) - 4.0).abs() < 1e-12);
        // the interior diagonal (0,0,0)-(1,1,0) must not be drawn
        let diagonal = pair(point_key([0.0, 0.0, 0.0]), point_key([1.0, 1.0, 0.0]));
        assert!(
            !segs.contains(&diagonal),
            "diagonal leaked into the wireframe"
        );
    }

    /// `feature_angle_deg = 180` keeps *every* edge: the 12 cube edges plus the
    /// 6 face diagonals = 18 unique edges (each used by exactly two triangles).
    #[test]
    fn mesh_cube_at_180_degrees_keeps_all_eighteen_edges() {
        let geo = import(&cube_obj(), "obj", &opts(180.0)).expect("parses");
        let segs = segments(&geo);
        assert_eq!(segs.len(), 18, "all cube edges: {segs:?}");
        assert_eq!(
            segs.len(),
            CUBE_EDGES.len() + CUBE_DIAGONALS.len(),
            "12 cube edges + 6 face diagonals = 18 unique edges"
        );
        let mut all: Vec<(u32, u32)> = CUBE_EDGES.to_vec();
        all.extend_from_slice(&CUBE_DIAGONALS);
        assert_eq!(segs, expected_edges(&all));
        let unique: BTreeSet<Key> = segs.iter().copied().collect();
        assert_eq!(unique.len(), 18, "no edge is drawn twice");
    }

    //--- other formats carry the same topology ------------------------------

    #[test]
    fn mesh_binary_stl_cube_matches_obj_cube() {
        let bytes = cube_stl_binary();
        assert_eq!(bytes.len(), 84 + 12 * 50);
        let geo = import(&bytes, "stl", &ImportOptions::default()).expect("binary stl parses");
        assert_eq!(segments(&geo), expected_edges(&CUBE_EDGES));
        assert_eq!(segments(&geo).len(), 12);
    }

    #[test]
    fn mesh_ascii_stl_cube_matches_obj_cube() {
        let geo = import(&cube_stl_ascii(), "stl", &ImportOptions::default()).expect("ascii stl");
        assert_eq!(segments(&geo), expected_edges(&CUBE_EDGES));
        assert_eq!(segments(&geo).len(), 12);
    }

    #[test]
    fn mesh_glb_cube_matches_obj_cube() {
        let bytes = cube_glb();
        let geo = import(&bytes, "glb", &ImportOptions::default()).expect("glb parses");
        assert_eq!(segments(&geo), expected_edges(&CUBE_EDGES));
        assert_eq!(segments(&geo).len(), 12);
        let (lo, hi) = geo.bbox().expect("non-empty");
        assert_eq!(lo, [0.0, 0.0, 0.0]);
        assert_eq!(hi, [1.0, 1.0, 1.0]);
    }

    #[test]
    fn issue_65_malformed_glb_is_an_import_error_not_a_panic() {
        // `gltf::Gltf::from_slice` computes `header.length - 12` in `u32` before it looks
        // at the buffer, so a length word smaller than the header panicked with "attempt
        // to subtract with overflow" (exit 101) on a debug build while release builds
        // reached a clean error. `mesh::import` must refuse every one of these files with
        // its own `glb:` message and no panic.
        let good = cube_glb();

        // `head -c 40 valid.glb > trunc.glb`: the JSON chunk is cut in half.
        let truncated = good[..40].to_vec();
        // A header length word below the 12 bytes of the header itself (the panic).
        let mut short_header = good.clone();
        short_header[8..12].copy_from_slice(&4u32.to_le_bytes());
        // A header length word past the buffer: four gigabytes declared, 40 kB read.
        let mut long_header = good.clone();
        long_header[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        // The same file twice, and the same file with 500 zero bytes appended.
        let mut doubled = good.clone();
        doubled.extend_from_slice(&good);
        let mut padded = good.clone();
        padded.extend_from_slice(&[0u8; 500]);
        // Enough bytes for the magic and nothing else.
        let stub = b"glTF".to_vec();

        for (what, bytes) in [
            ("truncated", truncated),
            ("short header length", short_header),
            ("header length past the buffer", long_header),
            ("doubled file", doubled),
            ("zero-padded file", padded),
            ("header-only stub", stub),
        ] {
            let err = import(&bytes, "glb", &ImportOptions::default()).expect_err(what);
            assert!(
                err.0.starts_with("glb: "),
                "{what}: the importer must name the container, got {:?}",
                err.0
            );
        }
    }

    //--- stroke metadata ----------------------------------------------------

    #[test]
    fn mesh_stroke_metadata_is_one_group_zero_sequential_ids() {
        let geo = import(&cube_obj(), "obj", &ImportOptions::default()).expect("parses");
        for (i, s) in geo.strokes.iter().enumerate() {
            assert_eq!(s.weight, 1.0);
            assert_eq!(s.group, 0);
            assert_eq!(s.id.0, i as u32);
            assert!(s.pts.len() >= 2);
            assert!(s.pts.iter().all(|p| p.iter().all(|c| c.is_finite())));
        }
        assert_eq!(geo.version, 1);
    }

    //--- edge cases ---------------------------------------------------------

    #[test]
    fn mesh_empty_input_is_empty_geo() {
        for ext in ["stl", "obj", "glb"] {
            let geo = import(b"", ext, &ImportOptions::default()).expect("empty slice");
            assert!(geo.is_empty(), "empty {ext}");
        }
    }

    #[test]
    fn mesh_without_triangles_is_empty_geo() {
        // OBJ with vertices but no faces
        let obj = b"v 0 0 0\nv 1 0 0\nv 0 1 0\n";
        assert!(import(obj, "obj", &ImportOptions::default())
            .expect("parses")
            .is_empty());
        // binary STL declaring zero triangles
        let mut stl = vec![0u8; 80];
        stl.extend_from_slice(&0u32.to_le_bytes());
        assert!(import(&stl, "stl", &ImportOptions::default())
            .expect("parses")
            .is_empty());
        // ASCII STL with an empty solid
        assert!(import(
            b"solid empty\nendsolid empty\n",
            "stl",
            &ImportOptions::default()
        )
        .expect("parses")
        .is_empty());
    }

    #[test]
    fn mesh_malformed_input_is_an_error() {
        // OBJ: non-numeric coordinate, zero index, out-of-range index, short face
        for bad in [
            &b"v 0 0 0\nv x 0 0\nf 1 2 3\n"[..],
            &b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf 0 1 2\n"[..],
            &b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 9\n"[..],
            &b"v 0 0 0\nf 1 1\n"[..],
        ] {
            assert!(
                import(bad, "obj", &ImportOptions::default()).is_err(),
                "accepted malformed obj: {:?}",
                String::from_utf8_lossy(bad)
            );
        }
        // truncated binary STL: header claims 3 triangles, payload is missing
        let mut stl = vec![0u8; 80];
        stl.extend_from_slice(&3u32.to_le_bytes());
        assert!(import(&stl, "stl", &ImportOptions::default()).is_err());
        // truncated GLB
        assert!(import(
            b"glTF\x02\x00\x00\x00\xff\x00\x00\x00",
            "glb",
            &ImportOptions::default()
        )
        .is_err());
        // random bytes, and an unsupported extension
        assert!(import(
            &[0x00u8, 0xff, 0x7f, 0x01],
            "obj",
            &ImportOptions::default()
        )
        .is_err());
        assert!(import(b"v 0 0 0\n", "step", &ImportOptions::default()).is_err());
    }

    /// OBJ faces may be polygons (fan) and may use `v/vt/vn` or negative indices.
    #[test]
    fn mesh_obj_polygons_and_relative_indices_are_triangulated() {
        let obj = b"v 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\n\
                    vt 0 0\nvn 0 0 1\n\
                    f 1/1/1 2/1/1 3/1/1 4/1/1\n";
        let geo = import(obj, "obj", &ImportOptions::default()).expect("parses");
        assert_eq!(segments(&geo).len(), 4);
        assert_eq!(geo.strokes.len(), 1);
        assert!(geo.strokes[0].closed);

        let with_negative = b"v 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\nf -4 -3 -2 -1\n";
        let geo = import(with_negative, "obj", &ImportOptions::default()).expect("parses");
        assert_eq!(segments(&geo).len(), 4);
    }

    /// A non-manifold edge (3 faces) has no single dihedral angle: keep it.
    #[test]
    fn mesh_non_manifold_edge_is_kept() {
        let obj = b"v 0 0 0\nv 1 0 0\nv 0 1 0\nv 0 -1 0\nv 0 0 1\n\
                    f 1 2 3\nf 2 1 4\nf 1 2 5\n";
        let geo = import(obj, "obj", &ImportOptions::default()).expect("parses");
        // 7 unique edges: the shared 0-1 plus two outer edges per triangle
        assert_eq!(segments(&geo).len(), 7);
        let shared = pair(point_key([0.0, 0.0, 0.0]), point_key([1.0, 0.0, 0.0]));
        assert!(
            segments(&geo).contains(&shared),
            "non-manifold edge dropped"
        );
    }

    /// Degenerate triangles (repeated or collinear corners) carry no normal and
    /// are dropped instead of poisoning the edge graph.
    #[test]
    fn mesh_degenerate_triangles_are_dropped() {
        let obj = b"v 0 0 0\nv 1 0 0\nv 2 0 0\nv 0 1 0\nf 1 2 2\nf 1 2 3\nf 1 2 4\n";
        let geo = import(obj, "obj", &ImportOptions::default()).expect("parses");
        // Only the last triangle survives; the first two are degenerate.
        assert_eq!(segments(&geo).len(), 3);
    }

    /// The threshold comparison is strictly greater-than: a value above the
    /// cube's 90° dihedral drops every crease, one below keeps them.
    #[test]
    fn mesh_threshold_is_strictly_greater_than() {
        let below = import(&cube_obj(), "obj", &opts(89.9)).expect("parses");
        assert_eq!(segments(&below).len(), 12);
        let above = import(&cube_obj(), "obj", &opts(90.1)).expect("parses");
        assert!(above.is_empty(), "90.1° drops every 90° cube edge");
        let zero = import(&cube_obj(), "obj", &opts(0.0)).expect("parses");
        assert_eq!(segments(&zero).len(), 12, "0° still ignores flat diagonals");
    }

    /// Extension dispatch tolerates case and a leading dot.
    #[test]
    fn mesh_extension_is_case_and_dot_insensitive() {
        let obj = cube_obj();
        let geo = import(&obj, ".OBJ", &ImportOptions::default()).expect("parses");
        assert_eq!(segments(&geo).len(), 12);
        assert!(import(&obj, "", &ImportOptions::default()).is_err());
    }
}
