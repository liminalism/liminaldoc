//! Link the reader icon into `liminaldoc-reader.exe` as a Windows resource so
//! Explorer, shortcuts and associated `.pdf` / `.md` files display it.
#![allow(missing_docs, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;

const ICON_PNG: &str = "assets/icon.png";
const ICON_GROUP_ID: u16 = 1;
const SIZES: [u32; 10] = [16, 20, 24, 32, 40, 48, 64, 96, 128, 256];

fn main() {
    println!("cargo:rerun-if-changed={ICON_PNG}");
    println!("cargo:rerun-if-changed=build.rs");
    let windows = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    if windows && msvc {
        let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
        let png = std::fs::read(ICON_PNG).expect("read reader icon.png");
        let bitmap = liminalkit_raster::png::decode(&png).expect("decode reader icon.png");
        let res = out.join("liminaldoc-reader-icon.res");
        std::fs::write(&res, icon_res(&bitmap, &png)).expect("write reader icon.res");
        println!("cargo:rustc-link-arg-bins={}", res.display());
    }
}

/// Build a 32-bit `.res` file with one `RT_ICON` resource per size (ids 1..=n)
/// and one `RT_GROUP_ICON` (`ICON_GROUP_ID`) listing them.
fn icon_res(bitmap: &liminalkit_raster::Bitmap, raw_png_256: &[u8]) -> Vec<u8> {
    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;

    let mut res = Vec::new();
    // A 32-bit .res file starts with an empty resource entry.
    entry(&mut res, 0, 0, 0, &[]);

    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(&(SIZES.len() as u16).to_le_bytes());

    for (index, &side) in SIZES.iter().enumerate() {
        let id = index as u16 + 1;
        let image: Vec<u8> = if side == 256 && bitmap.width == 256 && bitmap.height == 256 {
            raw_png_256.to_vec()
        } else {
            dib_icon(bitmap, side)
        };
        entry(&mut res, RT_ICON, id, 0x1010, &image);

        let dim = if side >= 256 { 0u8 } else { side as u8 };
        group.extend_from_slice(&[dim, dim, 0, 0]);
        group.extend_from_slice(&1u16.to_le_bytes());
        group.extend_from_slice(&32u16.to_le_bytes());
        group.extend_from_slice(&(image.len() as u32).to_le_bytes());
        group.extend_from_slice(&id.to_le_bytes());
    }

    entry(&mut res, RT_GROUP_ICON, ICON_GROUP_ID, 0x1030, &group);
    res
}

/// Downsample `bitmap` to `side x side` (premultiplied-alpha box filter) and
/// encode as a 32-bit BGRA DIB (`BITMAPINFOHEADER` + XOR pixels + AND mask).
fn dib_icon(bitmap: &liminalkit_raster::Bitmap, side: u32) -> Vec<u8> {
    let mut rgba = vec![[0u8; 4]; (side * side) as usize];
    for y in 0..side {
        let y0 = y * bitmap.height / side;
        let y1 = ((y + 1) * bitmap.height / side).max(y0 + 1);
        for x in 0..side {
            let x0 = x * bitmap.width / side;
            let x1 = ((x + 1) * bitmap.width / side).max(x0 + 1);
            let mut a_sum = 0u64;
            let mut r_sum = 0u64;
            let mut g_sum = 0u64;
            let mut b_sum = 0u64;
            let mut count = 0u64;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let pixel = bitmap.pixels[(sy * bitmap.width + sx) as usize];
                    let a = u64::from((pixel >> 24) & 255);
                    let r = u64::from((pixel >> 16) & 255);
                    let g = u64::from((pixel >> 8) & 255);
                    let b = u64::from(pixel & 255);
                    a_sum += a;
                    r_sum += r * a;
                    g_sum += g * a;
                    b_sum += b * a;
                    count += 1;
                }
            }
            let a = ((a_sum + count / 2) / count).min(255) as u8;
            let (r, g, b) = if a_sum == 0 {
                (0, 0, 0)
            } else {
                (
                    ((r_sum + a_sum / 2) / a_sum).min(255) as u8,
                    ((g_sum + a_sum / 2) / a_sum).min(255) as u8,
                    ((b_sum + a_sum / 2) / a_sum).min(255) as u8,
                )
            };
            rgba[(y * side + x) as usize] = [b, g, r, a];
        }
    }

    let xor_bytes = side * side * 4;
    let and_row_bytes = side.div_ceil(32) * 4;
    let and_bytes = and_row_bytes * side;
    let mut out = Vec::with_capacity((40 + xor_bytes + and_bytes) as usize);

    // BITMAPINFOHEADER (40 bytes)
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(side as i32).to_le_bytes());
    out.extend_from_slice(&((side * 2) as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(xor_bytes + and_bytes).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    // Bottom-up BGRA XOR mask
    for y in (0..side).rev() {
        for x in 0..side {
            out.extend_from_slice(&rgba[(y * side + x) as usize]);
        }
    }

    // Bottom-up 1-bit AND mask (1 = transparent where alpha == 0)
    let mut row = vec![0u8; and_row_bytes as usize];
    for y in (0..side).rev() {
        row.fill(0);
        for x in 0..side {
            if rgba[(y * side + x) as usize][3] == 0 {
                row[(x / 8) as usize] |= 0x80 >> (x % 8);
            }
        }
        out.extend_from_slice(&row);
    }

    out
}

/// Append one resource with an ordinal type and name, English (US), padded
/// to a 4-byte boundary as the `.res` format requires.
fn entry(res: &mut Vec<u8>, kind: u16, name: u16, flags: u16, data: &[u8]) {
    res.extend_from_slice(&(data.len() as u32).to_le_bytes());
    res.extend_from_slice(&32u32.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&kind.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&name.to_le_bytes());
    res.extend_from_slice(&0u32.to_le_bytes());
    res.extend_from_slice(&flags.to_le_bytes());
    let language: u16 = if kind == 0 { 0 } else { 0x0409 };
    res.extend_from_slice(&language.to_le_bytes());
    res.extend_from_slice(&0u32.to_le_bytes());
    res.extend_from_slice(&0u32.to_le_bytes());
    res.extend_from_slice(data);
    while !res.len().is_multiple_of(4) {
        res.push(0);
    }
}
