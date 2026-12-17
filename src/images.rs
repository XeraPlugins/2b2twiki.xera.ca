//! Image storage and on-demand thumbnails.

use anyhow::Result;
use std::path::{Path, PathBuf};

pub const ALLOWED_EXT: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "ico", "mp4", "webm", "ogv", "mp3", "ogg", "oga", "wav", "flac", "pdf",
];

/// File name on disk for a wiki file name.
pub fn disk_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if matches!(c, '/' | '\\' | '\0' | ':' ) || c.is_control() { '_' } else if c == ' ' { '_' } else { c })
        .collect();
    s.trim_start_matches('.').to_string()
}

pub fn extension(name: &str) -> String {
    name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default()
}

pub fn allowed(name: &str) -> bool {
    ALLOWED_EXT.contains(&extension(name).as_str())
}

pub fn mime_for(name: &str) -> String {
    mime_guess::from_path(name).first_or_octet_stream().essence_str().to_string()
}

/// Return a path to a thumbnail no wider than `w`, generating it if needed.
/// Falls back to the original for formats we don't resize.
pub fn thumbnail(data_dir: &Path, name: &str, w: u32) -> Result<PathBuf> {
    let orig = data_dir.join("images").join(disk_name(name));
    let ext = extension(name);
    if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "bmp") || w == 0 || w > 4000 {
        return Ok(orig);
    }
    let dir = data_dir.join("thumbs").join(w.to_string());
    let out = dir.join(disk_name(name));
    if let (Ok(t), Ok(o)) = (std::fs::metadata(&out), std::fs::metadata(&orig)) {
        if t.modified()? >= o.modified()? {
            return Ok(out);
        }
    }
    let img = image::open(&orig)?;
    if img.width() <= w {
        return Ok(orig);
    }
    let h = ((img.height() as f64) * (w as f64) / (img.width() as f64)).round().max(1.0) as u32;
    let small = img.resize_exact(w, h, image::imageops::FilterType::Triangle);
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!(".{}.tmp", disk_name(name)));
    let fmt = image::ImageFormat::from_extension(&ext).unwrap_or(image::ImageFormat::Png);
    if fmt == image::ImageFormat::Jpeg {
        small.to_rgb8().save_with_format(&tmp, fmt)?;
    } else {
        small.save_with_format(&tmp, fmt)?;
    }
    std::fs::rename(&tmp, &out)?;
    Ok(out)
}
