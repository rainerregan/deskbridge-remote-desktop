//! The viewer's copy of the host screen, and decoding of the host's updates.

use std::sync::Mutex;

use anyhow::{Context, Result, ensure};
use deskbridge_protocol::{Encoding, FrameUpdate, Rect};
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
}
