//! Turns captured RGBA frames into the few rectangles that changed.
//!
//! The screen is split into 64x64 tiles. Each frame, tiles that differ from
//! the last frame sent are re-encoded; neighbouring changed tiles in a row are
//! merged into one rectangle so per-rect overhead stays small.
//!
//! In `Auto` mode a frame where much of the screen changed (scrolling,
//! video) goes out as JPEG to keep bandwidth down, and once those tiles have
//! been still for a moment they are resent losslessly so text ends up crisp.

use std::time::{Duration, Instant};

use deskbridge_protocol::{Encoding, Rect, TILE_SIZE};
use rayon::prelude::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
pub enum Codec {
    /// Lossless for small changes, JPEG for big ones, lossless again once still.
    Auto,
    /// Always lossless (best on wired gigabit).
    Lossless,
    /// Always JPEG (lowest bandwidth, slightly soft text).
    Jpeg,
}

/// How long a JPEG tile must stay unchanged before it is resent losslessly.
const LOSSLESS_REFRESH_AFTER: Duration = Duration::from_millis(300);
/// In `Auto`, a frame where at least this share of tiles changed goes out as JPEG.
const AUTO_JPEG_MIN_CHANGED: f32 = 0.15;
/// Longest run of tiles merged into one rect, so big updates still encode in parallel.
const MAX_RUN_TILES: u32 = 16;

pub struct Encoder {
    codec: Codec,
    quality: u8,
    width: u32,
    height: u32,
    /// RGBA of the last frame sent: what the viewer is showing.
    prev: Vec<u8>,
    /// Per tile: when it was last sent as JPEG, if the viewer still holds that lossy copy.
    lossy_since: Vec<Option<Instant>>,
    force_full: bool,
}

/// What to do with one tile this round.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Plan {
    Skip,
    Lossless,
    Jpeg,
}

impl Encoder {
    pub fn new(codec: Codec, quality: u8) -> Self {
        Self {
            codec,
            quality: quality.clamp(1, 100),
            width: 0,
            height: 0,
            prev: Vec::new(),
            lossy_since: Vec::new(),
            force_full: true,
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Resend every pixel with the next update.
    pub fn request_full(&mut self) {
        self.force_full = true;
    }

    fn grid(&self) -> (u32, u32) {
        (self.width.div_ceil(TILE_SIZE), self.height.div_ceil(TILE_SIZE))
    }

    /// Encode a new frame. Returns the rects to send and the previous frame's
    /// buffer, which the caller can hand back to the capture pool.
    pub fn encode_frame(
        &mut self,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        now: Instant,
    ) -> (Vec<Rect>, Option<Vec<u8>>) {
        assert_eq!(rgba.len(), width as usize * height as usize * 4, "frame size mismatch");
        if width != self.width || height != self.height || self.prev.len() != rgba.len() {
            self.width = width;
            self.height = height;
            let (cols, rows) = self.grid();
            self.lossy_since = vec![None; (cols * rows) as usize];
            self.force_full = true;
        }

        let changed = if self.force_full {
            vec![true; self.lossy_since.len()]
        } else {
            changed_tiles(&self.prev, &rgba, width, height)
        };
        let full = std::mem::take(&mut self.force_full);
        let plans = self.plan(&changed, full, now);
        let rects = encode_plans(&plans, &rgba, width, height, self.quality);
        let old = std::mem::replace(&mut self.prev, rgba);
        (rects, (!old.is_empty()).then_some(old))
    }

    /// With no new frame: resend still JPEG tiles losslessly, or everything
    /// if a full refresh was requested.
    pub fn refresh(&mut self, now: Instant) -> Vec<Rect> {
        if self.prev.is_empty() {
            return Vec::new();
        }
        let full = std::mem::take(&mut self.force_full);
        let changed = vec![full; self.lossy_since.len()];
        let plans = self.plan(&changed, full, now);
        encode_plans(&plans, &self.prev, self.width, self.height, self.quality)
    }

    fn plan(&mut self, changed: &[bool], full: bool, now: Instant) -> Vec<Plan> {
        let changed_count = changed.iter().filter(|&&c| c).count();
        let share = changed_count as f32 / changed.len().max(1) as f32;
        let changed_plan = match self.codec {
            Codec::Lossless => Plan::Lossless,
            Codec::Jpeg => Plan::Jpeg,
            // A full refresh on request is a one-off: keep it crisp.
            Codec::Auto if full => Plan::Lossless,
            Codec::Auto if share >= AUTO_JPEG_MIN_CHANGED => Plan::Jpeg,
            Codec::Auto => Plan::Lossless,
        };

        changed
            .iter()
            .zip(self.lossy_since.iter_mut())
            .map(|(&changed, lossy_since)| {
                if changed {
                    *lossy_since = (changed_plan == Plan::Jpeg).then_some(now);
                    changed_plan
                } else if self.codec != Codec::Jpeg
                    && lossy_since.is_some_and(|t| now.duration_since(t) >= LOSSLESS_REFRESH_AFTER)
                {
                    *lossy_since = None;
                    Plan::Lossless
                } else {
                    Plan::Skip
                }
            })
            .collect()
    }
}

/// Which tiles differ between two same-sized RGBA frames.
fn changed_tiles(prev: &[u8], cur: &[u8], width: u32, height: u32) -> Vec<bool> {
    let cols = width.div_ceil(TILE_SIZE);
    let rows = height.div_ceil(TILE_SIZE);
    let stride = width as usize * 4;
    (0..rows)
        .into_par_iter()
        .flat_map_iter(|row| {
            let y0 = row * TILE_SIZE;
            let y1 = (y0 + TILE_SIZE).min(height);
            let mut out = vec![false; cols as usize];
            for y in y0..y1 {
                let line = y as usize * stride;
                for (col, changed) in out.iter_mut().enumerate() {
                    if *changed {
                        continue;
                    }
                    let x0 = col * TILE_SIZE as usize;
                    let x1 = (x0 + TILE_SIZE as usize).min(width as usize);
                    let range = line + x0 * 4..line + x1 * 4;
                    *changed = prev[range.clone()] != cur[range];
                }
            }
            out
        })
        .collect()
}

/// Merge runs of same-plan tiles in each tile row into rects and encode them.
fn encode_plans(plans: &[Plan], rgba: &[u8], width: u32, height: u32, quality: u8) -> Vec<Rect> {
    let cols = width.div_ceil(TILE_SIZE);
    let mut jobs = Vec::new();
    for (row, row_plans) in plans.chunks(cols as usize).enumerate() {
        let mut col = 0;
        while col < cols {
            let plan = row_plans[col as usize];
            if plan == Plan::Skip {
                col += 1;
                continue;
            }
            let start = col;
            while col < cols && row_plans[col as usize] == plan && col - start < MAX_RUN_TILES {
                col += 1;
            }
            let x = start * TILE_SIZE;
            let y = row as u32 * TILE_SIZE;
            let w = ((col - start) * TILE_SIZE).min(width - x);
            let h = TILE_SIZE.min(height - y);
            jobs.push((x, y, w, h, plan == Plan::Jpeg));
        }
    }
    jobs.into_par_iter()
        .map(|(x, y, w, h, jpeg)| encode_rect(rgba, width, x, y, w, h, jpeg, quality))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn encode_rect(rgba: &[u8], width: u32, x: u32, y: u32, w: u32, h: u32, jpeg: bool, quality: u8) -> Rect {
    let stride = width as usize * 4;
    let rows = || {
        (y..y + h).map(move |row| {
            let start = row as usize * stride + x as usize * 4;
            &rgba[start..start + w as usize * 4]
        })
    };

    let first = {
        let p = &rgba[y as usize * stride + x as usize * 4..][..3];
        [p[0], p[1], p[2]]
    };
    let solid = rows().all(|line| line.as_chunks::<4>().0.iter().all(|px| px[..3] == first));

    let (encoding, data) = if solid {
        (Encoding::Solid, first.to_vec())
    } else if jpeg {
        let mut pixels = Vec::with_capacity(w as usize * h as usize * 4);
        rows().for_each(|line| pixels.extend_from_slice(line));
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, quality)
            .encode(&pixels, w as u16, h as u16, jpeg_encoder::ColorType::Rgba)
            .expect("JPEG encoding into memory cannot fail for valid sizes");
        (Encoding::Jpeg, out)
    } else {
        let mut rgb = Vec::with_capacity(w as usize * h as usize * 3);
        rows().for_each(|line| line.as_chunks::<4>().0.iter().for_each(|px| rgb.extend_from_slice(&px[..3])));
        (Encoding::Lz4Rgb, lz4_flex::block::compress(&rgb))
    };
    Rect { x, y, w, h, encoding, data }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32, fill: [u8; 4]) -> Vec<u8> {
        fill.repeat((width * height) as usize)
    }

    #[test]
    fn first_frame_sends_everything_then_only_changes() {
        let (w, h) = (200, 100); // 4x2 tiles, last column and row partial
        let mut enc = Encoder::new(Codec::Lossless, 80);
        let t = Instant::now();

        let (rects, _) = enc.encode_frame(w, h, frame(w, h, [10, 20, 30, 255]), t);
        let area: u32 = rects.iter().map(|r| r.w * r.h).sum();
        assert_eq!(area, w * h);
        assert!(rects.iter().all(|r| r.encoding == Encoding::Solid));

        let mut next = frame(w, h, [10, 20, 30, 255]);
        let px = (70 * w as usize + 130) * 4; // inside tile (col 2, row 1)
        next[px] = 99;
        let (rects, old) = enc.encode_frame(w, h, next, t);
        assert!(old.is_some());
        assert_eq!(rects.len(), 1);
        let r = &rects[0];
        assert_eq!((r.x, r.y, r.w, r.h), (128, 64, 64, 36));
        assert_eq!(r.encoding, Encoding::Lz4Rgb);

        let unchanged = enc.prev.clone();
        let (rects, _) = enc.encode_frame(w, h, unchanged, t);
        assert!(rects.is_empty());
    }

    #[test]
    fn auto_sends_big_changes_as_jpeg_then_refreshes_losslessly() {
        let (w, h) = (256, 128);
        let mut enc = Encoder::new(Codec::Auto, 80);
        let t0 = Instant::now();
        enc.encode_frame(w, h, frame(w, h, [0, 0, 0, 255]), t0);

        // Change every tile with non-solid content.
        let noisy: Vec<u8> = (0..w * h * 4).map(|i| (i * 7 % 251) as u8).collect();
        let (rects, _) = enc.encode_frame(w, h, noisy, t0);
        assert!(!rects.is_empty());
        assert!(rects.iter().all(|r| r.encoding == Encoding::Jpeg));

        assert!(enc.refresh(t0 + Duration::from_millis(100)).is_empty());
        let refreshed = enc.refresh(t0 + LOSSLESS_REFRESH_AFTER);
        let area: u32 = refreshed.iter().map(|r| r.w * r.h).sum();
        assert_eq!(area, w * h);
        assert!(refreshed.iter().all(|r| r.encoding == Encoding::Lz4Rgb));
        assert!(enc.refresh(t0 + Duration::from_secs(5)).is_empty());
    }

    #[test]
    fn lossless_rect_round_trips() {
        let (w, h) = (70, 20);
        let rgba: Vec<u8> = (0..w * h * 4).map(|i| (i % 256) as u8).collect();
        let r = encode_rect(&rgba, w, 0, 0, w, h, false, 80);
        assert_eq!(r.encoding, Encoding::Lz4Rgb);
        let rgb = lz4_flex::block::decompress(&r.data, (w * h * 3) as usize).unwrap();
        for (i, px) in rgba.as_chunks::<4>().0.iter().enumerate() {
            assert_eq!(&rgb[i * 3..i * 3 + 3], &px[..3]);
        }
    }
}
