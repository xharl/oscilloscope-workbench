//! Asset cache.
//!
//! Content-keyed cache for imported geometry: the key is a 64-bit FNV-1a hash
//! over the (case-folded) extension, a `0xff` separator byte, and the raw file
//! bytes. Two assets with the same bytes and extension hit the same key;
//! flipping any single byte changes it.

use owb_core::geo::Geo;
use std::path::{Path, PathBuf};

/// FNV-1a 64-bit basis and prime.
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Cache file extension for a serialised `Geo`.
const CACHE_EXT: &str = "owbgeo";

/// Separator between the extension and the content inside the hash input.
const SEP: u8 = 0xff;

/// Content key: 64-bit FNV-1a over (ext, bytes), lowercase hex (16 chars).
///
/// The extension is folded to lowercase (so `PNG` and `png` share a key) and
/// separated from the content by a `0xff` byte, so `("ab", b"c")` and
/// `("a", b"bc")` cannot collide by construction.
pub fn cache_key(bytes: &[u8], ext: &str) -> String {
    let mut h = FNV_OFFSET_BASIS;
    for &b in ext.as_bytes() {
        h ^= u64::from(b.to_ascii_lowercase());
        h = h.wrapping_mul(FNV_PRIME);
    }
    h ^= u64::from(SEP);
    h = h.wrapping_mul(FNV_PRIME);
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    format!("{h:016x}")
}

fn non_empty_env(name: &str) -> Option<PathBuf> {
    let v = std::env::var_os(name)?;
    if v.is_empty() {
        None
    } else {
        Some(PathBuf::from(v))
    }
}

/// Cache directory: `$OWB_CACHE_DIR/assets`, else `$XDG_CACHE_HOME/owb/assets`,
/// else `~/.cache/owb/assets`.
///
/// Falls back to `./.cache/owb/assets` when `HOME` is unset — never panics.
pub fn cache_dir() -> PathBuf {
    if let Some(base) = non_empty_env("OWB_CACHE_DIR") {
        return base.join("assets");
    }
    if let Some(base) = non_empty_env("XDG_CACHE_HOME") {
        return base.join("owb").join("assets");
    }
    let home = non_empty_env("HOME").unwrap_or_else(|| PathBuf::from("."));
    home.join(".cache").join("owb").join("assets")
}

fn cache_path(key: &str) -> PathBuf {
    cache_dir().join(format!("{key}.{CACHE_EXT}"))
}

/// Load a cached Geo by key (`<dir>/<key>.owbgeo`, JSON via serde_json). None on any error.
pub fn load_cached(key: &str) -> Option<Geo> {
    let data = std::fs::read(cache_path(key)).ok()?;
    serde_json::from_slice::<Geo>(&data).ok()
}

/// Store a Geo under `key`. Creates the directory if needed.
pub fn store_cached(key: &str, geo: &Geo) -> std::io::Result<()> {
    let dir = cache_dir();
    let path: PathBuf = dir.join(format!("{key}.{CACHE_EXT}"));
    write_at(&dir, &path, geo)
}

fn write_at(dir: &Path, path: &Path, geo: &Geo) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let json = serde_json::to_vec(geo)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(path, json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::geo::{GeoBuilder, StrokeId};
    use std::sync::{Mutex, MutexGuard, OnceLock};

    /// Serialises tests that mutate the process-wide cache env vars.
    fn env_lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        match LOCK.get_or_init(|| Mutex::new(())).lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    /// Temp dir that removes itself on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let p = std::env::temp_dir().join(format!(
                "owb-cache-test-{tag}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&p).expect("create temp dir");
            TempDir(p)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Runs `f` with `OWB_CACHE_DIR` pointed at a fresh temp dir, restoring the
    /// previous value (and the lock guard is held for the whole call).
    fn with_cache_dir<T>(tag: &str, f: impl FnOnce(&Path) -> T) -> T {
        let _g = env_lock();
        let td = TempDir::new(tag);
        let saved = std::env::var_os("OWB_CACHE_DIR");
        std::env::set_var("OWB_CACHE_DIR", td.path());
        let out = f(td.path());
        match saved {
            Some(v) => std::env::set_var("OWB_CACHE_DIR", v),
            None => std::env::remove_var("OWB_CACHE_DIR"),
        }
        out
    }

    fn sample_geo() -> Geo {
        let mut b = GeoBuilder::new();
        b.polyline(&[(0.0, 0.0), (1.0, 0.5), (2.0, 0.0)], 1.0, 0);
        b.stroke_closed(
            vec![
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [1.0, 1.0, 0.5],
                [0.0, 1.0, 0.0],
            ],
            0.5,
            3,
        );
        b.build()
    }

    #[test]
    fn cache_key_is_sixteen_lowercase_hex_chars() {
        let k = cache_key(b"<svg/>", "svg");
        assert_eq!(k.len(), 16, "key must be 16 hex chars: {k}");
        assert!(
            k.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "key must be lowercase hex: {k}"
        );
    }

    #[test]
    fn cache_key_is_deterministic_for_same_bytes() {
        let a = cache_key(b"G1 X1 Y1\n", "gcode");
        let b = cache_key(b"G1 X1 Y1\n", "gcode");
        assert_eq!(a, b);
    }

    #[test]
    fn cache_key_changes_when_one_byte_flips() {
        let mut bytes = b"G1 X1 Y1\n".to_vec();
        let before = cache_key(&bytes, "gcode");
        bytes[3] ^= 0x01;
        let after = cache_key(&bytes, "gcode");
        assert_ne!(before, after, "one flipped byte must change the key");
    }

    #[test]
    fn cache_key_folds_extension_case_and_separates_content() {
        assert_eq!(cache_key(b"abc", "PNG"), cache_key(b"abc", "png"));
        assert_ne!(cache_key(b"abc", "png"), cache_key(b"abd", "png"));
        // The 0xff separator prevents (ext || content) boundary collisions.
        assert_ne!(cache_key(b"c", "ab"), cache_key(b"bc", "a"));
    }

    #[test]
    fn cache_key_matches_reference_fnv1a() {
        // Independent FNV-1a 64 reference over ext || 0xff || content.
        fn reference(ext: &str, bytes: &[u8]) -> u64 {
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for b in ext
                .to_ascii_lowercase()
                .bytes()
                .chain([0xffu8])
                .chain(bytes.iter().copied())
            {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
            h
        }

        for (ext, bytes) in [
            ("", &b""[..]),
            ("svg", &b"<svg/>"[..]),
            ("gcode", &b"G1 X0 Y0\n"[..]),
        ] {
            assert_eq!(
                cache_key(bytes, ext),
                format!("{:016x}", reference(ext, bytes)),
                "key must be FNV-1a 64 over ext + 0xff + content ({ext:?})"
            );
        }
    }

    #[test]
    fn cache_dir_honours_owb_cache_dir() {
        with_cache_dir("dir-owb", |dir| {
            assert_eq!(cache_dir(), dir.join("assets"));
        });
    }

    #[test]
    fn cache_dir_falls_back_to_xdg_then_home() {
        let _g = env_lock();
        let td = TempDir::new("dir-fallback");
        let saved = (
            std::env::var_os("OWB_CACHE_DIR"),
            std::env::var_os("XDG_CACHE_HOME"),
            std::env::var_os("HOME"),
        );

        std::env::remove_var("OWB_CACHE_DIR");
        std::env::set_var("XDG_CACHE_HOME", td.path());
        let with_xdg = cache_dir();

        std::env::remove_var("XDG_CACHE_HOME");
        std::env::set_var("HOME", td.path());
        let with_home = cache_dir();

        for (name, val) in [
            ("OWB_CACHE_DIR", saved.0),
            ("XDG_CACHE_HOME", saved.1),
            ("HOME", saved.2),
        ] {
            match val {
                Some(v) => std::env::set_var(name, v),
                None => std::env::remove_var(name),
            }
        }

        assert_eq!(with_xdg, td.path().join("owb").join("assets"));
        assert_eq!(
            with_home,
            td.path().join(".cache").join("owb").join("assets")
        );
    }

    #[test]
    fn cache_store_then_load_roundtrips_geo() {
        let geo = sample_geo();
        let key = cache_key(b"payload", "svg");
        let (stored, loaded) = with_cache_dir("roundtrip", |_dir| {
            let s = store_cached(&key, &geo);
            let l = load_cached(&key);
            (s, l)
        });

        stored.expect("store must succeed");
        let loaded = loaded.expect("load must find the stored Geo");
        assert_eq!(loaded, geo);
        assert_eq!(loaded.strokes.len(), 2);
        assert_eq!(loaded.strokes[1].id, StrokeId(1));
        assert!(loaded.strokes[1].closed);
        assert_eq!(loaded.version, geo.version);
    }

    #[test]
    fn cache_load_missing_key_is_none() {
        let got = with_cache_dir("missing", |_dir| load_cached("0000000000000000"));
        assert!(got.is_none());
    }

    #[test]
    fn cache_load_corrupt_file_is_none() {
        let got = with_cache_dir("corrupt", |_dir| {
            let dir = cache_dir();
            std::fs::create_dir_all(&dir).expect("mkdir");
            std::fs::write(
                dir.join(format!("deadbeefdeadbeef.{CACHE_EXT}")),
                b"{not json",
            )
            .expect("write junk");
            load_cached("deadbeefdeadbeef")
        });
        assert!(got.is_none(), "corrupt cache entries must not surface");
    }

    #[test]
    fn cache_store_creates_directory_and_writes_expected_filename() {
        let key = cache_key(b"abc", "csv");
        let (res, path, exists, bytes) = with_cache_dir("mkdir", |dir| {
            let r = store_cached(&key, &sample_geo());
            let p = dir.join("assets").join(format!("{key}.{CACHE_EXT}"));
            let e = p.exists();
            let b = std::fs::read(&p).unwrap_or_default();
            (r, p, e, b)
        });

        res.expect("store must succeed");
        assert!(exists, "expected cache file at {}", path.display());
        assert!(!bytes.is_empty(), "cache file must not be empty");
        assert_eq!(bytes.first().copied(), Some(b'{'), "cache payload is JSON");
    }

    #[test]
    fn cache_empty_geo_roundtrips() {
        let geo = Geo::new();
        let key = cache_key(b"", "txt");
        let (stored, loaded) = with_cache_dir("empty", |_dir| {
            let s = store_cached(&key, &geo);
            let l = load_cached(&key);
            (s, l)
        });

        stored.expect("store empty Geo");
        assert_eq!(loaded.expect("load empty Geo"), geo);
    }
}

/// Registry tests for `importer_for`. They live here (not in `lib.rs`) because
/// this task's write scope in `lib.rs` is the `importer_for` body alone; the
/// `cargo test -p owb-import registry` filter still finds them by name.
#[cfg(test)]
mod registry_tests {
    use crate::{importer_for, mesh, ImportOptions};

    const LISTED: [&str; 12] = [
        "svg", "dxf", "gcode", "nc", "stl", "obj", "glb", "png", "jpg", "jpeg", "csv", "SVG",
    ];

    #[test]
    fn registry_every_listed_extension_maps_to_some() {
        for ext in LISTED {
            assert!(
                importer_for(ext).is_some(),
                "extension {ext:?} must map to an importer"
            );
        }
    }

    #[test]
    fn registry_unknown_extension_is_none() {
        assert!(importer_for("xyz").is_none(), "\"xyz\" must map to None");
        for ext in ["", "svgz", "gco", "txt-as-svg", "stl_", ".svg"] {
            assert!(importer_for(ext).is_none(), "{ext:?} must map to None");
        }
    }

    #[test]
    fn registry_lookup_is_case_insensitive() {
        for (lower, upper) in [
            ("svg", "SVG"),
            ("dxf", "Dxf"),
            ("csv", "CSV"),
            ("glb", "GLB"),
        ] {
            let a = importer_for(lower).map(|f| f as usize);
            let b = importer_for(upper).map(|f| f as usize);
            assert_eq!(a, b, "{lower:?} and {upper:?} must resolve identically");
        }
    }

    #[test]
    fn registry_synonyms_share_one_importer() {
        use std::ptr::fn_addr_eq;
        let gcode = importer_for("gcode").expect("gcode");
        assert!(
            fn_addr_eq(gcode, importer_for("nc").expect("nc")),
            "gcode and nc must share the gcode importer"
        );
        let png = importer_for("png").expect("png");
        for ext in ["jpg", "jpeg"] {
            assert!(
                fn_addr_eq(png, importer_for(ext).expect(ext)),
                "{ext} must share the raster importer"
            );
        }
    }

    #[test]
    fn registry_mesh_shims_dispatch_with_the_right_extension() {
        // A non-empty STL: the shim must hand "stl" to mesh::import, so the
        // result matches a direct mesh::import call (and differs from "obj").
        let stl = b"solid t\nfacet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 1 0 0\nvertex 0 1 0\nendloop\nendfacet\nendsolid t\n";
        let opts = ImportOptions::default();
        let via_registry = importer_for("stl").expect("stl")(stl, &opts);
        let direct = mesh::import(stl, "stl", &opts);
        assert_eq!(
            via_registry.as_ref().map(|g| g.strokes.len()).ok(),
            direct.as_ref().map(|g| g.strokes.len()).ok(),
            "stl shim must dispatch to mesh::import with ext=\"stl\""
        );

        // The obj shim is a distinct fn item and must not be the stl shim.
        let stl_fn = importer_for("stl").expect("stl");
        let obj_fn = importer_for("obj").expect("obj");
        assert!(!std::ptr::fn_addr_eq(stl_fn, obj_fn));
    }

    #[test]
    fn registry_importer_rejects_garbage_without_panicking() {
        let opts = ImportOptions::default();
        for ext in LISTED {
            let f = importer_for(ext).expect("listed extension");
            let res = f(b"\x00\x01\x02 not an asset", &opts);
            // Either path is acceptable; the requirement is no panic.
            let _ = res;
        }
    }
}
