//! RGB to NV12 and back, in BT.709 full range (0-255 for every component).
//!
//! Both ends of a DeskBridge connection convert with these same numbers, so
//! colors come back as they left whatever a decoder assumes by default.

use rayon::prelude::*;

use crate::Picture;

// Forward coefficients in 16.16 fixed point. Kr = 0.2126, Kb = 0.0722.
const Y_R: i32 = 13933;
const Y_G: i32 = 46871;
const Y_B: i32 = 4732;
const CB_R: i32 = -7509;
const CB_G: i32 = -25259;
const CB_B: i32 = 32768;
const CR_R: i32 = 32768;
const CR_G: i32 = -29763;
const CR_B: i32 = -3005;

// Inverse coefficients in 16.16 fixed point.
const R_CR: i32 = 103206; // 1.5748
const G_CB: i32 = -12276; // -0.1873
const G_CR: i32 = -30679; // -0.4681
const B_CB: i32 = 121609; // 1.8556

/// A picture's size once rounded up to even numbers, as 4:2:0 needs.
pub fn even_size(width: u32, height: u32) -> (u32, u32) {
    (width.next_multiple_of(2), height.next_multiple_of(2))
}

fn luma(px: &[u8; 4]) -> u8 {
    ((Y_R * i32::from(px[0]) + Y_G * i32::from(px[1]) + Y_B * i32::from(px[2]) + (1 << 15)) >> 16) as u8
}

/// Convert an RGBA frame to NV12, writing into the planes of a picture of
/// [`even_size`]. An odd last column or row is repeated to fill it.
///
/// `y` holds rows of `y_stride` bytes; `uv` holds half as many rows of
/// `uv_stride` bytes, each an interleaved Cb, Cr pair per two pixels.
pub fn rgba_to_nv12(rgba: &[u8], width: u32, height: u32, y: &mut [u8], y_stride: usize, uv: &mut [u8], uv_stride: usize) {
    let (w, h) = (width as usize, height as usize);
    let (pw, ph) = (w.next_multiple_of(2), h.next_multiple_of(2));
    assert!(w > 0 && h > 0 && rgba.len() >= w * h * 4, "the RGBA frame is smaller than {w}x{h}");
    assert!(y_stride >= pw && uv_stride >= pw, "plane rows are narrower than the picture");
    assert!(y.len() >= y_stride * (ph - 1) + pw, "the luma plane is too small");
    assert!(uv.len() >= uv_stride * (ph / 2 - 1) + pw, "the chroma plane is too small");

    let pixels = rgba.as_chunks::<4>().0;
    y.par_chunks_mut(2 * y_stride).zip(uv.par_chunks_mut(uv_stride)).take(ph / 2).enumerate().for_each(
        |(pair, (luma_rows, chroma))| {
            let top = 2 * pair;
            let bottom = (top + 1).min(h - 1);
            let row0 = &pixels[top * w..][..w];
            let row1 = &pixels[bottom * w..][..w];
            let (y0, y1) = luma_rows.split_at_mut(y_stride);
            for cx in 0..pw / 2 {
                let left = 2 * cx;
                let right = (left + 1).min(w - 1);
                let quad = [&row0[left], &row0[right], &row1[left], &row1[right]];
                y0[left] = luma(quad[0]);
                y0[left + 1] = luma(quad[1]);
                y1[left] = luma(quad[2]);
                y1[left + 1] = luma(quad[3]);
                let sum = |c: usize| quad.iter().map(|px| i32::from(px[c])).sum::<i32>();
                let (r, g, b) = (sum(0), sum(1), sum(2));
                // Four pixels summed: 2 more bits to shift away.
                let chroma_of = |kr: i32, kg: i32, kb: i32| {
                    ((kr * r + kg * g + kb * b + (128 << 18) + (1 << 17)) >> 18).clamp(0, 255) as u8
                };
                chroma[left] = chroma_of(CB_R, CB_G, CB_B);
                chroma[left + 1] = chroma_of(CR_R, CR_G, CR_B);
            }
        },
    );
}

/// Convert `out.len()` pixels of row `row` of a picture, starting at column
/// `x`, to `0x00RRGGBB` values.
pub fn nv12_row_to_xrgb(picture: &Picture<'_>, row: usize, x: usize, out: &mut [u32]) {
    let luma = &picture.y[row * picture.y_stride + x..][..out.len()];
    let chroma = &picture.uv[(row / 2) * picture.uv_stride..];
    for (i, (px, &l)) in out.iter_mut().zip(luma).enumerate() {
        let c = ((x + i) / 2) * 2;
        let cb = i32::from(chroma[c]) - 128;
        let cr = i32::from(chroma[c + 1]) - 128;
        let l = i32::from(l);
        let r = (l + ((R_CR * cr + (1 << 15)) >> 16)).clamp(0, 255) as u32;
        let g = (l + ((G_CB * cb + G_CR * cr + (1 << 15)) >> 16)).clamp(0, 255) as u32;
        let b = (l + ((B_CB * cb + (1 << 15)) >> 16)).clamp(0, 255) as u32;
        *px = (r << 16) | (g << 8) | b;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_nv12(rgba: &[u8], w: u32, h: u32) -> (Vec<u8>, Vec<u8>, usize) {
        let (pw, ph) = even_size(w, h);
        let stride = pw as usize + 6; // padded rows, as real buffers often have
        let mut y = vec![0; stride * ph as usize];
        let mut uv = vec![0; stride * ph as usize / 2];
        rgba_to_nv12(rgba, w, h, &mut y, stride, &mut uv, stride);
        (y, uv, stride)
    }

    fn back(y: &[u8], uv: &[u8], stride: usize, w: u32, h: u32) -> Vec<u32> {
        let picture = Picture { width: w, height: h, y, y_stride: stride, uv, uv_stride: stride };
        let mut out = vec![0; (w * h) as usize];
        for (row, line) in out.chunks_mut(w as usize).enumerate() {
            nv12_row_to_xrgb(&picture, row, 0, line);
        }
        out
    }

    fn channels(px: u32) -> [i32; 3] {
        [(px >> 16) as i32 & 255, (px >> 8) as i32 & 255, px as i32 & 255]
    }

    #[test]
    fn flat_colors_survive_the_round_trip() {
        let colors: [[u8; 3]; 8] = [
            [0, 0, 0],
            [255, 255, 255],
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [30, 144, 255],
            [250, 128, 114],
            [128, 128, 128],
        ];
        for [r, g, b] in colors {
            let (w, h) = (6, 4);
            let rgba = [r, g, b, 255].repeat((w * h) as usize);
            let (y, uv, stride) = to_nv12(&rgba, w, h);
            for px in back(&y, &uv, stride, w, h) {
                let got = channels(px);
                for (c, want) in got.iter().zip([r, g, b]) {
                    assert!((c - i32::from(want)).abs() <= 2, "{:?} came back as {got:?}", [r, g, b]);
                }
            }
        }
    }

    #[test]
    fn grey_keeps_neutral_chroma_and_exact_luma() {
        let (w, h) = (4, 2);
        let rgba: Vec<u8> = (0..w * h).flat_map(|i| [i as u8 * 30; 3].into_iter().chain([255])).collect();
        let (y, uv, stride) = to_nv12(&rgba, w, h);
        assert_eq!(&y[..4], &[0, 30, 60, 90]);
        assert_eq!(&y[stride..stride + 4], &[120, 150, 180, 210]);
        assert!(uv[..4].iter().all(|&c| c == 128));
    }

    #[test]
    fn odd_sizes_repeat_the_last_column_and_row() {
        let (w, h) = (3, 3);
        let rgba: Vec<u8> = (0..w * h).flat_map(|i| [i as u8 * 20, 0, 0, 255]).collect();
        let (y, _, stride) = to_nv12(&rgba, w, h);
        let at = |x: usize, row: usize| y[row * stride + x];
        assert_eq!(at(3, 0), at(2, 0), "column 3 repeats column 2");
        assert_eq!(at(1, 3), at(1, 2), "row 3 repeats row 2");
    }
}
