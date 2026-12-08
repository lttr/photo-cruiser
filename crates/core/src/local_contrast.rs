//! The Local contrast tool's pixel math: darktable's local contrast module in its default
//! mode, the local Laplacian filter (Paris, Hasinoff and Kautz, "Local Laplacian
//! Filters", 2011, as darktable's `common/locallaplacian.c` implements it). The slider is
//! darktable's "detail" (100 % changes nothing, opens at 125 %, 200 % for an HDR look).
//!
//! The lightness (Lab L, 0–1) is split into a Laplacian pyramid: one band of detail per
//! octave, from single pixels up to the whole photo. Each band is taken from a copy of
//! the photo remapped by a curve around the pixel's own lightness: differences up to about
//! a third of the tonal range (texture, fine edges) grow by the slider, bigger ones (a
//! window against a wall) hardly change. So detail at every scale gets stronger, fine
//! detail too (it looks sharper), and strong edges get no halo.
//!
//! The curve is evaluated at six lightness levels and blended between them, as darktable
//! does. darktable's shadows and highlights sliders stay at 100 % here (no change), so 100 %
//! detail is the identity; tones are left to Shadows & highlights.

use crate::adjust::LUMA;
use crate::warmth::{encode, linear_lut};
use image::RgbaImage;

/// The lightness levels the curve is evaluated at: `(k + ½) / 6`.
const GAMMA: [f32; 6] = [1.0 / 12.0, 3.0 / 12.0, 5.0 / 12.0, 7.0 / 12.0, 9.0 / 12.0, 11.0 / 12.0];
/// darktable's "midtone range" at its default: differences in lightness up to about this
/// count as detail.
const SIGMA: f32 = 0.5;

/// darktable's remapping curve at its default shadows and highlights of 100 %: `x` around
/// the level `g`, its detail boosted by `clarity` (detail − 100 %).
pub fn curve(x: f32, g: f32, clarity: f32) -> f32 {
    let c = x - g;
    x + clarity * c * (-c * c / (2.0 * SIGMA * SIGMA / 3.0)).exp()
}

/// Apply the tool at `amount` to `img` in place; alpha stays.
pub fn apply(img: &mut RgbaImage, amount: f32) {
    let (w, h) = (img.width() as usize, img.height() as usize);
    if amount == 1.0 || w < 2 || h < 2 {
        return;
    }
    let lin = linear_lut();
    let mut luma = vec![0f32; w * h];
    let mut l = vec![0f32; w * h];
    let src: &[u8] = img.as_raw();
    par_rows(&mut luma, w, |y, row| {
        for (x, o) in row.iter_mut().enumerate() {
            let px = &src[(y * w + x) * 4..][..3];
            *o = (0..3).map(|c| LUMA[c] * lin[px[c] as usize]).sum();
        }
    });
    par_rows(&mut l, w, |y, row| row.iter_mut().zip(&luma[y * w..]).for_each(|(o, y)| *o = lab_l(*y)));
    let out = filter(Level { w, h, data: l }, amount - 1.0);
    // The new luminance as a gain on linear RGB, so the hue stays.
    par_rows(img.as_mut(), w * 4, |y, row| {
        for (x, px) in row.chunks_exact_mut(4).enumerate() {
            let (i, old) = (y * w + x, luma[y * w + x]);
            let k = if old > 1e-5 { lab_l_to_y(out[i]) / old } else { 1.0 };
            for c in &mut px[..3] {
                *c = encode(lin[*c as usize] * k);
            }
        }
    });
}

/// The local Laplacian filter of `l` (Lab L, 0–1) at `clarity`.
fn filter(l: Level, clarity: f32) -> Vec<f32> {
    // Halve as often as the shorter side allows, like darktable.
    let levels = (l.w.min(l.h).ilog2() as usize).min(30);
    let last = levels - 1;
    let mut gauss = vec![l];
    for i in 0..last {
        gauss.push(gauss[i].reduce());
    }
    // The detail bands of the output, blended from the remapped copies.
    let mut bands: Vec<Vec<f32>> = gauss[..last].iter().map(|g| vec![0.0; g.data.len()]).collect();
    for (k, &g) in GAMMA.iter().enumerate() {
        let (w, h) = (gauss[0].w, gauss[0].h);
        let mut data = vec![0f32; w * h];
        par_rows(&mut data, w, |y, row| {
            let src = &gauss[0].data[y * w..][..w];
            row.iter_mut().zip(src).for_each(|(o, x)| *o = curve(*x, g, clarity));
        });
        let mut remapped = Level { w, h, data };
        for (i, band) in bands.iter_mut().enumerate() {
            let coarse = remapped.reduce();
            let up = coarse.expand(remapped.w, remapped.h);
            let w = remapped.w;
            par_rows(band, w, |y, row| {
                let at = y * w;
                for (x, b) in row.iter_mut().enumerate() {
                    let weight = weight(k, gauss[i].data[at + x]);
                    if weight > 0.0 {
                        *b += weight * (remapped.data[at + x] - up.data[at + x]);
                    }
                }
            });
            remapped = coarse;
        }
    }
    // Collapse: the coarsest level of the original, plus the bands from coarse to fine.
    let mut out = gauss.pop().unwrap();
    for (i, band) in bands.iter().enumerate().rev() {
        let mut up = out.expand(gauss[i].w, gauss[i].h);
        par_rows(&mut up.data, gauss[i].w, |y, row| {
            row.iter_mut().zip(&band[y * gauss[i].w..]).for_each(|(o, b)| *o += b);
        });
        out = up;
    }
    out.data
}

/// How much the copy remapped at `GAMMA[k]` counts for a pixel of lightness `v`: linear
/// between the two levels around `v`, all of the nearest one beyond the ends.
fn weight(k: usize, v: f32) -> f32 {
    let hi = GAMMA[1..GAMMA.len() - 1].iter().take_while(|g| **g <= v).count() + 1;
    let a = ((v - GAMMA[hi - 1]) / (GAMMA[hi] - GAMMA[hi - 1])).clamp(0.0, 1.0);
    if k == hi - 1 {
        1.0 - a
    } else if k == hi {
        a
    } else {
        0.0
    }
}

/// `f(y, row)` for each row of `data` (`w` wide), the rows split among the CPU's threads.
fn par_rows<T: Send>(data: &mut [T], w: usize, f: impl Fn(usize, &mut [T]) + Sync) {
    let rows = data.len() / w;
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    // Small levels aren't worth a thread.
    let per = rows.div_ceil(threads).max(65_536usize.div_ceil(w));
    let run = |c: usize, chunk: &mut [T]| {
        chunk.chunks_exact_mut(w).enumerate().for_each(|(i, row)| f(c * per + i, row));
    };
    if per >= rows {
        return run(0, data);
    }
    std::thread::scope(|s| {
        for (c, chunk) in data.chunks_mut(per * w).enumerate() {
            let run = &run;
            s.spawn(move || run(c, chunk));
        }
    });
}

/// One level of a pyramid, row by row.
struct Level {
    w: usize,
    h: usize,
    data: Vec<f32>,
}

impl Level {
    /// Half the size (rounded up), blurred by the 1-4-6-4-1 kernel first; edges clamped.
    fn reduce(&self) -> Level {
        const K: [f32; 5] = [1.0 / 16.0, 4.0 / 16.0, 6.0 / 16.0, 4.0 / 16.0, 1.0 / 16.0];
        let (w, h) = (self.w.div_ceil(2), self.h.div_ceil(2));
        let at = |i: isize, len: usize| i.clamp(0, len as isize - 1) as usize;
        // Rows first, at half the width.
        let mut rows = vec![0f32; w * self.h];
        par_rows(&mut rows, w, |y, row| {
            let src = &self.data[y * self.w..][..self.w];
            for (x, o) in row.iter_mut().enumerate() {
                *o = K
                    .iter()
                    .enumerate()
                    .map(|(t, k)| k * src[at(2 * x as isize + t as isize - 2, self.w)])
                    .sum();
            }
        });
        let mut data = vec![0f32; w * h];
        par_rows(&mut data, w, |y, row| {
            for (t, k) in K.iter().enumerate() {
                let src = &rows[at(2 * y as isize + t as isize - 2, self.h) * w..][..w];
                row.iter_mut().zip(src).for_each(|(o, s)| *o += k * s);
            }
        });
        Level { w, h, data }
    }

    /// Grown to `w × h` (twice the size, or one less): the inverse of [`Level::reduce`]'s
    /// subsampling, by the same kernel. Edges clamped.
    fn expand(&self, w: usize, h: usize) -> Level {
        // A fine sample on a coarse one: (1, 6, 1) / 8; between two: (½, ½).
        let taps = |i: usize, len: usize| -> [(usize, f32); 3] {
            let c = i / 2;
            let (prev, next) = (c.saturating_sub(1), (c + 1).min(len - 1));
            if i.is_multiple_of(2) {
                [(prev, 0.125), (c, 0.75), (next, 0.125)]
            } else {
                [(c, 0.5), (next, 0.5), (c, 0.0)]
            }
        };
        let mut rows = vec![0f32; w * self.h];
        par_rows(&mut rows, w, |y, row| {
            let src = &self.data[y * self.w..][..self.w];
            for (x, o) in row.iter_mut().enumerate() {
                *o = taps(x, self.w).iter().map(|(i, k)| k * src[*i]).sum();
            }
        });
        let mut data = vec![0f32; w * h];
        par_rows(&mut data, w, |y, row| {
            for (i, k) in taps(y, self.h) {
                if k > 0.0 {
                    row.iter_mut().zip(&rows[i * w..][..w]).for_each(|(o, s)| *o += k * s);
                }
            }
        });
        Level { w, h, data }
    }
}

/// CIE L* of luminance `y`, scaled to 0–1.
fn lab_l(y: f32) -> f32 {
    const E: f32 = 216.0 / 24389.0;
    let f = if y > E { y.cbrt() } else { (24389.0 / 27.0 * y + 16.0) / 116.0 };
    (1.16 * f - 0.16).max(0.0)
}

/// The luminance of L* `l` (0–1), clamped to 0–1.
fn lab_l_to_y(l: f32) -> f32 {
    let l = l.clamp(0.0, 1.0);
    let f = (l + 0.16) / 1.16;
    if f > 6.0 / 29.0 { f * f * f } else { l * 100.0 * 27.0 / 24389.0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn curve_boosts_small_differences_only() {
        assert_eq!(curve(0.3, 0.3, 1.0), 0.3);
        assert_eq!(curve(0.4, 0.3, 0.0), 0.4, "100 % changes nothing");
        // A small difference nearly doubles at 200 %, a large one hardly grows.
        assert!((curve(0.32, 0.3, 1.0) - 0.3 - 0.04).abs() < 0.001);
        assert!(curve(1.0, 0.0, 1.0) - 1.0 < 0.01);
    }

    #[test]
    fn weights_blend_the_two_levels_around() {
        for v in [0.0, 0.1, 0.3, 0.5, 0.77, 1.0] {
            let sum: f32 = (0..6).map(|k| weight(k, v)).sum();
            assert!((sum - 1.0).abs() < 1e-6, "{v}: {sum}");
        }
        assert_eq!(weight(0, 0.0), 1.0);
        assert_eq!(weight(5, 1.0), 1.0);
        assert!((weight(2, 0.5) - 0.5).abs() < 1e-6 && (weight(3, 0.5) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn lab_l_round_trips() {
        for y in [0.0, 0.001, 0.008, 0.18, 0.5, 1.0] {
            assert!((lab_l_to_y(lab_l(y)) - y).abs() < 1e-5, "{y}");
        }
        assert!((lab_l(0.18) - 0.4947).abs() < 0.001);
    }

    #[test]
    fn pyramid_of_a_flat_plane_stays_flat() {
        let l = Level { w: 7, h: 5, data: vec![0.4; 35] };
        let r = l.reduce();
        assert_eq!((r.w, r.h), (4, 3));
        let e = r.expand(7, 5);
        assert!(e.data.iter().all(|v| (v - 0.4).abs() < 1e-6));
    }

    /// A dark side and a bright side at sRGB `dark` and `bright` (the edge at x 150),
    /// each with a fine texture of +6.
    fn step(dark: u8, bright: u8) -> RgbaImage {
        RgbaImage::from_fn(300, 100, |x, y| {
            let tex = if (x / 2 + y / 2) % 2 == 0 { 6 } else { 0 };
            let v = if x < 150 { dark + tex } else { bright + tex };
            Rgba([v, v, v, 255])
        })
    }

    #[test]
    fn boosts_texture_on_both_sides_of_an_edge() {
        // A strong edge (about 3 EV), a medium one (about 1 EV) and a soft one (0.5 EV).
        for (d, b) in [(34, 184), (110, 184), (140, 184)] {
            let orig = step(d, b);
            let mut img = orig.clone();
            apply(&mut img, 2.0);
            let at = |x: u32| i32::from(img.get_pixel(x, 50).0[0]);
            let was = |x: u32| i32::from(orig.get_pixel(x, 50).0[0]);
            for x in [40, 140, 160, 250] {
                let (now, before) = ((at(x) - at(x + 2)).abs(), (was(x) - was(x + 2)).abs());
                assert!(now >= before + 3, "{d}/{b}, column {x}: texture {now} vs {before}");
            }
            assert_eq!(img.get_pixel(0, 0).0[3], 255);
        }
    }

    /// An edge is detail at its own scale: it gets stronger too, as a smooth ramp that
    /// fades with the distance (no ringing), mild at the opening 125 %.
    #[test]
    fn edges_ramp_smoothly() {
        let edge = |d: u8, amount: f32| {
            let mut img = RgbaImage::from_fn(300, 100, |x, _| {
                let v = if x < 150 { d } else { 184 };
                Rgba([v, v, v, 255])
            });
            apply(&mut img, amount);
            (0..300).map(|x| i32::from(img.get_pixel(x, 50).0[0])).collect::<Vec<_>>()
        };
        for d in [34, 110, 140] {
            for amount in [1.25, 2.0] {
                let row = edge(d, amount);
                // Darker towards the edge on the dark side, brighter on the bright one (1 level for
                // rounding). The pixel at the edge itself can blend a little with the other side.
                assert!(
                    row[..149].windows(2).all(|p| p[1] <= p[0] + 1),
                    "{d} at {amount}: {:?}",
                    &row[..149]
                );
                assert!(
                    row[151..].windows(2).all(|p| p[1] <= p[0] + 1),
                    "{d} at {amount}: {:?}",
                    &row[151..]
                );
                assert!((row[0] - i32::from(d)).abs() <= 1 && (row[299] - 184).abs() <= 1, "{d} at {amount}");
                if amount == 1.25 {
                    let (dip, peak) = (i32::from(d) - row[148], row[151] - 184);
                    assert!(dip <= 6 && peak <= 7, "{d}: {dip} {peak}");
                }
            }
        }
    }

    #[test]
    fn hundred_percent_and_flat_are_identity() {
        let mut img = step(34, 184);
        apply(&mut img, 1.0);
        assert_eq!(img, step(34, 184));
        let mut flat = RgbaImage::from_pixel(32, 32, Rgba([90, 120, 150, 200]));
        apply(&mut flat, 2.0);
        assert!(flat.get_pixel(5, 5).0.iter().zip([90, 120, 150, 200]).all(|(a, b)| a.abs_diff(b) <= 1));
        apply(&mut RgbaImage::new(0, 0), 2.0);
        apply(&mut RgbaImage::new(1, 9), 2.0);
    }
}
