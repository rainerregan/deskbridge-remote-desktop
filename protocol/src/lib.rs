//! Wire protocol shared by the DeskBridge host (the machine being controlled)
//! and viewer (the machine you sit at).
//!
//! Every message is a little-endian `u32` byte length followed by a
//! [postcard]-encoded message. The handshake is in the clear ([`write_msg`],
//! [`read_msg`]); everything after it is encrypted ([`secure`]).
//!
//! Session outline:
//! 1. Host sends [`HostHandshake::Challenge`]: its half of a SPAKE2 key exchange.
//! 2. Viewer answers [`ViewerHandshake::Hello`]: its half, plus a proof that it
//!    derived the same key (so it knows the password).
//! 3. Host checks the proof and sends [`HostHandshake::Accepted`] with its own
//!    proof, or [`HostHandshake::Refused`] and closes.
//! 4. Encrypted from here on. The viewer sends [`ViewerMsg::Start`], naming
//!    the display it wants. The host answers [`HostMsg::Welcome`], or
//!    [`HostMsg::Refused`] and closes. It then streams [`HostMsg::Frame`];
//!    the viewer acks each one with [`ViewerMsg::Ack`] and sends
//!    [`ViewerMsg::Input`] as the user interacts. A host serves one viewer
//!    per display at a time; another viewer for the same display waits.
//! 5. Either side sends `Clipboard` whenever its clipboard changes.
//! 6. After [`ViewerMsg::SetAudio`] the host streams [`HostMsg::Audio`].
//! 7. Files travel either way as [`FileMsg`]s, always started by the viewer.
//! 8. The viewer sends [`ViewerMsg::Ping`] every [`PING_INTERVAL`], and the
//!    host answers each with [`HostMsg::Pong`]. A side that hears nothing for
//!    [`PEER_TIMEOUT`] treats the connection as lost.
//! 9. The viewer sends [`ViewerMsg::Viewport`] when its window size settles,
//!    so the host can pick a capture resolution.
//! 10. A viewer that can decode H.264 says so with [`ViewerMsg::VideoSupport`].
//!     The host may then send big or animated changes as [`HostMsg::Video`],
//!     acked like frames and numbered in the same sequence. A video frame
//!     and the tiles sent with it from the same capture share a number.
//! 11. A viewer that only wants to know what the host has sends
//!     [`ViewerMsg::ListDisplays`] in place of `Start`. The host answers
//!     [`HostMsg::Displays`] and hangs up. Before any of this, a viewer can
//!     look for hosts on the network: see [`discovery`].

use std::io::{self, Read, Write};
use std::time::Duration;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub mod conf;
pub mod discovery;
pub mod hid;
pub mod icon;
pub mod secure;

pub const PROTOCOL_VERSION: u32 = 9;
pub const DEFAULT_PORT: u16 = 5960;

/// How often the viewer pings the host.
pub const PING_INTERVAL: Duration = Duration::from_secs(1);

/// Silence after which either side gives a connection up. Without it, a
/// machine that sleeps or leaves the network goes unnoticed until TCP
/// gives up, which takes far longer.
pub const PEER_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a host keeps a viewer waiting for a display that has a viewer
/// already, before it turns the newcomer away. A little longer than
/// [`PEER_TIMEOUT`], so a viewer that lost its connection and comes back
/// gets its display again once the host has given the old connection up.
pub const DISPLAY_WAIT: Duration = Duration::from_secs(PEER_TIMEOUT.as_secs() + 2);

/// Side length of the square tiles the host diffs the screen in.
pub const TILE_SIZE: u32 = 64;

/// Upper bound on one message, so a bad peer cannot make us allocate gigabytes.
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024 * 1024;

/// Unencrypted messages from the host that set up a session.
///
/// Keep `Challenge` first with `version` as its first field, followed by
/// 32 bytes, and `Refused` third: viewers from older versions can then still
/// read the version and say what's wrong.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum HostHandshake {
    /// `spake` is the host's half of the key exchange ([`secure::KeyExchange`]).
    Challenge { version: u32, spake: [u8; 32] },
    /// The viewer's proof checked out. `proof` is the host's own.
    Accepted { proof: [u8; 32] },
    /// The host closes the connection after sending this.
    Refused { reason: String },
}

/// The viewer's unencrypted reply to [`HostHandshake::Challenge`].
#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum ViewerHandshake {
    Hello { version: u32, spake: [u8; 32], proof: [u8; 32] },
}

/// Encrypted messages from the host.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum HostMsg {
    /// The answer to [`ViewerMsg::Start`]: `display` is the one this
    /// session shows, `displays` everything the host could show.
    Welcome { host_name: String, host_os: String, display: u32, displays: Vec<DisplayInfo> },
    Frame(FrameUpdate),
    /// The host's clipboard changed.
    Clipboard(ClipboardData),
    /// The next slice of the host's sound output.
    Audio(AudioChunk),
    Files(FileMsg),
    /// The answer to [`ViewerMsg::Ping`], echoing its `sent_us`.
    Pong { sent_us: u64 },
    Video(VideoFrame),
    /// Instead of [`HostMsg::Welcome`]: the host will not serve this
    /// session. `try_again` tells a display that has a viewer already,
    /// which can change, from a request that can never work, such as a
    /// display the host does not have.
    Refused { reason: String, try_again: bool },
    /// The answer to [`ViewerMsg::ListDisplays`]: `default` is the display
    /// a viewer gets when it asks for none.
    Displays { host_name: String, host_os: String, default: u32, displays: Vec<DisplayInfo> },
}

/// One of the host's displays, as `deskbridge-host --list-displays` numbers them.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DisplayInfo {
    pub index: u32,
    pub name: String,
    /// The size in points (pixels on anything but a Retina display).
    pub width: u32,
    pub height: u32,
    /// The most pixels the host sends of it: twice the points each way on a
    /// Retina display, unless the host only sends points. A viewer sizes its
    /// window by this.
    pub pixel_width: u32,
    pub pixel_height: u32,
    /// The host's main display.
    pub main: bool,
}

/// Encrypted messages from the viewer.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum ViewerMsg {
    /// The viewer has decoded and stored frame `seq`.
    Ack { seq: u64 },
    Input(InputEvent),
    /// Ask the host to resend every pixel (for example after a decode error).
    RequestFullFrame,
    /// The viewer's clipboard changed.
    Clipboard(ClipboardData),
    /// Start or stop sending the host's sound.
    SetAudio { enabled: bool },
    Files(FileMsg),
    /// Proves the viewer is still there. `sent_us` is the viewer's own clock
    /// in microseconds; the host echoes it so the viewer can time the trip.
    Ping { sent_us: u64 },
    /// The viewer's window is `width` x `height` pixels.
    Viewport { width: u32, height: u32 },
    /// Whether the viewer can decode [`HostMsg::Video`]. Without this the
    /// host sends only [`HostMsg::Frame`].
    VideoSupport { h264: bool },
    /// The first message of every session. `display` picks one of the
    /// host's displays by index; `None` leaves the choice to the host.
    /// `clipboard` and `files` say whether this viewer takes part in
    /// clipboard sharing and file transfer: a second window onto the same
    /// host leaves them to the first.
    Start { display: Option<u32>, clipboard: bool, files: bool },
    /// In place of [`ViewerMsg::Start`]: ask which displays the host has,
    /// without showing any. It needs the password like everything else, so
    /// it also tells a viewer whether its password is right.
    ListDisplays,
}

/// File transfer, in either direction. The viewer starts every transfer:
/// it sends files ([`FileMsg::Start`]) or asks for the files copied on the
/// host ([`FileMsg::Request`]). So the viewer picks every `id`, and the host
/// can't send files the viewer didn't ask for.
///
/// A transfer is `Start`, then each `Folder` and `File` (a file's contents
/// follow in `Data` chunks), then `Finish`. The receiver confirms progress
/// with `Received`, and ends it with `Saved` or `Cancel`. Paths are lists of
/// names relative to the transfer, so neither side's separators matter.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum FileMsg {
    /// Viewer to host: send the files copied on the host, as transfer `id`.
    Request { id: u32 },
    /// `items` top-level files and folders, `files` files in all, `bytes` in all.
    Start { id: u32, items: u32, files: u64, bytes: u64 },
    Folder { id: u32, path: Vec<String> },
    /// `modified` is in milliseconds since 1970.
    File { id: u32, path: Vec<String>, size: u64, modified: Option<u64> },
    Data { id: u32, bytes: Vec<u8> },
    /// Everything was sent.
    Finish { id: u32 },
    /// Receiver to sender: bytes written so far, for flow control.
    Received { id: u32, bytes: u64 },
    /// Receiver to sender: saved in `folder` under `names` (the top-level
    /// items, renamed where the name was taken).
    Saved { id: u32, folder: String, names: Vec<String> },
    /// Either way: the transfer stopped, and the receiver kept nothing.
    Cancel { id: u32, reason: String },
}

/// Stereo sound as 16-bit PCM: left and right samples alternate, each a
/// little-endian `i16`. About 1.5 Mbit/s at 48 kHz.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct AudioChunk {
    pub sample_rate: u32,
    pub pcm: Vec<u8>,
}

impl AudioChunk {
    /// Build a chunk from stereo frames of `-1.0..=1.0` samples (louder is clipped).
    pub fn from_frames(sample_rate: u32, frames: impl Iterator<Item = [f32; 2]>) -> Self {
        let mut pcm = Vec::with_capacity(frames.size_hint().0 * 4);
        for [left, right] in frames {
            for sample in [left, right] {
                let value = (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
                pcm.extend_from_slice(&value.to_le_bytes());
            }
        }
        Self { sample_rate, pcm }
    }

    /// Build a chunk from interleaved samples with any number of channels:
    /// mono is copied to both sides, and only the front left and right of
    /// surround sound are kept.
    pub fn from_interleaved(sample_rate: u32, channels: usize, samples: &[f32]) -> Self {
        let frames = samples.chunks_exact(channels.max(1)).map(|frame| match frame {
            [mono] => [*mono, *mono],
            [left, right, ..] => [*left, *right],
            [] => [0.0, 0.0],
        });
        Self::from_frames(sample_rate, frames)
    }

    /// The stereo frames, as `-1.0..1.0` samples.
    pub fn frames(&self) -> impl ExactSizeIterator<Item = [f32; 2]> + '_ {
        let sample = |lo: u8, hi: u8| f32::from(i16::from_le_bytes([lo, hi])) / f32::from(i16::MAX);
        self.pcm.as_chunks::<4>().0.iter().map(move |&[a, b, c, d]| [sample(a, b), sample(c, d)])
    }

    pub fn frame_count(&self) -> usize {
        self.pcm.len() / 4
    }
}

/// Clipboard contents copied from one machine to the other.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
pub enum ClipboardData {
    Text(String),
    /// An RGBA image, LZ4 block-compressed; `width * height * 4` bytes once
    /// decompressed.
    Image { width: u32, height: u32, rgba_lz4: Vec<u8> },
}

/// Changed regions of the host screen. `width`/`height` are the full frame
/// size; when they change the host sends every pixel again.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FrameUpdate {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub rects: Vec<Rect>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub encoding: Encoding,
    pub data: Vec<u8>,
}

/// The whole screen as one H.264 access unit (Annex B; keyframes carry
/// their SPS and PPS). The viewer decodes every one, in order, but copies
/// only `regions` to its screen: everything else already shows what the
/// host has, often sharper than this frame would.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct VideoFrame {
    pub seq: u64,
    /// The screen size, as in [`FrameUpdate`]. The host sends a [`FrameUpdate`]
    /// of every pixel before video at a new size.
    pub width: u32,
    pub height: u32,
    pub h264: Vec<u8>,
    pub regions: Vec<Region>,
}

/// A rectangle of the screen, in pixels.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Encoding {
    /// `data` is `[r, g, b]`: the whole rect is one colour.
    Solid,
    /// `data` is LZ4 block-compressed packed RGB (3 bytes per pixel, row-major).
    Lz4Rgb,
    /// `data` is a baseline JPEG of the rect.
    Jpeg,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum InputEvent {
    /// Pointer position as a fraction (0.0..=1.0) of the shared display.
    MouseMove { x: f32, y: f32 },
    MouseButton { button: MouseButton, pressed: bool },
    /// Scroll in wheel notches ("lines"). Positive `dy` scrolls up, positive
    /// `dx` scrolls left: the content moves right/down, as in winit.
    Scroll { dx: f32, dy: f32 },
    /// A physical key, identified by its USB HID usage ID (page 0x07).
    Key { usage: u16, pressed: bool },
    /// The viewer lost focus: release every key and button still held.
    ReleaseAll,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Write one length-prefixed message. Does not flush.
pub fn write_msg<W: Write, T: Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    let bytes = postcard::to_allocvec(msg).map_err(io::Error::other)?;
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(io::Error::other("message too large"));
    }
    w.write_all(&(bytes.len() as u32).to_le_bytes())?;
    w.write_all(&bytes)
}

/// Read one length-prefixed message, reusing `buf` for the payload.
pub fn read_msg<R: Read, T: DeserializeOwned>(r: &mut R, buf: &mut Vec<u8>) -> io::Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("peer sent a {len}-byte message, over the limit"),
        ));
    }
    buf.resize(len, 0);
    r.read_exact(buf)?;
    postcard::from_bytes(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_viewers_can_still_read_the_version() {
        // What protocol 1 and 2 viewers expect as the first message.
        #[derive(Deserialize)]
        enum OldHostMsg {
            Challenge { version: u32, nonce: [u8; 32] },
            _Welcome,
            AuthFailed { reason: String },
        }
        let mut wire = Vec::new();
        write_msg(&mut wire, &HostHandshake::Challenge { version: PROTOCOL_VERSION, spake: [5; 32] }).unwrap();
        write_msg(&mut wire, &HostHandshake::Refused { reason: "no".into() }).unwrap();
        let (mut r, mut buf) = (wire.as_slice(), Vec::new());
        let OldHostMsg::Challenge { version, nonce } = read_msg(&mut r, &mut buf).unwrap() else { panic!() };
        assert_eq!((version, nonce), (PROTOCOL_VERSION, [5; 32]));
        let OldHostMsg::AuthFailed { reason } = read_msg(&mut r, &mut buf).unwrap() else { panic!() };
        assert_eq!(reason, "no");
    }

    #[test]
    fn audio_converts_channels_and_round_trips() {
        let stereo = AudioChunk::from_interleaved(48_000, 2, &[0.5, -0.5, 1.0, -1.0]);
        assert_eq!(stereo.frame_count(), 2);
        let frames: Vec<_> = stereo.frames().collect();
        assert!((frames[0][0] - 0.5).abs() < 1e-4 && (frames[0][1] + 0.5).abs() < 1e-4);
        assert_eq!(frames[1], [1.0, -1.0]);

        let mono = AudioChunk::from_interleaved(44_100, 1, &[0.25]);
        let [l, r] = mono.frames().next().unwrap();
        assert_eq!(l, r);

        // 5.1: front left/right are kept, the rest dropped; an incomplete frame is ignored.
        let surround = AudioChunk::from_interleaved(48_000, 6, &[0.1, 0.2, 0.9, 0.9, 0.9, 0.9, 0.7]);
        assert_eq!(surround.frame_count(), 1);
        let [l, r] = surround.frames().next().unwrap();
        assert!((l - 0.1).abs() < 1e-4 && (r - 0.2).abs() < 1e-4);

        let loud = AudioChunk::from_frames(48_000, [[3.0, -3.0]].into_iter());
        assert_eq!(loud.frames().next().unwrap(), [1.0, -1.0], "out-of-range samples are clipped");
    }

    #[test]
    fn messages_round_trip() {
        let msg = HostMsg::Frame(FrameUpdate {
            seq: 7,
            width: 100,
            height: 50,
            rects: vec![Rect {
                x: 0,
                y: 64,
                w: 64,
                h: 32,
                encoding: Encoding::Lz4Rgb,
                data: vec![1, 2, 3],
            }],
        });
        let mut wire = Vec::new();
        write_msg(&mut wire, &msg).unwrap();
        let mut buf = Vec::new();
        let back: HostMsg = read_msg(&mut wire.as_slice(), &mut buf).unwrap();
        let HostMsg::Frame(f) = back else { panic!("wrong variant") };
        assert_eq!((f.seq, f.width, f.rects[0].y, f.rects[0].data.len()), (7, 100, 64, 3));

        let file = FileMsg::File { id: 3, path: vec!["a b".into(), "ü.txt".into()], size: 9, modified: Some(1) };
        wire.clear();
        write_msg(&mut wire, &ViewerMsg::Files(file.clone())).unwrap();
        let ViewerMsg::Files(back) = read_msg(&mut wire.as_slice(), &mut buf).unwrap() else { panic!() };
        assert_eq!(back, file);

        wire.clear();
        write_msg(&mut wire, &ViewerMsg::Viewport { width: 2560, height: 1440 }).unwrap();
        write_msg(&mut wire, &HostMsg::Pong { sent_us: 123_456 }).unwrap();
        let mut r = wire.as_slice();
        let ViewerMsg::Viewport { width, height } = read_msg(&mut r, &mut buf).unwrap() else { panic!() };
        assert_eq!((width, height), (2560, 1440));
        let HostMsg::Pong { sent_us } = read_msg(&mut r, &mut buf).unwrap() else { panic!() };
        assert_eq!(sent_us, 123_456);

        wire.clear();
        let region = Region { x: 64, y: 128, w: 640, h: 64 };
        let video = VideoFrame { seq: 9, width: 3024, height: 1964, h264: vec![0, 0, 0, 1, 0x65], regions: vec![region] };
        write_msg(&mut wire, &HostMsg::Video(video)).unwrap();
        write_msg(&mut wire, &ViewerMsg::VideoSupport { h264: true }).unwrap();
        let mut r = wire.as_slice();
        let HostMsg::Video(v) = read_msg(&mut r, &mut buf).unwrap() else { panic!() };
        assert_eq!((v.seq, v.width, v.h264.len(), v.regions[0]), (9, 3024, 5, region));
        let ViewerMsg::VideoSupport { h264 } = read_msg(&mut r, &mut buf).unwrap() else { panic!() };
        assert!(h264);

        wire.clear();
        let second = DisplayInfo {
            index: 1,
            name: "DeskBridge".into(),
            width: 2560,
            height: 1440,
            pixel_width: 2560,
            pixel_height: 1440,
            main: false,
        };
        write_msg(&mut wire, &ViewerMsg::Start { display: Some(1), clipboard: false, files: true }).unwrap();
        let welcome =
            HostMsg::Welcome { host_name: "mac".into(), host_os: "macos".into(), display: 1, displays: vec![second.clone()] };
        write_msg(&mut wire, &welcome).unwrap();
        write_msg(&mut wire, &HostMsg::Refused { reason: "there is no display 4".into(), try_again: false }).unwrap();
        let mut r = wire.as_slice();
        let ViewerMsg::Start { display, clipboard, files } = read_msg(&mut r, &mut buf).unwrap() else { panic!() };
        assert_eq!((display, clipboard, files), (Some(1), false, true));
        let HostMsg::Welcome { display, displays, .. } = read_msg(&mut r, &mut buf).unwrap() else { panic!() };
        assert_eq!((display, displays), (1, vec![second]));
        let HostMsg::Refused { reason, try_again } = read_msg(&mut r, &mut buf).unwrap() else { panic!() };
        assert_eq!((reason.as_str(), try_again), ("there is no display 4", false));

        wire.clear();
        let only = DisplayInfo {
            index: 0,
            name: "Built-in".into(),
            width: 1512,
            height: 982,
            pixel_width: 3024,
            pixel_height: 1964,
            main: true,
        };
        write_msg(&mut wire, &ViewerMsg::ListDisplays).unwrap();
        let list = HostMsg::Displays { host_name: "mac".into(), host_os: "macos".into(), default: 0, displays: vec![only.clone()] };
        write_msg(&mut wire, &list).unwrap();
        let mut r = wire.as_slice();
        assert!(matches!(read_msg(&mut r, &mut buf).unwrap(), ViewerMsg::ListDisplays));
        let HostMsg::Displays { default, displays, .. } = read_msg(&mut r, &mut buf).unwrap() else { panic!() };
        assert_eq!((default, displays), (0, vec![only]));
    }

    #[test]
    fn oversized_length_is_rejected() {
        let wire = (u32::MAX).to_le_bytes();
        let mut buf = Vec::new();
        let err = read_msg::<_, HostMsg>(&mut wire.as_slice(), &mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
