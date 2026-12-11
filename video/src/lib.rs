//! H.264 video for DeskBridge.
//!
//! The host turns frames where much of the screen moves (scrolling, video,
//! dragged windows) into H.264 with the system's encoder: VideoToolbox on a
//! Mac (hardware), Media Foundation on Windows. The viewer decodes them with
//! Media Foundation. Both ends use the color conversion here, so they agree
//! on colors whatever a codec assumes.
//!
//! Access units travel as Annex B byte streams, and every keyframe carries
//! its parameter sets, so a decoder can start from any keyframe.

mod color;
pub mod h264;
#[doc(hidden)]
pub mod testing;

#[cfg(target_os = "macos")]
mod vt;
#[cfg(windows)]
mod mf;

use anyhow::Result;

pub use color::{even_size, nv12_row_to_xrgb, rgba_to_nv12};

/// One decoded picture in NV12, borrowed from the decoder.
pub struct Picture<'a> {
    /// The decoded size, which can be a little larger than the encoded frame
    /// (decoders round up to whole macroblocks).
    pub width: u32,
    pub height: u32,
    pub y: &'a [u8],
    pub y_stride: usize,
    pub uv: &'a [u8],
    pub uv_stride: usize,
}

/// How to encode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    /// The highest frame rate frames will arrive at.
    pub fps: u32,
    /// Target bits per second.
    pub bitrate: u32,
}

impl Settings {
    /// Enough bits to keep text readable while a `width` x `height` screen
    /// scrolls at `fps`: 0.15 bit per pixel per frame, so 53 Mbit/s for a
    /// Retina MacBook screen at 60 frames per second, and 13 Mbit/s at its
    /// point size. Video only flows while the screen moves.
    pub fn default_bitrate(width: u32, height: u32, fps: u32) -> u32 {
        let bits = f64::from(width) * f64::from(height) * f64::from(fps) * 0.15;
        bits.clamp(10e6, 100e6) as u32
    }
}

/// The system's H.264 encoder for frames of one size.
pub struct Encoder {
    inner: platform::Encoder,
    width: u32,
    height: u32,
}

impl Encoder {
    pub fn new(width: u32, height: u32, settings: Settings) -> Result<Self> {
        anyhow::ensure!(width >= 16 && height >= 16, "a {width}x{height} frame is too small for video");
        Ok(Self { inner: platform::Encoder::new(width, height, settings)?, width, height })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Which encoder this is, for the log.
    pub fn name(&self) -> &str {
        self.inner.name()
    }

    /// Encode an RGBA frame of this encoder's size into one Annex B access
    /// unit. `None` when the encoder dropped the frame.
    pub fn encode(&mut self, rgba: &[u8], keyframe: bool) -> Result<Option<Vec<u8>>> {
        anyhow::ensure!(
            rgba.len() == self.width as usize * self.height as usize * 4,
            "the frame is not {}x{} RGBA",
            self.width,
            self.height
        );
        self.inner.encode(rgba, keyframe)
    }
}

/// The system's H.264 decoder.
pub struct Decoder {
    inner: platform::Decoder,
}

impl Decoder {
    /// Fails where this system has no H.264 decoder.
    pub fn new() -> Result<Self> {
        Ok(Self { inner: platform::Decoder::new()? })
    }

    /// Which decoder this is, for the log.
    pub fn name(&self) -> &str {
        self.inner.name()
    }

    /// Decode one Annex B access unit and pass the picture to `show`.
    /// Returns whether a picture came out.
    pub fn decode(&mut self, h264: &[u8], show: impl FnOnce(&Picture<'_>)) -> Result<bool> {
        self.inner.decode(h264, show)
    }
}

#[cfg(windows)]
use mf as platform;

#[cfg(target_os = "macos")]
mod platform {
    pub use crate::vt::Encoder;
    pub use crate::unsupported::Decoder;
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    pub use crate::unsupported::{Decoder, Encoder};
}

/// Stand-ins that report what this system lacks. Each system uses some.
#[allow(dead_code)]
mod unsupported {
    use anyhow::{Result, bail};

    use crate::{Picture, Settings};

    pub struct Encoder;

    impl Encoder {
        pub fn new(_width: u32, _height: u32, _settings: Settings) -> Result<Self> {
            bail!("H.264 encoding is not built for this system")
        }

        pub fn name(&self) -> &str {
            "none"
        }

        pub fn encode(&mut self, _rgba: &[u8], _keyframe: bool) -> Result<Option<Vec<u8>>> {
            bail!("H.264 encoding is not built for this system")
        }
    }

    pub struct Decoder;

    impl Decoder {
        pub fn new() -> Result<Self> {
            bail!("H.264 decoding is not built for this system yet")
        }

        pub fn name(&self) -> &str {
            "none"
        }

        pub fn decode(&mut self, _h264: &[u8], _show: impl FnOnce(&Picture<'_>)) -> Result<bool> {
            bail!("H.264 decoding is not built for this system yet")
        }
    }
}

/// The system's encoder, as the host uses it (on macOS this is the
/// VideoToolbox encoder, which CI runs on every push).
#[cfg(all(test, any(windows, target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn the_system_encoder_makes_a_stream_a_decoder_can_join() {
        let (w, h) = (320, 180);
        let settings = Settings { fps: 60, bitrate: Settings::default_bitrate(w, h, 60) };
        let mut encoder = Encoder::new(w, h, settings).expect("the system has an H.264 encoder");
        eprintln!("encoding with {}", encoder.name());
        assert!(encoder.encode(&[0; 4], false).is_err(), "a buffer of the wrong size is refused");

        let page = testing::desktop_page(w, h * 2, 1);
        let mut frames = 0;
        for i in 0..8u32 {
            let top = (i * 10 * w * 4) as usize;
            let rgba = &page[top..top + (w * h * 4) as usize];
            let keyframe = i == 0 || i == 5;
            let Some(au) = encoder.encode(rgba, keyframe).unwrap() else { continue };
            frames += 1;
            assert!(au.starts_with(&[0, 0, 0, 1]) || au.starts_with(&[0, 0, 1]), "Annex B start code");
            assert!(h264::nal_units(&au).count() > 0);
            if keyframe {
                assert!(h264::is_keyframe(&au), "frame {i} was asked to be a keyframe");
                assert!(h264::has_parameter_sets(&au), "keyframe {i} carries SPS and PPS");
            } else {
                assert!(!h264::is_keyframe(&au), "frame {i} is not a keyframe");
            }
        }
        assert!(frames >= 6, "only {frames} of 8 frames came out");
    }
}
