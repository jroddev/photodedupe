#![allow(dead_code)]

use image::{DynamicImage, Rgb, RgbImage};
use std::fs;
use std::path::Path;

/// Synthetic test image A: gradient sky, sun, mountain silhouette.
pub fn scene_a(w: u32, h: u32) -> DynamicImage {
    let mut img = RgbImage::new(w, h);
    for (x, y, p) in img.enumerate_pixels_mut() {
        let fx = x as f32 / w as f32;
        let fy = y as f32 / h as f32;
        *p = Rgb([
            (40.0 + 180.0 * fx) as u8,
            (60.0 + 150.0 * (1.0 - fy)) as u8,
            (200.0 * (1.0 - fx * fy)) as u8,
        ]);
    }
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

/// Synthetic test image B: red/dark checkerboard.
pub fn scene_b(w: u32, h: u32) -> DynamicImage {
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

/// Synthetic test image C: green field with a white cross and blue circle.
pub fn scene_c(w: u32, h: u32) -> DynamicImage {
    let mut img = RgbImage::new(w, h);
    for (x, y, p) in img.enumerate_pixels_mut() {
        let fx = x as f32 / w as f32;
        let fy = y as f32 / h as f32;
        let mut c = Rgb([
            (30.0 + 60.0 * fy) as u8,
            (120.0 + 90.0 * fx) as u8,
            (50.0 + 40.0 * (1.0 - fx)) as u8,
        ]);
        if (x > w / 2 - w / 20 && x < w / 2 + w / 20) || (y > h / 2 - h / 20 && y < h / 2 + h / 20)
        {
            c = Rgb([245, 245, 240]);
        }
        let dx = x as i32 - (w * 3 / 4) as i32;
        let dy = y as i32 - (h / 4) as i32;
        let r = (w.min(h) / 5).max(2) as i32;
        if dx * dx + dy * dy <= r * r {
            c = Rgb([40, 90, 220]);
        }
        *p = c;
    }
    DynamicImage::ImageRgb8(img)
}

/// Synthetic test image D: purple/orange diagonal bands with dark triangles.
pub fn scene_d(w: u32, h: u32) -> DynamicImage {
    let mut img = RgbImage::new(w, h);
    for (x, y, p) in img.enumerate_pixels_mut() {
        let fx = x as f32 / w as f32;
        let fy = y as f32 / h as f32;
        let band = ((((fx + fy) * 6.0).floor() as i32) & 1) == 0;
        *p = if band {
            Rgb([250, 120, 30])
        } else {
            Rgb([110, 30, 170])
        };
    }
    let step = (w / 5).max(1);
    for y in 0..h {
        for x in 0..w {
            if (x % step) < step / 3 && (y % step) < step / 3 {
                img.put_pixel(x, y, Rgb([10, 10, 60]));
            }
        }
    }
    DynamicImage::ImageRgb8(img)
}

pub fn encode_jpeg(img: &DynamicImage, quality: u8) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
    enc.encode_image(img).unwrap();
    buf
}

pub fn encode_png(img: &DynamicImage) -> Vec<u8> {
    let mut buf = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .unwrap();
    buf
}

/// Insert an EXIF APP1 segment (Orientation + DateTimeOriginal) into a JPEG.
pub fn add_exif(jpeg: &[u8], orientation: u8, datetime: &str) -> Vec<u8> {
    assert!(jpeg.len() > 2 && jpeg[0] == 0xff && jpeg[1] == 0xd8);

    let mut dt = datetime.as_bytes().to_vec();
    dt.push(0); // NUL terminator
    let dt_count = dt.len();

    // TIFF layout (little endian):
    // header 8 bytes -> IFD0 at 8 (2 entries: orientation + ExifIFD pointer)
    // IFD0 size = 2 + 2*12 + 4 = 30 -> Exif IFD at 38
    // Exif IFD: 1 entry (DateTimeOriginal) size = 2 + 12 + 4 = 18 -> string at 56
    let ifd0_off: u32 = 8;
    let exif_ifd_off: u32 = 38;
    let string_off: u32 = 56;

    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II");
    tiff.extend_from_slice(&42u16.to_le_bytes());
    tiff.extend_from_slice(&ifd0_off.to_le_bytes());

    // IFD0
    tiff.extend_from_slice(&2u16.to_le_bytes());
    // Orientation (0x0112), SHORT, count 1, value in first 2 bytes
    tiff.extend_from_slice(&0x0112u16.to_le_bytes());
    tiff.extend_from_slice(&3u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&(orientation as u16).to_le_bytes());
    tiff.extend_from_slice(&[0u8, 0u8]);
    // ExifIFDPointer (0x8769), LONG, count 1
    tiff.extend_from_slice(&0x8769u16.to_le_bytes());
    tiff.extend_from_slice(&4u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&exif_ifd_off.to_le_bytes());
    // next IFD
    tiff.extend_from_slice(&0u32.to_le_bytes());

    // Exif IFD
    tiff.extend_from_slice(&1u16.to_le_bytes());
    // DateTimeOriginal (0x9003), ASCII, count dt_count
    tiff.extend_from_slice(&0x9003u16.to_le_bytes());
    tiff.extend_from_slice(&2u16.to_le_bytes());
    tiff.extend_from_slice(&(dt_count as u32).to_le_bytes());
    tiff.extend_from_slice(&string_off.to_le_bytes());
    // next IFD
    tiff.extend_from_slice(&0u32.to_le_bytes());

    assert_eq!(tiff.len(), string_off as usize);
    tiff.extend_from_slice(&dt);

    let mut payload = Vec::new();
    payload.extend_from_slice(b"Exif\0\0");
    payload.extend_from_slice(&tiff);
    let seg_len = (payload.len() + 2) as u16;

    let mut out = Vec::new();
    out.extend_from_slice(&jpeg[..2]); // SOI
    out.extend_from_slice(&[0xff, 0xe1]); // APP1
    out.extend_from_slice(&seg_len.to_be_bytes());
    out.extend_from_slice(&payload);
    out.extend_from_slice(&jpeg[2..]);
    out
}

pub fn write_file(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}
