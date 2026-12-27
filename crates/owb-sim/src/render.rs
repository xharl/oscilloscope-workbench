//! PNG output for the simulator raster (T-105).

use std::path::Path;

/// Write an 8-bit RGB `res x res` image (`3 * res * res` bytes, row-major) to `path`.
pub fn save_png_rgb(path: &Path, res: u32, rgb: &[u8]) -> std::io::Result<()> {
    assert_eq!(
        rgb.len(),
        3 * (res * res) as usize,
        "image buffer must be 3*res*res"
    );
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let file = std::fs::File::create(path)?;
    let w = std::io::BufWriter::new(file);
    let mut enc = png::Encoder::new(w, res, res);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc
        .write_header()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    writer
        .write_image_data(rgb)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    writer
        .finish()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(())
}

/// Write an 8-bit grayscale `res x res` image to `path`.
pub fn save_png(path: &Path, res: u32, img: &[u8]) -> std::io::Result<()> {
    assert_eq!(
        img.len(),
        (res * res) as usize,
        "image buffer must be res*res"
    );
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let file = std::fs::File::create(path)?;
    let w = std::io::BufWriter::new(file);
    let mut enc = png::Encoder::new(w, res, res);
    enc.set_color(png::ColorType::Grayscale);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc
        .write_header()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    writer
        .write_image_data(img)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    writer
        .finish()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(())
}
