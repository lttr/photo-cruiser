//! The star of a photo to keep, the mark of a rejected one, the mark of one in the bucket
//! and the play button of a video:
//! images drawn once here,
//! antialiased (the app turns the renderer's antialiasing off) and independent of the
//! font's glyphs.

use crate::message::Message;
use iced::widget::image::Handle;
use iced::{ContentFit, Element};
use std::sync::OnceLock;

/// Pixels of the drawn star; shown smaller, so it stays sharp on HiDPI.
const SIDE: u32 = 96;
/// Gold, with a dark rim so it shows on any photo.
const FILL: [u8; 3] = [250, 199, 46];
const RIM: [u8; 3] = [20, 20, 20];

/// A five-pointed star centred in a square of side 1, `grow` outwards.
fn inside(x: f32, y: f32, grow: f32) -> bool {
    let (outer, inner) = (0.47 + grow, 0.47 * 0.45 + grow);
    let pts: Vec<(f32, f32)> = (0..10)
        .map(|k| {
            let r = if k % 2 == 0 { outer } else { inner };
            let a = std::f32::consts::PI * (k as f32 / 5.0 - 0.5);
            (0.5 + r * a.cos(), 0.53 + r * a.sin())
        })
        .collect();
    // Even-odd ray casting.
    let mut odd = false;
    for i in 0..pts.len() {
        let ((x1, y1), (x2, y2)) = (pts[i], pts[(i + 1) % pts.len()]);
        if (y1 > y) != (y2 > y) && x < x1 + (y - y1) / (y2 - y1) * (x2 - x1) {
            odd = !odd;
        }
    }
    odd
}

/// Draw a badge, antialiased: `colour` gives the colour at a point of the unit square
/// (`None`: transparent), sampled 4×4 times per pixel.
fn draw(colour: impl Fn(f32, f32) -> Option<[u8; 3]>) -> Handle {
    const SS: u32 = 4;
    let mut px = Vec::with_capacity((SIDE * SIDE * 4) as usize);
    for y in 0..SIDE {
        for x in 0..SIDE {
            let (mut sum, mut n) = ([0u32; 3], 0u32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let fx = (x as f32 + (sx as f32 + 0.5) / SS as f32) / SIDE as f32;
                    let fy = (y as f32 + (sy as f32 + 0.5) / SS as f32) / SIDE as f32;
                    if let Some(c) = colour(fx, fy) {
                        (0..3).for_each(|i| sum[i] += u32::from(c[i]));
                        n += 1;
                    }
                }
            }
            let avg = |i: usize| if n == 0 { 0 } else { ((sum[i] as f32) / n as f32).round() as u8 };
            let cover = n as f32 / (SS * SS) as f32;
            px.extend([avg(0), avg(1), avg(2), (cover * 255.0).round() as u8]);
        }
    }
    Handle::from_rgba(SIDE, SIDE, px)
}

fn star_handle() -> Handle {
    static STAR: OnceLock<Handle> = OnceLock::new();
    STAR.get_or_init(|| {
        let rim = 0.035;
        draw(|x, y| match (inside(x, y, -rim), inside(x, y, 0.0)) {
            (true, _) => Some(FILL),
            (false, true) => Some(RIM),
            _ => None,
        })
    })
    .clone()
}

/// A star `side` units wide and high.
pub fn star<'a>(side: u16) -> Element<'a, Message> {
    badge(star_handle(), side)
}

/// Red, for a rejected photo.
const REJECT: [u8; 3] = [220, 50, 47];

fn reject_handle() -> Handle {
    static REJECTED: OnceLock<Handle> = OnceLock::new();
    REJECTED
        .get_or_init(|| {
            // A red disc with a dark rim and a white ✕.
            let (r, rim, arm, half) = (0.46, 0.035, 0.2, 0.06);
            draw(|x, y| {
                let (dx, dy) = (x - 0.5, y - 0.5);
                let d = (dx * dx + dy * dy).sqrt();
                // Distance to the diagonals, within the arms' length.
                let on_cross = (dx.abs() <= arm && dy.abs() <= arm)
                    && ((dx - dy).abs() / std::f32::consts::SQRT_2 <= half
                        || (dx + dy).abs() / std::f32::consts::SQRT_2 <= half);
                match d {
                    d if d <= r - rim && on_cross => Some([255, 255, 255]),
                    d if d <= r - rim => Some(REJECT),
                    d if d <= r => Some(RIM),
                    _ => None,
                }
            })
        })
        .clone()
}

/// The mark of a rejected photo, `side` units wide and high.
pub fn rejected<'a>(side: u16) -> Element<'a, Message> {
    badge(reject_handle(), side)
}

/// Blue, for a photo in the bucket.
const BUCKET: [u8; 3] = [38, 139, 210];

fn bucket_handle() -> Handle {
    static BUCKET_MARK: OnceLock<Handle> = OnceLock::new();
    BUCKET_MARK
        .get_or_init(|| {
            // A blue disc with a dark rim and a white bucket: a trapezoid, wider at the top,
            // with a rim across it.
            let (r, rim) = (0.46, 0.035);
            let (top, bottom, top_half, bottom_half, lip) = (0.32, 0.74, 0.25, 0.17, 0.07);
            draw(|x, y| {
                let d = ((x - 0.5).powi(2) + (y - 0.5).powi(2)).sqrt();
                let t = (y - top) / (bottom - top);
                let half = top_half + (bottom_half - top_half) * t;
                let in_bucket = (top..=bottom).contains(&y) && (x - 0.5).abs() <= half;
                let lip_band = y >= top - 0.03 && y <= top + lip && (x - 0.5).abs() <= top_half + 0.04;
                match d {
                    d if d <= r - rim && (in_bucket || lip_band) => Some([255, 255, 255]),
                    d if d <= r - rim => Some(BUCKET),
                    d if d <= r => Some(RIM),
                    _ => None,
                }
            })
        })
        .clone()
}

/// The mark of a photo in the bucket, `side` units wide and high.
pub fn bucket<'a>(side: u16) -> Element<'a, Message> {
    badge(bucket_handle(), side)
}

fn play_handle() -> Handle {
    static PLAY: OnceLock<Handle> = OnceLock::new();
    PLAY.get_or_init(|| {
        // A dark disc with a light rim and a white triangle pointing right, a little right
        // of centre so it looks centred.
        let (r, rim) = (0.47, 0.03);
        let (left, right, half) = (0.39, 0.70, 0.18);
        draw(|x, y| {
            let d = ((x - 0.5).powi(2) + (y - 0.5).powi(2)).sqrt();
            let in_triangle =
                x >= left && x <= right && (y - 0.5).abs() <= half * (right - x) / (right - left);
            match d {
                d if d <= r - rim && in_triangle => Some([255, 255, 255]),
                d if d <= r - rim => Some([25, 25, 25]),
                d if d <= r => Some([235, 235, 235]),
                _ => None,
            }
        })
    })
    .clone()
}

/// The play button of a video, `side` units wide and high.
pub fn play<'a>(side: u16) -> Element<'a, Message> {
    let side = f32::from(side);
    iced::widget::image(play_handle()).width(side).height(side).opacity(0.85).into()
}

fn badge<'a>(handle: Handle, side: u16) -> Element<'a, Message> {
    let side = f32::from(side);
    iced::widget::image(handle).width(side).height(side).content_fit(ContentFit::Contain).into()
}
