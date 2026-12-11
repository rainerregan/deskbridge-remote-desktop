//! Turns captured RGBA frames into updates for the viewer.
//!
//! The screen is split into 64x64 tiles. Each frame, tiles that differ from
//! the last frame sent are re-encoded; neighbouring changed tiles in a row are
//! merged into one rectangle so per-rect overhead stays small.
//!
//! In `Auto` mode, small changes (typing, a blinking cursor) go out
//! losslessly. A frame where much of the screen changed (scrolling, a dragged
//! window) or where the same tiles keep changing (video, animation) goes out
//! lossy: as H.264 video when the viewer can decode it, as JPEG otherwise.
//! Once those tiles have been still for a moment they are resent losslessly,
//! so text ends up crisp.

use std::time::{Duration, Instant};

use deskbridge_protocol::{Encoding, Rect, Region, TILE_SIZE};
use rayon::prelude::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
pub enum Codec {
    /// Lossless for small changes; H.264 video (or JPEG, where the viewer
    /// can't decode video) for big or animated ones; lossless again once still.
    Auto,
    /// Always lossless (best on wired gigabit).
    Lossless,
    /// Always JPEG (lowest bandwidth without video, slightly soft text).
    Jpeg,
}

/// How long a lossy tile must stay unchanged before it is resent losslessly.
const LOSSLESS_REFRESH_AFTER: Duration = Duration::from_millis(300);
/// In `Auto`, a frame where at least this share of tiles changed goes out lossy.
const AUTO_LOSSY_MIN_CHANGED: f32 = 0.15;
/// In `Auto`, a frame goes out lossy when at least this many tiles changed
/// in it and in the frame before: something is playing or animating.
const ANIMATED_MIN_TILES: usize = 4;
/// Longest run of tiles merged into one rect, so big updates still encode in parallel.
const MAX_RUN_TILES: u32 = 16;
/// Video shows only the blocks of this size that changed (an H.264
/// macroblock), so still text beside a moving area keeps its lossless pixels.
const BLOCK: u32 = 16;
const BLOCKS_PER_ROW: u32 = TILE_SIZE / BLOCK;

/// How to make video, once the viewer says it can decode it.
#[derive(Clone, Copy, Debug)]
pub struct VideoOptions {
    pub fps: u32,
    /// Bits per second; `None` picks one from the frame size.
    pub bitrate: Option<u32>,
}

/// What to send for one frame.
#[derive(Default)]
pub struct Update {
    /// The whole frame as H.264, and the regions the viewer should show.
    pub video: Option<(Vec<u8>, Vec<Region>)>,
    pub rects: Vec<Rect>,
}

impl Update {
    pub fn is_empty(&self) -> bool {
        self.video.is_none() && self.rects.is_empty()
    }
}

pub struct Encoder {
    codec: Codec,
    quality: u8,
    width: u32,
    height: u32,
    /// RGBA of the last frame sent: what the viewer is showing.
    prev: Vec<u8>,
    /// Per tile: when it was last sent lossy, if the viewer still holds that copy.
    lossy_since: Vec<Option<Instant>>,
    /// Per tile: whether it changed in the last frame encoded.
    changed_last: Vec<bool>,
    force_full: bool,
    /// Set when the viewer can decode video, and this codec uses it.
    video_options: Option<VideoOptions>,
    video_allowed: bool,
    video: Option<deskbridge_video::Encoder>,
    /// Video failed this session: stay with JPEG.
    video_failed: bool,
    /// The next video frame must be one a decoder can start from.
    force_keyframe: bool,
}

/// What to do with one tile this round.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Plan {
    Skip,
    Lossless,
    Jpeg,
    Video,
}

impl Encoder {
    pub fn new(codec: Codec, quality: u8, video: Option<VideoOptions>) -> Self {
        Self {
            codec,
            quality: quality.clamp(1, 100),
            width: 0,
            height: 0,
            prev: Vec::new(),
            lossy_since: Vec::new(),
            changed_last: Vec::new(),
            force_full: true,
            video_options: video.filter(|_| codec == Codec::Auto),
            video_allowed: false,
            video: None,
            video_failed: false,
            force_keyframe: true,
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Whether the viewer has said it can decode video.
    pub fn allow_video(&mut self, allowed: bool) {
        self.video_allowed = allowed;
        if !allowed {
            self.video = None;
        }
    }

    /// Resend every pixel with the next update, and start any video afresh.
    pub fn request_full(&mut self) {
        self.force_full = true;
        self.force_keyframe = true;
    }

    fn grid(&self) -> (u32, u32) {
        (self.width.div_ceil(TILE_SIZE), self.height.div_ceil(TILE_SIZE))
    }

    /// Start the video encoder for this frame size, if video is on.
    fn start_video(&mut self) {
        if self.video.is_some() || !self.video_allowed || self.video_failed || self.width == 0 {
            return;
        }
        let Some(options) = self.video_options else { return };
        let bitrate = options
            .bitrate
            .unwrap_or_else(|| deskbridge_video::Settings::default_bitrate(self.width, self.height, options.fps));
        let settings = deskbridge_video::Settings { fps: options.fps, bitrate };
        match deskbridge_video::Encoder::new(self.width, self.height, settings) {
            Ok(encoder) => {
                log::info!(
                    "moving content goes out as {}x{} H.264 video at up to {} Mbit/s ({})",
                    self.width,
                    self.height,
                    bitrate / 1_000_000,
                    encoder.name()
                );
                self.video = Some(encoder);
                self.force_keyframe = true;
            }
            Err(e) => {
                log::warn!("no video, moving content goes out as JPEG: {e:#}");
                self.video_failed = true;
            }
        }
    }

    /// Encode a new frame. Returns what to send and the previous frame's
    /// buffer, which the caller can hand back to the capture pool.
    pub fn encode_frame(&mut self, width: u32, height: u32, rgba: Vec<u8>, now: Instant) -> (Update, Option<Vec<u8>>) {
        assert_eq!(rgba.len(), width as usize * height as usize * 4, "frame size mismatch");
        if width != self.width || height != self.height || self.prev.len() != rgba.len() {
            self.width = width;
            self.height = height;
            let (cols, rows) = self.grid();
            self.lossy_since = vec![None; (cols * rows) as usize];
            self.changed_last = vec![false; (cols * rows) as usize];
            self.force_full = true;
            self.video = None; // made again for the new size
        }
        self.start_video();

        let blocks = if self.force_full {
            vec![u16::MAX; self.lossy_since.len()]
        } else {
            changed_blocks(&self.prev, &rgba, width, height)
        };
        let changed: Vec<bool> = blocks.iter().map(|&b| b != 0).collect();
        let full = std::mem::take(&mut self.force_full);
        let mut plans = self.plan(&changed, full, now);

        let mut update = Update::default();
        if plans.contains(&Plan::Video) {
            let keyframe = std::mem::take(&mut self.force_keyframe);
            let encoded = self.video.as_mut().expect("video plans need an encoder").encode(&rgba, keyframe);
            match encoded {
                Ok(Some(h264)) => update.video = Some((h264, video_regions(&plans, &blocks, width, height))),
                Ok(None) => {
                    log::debug!("the video encoder dropped a frame; sending it as JPEG");
                    self.force_keyframe |= keyframe;
                    replace(&mut plans, Plan::Video, Plan::Jpeg);
                }
                Err(e) => {
                    log::warn!("video stopped, moving content goes out as JPEG: {e:#}");
                    self.video = None;
                    self.video_failed = true;
                    replace(&mut plans, Plan::Video, Plan::Jpeg);
                }
            }
        }
        update.rects = encode_plans(&plans, &rgba, width, height, self.quality);
        // Resending everything is not the screen moving.
        self.changed_last = if full { vec![false; changed.len()] } else { changed };
        let old = std::mem::replace(&mut self.prev, rgba);
        (update, (!old.is_empty()).then_some(old))
    }

    /// With no new frame: resend still lossy tiles losslessly, or everything
    /// if a full refresh was requested.
    pub fn refresh(&mut self, now: Instant) -> Vec<Rect> {
        if self.prev.is_empty() {
            return Vec::new();
        }
        let full = std::mem::take(&mut self.force_full);
        let changed = vec![full; self.lossy_since.len()];
        let plans = self.plan(&changed, full, now);
        // A pause in frames ends any animation.
        self.changed_last.fill(false);
        encode_plans(&plans, &self.prev, self.width, self.height, self.quality)
    }

    fn plan(&mut self, changed: &[bool], full: bool, now: Instant) -> Vec<Plan> {
        let changed_count = changed.iter().filter(|&&c| c).count();
        let share = changed_count as f32 / changed.len().max(1) as f32;
        let animated = changed.iter().zip(&self.changed_last).filter(|&(&now, &before)| now && before).count()
            >= ANIMATED_MIN_TILES;
        let lossy = if self.video.is_some() { Plan::Video } else { Plan::Jpeg };
        let changed_plan = match self.codec {
            Codec::Lossless => Plan::Lossless,
            Codec::Jpeg => Plan::Jpeg,
            // A full refresh on request is a one-off: keep it crisp.
            Codec::Auto if full => Plan::Lossless,
            Codec::Auto if share >= AUTO_LOSSY_MIN_CHANGED || animated => lossy,
            Codec::Auto => Plan::Lossless,
        };

        changed
            .iter()
            .zip(self.lossy_since.iter_mut())
            .map(|(&changed, lossy_since)| {
                if changed {
                    *lossy_since = matches!(changed_plan, Plan::Jpeg | Plan::Video).then_some(now);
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

fn replace(plans: &mut [Plan], from: Plan, to: Plan) {
    plans.iter_mut().filter(|p| **p == from).for_each(|p| *p = to);
}

/// Which 16x16 blocks differ between two same-sized RGBA frames: for each
/// tile, a mask with bit `row * 4 + column` set for each changed block.
fn changed_blocks(prev: &[u8], cur: &[u8], width: u32, height: u32) -> Vec<u16> {
    let cols = width.div_ceil(TILE_SIZE);
    let rows = height.div_ceil(TILE_SIZE);
    let stride = width as usize * 4;
    (0..rows)
        .into_par_iter()
        .flat_map_iter(|row| {
            let y0 = row * TILE_SIZE;
            let y1 = (y0 + TILE_SIZE).min(height);
            let mut out = vec![0u16; cols as usize];
            for y in y0..y1 {
                let line = y as usize * stride;
                let block_row = (y - y0) / BLOCK;
                for (col, mask) in out.iter_mut().enumerate() {
                    let x0 = col * TILE_SIZE as usize;
                    let x1 = (x0 + TILE_SIZE as usize).min(width as usize);
                    let blocks = (x1 - x0).div_ceil(BLOCK as usize) as u32;
                    let row_bits = ((1u16 << blocks) - 1) << (block_row * BLOCKS_PER_ROW);
                    if *mask & row_bits == row_bits {
                        continue; // every block in this row of blocks already differs
                    }
                    let range = line + x0 * 4..line + x1 * 4;
                    if prev[range.clone()] == cur[range] {
                        continue;
                    }
                    for (i, start) in (x0..x1).step_by(BLOCK as usize).enumerate() {
                        let bit = 1u16 << (block_row * BLOCKS_PER_ROW + i as u32);
                        let end = (start + BLOCK as usize).min(x1);
                        let range = line + start * 4..line + end * 4;
                        if *mask & bit == 0 && prev[range.clone()] != cur[range] {
                            *mask |= bit;
                        }
                    }
                }
            }
            out
        })
        .collect()
}

/// The changed blocks of video tiles, as screen regions: runs along each
/// row of blocks, joined with the identical run above.
fn video_regions(plans: &[Plan], blocks: &[u16], width: u32, height: u32) -> Vec<Region> {
    let cols = width.div_ceil(TILE_SIZE) as usize;
    let mut out: Vec<Region> = Vec::new();
    let (mut above, mut this_row) = (Vec::new(), Vec::new());
    for y in (0..height).step_by(BLOCK as usize) {
        let h = BLOCK.min(height - y);
        let tile_row = (y / TILE_SIZE) as usize * cols;
        let block_row = (y % TILE_SIZE) / BLOCK;
        let mut cursor = 0;
        let mut add = |out: &mut Vec<Region>, x: u32, w: u32| {
            while above.get(cursor).is_some_and(|&i: &usize| out[i].x < x) {
                cursor += 1;
            }
            match above.get(cursor) {
                Some(&i) if out[i].x == x && out[i].w == w => {
                    out[i].h += h;
                    this_row.push(i);
                }
                _ => {
                    this_row.push(out.len());
                    out.push(Region { x, y, w, h });
                }
            }
        };
        let mut start = None;
        for x in (0..width).step_by(BLOCK as usize) {
            let tile = tile_row + (x / TILE_SIZE) as usize;
            let bit = 1u16 << (block_row * BLOCKS_PER_ROW + (x % TILE_SIZE) / BLOCK);
            let shown = plans[tile] == Plan::Video && blocks[tile] & bit != 0;
            match (shown, start) {
                (true, None) => start = Some(x),
                (false, Some(s)) => {
                    add(&mut out, s, x - s);
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(s) = start {
            add(&mut out, s, width - s);
        }
        std::mem::swap(&mut above, &mut this_row);
        this_row.clear();
    }
    out
}

/// Merge runs of same-plan tiles in each tile row into rects and encode
/// them. Video tiles travel in the video frame instead.
fn encode_plans(plans: &[Plan], rgba: &[u8], width: u32, height: u32, quality: u8) -> Vec<Rect> {
    let cols = width.div_ceil(TILE_SIZE);
    let mut jobs = Vec::new();
    for (row, row_plans) in plans.chunks(cols as usize).enumerate() {
        let mut col = 0;
        while col < cols {
            let plan = row_plans[col as usize];
            if matches!(plan, Plan::Skip | Plan::Video) {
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

    fn noisy(width: u32, height: u32, seed: u32) -> Vec<u8> {
        (0..width * height * 4).map(|i| (i.wrapping_mul(7).wrapping_add(seed) % 251) as u8).collect()
    }

    #[test]
    fn first_frame_sends_everything_then_only_changes() {
        let (w, h) = (200, 100); // 4x2 tiles, last column and row partial
        let mut enc = Encoder::new(Codec::Lossless, 80, None);
        let t = Instant::now();

        let (update, _) = enc.encode_frame(w, h, frame(w, h, [10, 20, 30, 255]), t);
        let area: u32 = update.rects.iter().map(|r| r.w * r.h).sum();
        assert_eq!(area, w * h);
        assert!(update.rects.iter().all(|r| r.encoding == Encoding::Solid));

        let mut next = frame(w, h, [10, 20, 30, 255]);
        let px = (70 * w as usize + 130) * 4; // inside tile (col 2, row 1)
        next[px] = 99;
        let (update, old) = enc.encode_frame(w, h, next, t);
        assert!(old.is_some());
        assert_eq!(update.rects.len(), 1);
        let r = &update.rects[0];
        assert_eq!((r.x, r.y, r.w, r.h), (128, 64, 64, 36));
        assert_eq!(r.encoding, Encoding::Lz4Rgb);

        let unchanged = enc.prev.clone();
        let (update, _) = enc.encode_frame(w, h, unchanged, t);
        assert!(update.is_empty());
    }

    #[test]
    fn auto_sends_big_changes_as_jpeg_then_refreshes_losslessly() {
        let (w, h) = (256, 128);
        let mut enc = Encoder::new(Codec::Auto, 80, None);
        let t0 = Instant::now();
        enc.encode_frame(w, h, frame(w, h, [0, 0, 0, 255]), t0);

        // Change every tile with non-solid content.
        let (update, _) = enc.encode_frame(w, h, noisy(w, h, 0), t0);
        assert!(update.video.is_none());
        assert!(!update.rects.is_empty());
        assert!(update.rects.iter().all(|r| r.encoding == Encoding::Jpeg));

        assert!(enc.refresh(t0 + Duration::from_millis(100)).is_empty());
        let refreshed = enc.refresh(t0 + LOSSLESS_REFRESH_AFTER);
        let area: u32 = refreshed.iter().map(|r| r.w * r.h).sum();
        assert_eq!(area, w * h);
        assert!(refreshed.iter().all(|r| r.encoding == Encoding::Lz4Rgb));
        assert!(enc.refresh(t0 + Duration::from_secs(5)).is_empty());
    }

    #[test]
    fn a_small_area_that_keeps_changing_goes_lossy() {
        let (w, h) = (1024, 1024); // 256 tiles: 4 changed tiles are under 2%
        let mut enc = Encoder::new(Codec::Auto, 80, None);
        let t = Instant::now();
        let base = frame(w, h, [200, 200, 200, 255]);
        enc.encode_frame(w, h, base.clone(), t);
        let with_box = |seed: u32| {
            let mut f = base.clone();
            let noise = noisy(128, 128, seed);
            for row in 0..128usize {
                let at = (row * w as usize + 256) * 4;
                f[at..at + 128 * 4].copy_from_slice(&noise[row * 128 * 4..][..128 * 4]);
            }
            f
        };
        // Once: lossless. Again straight after: animated, so lossy.
        let (first, _) = enc.encode_frame(w, h, with_box(1), t);
        assert!(first.rects.iter().all(|r| r.encoding == Encoding::Lz4Rgb));
        let (second, _) = enc.encode_frame(w, h, with_box(2), t);
        assert!(second.rects.iter().all(|r| r.encoding == Encoding::Jpeg));
        // After a pause the same change starts lossless again.
        enc.refresh(t);
        let (third, _) = enc.encode_frame(w, h, with_box(3), t);
        assert!(third.rects.iter().all(|r| r.encoding == Encoding::Lz4Rgb));
    }

    #[test]
    fn regions_cover_the_changed_blocks_of_video_tiles() {
        let (w, h) = (200, 100); // 4x2 tiles, the last column and row partial
        let all = u16::MAX;
        let p = [Plan::Video, Plan::Video, Plan::Skip, Plan::Video, Plan::Skip, Plan::Lossless, Plan::Video, Plan::Video];
        // Tile 1: only its top-left block. Tile 6: only the block at row 2, column 3.
        let blocks = [all, 1, all, all, all, all, 1 << (2 * 4 + 3), all];
        let mut r: Vec<_> = video_regions(&p, &blocks, w, h).iter().map(|r| (r.x, r.y, r.w, r.h)).collect();
        r.sort();
        assert_eq!(r, [(0, 0, 80, 16), (0, 16, 64, 48), (176, 96, 24, 4), (192, 0, 8, 96)]);
    }

    #[test]
    fn changed_blocks_are_found_inside_tiles() {
        let (w, h) = (100, 70); // 2x2 tiles, the last column and row partial
        let a = frame(w, h, [255, 255, 255, 255]);
        let mut b = a.clone();
        let mut poke = |x: usize, y: usize| b[(y * w as usize + x) * 4] = 0;
        poke(17, 0); // tile 0, block (0, 1)
        poke(63, 63); // tile 0, block (3, 3)
        poke(99, 20); // tile 1 (36 wide), block (1, 2)
        poke(64, 69); // tile 3 (6 tall), block (0, 0)
        assert_eq!(changed_blocks(&a, &b, w, h), [1 << 1 | 1 << 15, 1 << 6, 0, 1]);
        assert_eq!(changed_blocks(&a, &a, w, h), [0; 4]);
    }

    /// Text beside a moving box keeps its lossless pixels: video shows only
    /// the blocks that changed, not the whole tiles around them.
    #[test]
    #[cfg(windows)]
    fn video_regions_hug_what_moves() {
        let (w, h) = (512, 256);
        let mut enc = Encoder::new(Codec::Auto, 80, Some(VideoOptions { fps: 60, bitrate: None }));
        enc.allow_video(true);
        let t = Instant::now();
        let base = noisy(w, h, 0);
        enc.encode_frame(w, h, base.clone(), t);
        let with_box = |seed: u8| {
            let mut f = base.clone();
            for y in 40..72 {
                for x in 100..148 {
                    let i = (y * w as usize + x) * 4;
                    f[i..i + 3].copy_from_slice(&[seed, 255 - seed, seed / 2]);
                }
            }
            f
        };
        enc.encode_frame(w, h, with_box(1), t);
        let (update, _) = enc.encode_frame(w, h, with_box(2), t);
        let (_, regions) = update.video.expect("an animation goes out as video");
        let r: Vec<_> = regions.iter().map(|r| (r.x, r.y, r.w, r.h)).collect();
        // Blocks 96..160 x 32..80 hold the box at 100..148 x 40..72.
        assert_eq!(r, [(96, 32, 64, 48)]);
    }

    /// With the system's encoder (where there is one), big changes go out
    /// as video and come back losslessly once still.
    #[test]
    #[cfg(windows)]
    fn auto_sends_big_changes_as_video_where_the_viewer_decodes_it() {
        let (w, h) = (320, 192);
        let mut enc = Encoder::new(Codec::Auto, 80, Some(VideoOptions { fps: 60, bitrate: None }));
        enc.allow_video(true);
        let t0 = Instant::now();
        let (first, _) = enc.encode_frame(w, h, frame(w, h, [0, 0, 0, 255]), t0);
        assert!(first.video.is_none(), "the first frame is lossless");

        let (update, _) = enc.encode_frame(w, h, noisy(w, h, 0), t0);
        let (h264, regions) = update.video.expect("a full-screen change goes out as video");
        assert!(deskbridge_video::h264::is_keyframe(&h264), "the first video frame is a keyframe");
        let area: u32 = regions.iter().map(|r| r.w * r.h).sum();
        assert_eq!(area, w * h);
        assert!(update.rects.is_empty());

        let (update, _) = enc.encode_frame(w, h, noisy(w, h, 1), t0 + Duration::from_millis(16));
        let (h264, _) = update.video.expect("still video while it keeps moving");
        assert!(!deskbridge_video::h264::is_keyframe(&h264));

        let refreshed = enc.refresh(t0 + Duration::from_millis(16) + LOSSLESS_REFRESH_AFTER);
        let area: u32 = refreshed.iter().map(|r| r.w * r.h).sum();
        assert_eq!(area, w * h, "every video tile is resent losslessly");

        // After the viewer asks for everything, video starts from a keyframe again.
        enc.request_full();
        let (full, _) = enc.encode_frame(w, h, noisy(w, h, 2), t0 + Duration::from_secs(1));
        assert!(full.video.is_none());
        let (update, _) = enc.encode_frame(w, h, noisy(w, h, 3), t0 + Duration::from_secs(1));
        assert!(deskbridge_video::h264::is_keyframe(&update.video.unwrap().0));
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
