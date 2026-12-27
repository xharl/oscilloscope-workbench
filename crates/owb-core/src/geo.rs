//! Geo — canonical geometry: a 3D-capable stroke set (architecture §9.1).
//!
//! 2D is `z = 0`. `weight` is a time weight (the scan budget allocates
//! ∝ length × weight; a G-code feed sets `weight = 1/feed`). `group` carries
//! layer / tool / shell identity. Stroke ids are stable across ops.

use serde::{Deserialize, Serialize};

pub type P3 = [f64; 3];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct StrokeId(pub u32);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stroke {
    pub pts: Vec<P3>,
    pub weight: f32,
    pub id: StrokeId,
    pub group: u16,
    pub closed: bool,
}

fn dist(a: P3, b: P3) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let dz = b[2] - a[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

impl Stroke {
    /// Polyline length in geometric units (includes the closing segment when `closed`).
    pub fn length(&self) -> f64 {
        let mut l = 0.0;
        for w in self.pts.windows(2) {
            l += dist(w[0], w[1]);
        }
        if self.closed && self.pts.len() > 2 {
            l += dist(*self.pts.last().unwrap(), self.pts[0]);
        }
        l
    }

    pub fn bbox(&self) -> Option<(P3, P3)> {
        let mut it = self.pts.iter();
        let first = *it.next()?;
        let mut lo = first;
        let mut hi = first;
        for p in it {
            for k in 0..3 {
                lo[k] = lo[k].min(p[k]);
                hi[k] = hi[k].max(p[k]);
            }
        }
        Some((lo, hi))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Geo {
    pub strokes: Vec<Stroke>,
    /// Monotonic version counter; bump on every mutation (memoisation key).
    pub version: u64,
}

impl Default for Geo {
    fn default() -> Self {
        Self::new()
    }
}

impl Geo {
    pub fn new() -> Self {
        Self {
            strokes: Vec::new(),
            version: 1,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.strokes.is_empty()
    }

    pub fn bbox(&self) -> Option<(P3, P3)> {
        let mut out: Option<(P3, P3)> = None;
        for s in &self.strokes {
            if let Some((lo, hi)) = s.bbox() {
                out = Some(match out {
                    None => (lo, hi),
                    Some((olo, ohi)) => {
                        let mut l = olo;
                        let mut h = ohi;
                        for k in 0..3 {
                            l[k] = l[k].min(lo[k]);
                            h[k] = h[k].max(hi[k]);
                        }
                        (l, h)
                    }
                });
            }
        }
        out
    }

    pub fn stroke_length(&self, i: usize) -> f64 {
        self.strokes[i].length()
    }

    pub fn total_length(&self) -> f64 {
        self.strokes.iter().map(Stroke::length).sum()
    }

    /// Next free stroke id (max existing id + 1, or 0).
    pub fn next_id(&self) -> StrokeId {
        StrokeId(
            self.strokes
                .iter()
                .map(|s| s.id.0)
                .max()
                .map_or(0, |m| m + 1),
        )
    }

    /// Increment the version counter and return the new value.
    pub fn bump(&mut self) -> u64 {
        self.version += 1;
        self.version
    }
}

/// Builds a `Geo` and hands out sequential stroke ids.
#[derive(Debug, Clone, Default)]
pub struct GeoBuilder {
    strokes: Vec<Stroke>,
    next_id: u32,
}

impl GeoBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Continue numbering after an existing `Geo` (for appending to an asset).
    pub fn from_geo(geo: &Geo) -> Self {
        Self {
            strokes: Vec::new(),
            next_id: geo.next_id().0,
        }
    }

    fn push(&mut self, pts: Vec<P3>, weight: f32, group: u16, closed: bool) -> StrokeId {
        let id = StrokeId(self.next_id);
        self.next_id += 1;
        self.strokes.push(Stroke {
            pts,
            weight,
            id,
            group,
            closed,
        });
        id
    }

    /// Open stroke from 3D points.
    pub fn stroke(&mut self, pts: Vec<P3>, weight: f32, group: u16) -> StrokeId {
        self.push(pts, weight, group, false)
    }

    /// Closed stroke (the closing segment is implied).
    pub fn stroke_closed(&mut self, pts: Vec<P3>, weight: f32, group: u16) -> StrokeId {
        self.push(pts, weight, group, true)
    }

    /// Open stroke from 2D points (z = 0).
    pub fn polyline(&mut self, xy: &[(f64, f64)], weight: f32, group: u16) -> StrokeId {
        let pts = xy.iter().map(|&(x, y)| [x, y, 0.0]).collect();
        self.push(pts, weight, group, false)
    }

    pub fn build(self) -> Geo {
        Geo {
            strokes: self.strokes,
            version: 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_square_length_is_perimeter() {
        let mut b = GeoBuilder::new();
        b.stroke_closed(
            vec![
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [1.0, 1.0, 0.0],
                [0.0, 1.0, 0.0],
            ],
            1.0,
            0,
        );
        let g = b.build();
        assert!((g.total_length() - 4.0).abs() < 1e-12);
        assert_eq!(g.strokes.len(), 1);
        assert!(g.strokes[0].closed);
    }

    #[test]
    fn open_polyline_length_ignores_closing_segment() {
        let mut b = GeoBuilder::new();
        b.polyline(&[(0.0, 0.0), (3.0, 0.0), (3.0, 4.0)], 1.0, 0);
        let g = b.build();
        assert!((g.total_length() - 7.0).abs() < 1e-12);
        assert!(!g.strokes[0].closed);
    }

    #[test]
    fn bbox_covers_all_strokes() {
        let mut b = GeoBuilder::new();
        b.polyline(&[(0.0, 0.0), (1.0, 2.0)], 1.0, 0);
        b.stroke(vec![[-1.0, 0.5, 3.0]], 1.0, 1);
        let (lo, hi) = b.build().bbox().unwrap();
        assert_eq!(lo, [-1.0, 0.0, 0.0]);
        assert_eq!(hi, [1.0, 2.0, 3.0]);
    }

    #[test]
    fn ids_are_sequential_and_continue_from_existing() {
        let mut b = GeoBuilder::new();
        let a = b.stroke(vec![[0.0; 3]], 1.0, 0);
        let c = b.stroke(vec![[1.0, 0.0, 0.0]], 1.0, 0);
        assert_eq!(a, StrokeId(0));
        assert_eq!(c, StrokeId(1));
        let g = b.build();
        assert_eq!(g.next_id(), StrokeId(2));
        let mut b2 = GeoBuilder::from_geo(&g);
        assert_eq!(b2.stroke(vec![[0.0; 3]], 1.0, 0), StrokeId(2));
    }

    #[test]
    fn version_bumps() {
        let mut g = Geo::new();
        assert_eq!(g.version, 1);
        assert_eq!(g.bump(), 2);
    }
}
