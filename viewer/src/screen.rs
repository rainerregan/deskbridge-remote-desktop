//! The viewer's copy of the host screen, and decoding of the host's updates.

use std::sync::Mutex;

use anyhow::{Context, Result, ensure};
use deskbridge_protocol::{Encoding, FrameUpdate, Rect, Region, TILE_SIZE, VideoFrame};
use deskbridge_video::{Picture, h264, nv12_row_to_xrgb};
use rayon::prelude::*;
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

pub struct Screen {
    pub width: u32,
    pub height: u32,
    /// One `0x00RRGGBB` value per pixel, row-major: the layout softbuffer presents.
    pub pixels: Vec<u32>,
    /// Bumped on every change, so the renderer knows when to rescale.
    pub generation: u64,
}

pub enum Decoded {
    Fill(u32),
    Pixels(Vec<u32>),
}

impl Screen {
    pub fn new() -> Self {
        Self { width: 0, height: 0, pixels: Vec::new(), generation: 0 }
    }

    pub fn apply(&mut self, update: &FrameUpdate, decoded: Vec<Decoded>) {
        if update.width != self.width || update.height != self.height {
            self.width = update.width;
            self.height = update.height;
            self.pixels = vec![0; update.width as usize * update.height as usize];
        }
        for (rect, data) in update.rects.iter().zip(decoded) {
            for row in 0..rect.h as usize {
                let start = (rect.y as usize + row) * self.width as usize + rect.x as usize;
                let dst = &mut self.pixels[start..start + rect.w as usize];
                match &data {
                    Decoded::Fill(color) => dst.fill(*color),
                    Decoded::Pixels(px) => dst.copy_from_slice(&px[row * rect.w as usize..][..rect.w as usize]),
                }
            }
        }
        self.generation += 1;
    }

    /// Packed RGB bytes, for saving a snapshot.
    pub fn to_rgb(&self) -> Vec<u8> {
        self.pixels.iter().flat_map(|&p| [(p >> 16) as u8, (p >> 8) as u8, p as u8]).collect()
    }
}

/// Decode an update off-lock, then copy it in. Returns false if the update
/// was corrupt, in which case the caller should ask for a full frame.
pub fn apply_update(screen: &Mutex<Screen>, update: &FrameUpdate) -> bool {
    let decoded: Result<Vec<Decoded>> = update
        .rects
        .par_iter()
        .map(|r| decode_rect(r, update.width, update.height))
        .collect();
    match decoded {
        Ok(decoded) => {
            screen.lock().unwrap().apply(update, decoded);
            true
        }
        Err(e) => {
            log::warn!("dropping a corrupt update: {e:#}");
            false
        }
    }
}

fn decode_rect(r: &Rect, width: u32, height: u32) -> Result<Decoded> {
    ensure!(
        r.w > 0
            && r.h > 0
            && u64::from(r.x) + u64::from(r.w) <= u64::from(width)
            && u64::from(r.y) + u64::from(r.h) <= u64::from(height),
        "rect {}x{} at {},{} is outside the {width}x{height} screen",
        r.w,
        r.h,
        r.x,
        r.y
    );
    let pixels = r.w as usize * r.h as usize;
    match r.encoding {
        Encoding::Solid => {
            let rgb: &[u8; 3] = r.data.as_slice().try_into().context("solid rect needs 3 bytes")?;
            Ok(Decoded::Fill(pack(rgb)))
        }
        Encoding::Lz4Rgb => {
            let mut rgb = vec![0u8; pixels * 3];
            let written = lz4_flex::block::decompress_into(&r.data, &mut rgb).context("bad LZ4 data")?;
            ensure!(written == rgb.len(), "LZ4 rect decoded to {written} bytes, expected {}", rgb.len());
            Ok(Decoded::Pixels(rgb.as_chunks::<3>().0.iter().map(pack).collect()))
        }
        Encoding::Jpeg => {
            let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
            let mut decoder = JpegDecoder::new_with_options(ZCursor::new(&r.data), options);
            let rgb = decoder.decode().map_err(|e| anyhow::anyhow!("bad JPEG: {e:?}"))?;
            ensure!(rgb.len() == pixels * 3, "JPEG rect has the wrong size");
            Ok(Decoded::Pixels(rgb.as_chunks::<3>().0.iter().map(pack).collect()))
        }
    }
}

fn pack(rgb: &[u8; 3]) -> u32 {
    (u32::from(rgb[0]) << 16) | (u32::from(rgb[1]) << 8) | u32::from(rgb[2])
}

/// Decodes the host's H.264 video. One per connection: each host session
/// starts a fresh stream.
pub struct Video {
    decoder: Option<deskbridge_video::Decoder>,
    /// After a decoding error, frames are skipped until the next keyframe.
    waiting_for_keyframe: bool,
}

impl Video {
    /// Start the system's decoder, if it has one.
    pub fn start() -> Self {
        let decoder = deskbridge_video::Decoder::new()
            .map_err(|e| log::info!("no video decoding here, the host will send JPEG instead: {e:#}"))
            .ok();
        if let Some(d) = &decoder {
            log::debug!("video decoding with {}", d.name());
        }
        Self { decoder, waiting_for_keyframe: false }
    }

    pub fn supported(&self) -> bool {
        self.decoder.is_some()
    }

    /// Decode a video frame and copy its regions to the screen. Returns
    /// false if that failed, in which case the caller should ask for a full
    /// frame (and, if [`Self::supported`] turned false, say so).
    pub fn apply(&mut self, screen: &Mutex<Screen>, frame: &VideoFrame) -> bool {
        match self.try_apply(screen, frame) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("dropping a video frame: {e:#}");
                // Start over: the host resends every pixel, then video from a keyframe.
                self.decoder = deskbridge_video::Decoder::new().ok();
                self.waiting_for_keyframe = true;
                false
            }
        }
    }

    fn try_apply(&mut self, screen: &Mutex<Screen>, frame: &VideoFrame) -> Result<()> {
        let decoder = self.decoder.as_mut().context("this viewer cannot decode video")?;
        for r in &frame.regions {
            ensure!(
                r.w > 0
                    && r.h > 0
                    && u64::from(r.x) + u64::from(r.w) <= u64::from(frame.width)
                    && u64::from(r.y) + u64::from(r.h) <= u64::from(frame.height),
                "region {}x{} at {},{} is outside the {}x{} screen",
                r.w,
                r.h,
                r.x,
                r.y,
                frame.width,
                frame.height
            );
        }
        if self.waiting_for_keyframe {
            if !h264::is_keyframe(&frame.h264) {
                return Ok(()); // the full frame already asked for covers it
            }
            self.waiting_for_keyframe = false;
        }
        let mut copied = Ok(());
        let shown = decoder.decode(&frame.h264, |picture| copied = copy_regions(screen, frame, picture))?;
        ensure!(shown, "the decoder kept the frame back");
        copied
    }
}

/// Copy the regions of a decoded picture to the screen, one band of tile
/// rows per thread.
fn copy_regions(screen: &Mutex<Screen>, frame: &VideoFrame, picture: &Picture<'_>) -> Result<()> {
    ensure!(
        picture.width >= frame.width && picture.height >= frame.height,
        "the decoded picture is {}x{}, smaller than the {}x{} screen",
        picture.width,
        picture.height,
        frame.width,
        frame.height
    );
    let mut screen = screen.lock().unwrap();
    ensure!(
        (screen.width, screen.height) == (frame.width, frame.height),
        "video for a {}x{} screen arrived while showing {}x{}",
        frame.width,
        frame.height,
        screen.width,
        screen.height
    );
    let width = screen.width as usize;
    let band = TILE_SIZE as usize;
    screen.pixels.par_chunks_mut(width * band).enumerate().for_each(|(i, rows)| {
        let (top, bottom) = (i * band, i * band + rows.len() / width);
        for &Region { x, y, w, h } in &frame.regions {
            for row in (y as usize).max(top)..((y + h) as usize).min(bottom) {
                let line = &mut rows[(row - top) * width + x as usize..][..w as usize];
                nv12_row_to_xrgb(picture, row, x as usize, line);
            }
        }
    });
    screen.generation += 1;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_solid_and_lossless_rects() {
        let rgb: Vec<u8> = (0..2 * 2 * 3).map(|i| i as u8 * 10).collect();
        let update = FrameUpdate {
            seq: 1,
            width: 4,
            height: 2,
            rects: vec![
                Rect { x: 0, y: 0, w: 2, h: 2, encoding: Encoding::Solid, data: vec![1, 2, 3] },
                Rect {
                    x: 2,
                    y: 0,
                    w: 2,
                    h: 2,
                    encoding: Encoding::Lz4Rgb,
                    data: lz4_flex::block::compress(&rgb),
                },
            ],
        };
        let screen = Mutex::new(Screen::new());
        assert!(apply_update(&screen, &update));
        let s = screen.lock().unwrap();
        assert_eq!(s.pixels[0], 0x010203);
        assert_eq!(s.pixels[5], 0x010203);
        assert_eq!(s.pixels[2], pack(&[rgb[0], rgb[1], rgb[2]]));
        assert_eq!(s.pixels[7], pack(&[rgb[9], rgb[10], rgb[11]]));
    }

    #[test]
    fn rejects_rects_outside_the_screen() {
        let update = FrameUpdate {
            seq: 1,
            width: 4,
            height: 2,
            rects: vec![Rect { x: 3, y: 0, w: 2, h: 1, encoding: Encoding::Solid, data: vec![0; 3] }],
        };
        assert!(!apply_update(&Mutex::new(Screen::new()), &update));
    }

    /// Video changes only its regions; the rest keeps its lossless pixels.
    #[test]
    #[cfg(windows)]
    fn video_shows_only_its_regions() {
        use deskbridge_video::{Encoder, Settings};
        let (w, h) = (256u32, 192u32);
        let screen = Mutex::new(Screen::new());
        // What a host sends first: every pixel, losslessly.
        let grey = [90u8, 90, 90];
        let first = FrameUpdate {
            seq: 1,
            width: w,
            height: h,
            rects: vec![Rect { x: 0, y: 0, w, h, encoding: Encoding::Solid, data: grey.to_vec() }],
        };
        assert!(apply_update(&screen, &first));

        let mut encoder = Encoder::new(w, h, Settings { fps: 60, bitrate: 10_000_000 }).unwrap();
        let mut video = Video::start();
        assert!(video.supported());
        let orange = [255u8, 128, 0, 255].repeat((w * h) as usize);
        let h264 = encoder.encode(&orange, true).unwrap().unwrap();
        let region = Region { x: 64, y: 64, w: 128, h: 64 };
        let frame = VideoFrame { seq: 2, width: w, height: h, h264, regions: vec![region] };
        assert!(video.apply(&screen, &frame));

        let s = screen.lock().unwrap();
        let at = |x: u32, y: u32| s.pixels[(y * w + x) as usize];
        assert_eq!(at(10, 10), pack(&grey), "outside the region stays as it was");
        assert_eq!(at(63, 100), pack(&grey));
        let [r, g, b] = [(at(100, 100) >> 16) & 255, (at(100, 100) >> 8) & 255, at(100, 100) & 255];
        assert!(r > 245 && (118..=138).contains(&g) && b < 10, "inside shows the video: {r},{g},{b}");
    }

    #[test]
    #[cfg(windows)]
    fn a_bad_video_frame_asks_for_everything_and_waits_for_a_keyframe() {
        let screen = Mutex::new(Screen::new());
        let mut video = Video::start();
        let garbage = VideoFrame { seq: 1, width: 64, height: 64, h264: vec![0, 0, 1, 0x41, 1, 2, 3], regions: vec![] };
        assert!(!video.apply(&screen, &garbage));
        assert!(video.supported(), "the decoder was started again");
        // A frame that isn't a keyframe is skipped quietly until one comes.
        assert!(video.apply(&screen, &garbage));
        let outside = VideoFrame {
            regions: vec![Region { x: 60, y: 0, w: 8, h: 8 }],
            ..garbage
        };
        assert!(!video.apply(&screen, &outside), "regions outside the screen are refused");
    }
}
