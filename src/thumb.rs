//! 512px JPEG thumbnails cached under `<cache-dir>/thumbs/`.

use crate::hash;
use crate::session::ReviewRecord;
use crate::util;
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

pub fn thumb_cache_key(rec: &ReviewRecord) -> String {
    if !rec.sha256.is_empty() {
        rec.sha256.clone()
    } else {
        util::sha256_hex(format!("{}:{}", rec.path, rec.size).as_bytes())
    }
}

pub fn thumb_cache_path(cache_dir: &Path, rec: &ReviewRecord) -> PathBuf {
    cache_dir
        .join("thumbs")
        .join(format!("{}.jpg", thumb_cache_key(rec)))
}

/// Return the cached 512px JPEG bytes, generating (and caching) it on first use.
pub fn get_or_create_thumb(cache_dir: &Path, rec: &ReviewRecord) -> Result<Vec<u8>> {
    let path = thumb_cache_path(cache_dir, rec);
    if let Ok(bytes) = fs::read(&path)
        && bytes.len() >= 2
        && bytes[0] == 0xff
        && bytes[1] == 0xd8
    {
        return Ok(bytes);
    }

    let src = PathBuf::from(&rec.path);
    let bytes = fs::read(&src).with_context(|| format!("cannot read source {}", src.display()))?;
    let exif = hash::read_exif(&bytes);
    let img = image::load_from_memory(&bytes)
        .with_context(|| format!("cannot decode image {}", src.display()))?;
    let oriented = hash::apply_orientation(img, exif.orientation);
    let thumb = oriented.thumbnail(512, 512);
    let rgb = thumb.to_rgb8();
    let mut out = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80);
    enc.encode_image(&image::DynamicImage::ImageRgb8(rgb))
        .context("cannot encode thumbnail jpeg")?;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create thumb dir {}", parent.display()))?;
    }
    let tmp = path.with_file_name(format!(".tmp.{}.jpg", util::gen_uuid()));
    fs::write(&tmp, &out).with_context(|| format!("cannot write {}", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("cannot cache thumbnail {}", path.display()));
    }
    Ok(out)
}
