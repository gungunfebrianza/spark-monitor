//! Image encoders for screen updates.
//!
//! * JPEG through libjpeg-turbo (built from source by the `turbojpeg` crate, with NEON on ARM):
//!   about twice as fast as a pure-Rust encoder on the Spark, same size.
//! * Solid-fill fast path for 1-colour tiles/runs: 4 bytes `[0x00, R, G, B]`, zero decode.
//! * Lossless indexed PNG for areas with few colours (text on a plain background, icons, UI
//!   chrome): sharp at once, usually several times smaller than JPEG, and never needs the
//!   "send it again sharp" pass. Uses stack-allocated open-addressed hashing for O(1) lookup.

use std::cell::RefCell;

use anyhow::{Context, Result};
use turbojpeg::{Compressor, Image, PixelFormat, Subsamp};

thread_local! {
    /// One compressor per thread (capture runs on rayon's threads), reused across frames.
    static TJ: RefCell<Option<Compressor>> = const { RefCell::new(None) };
}

/// Pixel layout of the input.
#[derive(Clone, Copy)]
pub enum Layout {
    /// X ZPixmap: B, G, R, padding.
    Bgrx,
    Rgb,
}

/// JPEG of a `w`x`h` image whose rows are `pitch` bytes apart. `sharp`: full colour
/// resolution (4:4:4) instead of 4:2:0.
pub fn jpeg(px: &[u8], w: usize, h: usize, pitch: usize, layout: Layout, quality: u8, sharp: bool) -> Result<Vec<u8>> {
    TJ.with(|tj| {
        let mut slot = tj.borrow_mut();
        if slot.is_none() {
            *slot = Some(Compressor::new().context("libjpeg-turbo")?);
        }
        let c = slot.as_mut().expect("just set");
        c.set_quality(quality.clamp(1, 100) as i32)?;
        c.set_subsamp(if sharp { Subsamp::None } else { Subsamp::Sub2x2 })?;
        let format = match layout {
            Layout::Bgrx => PixelFormat::BGRX,
            Layout::Rgb => PixelFormat::RGB,
        };
        Ok(c.compress_to_vec(Image { pixels: px, width: w, pitch, height: h, format })?)
    })
}

#[inline]
fn color_hash(c: u32) -> usize {
    (c.wrapping_mul(0x9e37_79b1) >> 23) as usize & 511
}

/// Fast check: if every pixel in the `w`x`h` BGRX area has the exact same colour, returns
/// `[R, G, B]`. Otherwise `None` on the first differing pixel.
pub fn solid_color(px: &[u8], pitch: usize, x: usize, w: usize, h: usize) -> Option<[u8; 3]> {
    if w == 0 || h == 0 {
        return None;
    }
    let o0 = x * 4;
    let first = u32::from_le_bytes([px[o0], px[o0 + 1], px[o0 + 2], 0]);
    for r in 0..h {
        let row = &px[r * pitch + o0..][..w * 4];
        for p in row.as_chunks::<4>().0 {
            let c = u32::from_le_bytes([p[0], p[1], p[2], 0]);
            if c != first {
                return None;
            }
        }
    }
    let b = first.to_le_bytes();
    Some([b[2], b[1], b[0]])
}

/// The distinct colours (as 0x00RRGGBB-ish keys of the BGRX bytes) of a `w`x`h` BGRX area,
/// or None once there are more than `max`. Uses a stack-allocated hash table for O(1) lookups
/// when `max > 16`, and tight linear scan for tiny `max`.
pub fn palette(px: &[u8], pitch: usize, x: usize, w: usize, h: usize, max: usize) -> Option<Vec<u32>> {
    if max <= 16 {
        let mut pal: Vec<u32> = Vec::with_capacity(max);
        let mut last = u32::MAX;
        for r in 0..h {
            for p in px[r * pitch + x * 4..][..w * 4].as_chunks::<4>().0 {
                let c = u32::from_le_bytes([p[0], p[1], p[2], 0]);
                if c == last {
                    continue;
                }
                last = c;
                if !pal.contains(&c) {
                    if pal.len() == max {
                        return None;
                    }
                    pal.push(c);
                }
            }
        }
        return Some(pal);
    }

    // Open-addressed stack table (512 slots, sentinel u32::MAX) for up to 256 colours.
    let mut table = [u32::MAX; 512];
    let mut pal: Vec<u32> = Vec::with_capacity(max.min(64));
    let mut last = u32::MAX;
    for r in 0..h {
        for p in px[r * pitch + x * 4..][..w * 4].as_chunks::<4>().0 {
            let c = u32::from_le_bytes([p[0], p[1], p[2], 0]);
            if c == last {
                continue;
            }
            last = c;
            let mut slot = color_hash(c);
            loop {
                let cur = table[slot];
                if cur == c {
                    break;
                }
                if cur == u32::MAX {
                    if pal.len() == max {
                        return None;
                    }
                    table[slot] = c;
                    pal.push(c);
                    break;
                }
                slot = (slot + 1) & 511;
            }
        }
    }
    Some(pal)
}

/// Merge multiple tile palettes into one combined palette (up to `max` colours) without
/// rescanning any pixels.
pub fn merge_palettes<'a>(pals: impl IntoIterator<Item = &'a [u32]>, max: usize) -> Option<Vec<u32>> {
    let mut table = [u32::MAX; 512];
    let mut out = Vec::with_capacity(max.min(64));
    for pal in pals {
        for &c in pal {
            let mut slot = color_hash(c);
            loop {
                let cur = table[slot];
                if cur == c {
                    break;
                }
                if cur == u32::MAX {
                    if out.len() == max {
                        return None;
                    }
                    table[slot] = c;
                    out.push(c);
                    break;
                }
                slot = (slot + 1) & 511;
            }
        }
    }
    Some(out)
}

/// Indexed PNG of a `w`x`h` BGRX area at column `x`, using `pal` (at most 256 colours, every
/// pixel's colour in it), at the smallest bit depth that fits.
pub fn png_indexed(px: &[u8], pitch: usize, x: usize, w: usize, h: usize, pal: &[u32]) -> Result<Vec<u8>> {
    let depth: usize = match pal.len() {
        0..=2 => 1,
        3..=4 => 2,
        5..=16 => 4,
        _ => 8,
    };
    let per = 8 / depth;
    let row = w.div_ceil(per);
    let mut packed = vec![0u8; row * h];

    // Stack-allocated O(1) colour -> palette-index lookup table.
    let mut lut = [(u32::MAX, 0u8); 512];
    for (idx, &c) in pal.iter().enumerate() {
        let mut slot = color_hash(c);
        while lut[slot].0 != u32::MAX && lut[slot].0 != c {
            slot = (slot + 1) & 511;
        }
        lut[slot] = (c, idx as u8);
    }
    let lookup = |c: u32| -> Option<u8> {
        let mut slot = color_hash(c);
        loop {
            let (k, v) = lut[slot];
            if k == c {
                return Some(v);
            }
            if k == u32::MAX {
                return None;
            }
            slot = (slot + 1) & 511;
        }
    };

    let mut last = (u32::MAX, 0u8);
    for r in 0..h {
        let line = &mut packed[r * row..][..row];
        for (i, p) in px[r * pitch + x * 4..][..w * 4].as_chunks::<4>().0.iter().enumerate() {
            let c = u32::from_le_bytes([p[0], p[1], p[2], 0]);
            if c != last.0 {
                last = (c, lookup(c).context("colour missing from palette")?);
            }
            line[i / per] |= last.1 << (8 - depth * (i % per + 1));
        }
    }
    let mut rgb = Vec::with_capacity(pal.len() * 3);
    for c in pal {
        let b = c.to_le_bytes();
        rgb.extend_from_slice(&[b[2], b[1], b[0]]);
    }
    let mut out = Vec::with_capacity(row * h / 4 + 128);
    let mut enc = png::Encoder::new(&mut out, w as u32, h as u32);
    enc.set_color(png::ColorType::Indexed);
    enc.set_depth(match depth {
        1 => png::BitDepth::One,
        2 => png::BitDepth::Two,
        4 => png::BitDepth::Four,
        _ => png::BitDepth::Eight,
    });
    enc.set_palette(rgb);
    enc.set_compression(png::Compression::Fast);
    enc.set_filter(png::Filter::NoFilter);
    enc.write_header()?.write_image_data(&packed)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bgrx(w: usize, h: usize, f: impl Fn(usize, usize) -> [u8; 3]) -> Vec<u8> {
        let mut v = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let [r, g, b] = f(x, y);
                v.extend_from_slice(&[b, g, r, 0]);
            }
        }
        v
    }

    #[test]
    fn palette_counts_and_gives_up() {
        let px = bgrx(64, 64, |x, y| if (x + y) % 3 == 0 { [255, 255, 255] } else { [10, 20, (x % 2) as u8] });
        assert_eq!(palette(&px, 64 * 4, 0, 64, 64, 16).unwrap().len(), 3);
        let noisy = bgrx(64, 64, |x, y| [(x * 4) as u8, (y * 4) as u8, 0]);
        assert!(palette(&noisy, 64 * 4, 0, 64, 64, 16).is_none());
        let solid = bgrx(64, 64, |_, _| [12, 34, 56]);
        assert_eq!(solid_color(&solid, 64 * 4, 0, 64, 64), Some([12, 34, 56]));
        assert_eq!(solid_color(&px, 64 * 4, 0, 64, 64), None);
    }

    #[test]
    fn png_round_trips_exactly() {
        // 40x20 area at column 8 of a 64-wide buffer, 5 colours (4-bit).
        let cols = [[0, 0, 0], [255, 255, 255], [200, 30, 30], [30, 200, 30], [30, 30, 200]];
        let px = bgrx(64, 20, |x, y| cols[(x * 7 + y * 3) % 5]);
        let pal = palette(&px, 64 * 4, 8, 40, 20, 16).unwrap();
        let data = png_indexed(&px, 64 * 4, 8, 40, 20, &pal).unwrap();
        let mut dec = png::Decoder::new(std::io::Cursor::new(data));
        dec.set_transformations(png::Transformations::EXPAND);
        let mut r = dec.read_info().unwrap();
        let mut buf = vec![0; r.output_buffer_size().unwrap()];
        let info = r.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (40, 20));
        for y in 0..20 {
            for x in 0..40 {
                let o = (y * 40 + x) * 3;
                assert_eq!([buf[o], buf[o + 1], buf[o + 2]], cols[((x + 8) * 7 + y * 3) % 5], "pixel {x},{y}");
            }
        }
    }

    #[test]
    fn jpeg_encodes_both_layouts() {
        let px = bgrx(100, 50, |x, y| [x as u8, y as u8, 128]);
        let a = jpeg(&px, 100, 50, 400, Layout::Bgrx, 70, false).unwrap();
        let b = jpeg(&px, 100, 50, 400, Layout::Bgrx, 90, true).unwrap();
        assert_eq!(&a[..2], &[0xFF, 0xD8]);
        assert!(b.len() > a.len());
        let rgb: Vec<u8> = px.chunks(4).flat_map(|p| [p[2], p[1], p[0]]).collect();
        assert_eq!(&jpeg(&rgb, 100, 50, 300, Layout::Rgb, 80, false).unwrap()[..2], &[0xFF, 0xD8]);
    }
}
