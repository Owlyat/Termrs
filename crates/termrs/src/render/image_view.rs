//! Image decoding shared by the backdrop and the `ctrl+i` overlay.
//!
//! Termrs is the terminal, so it draws images itself via a wgpu post-process
//! pass (see `image_gpu.rs`) rather than emitting sixel/kitty sequences for an
//! outer terminal to interpret.

// File order (§7-module-map §3): §2 types → §4 `open` entry → §7 helpers.

/// Largest image side uploaded to the GPU. Every wgpu backend guarantees
/// `max_texture_dimension_2d = 8192`; a larger upload is a validation error
/// that aborts the process, so images are downscaled to fit instead.
const MAX_GPU_DIM: u32 = 8192;

/// Largest image area decoded eagerly (32 Mi pixels = 128 MiB of RGBA).
/// Bounds the peak allocation for a photograph-sized image and its resize.
const MAX_DECODE_PIXELS: u64 = 32 * 1024 * 1024;

/// Decoded image: tightly packed RGBA8 pixels plus dimensions.
pub struct Rgba {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// One open overlay image: decoded RGBA bytes plus dimensions.
pub struct ImageView {
    /// File path as given (shown in the title).
    pub path: String,
    /// Pixel dimensions of the decoded image.
    pub dims: (u32, u32),
    /// Tightly packed RGBA8 pixels (`dims.0 * dims.1 * 4` bytes).
    pub rgba: Vec<u8>,
}

impl ImageView {
    /// Decode `path` into RGBA.
    pub fn open(path: &str) -> Result<Self, String> {
        let rgba = decode(path)?;
        Ok(Self {
            path: path.to_string(),
            dims: (rgba.width, rgba.height),
            rgba: rgba.data,
        })
    }
}

// §7 Helpers.

/// Decode an image file to RGBA, downscaling so it can be uploaded as a
/// texture. The header is checked before pixels are allocated, so a small file
/// declaring a giant canvas is refused rather than expanded.
pub fn decode(path: &str) -> Result<Rgba, String> {
    let dims = image::ImageReader::open(path)
        .map_err(|e| format!("{path}: {e}"))?
        .with_guessed_format()
        .map_err(|e| format!("{path}: {e}"))?
        .into_dimensions()
        .map_err(|e| format!("{path}: {e}"))?;
    let (w, h) = dims;
    if w == 0 || h == 0 {
        return Err(format!("{path}: empty image"));
    }
    if u64::from(w) * u64::from(h) > MAX_DECODE_PIXELS {
        return Err(format!(
            "{path}: {w}x{h} is too large to decode (limit {MAX_DECODE_PIXELS} pixels)"
        ));
    }
    let mut reader = image::ImageReader::open(path)
        .map_err(|e| format!("{path}: {e}"))?
        .with_guessed_format()
        .map_err(|e| format!("{path}: {e}"))?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODE_PIXELS * 4 * 2);
    reader.limits(limits);
    let rgba = reader
        .decode()
        .map_err(|e| format!("{path}: {e}"))?
        .to_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    if w <= MAX_GPU_DIM && h <= MAX_GPU_DIM {
        return Ok(Rgba { width: w, height: h, data: rgba.into_raw() });
    }
    // Fit the long side to the GPU limit, preserving the aspect ratio.
    let scale = f64::from(MAX_GPU_DIM) / f64::from(w.max(h));
    let tw = ((f64::from(w) * scale).round() as u32).clamp(1, MAX_GPU_DIM);
    let th = ((f64::from(h) * scale).round() as u32).clamp(1, MAX_GPU_DIM);
    let small = image::imageops::resize(&rgba, tw, th, image::imageops::FilterType::Triangle);
    Ok(Rgba { width: small.width(), height: small.height(), data: small.into_raw() })
}

/// Whether `name` has a raster-image extension we can decode.
pub fn is_image(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["png", "jpg", "jpeg", "gif", "bmp", "webp"]
        .iter()
        .any(|ext| lower.ends_with(&format!(".{ext}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "termrs-img-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_png(dir: &std::path::Path, name: &str, w: u32, h: u32) -> String {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([1, 2, 3, 255]));
        let path = dir.join(name);
        img.save(&path).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn decodes_normal_image() {
        let dir = scratch("ok");
        let path = write_png(&dir, "tiny.png", 3, 2);
        let px = decode(&path).expect("decode");
        assert_eq!((px.width, px.height), (3, 2));
        assert_eq!(px.data.len(), 3 * 2 * 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An image wider than the GPU texture limit is downscaled, not rejected
    /// (uploading it as-is aborts the process in wgpu validation).
    #[test]
    fn oversized_image_is_downscaled_to_gpu_limit() {
        let dir = scratch("wide");
        let path = write_png(&dir, "wide.png", MAX_GPU_DIM + 500, 10);
        let px = decode(&path).expect("decode");
        assert_eq!(px.width, MAX_GPU_DIM);
        assert!(px.height >= 1 && px.height <= 10);
        assert_eq!(px.data.len() as u32, px.width * px.height * 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_image_file_is_an_error() {
        let dir = scratch("bad");
        let path = dir.join("notimage.txt");
        std::fs::write(&path, b"hello").unwrap();
        assert!(decode(&path.to_string_lossy()).is_err());
        assert!(decode(&dir.join("missing.png").to_string_lossy()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}


