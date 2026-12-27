//! Group selection.
//!
//! `group` carries layer / tool / shell identity (see `owb_core::geo`), so the
//! two filters here are the "show me this tool only" / "hide these shells"
//! operations of the node graph. Both are pure `Geo -> Geo` ops: stroke payload
//! (`pts`, `weight`, `id`, `group`, `closed`) is copied untouched, only the
//! stroke *set* changes, and the output carries the next `version` so the
//! memoisation keys of downstream nodes stay honest.

use owb_core::geo::Geo;

/// Keep only strokes in `group`.
///
/// Stroke order is preserved. An unknown group yields a `Geo` with no strokes
/// (not an error), and the version is still bumped.
pub fn by_group(geo: &Geo, group: u16) -> Geo {
    let mut out = geo.clone();
    out.strokes.retain(|s| s.group == group);
    out.bump();
    out
}

/// Remove strokes whose group is in `groups`.
///
/// `groups` is a set by intent; duplicates and order do not matter. An empty
/// list keeps every stroke (the version is still bumped, because the op ran).
pub fn drop_groups(geo: &Geo, groups: &[u16]) -> Geo {
    let mut out = geo.clone();
    out.strokes.retain(|s| !groups.contains(&s.group));
    out.bump();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::geo::{GeoBuilder, StrokeId};

    /// Strokes with groups 0, 1, 2, 1 (ids 0..4) so filters have something to
    /// pick from in both directions.
    fn sample() -> Geo {
        let mut b = GeoBuilder::new();
        b.polyline(&[(0.0, 0.0), (1.0, 0.0)], 1.0, 0);
        b.polyline(&[(1.0, 0.0), (1.0, 1.0)], 0.5, 1);
        b.polyline(&[(1.0, 1.0), (0.0, 1.0)], 2.0, 2);
        b.polyline(&[(0.0, 1.0), (0.0, 0.0)], 1.5, 1);
        b.build()
    }

    fn groups(g: &Geo) -> Vec<u16> {
        g.strokes.iter().map(|s| s.group).collect()
    }

    #[test]
    fn select_by_group_keeps_only_that_group() {
        let g = sample();
        let s1 = by_group(&g, 1);
        assert_eq!(s1.strokes.len(), 2);
        assert_eq!(groups(&s1), vec![1, 1]);
        assert_eq!(
            s1.strokes.iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![StrokeId(1), StrokeId(3)]
        );

        let s0 = by_group(&g, 0);
        assert_eq!(groups(&s0), vec![0]);
        assert_eq!(s0.strokes[0].id, StrokeId(0));
    }

    #[test]
    fn select_by_group_on_unknown_group_is_empty() {
        let s = by_group(&sample(), 99);
        assert!(s.is_empty());
        assert!(s.strokes.is_empty());
    }

    #[test]
    fn select_by_group_preserves_payload_and_bumps_version() {
        let g = sample();
        let s = by_group(&g, 2);
        assert_eq!(s.strokes.len(), 1);
        let (a, b) = (&s.strokes[0], &g.strokes[2]);
        assert_eq!(a.pts, b.pts);
        assert_eq!(a.weight, b.weight);
        assert_eq!(a.id, b.id);
        assert_eq!(a.group, b.group);
        assert_eq!(a.closed, b.closed);
        assert_eq!(s.version, g.version + 1);
    }

    #[test]
    fn select_drop_groups_removes_exactly_the_listed_groups() {
        let g = sample();
        let s = drop_groups(&g, &[1]);
        assert_eq!(groups(&s), vec![0, 2]);

        let s = drop_groups(&g, &[0, 2]);
        assert_eq!(groups(&s), vec![1, 1]);
        assert_eq!(s.strokes.len(), 2);

        let s = drop_groups(&g, &[2, 2, 0]);
        assert_eq!(groups(&s), vec![1, 1]);
    }

    #[test]
    fn select_drop_groups_with_empty_list_keeps_every_stroke() {
        let g = sample();
        let s = drop_groups(&g, &[]);
        assert_eq!(s.strokes.len(), g.strokes.len());
        assert_eq!(groups(&s), groups(&g));
        assert_eq!(s.version, g.version + 1);
    }

    #[test]
    fn select_drop_groups_everything_is_empty() {
        let s = drop_groups(&sample(), &[0, 1, 2]);
        assert!(s.is_empty());
    }

    #[test]
    fn select_drop_groups_keeps_unrelated_groups_and_payload() {
        let g = sample();
        let s = drop_groups(&g, &[1]);
        let kept: Vec<Vec<[f64; 3]>> = g.strokes.iter().map(|x| x.pts.clone()).collect();
        for st in &s.strokes {
            assert!(kept.contains(&st.pts));
            assert_ne!(st.group, 1);
        }
        assert_eq!(s.strokes[0].weight, g.strokes[0].weight);
    }

    #[test]
    fn select_empty_geo_stays_empty() {
        let g = Geo::new();
        assert!(by_group(&g, 0).is_empty());
        assert!(drop_groups(&g, &[0]).is_empty());
        assert_eq!(by_group(&g, 0).version, g.version + 1);
    }

    #[test]
    fn select_does_not_mutate_the_input() {
        let g = sample();
        let before = g.clone();
        let _ = by_group(&g, 1);
        let _ = drop_groups(&g, &[0, 2]);
        assert_eq!(g, before);
    }
}
