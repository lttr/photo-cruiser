//! Pixel loops split among the CPU's threads (scoped threads, no pool). Each row is
//! computed as it would be alone, so the result is the same as a plain loop's.

use image::RgbaImage;

/// `f(y, row)` for each row of `data` (`w` wide), the rows split among the CPU's threads.
pub(crate) fn par_rows<T: Send>(data: &mut [T], w: usize, f: impl Fn(usize, &mut [T]) + Sync) {
    if w == 0 {
        return;
    }
    let rows = data.len() / w;
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    // Small images aren't worth a thread.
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

/// `f(i, px)` for each pixel `i` (row by row) of `img`, `px` its RGBA bytes.
pub(crate) fn par_pixels(img: &mut RgbaImage, f: impl Fn(usize, &mut [u8]) + Sync) {
    let w = img.width() as usize;
    par_rows(img.as_mut(), w * 4, |y, row| {
        row.chunks_exact_mut(4).enumerate().for_each(|(x, px)| f(y * w + x, px));
    });
}

/// `f(i)` for each `i` of a `w × h` plane, row by row.
pub(crate) fn par_map(w: usize, h: usize, f: impl Fn(usize) -> f32 + Sync) -> Vec<f32> {
    let mut out = vec![0f32; w * h];
    par_rows(&mut out, w, |y, row| row.iter_mut().enumerate().for_each(|(x, o)| *o = f(y * w + x)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_as_a_plain_loop() {
        let (w, h) = (300, 700);
        assert_eq!(par_map(w, h, |i| i as f32), (0..w * h).map(|i| i as f32).collect::<Vec<_>>());
        let mut img = RgbaImage::new(w as u32, h as u32);
        par_pixels(&mut img, |i, px| px.copy_from_slice(&(i as u32).to_le_bytes()));
        assert!(img.pixels().enumerate().all(|(i, px)| px.0 == (i as u32).to_le_bytes()));
        par_rows(&mut [0u8; 3], 0, |_, _| unreachable!());
    }
}
