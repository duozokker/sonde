//! Is this picture that logo? A difference hash over the picture without its margin, which
//! survives other sizes, formats and compression, but not other versions of the logo.

use image::{GrayImage, ImageReader, Limits, imageops::FilterType};
use std::io::Cursor;

const SIDE: u32 = 16;
/// Of 256 bits. On 497 images of real firm sites the same badge differed by up to 18, any
/// other by 79 or more.
const SAME: u32 = 30;
/// Steps between neighbours that small count as flat.
const NOISE: u8 = 2;
const MARGIN: u8 = 24;

#[derive(Debug, Clone, PartialEq)]
pub struct Logo {
    bits: [u128; 2],
    /// Width by height.
    shape: f32,
}

impl Logo {
    /// `None` for what is no PNG, JPEG, GIF or WebP, and for pictures that show nothing.
    pub fn of(bytes: &[u8]) -> Option<Self> {
        let mut reader = ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .ok()?;
        let mut limits = Limits::default();
        (limits.max_image_width, limits.max_image_height) = (Some(6_000), Some(6_000));
        limits.max_alloc = Some(150 * 1024 * 1024);
        reader.limits(limits);
        let picture = reader.decode().ok()?.into_rgba8();
        let on_white = GrayImage::from_fn(picture.width(), picture.height(), |x, y| {
            let [r, g, b, a] = picture.get_pixel(x, y).0.map(u32::from);
            let light = (299 * r + 587 * g + 114 * b) / 1000;
            image::Luma([((light * a + 255 * (255 - a)) / 255) as u8])
        });
        let (x, y, w, h) = inside(&on_white)?;
        let cut = image::imageops::crop_imm(&on_white, x, y, w, h).to_image();
        let small = image::imageops::resize(&cut, SIDE + 1, SIDE, FilterType::Triangle);
        let mut bits = [0u128; 2];
        for i in 0..SIDE * SIDE {
            let (x, y) = (i % SIDE, i / SIDE);
            let falls =
                small.get_pixel(x, y).0[0] > small.get_pixel(x + 1, y).0[0].saturating_add(NOISE);
            bits[(i / 128) as usize] |= u128::from(falls) << (i % 128);
        }
        let shows = bits.iter().map(|b| b.count_ones()).sum::<u32>() > SAME;
        shows.then_some(Self {
            bits,
            shape: w as f32 / h as f32,
        })
    }

    pub fn is(&self, other: &Self) -> bool {
        let apart: u32 = self
            .bits
            .iter()
            .zip(&other.bits)
            .map(|(a, b)| (a ^ b).count_ones())
            .sum();
        apart <= SAME && (0.85..1.18).contains(&(self.shape / other.shape))
    }
}

/// The part within a margin of one shade.
fn inside(picture: &GrayImage) -> Option<(u32, u32, u32, u32)> {
    let edge = picture.get_pixel_checked(0, 0)?.0[0];
    let drawn = picture
        .enumerate_pixels()
        .filter(|(_, _, p)| p.0[0].abs_diff(edge) > MARGIN);
    let area = drawn.fold(None, |area: Option<(u32, u32, u32, u32)>, (x, y, _)| {
        let (a, b, c, d) = area.unwrap_or((x, y, x, y));
        Some((a.min(x), b.min(y), c.max(x), d.max(y)))
    });
    area.map(|(a, b, c, d)| (a, b, c - a + 1, d - b + 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgba, RgbaImage};

    /// A ring next to a bar, `scale` times as large and with a `margin`.
    fn badge(scale: u32, margin: u32, format: ImageFormat) -> Vec<u8> {
        let (w, h) = (90 * scale + 2 * margin, 60 * scale + 2 * margin);
        let picture = RgbaImage::from_fn(w, h, |x, y| {
            let at = |v: u32| (i64::from(v) - i64::from(margin)) / i64::from(scale);
            let (x, y) = (at(x), at(y));
            let far = (x - 30).pow(2) + (y - 30).pow(2);
            let drawn = (400..900).contains(&far) || (70..90).contains(&x) && (10..50).contains(&y);
            Rgba(if drawn { [20, 120, 40, 255] } else { [255; 4] })
        });
        let mut out = Cursor::new(Vec::new());
        image::DynamicImage::from(picture)
            .to_rgb8()
            .write_to(&mut out, format)
            .unwrap();
        out.into_inner()
    }

    #[test]
    fn a_logo_is_found_again_in_another_size_and_format() {
        let logo = Logo::of(&badge(4, 0, ImageFormat::Png)).unwrap();
        assert!(logo.is(&Logo::of(&badge(2, 17, ImageFormat::Jpeg)).unwrap()));
        let mirrored = image::load_from_memory(&badge(4, 0, ImageFormat::Png))
            .unwrap()
            .fliph();
        let mut other = Cursor::new(Vec::new());
        mirrored.write_to(&mut other, ImageFormat::Png).unwrap();
        assert!(!logo.is(&Logo::of(&other.into_inner()).unwrap()));
        assert_eq!(Logo::of(b"<svg/>"), None);
    }
}
