//! Markdown images: found in the parsed blocks, read from disk and decoded
//! once when the document opens.
//!
//! The WPF viewer drew images through `BitmapImage`, relative to the
//! document's folder and decoded no wider than 1600 pixels; this does the
//! same. Two deliberate differences: nothing is fetched over the network (a
//! reader that opens files by double-click must not phone out because a
//! README links a badge), and a file larger than [`MAX_IMAGE_FILE_BYTES`] is
//! skipped. An image that is not drawn keeps the WPF fallback: its alt text.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::layout::{MdImage, MdImages};
use super::model::{Block, Inline};

/// Widest an image is decoded: the WPF viewer's `MaxInlineImageDecodeWidth`.
pub const MAX_DECODE_WIDTH: u32 = 1600;
/// Image files above this size are not read.
pub const MAX_IMAGE_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Decode every local image `blocks` refer to, resolving relative URLs
/// against `base` (the document's folder). URLs that do not name a readable,
/// decodable local file are left out.
pub fn load_images(blocks: &[Block], base: Option<&Path>) -> MdImages {
    let mut urls = Vec::new();
    collect_block_urls(blocks, &mut urls);
    urls.sort();
    urls.dedup();
    urls.into_iter()
        .filter_map(|url| {
            let path = resolve_local(&url, base)?;
            let image = decode_file(&path)?;
            Some((url, Arc::new(image)))
        })
        .collect()
}

/// The local file an image URL names, if it names one.
pub fn resolve_local(url: &str, base: Option<&Path>) -> Option<PathBuf> {
    let url = url.trim();
    if url.is_empty() || url.starts_with('#') {
        return None;
    }
    let lower = url.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("file://") {
        // `file:///C:/x.png` and `file:///home/x.png` both keep their path
        // after the scheme; Windows drops the leading slash before a drive.
        let path = &url[url.len() - rest.len()..];
        let path = percent_decode(path);
        let path = if cfg!(windows) {
            path.strip_prefix('/')
                .filter(|rest| rest.as_bytes().get(1) == Some(&b':'))
                .map_or(path.clone(), str::to_owned)
        } else {
            path
        };
        return Some(PathBuf::from(path));
    }
    // Any other scheme (http, https, data, mailto…) is not a local file. A
    // Windows drive letter looks like a one-letter scheme and is let through.
    if let Some(colon) = url.find(':') {
        let scheme = &url[..colon];
        let is_drive = scheme.len() == 1 && scheme.chars().all(|c| c.is_ascii_alphabetic());
        if !is_drive
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
        {
            return None;
        }
    }
    // Drop a query or fragment, then undo percent-encoding of the path.
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let path = PathBuf::from(percent_decode(path));
    if path.is_absolute() {
        return Some(path);
    }
    Some(base.map_or(path.clone(), |base| base.join(&path)))
}

fn decode_file(path: &Path) -> Option<MdImage> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_IMAGE_FILE_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    decode_bytes(&bytes)
}

/// Decode an encoded image (PNG, JPEG, GIF, BMP, WebP) into ARGB pixels no
/// wider than [`MAX_DECODE_WIDTH`].
pub fn decode_bytes(bytes: &[u8]) -> Option<MdImage> {
    let decoded = image::load_from_memory(bytes).ok()?;
    let decoded = if decoded.width() > MAX_DECODE_WIDTH {
        let height = (u64::from(decoded.height()) * u64::from(MAX_DECODE_WIDTH)
            / u64::from(decoded.width().max(1)))
        .max(1) as u32;
        decoded.resize_exact(
            MAX_DECODE_WIDTH,
            height,
            image::imageops::FilterType::Triangle,
        )
    } else {
        decoded
    };
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    let pixels: Arc<[u32]> = rgba
        .pixels()
        .map(|pixel| {
            let [r, g, b, a] = pixel.0;
            (u32::from(a) << 24) | (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
        })
        .collect();
    Some(MdImage {
        width,
        height,
        pixels,
    })
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let (Some(high), Some(low)) = (
                bytes.get(index + 1).and_then(|b| (*b as char).to_digit(16)),
                bytes.get(index + 2).and_then(|b| (*b as char).to_digit(16)),
            )
        {
            out.push((high * 16 + low) as u8);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn collect_block_urls(blocks: &[Block], urls: &mut Vec<String>) {
    for block in blocks {
        match block {
            Block::Heading { inlines, .. } | Block::Paragraph(inlines) => {
                collect_inline_urls(inlines, urls);
            }
            Block::Quote(blocks) => collect_block_urls(blocks, urls),
            Block::List { items, .. } => {
                for item in items {
                    collect_block_urls(item, urls);
                }
            }
            Block::Table { .. } | Block::Code { .. } | Block::Rule | Block::Html(_) => {}
        }
    }
}

fn collect_inline_urls(inlines: &[Inline], urls: &mut Vec<String>) {
    for inline in inlines {
        match inline {
            Inline::Image { url, .. } => urls.push(url.clone()),
            Inline::Emphasis(children) | Inline::Strong(children) | Inline::Strike(children) => {
                collect_inline_urls(children, urls);
            }
            Inline::Link { children, .. } => collect_inline_urls(children, urls),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    #[test]
    fn local_paths_resolve_and_remote_urls_do_not() {
        let base = Path::new("docs");
        assert_eq!(
            resolve_local("img/a%20b.png", Some(base)),
            Some(Path::new("docs").join("img/a b.png"))
        );
        assert_eq!(
            resolve_local("pic.png?raw=true", Some(base)),
            Some(Path::new("docs").join("pic.png"))
        );
        assert_eq!(resolve_local("https://example.com/a.png", Some(base)), None);
        assert_eq!(
            resolve_local("data:image/png;base64,AAAA", Some(base)),
            None
        );
        assert_eq!(resolve_local("#anchor", Some(base)), None);
        if cfg!(windows) {
            assert_eq!(
                resolve_local("C:\\pics\\a.png", Some(base)),
                Some(PathBuf::from("C:\\pics\\a.png"))
            );
            assert_eq!(
                resolve_local("file:///C:/pics/a.png", None),
                Some(PathBuf::from("C:/pics/a.png"))
            );
        }
    }

    #[test]
    fn png_decodes_to_argb_and_wide_images_are_capped() {
        let mut encoded = Vec::new();
        let source = image::RgbaImage::from_pixel(2000, 10, image::Rgba([255, 0, 0, 128]));
        source
            .write_to(
                &mut std::io::Cursor::new(&mut encoded),
                image::ImageFormat::Png,
            )
            .expect("encode png");
        let decoded = decode_bytes(&encoded).expect("decode png");
        assert_eq!(decoded.width, MAX_DECODE_WIDTH);
        assert_eq!(decoded.height, 8);
        assert_eq!(decoded.pixels[0], 0x80ff_0000);
    }
}
