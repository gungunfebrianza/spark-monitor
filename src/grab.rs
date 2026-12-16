//! One-off screen grabs for the slow helpers (thumbnails, region watching, the replay recorder,
//! "Ask Claude"). The live picture has its own, much faster path in capture.rs.

use anyhow::{Result, bail};
use x11rb::{
    connection::Connection,
    protocol::xproto::{ConnectionExt as _, ImageFormat},
    rust_connection::RustConnection,
};

pub struct Grabber {
    conn: RustConnection,
    root: u32,
}

/// An RGB image.
pub struct Rgb {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

impl Grabber {
    pub fn new() -> Result<Self> {
        let (conn, screen) = x11rb::connect(None)?;
        let root = conn.setup().roots[screen].root;
        Ok(Self { conn, root })
    }

    pub fn size(&self) -> Result<(u16, u16)> {
        let g = self.conn.get_geometry(self.root)?.reply()?;
        Ok((g.width, g.height))
    }

    /// Part of the screen (clipped to it); None = all of it.
    pub fn grab(&self, region: Option<(i32, i32, u32, u32)>) -> Result<Rgb> {
        let (sw, sh) = self.size()?;
        let (x, y, w, h) = region.unwrap_or((0, 0, sw as u32, sh as u32));
        let x0 = x.clamp(0, sw as i32 - 1);
        let y0 = y.clamp(0, sh as i32 - 1);
        let w = (w as i32).min(sw as i32 - x0).max(1) as u16;
        let h = (h as i32).min(sh as i32 - y0).max(1) as u16;
        let img = self.conn.get_image(ImageFormat::Z_PIXMAP, self.root, x0 as i16, y0 as i16, w, h, !0)?.reply()?;
        let (w, h) = (w as usize, h as usize);
        if img.data.len() < w * h * 4 {
            bail!("unexpected image format");
        }
        let mut px = Vec::with_capacity(w * h * 3);
        for p in img.data.as_chunks::<4>().0.iter().take(w * h) {
            px.extend_from_slice(&[p[2], p[1], p[0]]);
        }
        Ok(Rgb { w, h, px })
    }
}

impl Rgb {
    /// Shrink to at most `max_w` wide (box filter), keeping the aspect ratio.
    pub fn shrink(&self, max_w: usize) -> Rgb {
        if self.w <= max_w || max_w == 0 {
            return Rgb { w: self.w, h: self.h, px: self.px.clone() };
        }
        let (nw, nh) = (max_w, (self.h * max_w / self.w).max(1));
        let mut px = vec![0u8; nw * nh * 3];
        for ny in 0..nh {
            let (y0, y1) = (ny * self.h / nh, ((ny + 1) * self.h / nh).max(ny * self.h / nh + 1));
            for nx in 0..nw {
                let (x0, x1) = (nx * self.w / nw, ((nx + 1) * self.w / nw).max(nx * self.w / nw + 1));
                let mut acc = [0u32; 3];
                for y in y0..y1 {
                    for x in x0..x1 {
                        let i = (y * self.w + x) * 3;
                        acc[0] += self.px[i] as u32;
                        acc[1] += self.px[i + 1] as u32;
                        acc[2] += self.px[i + 2] as u32;
                    }
                }
                let n = ((y1 - y0) * (x1 - x0)) as u32;
                let o = (ny * nw + nx) * 3;
                px[o..o + 3].copy_from_slice(&[(acc[0] / n) as u8, (acc[1] / n) as u8, (acc[2] / n) as u8]);
            }
        }
        Rgb { w: nw, h: nh, px }
    }

    pub fn jpeg(&self, quality: u8) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, quality).encode(&self.px, self.w as u16, self.h as u16, jpeg_encoder::ColorType::Rgb)?;
        Ok(out)
    }

    pub fn png(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut enc = png::Encoder::new(&mut out, self.w as u32, self.h as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        enc.write_header()?.write_image_data(&self.px)?;
        Ok(out)
    }

    /// A rough fingerprint: equal for pictures that look the same (a blinking cursor or a
    /// clock aside, small changes still change it).
    pub fn fingerprint(&self) -> Vec<u8> {
        let s = self.shrink(96);
        s.px.iter().map(|v| v >> 3).collect()
    }

    /// How much two fingerprints differ, 0.0 to 1.0.
    pub fn difference(a: &[u8], b: &[u8]) -> f64 {
        if a.len() != b.len() || a.is_empty() {
            return 1.0;
        }
        a.iter().zip(b).filter(|(x, y)| x.abs_diff(**y) > 1).count() as f64 / a.len() as f64
    }
}

#[cfg(test)]
mod tests {
    use super::Rgb;

    #[test]
    fn shrink_and_compare() {
        let img = Rgb { w: 4, h: 2, px: vec![200; 4 * 2 * 3] };
        let s = img.shrink(2);
        assert_eq!((s.w, s.h, s.px.len()), (2, 1, 6));
        assert!(s.px.iter().all(|&v| v == 200));
        let a = img.fingerprint();
        let mut other = img.px.clone();
        other.iter_mut().for_each(|v| *v = 10);
        let b = Rgb { w: 4, h: 2, px: other }.fingerprint();
        assert_eq!(Rgb::difference(&a, &a), 0.0);
        assert_eq!(Rgb::difference(&a, &b), 1.0);
    }
}
