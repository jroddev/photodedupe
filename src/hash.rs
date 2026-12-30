//! Perceptual fingerprints: EXIF handling, 64-bit DCT pHash, 16x16 RGB thumbnail, gating.

use crate::model::{
    ASPECT_RATIO_TOLERANCE, PHASH_CLOSE_HAMMING, PHASH_MAX_HAMMING, RGB_MAD_MAX_CLOSE,
    RGB_MAD_MAX_FAR,
};
use image::DynamicImage;
use image::imageops::FilterType;
use image::metadata::Orientation;
use std::io::Cursor;
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct Perceptual {
    pub width: u32,
    pub height: u32,
    pub phash: u64,
    pub rgb16: Vec<u8>,
}

impl From<&crate::model::ImageRecord> for Perceptual {
    fn from(r: &crate::model::ImageRecord) -> Self {
        Perceptual {
            width: r.width,
            height: r.height,
            phash: r.phash,
            rgb16: r.rgb16.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct GateInfo {
    pub hamming: u32,
    pub mad: f64,
    pub aspect_ratio_a: f64,
    pub aspect_ratio_b: f64,
}

/// Metadata parsed from EXIF before the image is decoded.
pub struct ExifMeta {
    pub orientation: u8,
    pub datetime_original: Option<String>,
}

impl Default for ExifMeta {
    fn default() -> Self {
        ExifMeta {
            orientation: 1,
            datetime_original: None,
        }
    }
}

/// Normalize an EXIF datetime string to `YYYY-MM-DD HH:MM:SS`, or None if invalid.
pub fn normalize_exif_datetime(raw: &str) -> Option<String> {
    let s = raw.trim().trim_matches('\0').trim();
    let mut parts = s.split_whitespace();
    let date = parts.next()?;
    let time = parts.next()?;
    let mut dp = date.split([':', '-']);
    let y: i64 = dp.next()?.parse().ok()?;
    let mo: u32 = dp.next()?.parse().ok()?;
    let d: u32 = dp.next()?.parse().ok()?;
    if dp.next().is_some() {
        return None;
    }
    let mut tp = time.split(':');
    let h: u32 = tp.next()?.parse().ok()?;
    let mi: u32 = tp.next()?.parse().ok()?;
    let sec_str = tp.next()?;
    let sec: u32 = sec_str
        .split('.')
        .next()
        .unwrap_or("0")
        .parse()
        .ok()?;
    if tp.next().is_some() {
        return None;
    }
    if !(1900..=2100).contains(&y)
        || !(1..=12).contains(&mo)
        || !(1..=31).contains(&d)
        || h > 23
        || mi > 59
        || sec > 60
    {
        return None;
    }
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        y, mo, d, h, mi, sec
    ))
}

/// Read EXIF orientation and DateTimeOriginal from encoded image bytes. Never fails.
pub fn read_exif(bytes: &[u8]) -> ExifMeta {
    let mut meta = ExifMeta::default();
    let Ok(exif) = exif::Reader::new().read_from_container(&mut Cursor::new(bytes)) else {
        return meta;
    };
    let mut orientation_seen = false;
    for field in exif.fields() {
        match field.tag {
            exif::Tag::Orientation => {
                if !orientation_seen
                    && let Some(v) = field.value.get_uint(0)
                    && (1..=8).contains(&v)
                {
                    meta.orientation = v as u8;
                    orientation_seen = true;
                }
            }
            exif::Tag::DateTimeOriginal => {
                if meta.datetime_original.is_none()
                    && let exif::Value::Ascii(ref vals) = field.value
                    && let Some(first) = vals.first()
                {
                    let s = String::from_utf8_lossy(first);
                    if let Some(norm) = normalize_exif_datetime(&s) {
                        meta.datetime_original = Some(norm);
                    }
                }
            }
            _ => {}
        }
    }
    meta
}

/// Apply an EXIF orientation value (1..=8) to a decoded image.
pub fn apply_orientation(mut img: DynamicImage, orientation: u8) -> DynamicImage {
    if orientation <= 1 || orientation > 8 {
        return img;
    }
    if let Some(o) = Orientation::from_exif(orientation) {
        img.apply_orientation(o);
    }
    img
}

fn dct_basis() -> &'static [[f64; 32]; 8] {
    static BASIS: OnceLock<[[f64; 32]; 8]> = OnceLock::new();
    BASIS.get_or_init(|| {
        let mut b = [[0.0f64; 32]; 8];
        for (u, row) in b.iter_mut().enumerate() {
            let alpha = if u == 0 {
                (1.0f64 / 32.0).sqrt()
            } else {
                (2.0f64 / 32.0).sqrt()
            };
            for (n, cell) in row.iter_mut().enumerate() {
                let angle = ((2 * n + 1) as f64 * u as f64 * std::f64::consts::PI) / 64.0;
                *cell = alpha * angle.cos();
            }
        }
        b
    })
}

/// 64-bit pHash: EXIF-rotated grayscale 32x32 -> DCT-II low 8x8 frequencies via a fixed
/// 8x32 basis matrix -> bit = coefficient > median of the 64 coefficients.
pub fn phash(img: &DynamicImage) -> u64 {
    let small = img.resize_exact(32, 32, FilterType::Triangle).to_rgb8();
    let mut gray = [[0.0f64; 32]; 32];
    for (x, y, p) in small.enumerate_pixels() {
        gray[y as usize][x as usize] =
            0.299 * p[0] as f64 + 0.587 * p[1] as f64 + 0.114 * p[2] as f64;
    }
    let basis = dct_basis();
    let mut rows = [[0.0f64; 32]; 8];
    for (u, row_out) in rows.iter_mut().enumerate() {
        for (x, cell) in row_out.iter_mut().enumerate() {
            let mut sum = 0.0;
            for y in 0..32 {
                sum += basis[u][y] * gray[y][x];
            }
            *cell = sum;
        }
    }
    let mut coeffs = [0.0f64; 64];
    for u in 0..8 {
        for v in 0..8 {
            let mut sum = 0.0;
            for x in 0..32 {
                sum += rows[u][x] * basis[v][x];
            }
            coeffs[u * 8 + v] = sum;
        }
    }
    let mut sorted = coeffs;
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = (sorted[31] + sorted[32]) / 2.0;
    let mut bits = 0u64;
    for (i, &c) in coeffs.iter().enumerate() {
        if c > median {
            bits |= 1u64 << i;
        }
    }
    bits
}

/// 16x16 RGB thumbnail (768 bytes).
pub fn rgb16(img: &DynamicImage) -> Vec<u8> {
    img.resize_exact(16, 16, FilterType::Triangle)
        .to_rgb8()
        .into_raw()
}

pub fn hamming(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Mean absolute difference across the 768 RGB bytes (0..255 scale). Returns +inf on mismatch.
pub fn rgb_mad(a: &[u8], b: &[u8]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return f64::INFINITY;
    }
    let sum: u64 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| x.abs_diff(y) as u64)
        .sum();
    sum as f64 / a.len() as f64
}

fn aspect_ratio(p: &Perceptual) -> f64 {
    if p.height == 0 {
        0.0
    } else {
        p.width as f64 / p.height as f64
    }
}

/// Edge gate: aspect ratio within 10%, pHash Hamming <= 10, RGB MAD (looser when Hamming <= 4,
/// stricter for 5..=10). Returns the confidence info when the pair passes.
pub fn gate(a: &Perceptual, b: &Perceptual) -> Option<GateInfo> {
    let ra = aspect_ratio(a);
    let rb = aspect_ratio(b);
    if ra <= 0.0 || rb <= 0.0 {
        return None;
    }
    let (lo, hi) = if ra <= rb { (ra, rb) } else { (rb, ra) };
    if hi > lo * (1.0 + ASPECT_RATIO_TOLERANCE) + 1e-9 {
        return None;
    }
    let h = hamming(a.phash, b.phash);
    if h > PHASH_MAX_HAMMING {
        return None;
    }
    let mad = rgb_mad(&a.rgb16, &b.rgb16);
    let limit = if h <= PHASH_CLOSE_HAMMING {
        RGB_MAD_MAX_CLOSE
    } else {
        RGB_MAD_MAX_FAR
    };
    if mad > limit {
        return None;
    }
    Some(GateInfo {
        hamming: h,
        mad,
        aspect_ratio_a: ra,
        aspect_ratio_b: rb,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    fn scene_a(w: u32, h: u32) -> DynamicImage {
        let mut img = RgbImage::new(w, h);
        for (x, y, p) in img.enumerate_pixels_mut() {
            let fx = x as f32 / w as f32;
            let fy = y as f32 / h as f32;
            let r = (40.0 + 180.0 * fx) as u8;
            let g = (60.0 + 150.0 * (1.0 - fy)) as u8;
            let b = (200.0 * (1.0 - fx * fy)) as u8;
            *p = Rgb([r, g, b]);
        }
        // bright sun in upper left
        let cx = w / 4;
        let cy = h / 4;
        let rad = (w.min(h) / 6).max(2);
        for y in 0..h {
            for x in 0..w {
                let dx = x as i32 - cx as i32;
                let dy = y as i32 - cy as i32;
                if dx * dx + dy * dy <= (rad * rad) as i32 {
                    img.put_pixel(x, y, Rgb([250, 230, 90]));
                }
            }
        }
        // dark mountain silhouette at the bottom right
        for y in (h * 2 / 3)..h {
            for x in (w / 2)..w {
                let lim = h * 2 / 3 + ((x - w / 2) * (h / 3) / (w / 2).max(1));
                if y < lim {
                    img.put_pixel(x, y, Rgb([25, 35, 30]));
                }
            }
        }
        DynamicImage::ImageRgb8(img)
    }

    fn scene_b(w: u32, h: u32) -> DynamicImage {
        let mut img = RgbImage::new(w, h);
        for (x, y, p) in img.enumerate_pixels_mut() {
            let stripe = ((x / (w / 8).max(1)) + (y / (h / 8).max(1))).is_multiple_of(2);
            *p = if stripe {
                Rgb([235, 40, 55])
            } else {
                Rgb([20, 20, 25])
            };
        }
        DynamicImage::ImageRgb8(img)
    }

    fn encode_jpeg(img: &DynamicImage, quality: u8) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
        enc.encode_image(img).unwrap();
        buf
    }

    fn decode(bytes: &[u8]) -> DynamicImage {
        image::load_from_memory(bytes).unwrap()
    }

    #[test]
    fn phash_stable_across_resize_and_recompress() {
        let base = scene_a(128, 96);
        let resized = base.resize_exact(80, 60, FilterType::Lanczos3);
        let h1 = phash(&base);
        let h2 = phash(&resized);
        let ham = hamming(h1, h2);
        assert!(ham <= 4, "hamming {ham} should be small for resized copy");

        let j1 = decode(&encode_jpeg(&base, 90));
        let j2 = decode(&encode_jpeg(&resized, 60));
        let p1 = Perceptual {
            width: j1.width(),
            height: j1.height(),
            phash: phash(&j1),
            rgb16: rgb16(&j1),
        };
        let p2 = Perceptual {
            width: j2.width(),
            height: j2.height(),
            phash: phash(&j2),
            rgb16: rgb16(&j2),
        };
        let info = gate(&p1, &p2).expect("near-dup pair should pass gate");
        assert!(info.hamming <= 4, "hamming was {}", info.hamming);
        assert!(info.mad < RGB_MAD_MAX_CLOSE);
    }

    #[test]
    fn unrelated_image_fails_gate() {
        let a = decode(&encode_jpeg(&scene_a(128, 96), 90));
        let b = decode(&encode_jpeg(&scene_b(128, 96), 90));
        let pa = Perceptual {
            width: a.width(),
            height: a.height(),
            phash: phash(&a),
            rgb16: rgb16(&a),
        };
        let pb = Perceptual {
            width: b.width(),
            height: b.height(),
            phash: phash(&b),
            rgb16: rgb16(&b),
        };
        assert!(
            gate(&pa, &pb).is_none(),
            "unrelated scenes must not pass the gate (hamming {}, mad {})",
            hamming(pa.phash, pb.phash),
            rgb_mad(&pa.rgb16, &pb.rgb16)
        );
    }

    #[test]
    fn aspect_ratio_gate() {
        let a = Perceptual {
            width: 100,
            height: 100,
            phash: 0,
            rgb16: vec![0; 768],
        };
        let mut b = Perceptual {
            width: 200,
            height: 100,
            phash: 0,
            rgb16: vec![0; 768],
        };
        assert!(gate(&a, &b).is_none());
        b.width = 111;
        assert!(gate(&a, &b).is_none());
        b.width = 110;
        assert!(gate(&a, &b).is_some(), "10% boundary should pass");
        b.width = 100;
        b.height = 110;
        assert!(gate(&a, &b).is_some());
    }

    #[test]
    fn exif_datetime_normalization() {
        assert_eq!(
            normalize_exif_datetime("2019:05:07 12:34:56"),
            Some("2019-05-07 12:34:56".into())
        );
        assert_eq!(
            normalize_exif_datetime("2019:05:07 12:34:56\0"),
            Some("2019-05-07 12:34:56".into())
        );
        assert_eq!(normalize_exif_datetime("0000:00:00 00:00:00"), None);
        assert_eq!(normalize_exif_datetime("garbage"), None);
    }

    #[test]
    fn hamming_and_mad_basics() {
        assert_eq!(hamming(0, 0), 0);
        assert_eq!(hamming(0, 0b1011), 3);
        let a = vec![10u8; 768];
        let b = vec![12u8; 768];
        assert!((rgb_mad(&a, &b) - 2.0).abs() < 1e-9);
    }
}
