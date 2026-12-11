//! Two-way clipboard sync between the DeskBridge host and viewer.
//!
//! A background thread polls the OS clipboard's change counter (cheap: no
//! clipboard read) and only reads the contents when it moves. Text wins over
//! images when both are present. Contents applied from the peer are
//! remembered, so they are never echoed straight back.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use deskbridge_protocol::ClipboardData;

/// How often the local clipboard is checked for changes.
const POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Larger text is not shared.
const MAX_TEXT_BYTES: usize = 32 * 1024 * 1024;
/// Larger images (uncompressed RGBA) are not shared: about 5000x5000 pixels.
const MAX_IMAGE_BYTES: usize = 100 * 1024 * 1024;

/// Start sharing the system clipboard. `send` is called with every local
/// change; send the peer's changes into the returned channel to apply them.
/// The background thread stops once every clone of that sender is dropped.
pub fn start(send: impl FnMut(ClipboardData) + Send + 'static) -> std::io::Result<Sender<ClipboardData>> {
    let (tx, rx) = mpsc::channel::<ClipboardData>();
    thread::Builder::new().name("clipboard".into()).spawn(move || {
        let backend = match SystemClipboard::new() {
            Ok(b) => b,
            Err(e) => {
                log::warn!("clipboard sharing is off: {e}");
                return;
            }
        };
        let mut syncer = Syncer::new(backend);
        let mut send = send;
        loop {
            match rx.recv_timeout(POLL_INTERVAL) {
                Ok(data) => {
                    log::info!("clipboard: received {}", describe(&data));
                    syncer.apply(&data);
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(data) = syncer.poll() {
                        log::info!("clipboard: sending {}", describe(&data));
                        send(data);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    })?;
    Ok(tx)
}

/// The files and folders copied in Finder or Explorer, if any. Read on
/// demand, separately from the sync above.
pub fn copied_files() -> Result<Vec<std::path::PathBuf>, String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|e| format!("cannot open the clipboard: {e}"))?;
    match clipboard.get().file_list() {
        Ok(files) => Ok(files),
        Err(arboard::Error::ContentNotAvailable) => Ok(Vec::new()),
        Err(e) => Err(format!("cannot read the clipboard: {e}")),
    }
}

/// A short, content-free description for logs.
pub fn describe(data: &ClipboardData) -> String {
    match data {
        ClipboardData::Text(text) => format!("text ({} characters)", text.chars().count()),
        ClipboardData::Image { width, height, .. } => format!("image ({width}x{height})"),
    }
}

/// Access to one machine's clipboard.
trait Backend {
    /// A number that changes whenever the clipboard does, if the OS has one.
    fn change_count(&mut self) -> Option<u64>;
    fn read(&mut self) -> Option<ClipboardData>;
    fn write(&mut self, data: &ClipboardData) -> Result<(), String>;
}

/// Decides what to send and applies what arrives, without echo loops.
struct Syncer<B> {
    backend: B,
    last_count: Option<u64>,
    /// Hash of the contents last sent or received.
    last_hash: Option<u64>,
}

impl<B: Backend> Syncer<B> {
    fn new(mut backend: B) -> Self {
        // Whatever is on the clipboard at connect time stays local; only
        // changes made during the session are shared.
        let last_count = backend.change_count();
        let last_hash = if last_count.is_none() { backend.read().as_ref().map(hash_of) } else { None };
        Self { backend, last_count, last_hash }
    }

    /// Local contents to send to the peer, if they changed.
    fn poll(&mut self) -> Option<ClipboardData> {
        let count = self.backend.change_count();
        if count.is_some() && count == self.last_count {
            return None;
        }
        self.last_count = count;
        let data = self.backend.read()?;
        let hash = hash_of(&data);
        if self.last_hash == Some(hash) {
            return None; // same contents copied again, or our own write
        }
        self.last_hash = Some(hash);
        Some(data)
    }

    /// Put the peer's contents on the local clipboard.
    fn apply(&mut self, data: &ClipboardData) {
        match self.backend.write(data) {
            Ok(()) => {
                self.last_hash = Some(hash_of(data));
                self.last_count = self.backend.change_count();
            }
            Err(e) => log::warn!("clipboard: cannot set {}: {e}", describe(data)),
        }
    }
}

fn hash_of(data: &ClipboardData) -> u64 {
    let mut h = DefaultHasher::new();
    data.hash(&mut h);
    h.finish()
}

fn encode_image(width: usize, height: usize, rgba: &[u8]) -> Option<ClipboardData> {
    let len = width.checked_mul(height)?.checked_mul(4)?;
    if len == 0 || len > MAX_IMAGE_BYTES || rgba.len() != len {
        log::debug!("clipboard: skipping a {width}x{height} image");
        return None;
    }
    Some(ClipboardData::Image {
        width: width as u32,
        height: height as u32,
        rgba_lz4: lz4_flex::block::compress(rgba),
    })
}

fn decode_image(width: u32, height: u32, rgba_lz4: &[u8]) -> Result<Vec<u8>, String> {
    let len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .filter(|&n| n > 0 && n <= MAX_IMAGE_BYTES)
        .ok_or_else(|| format!("unsupported image size {width}x{height}"))?;
    let rgba = lz4_flex::block::decompress(rgba_lz4, len).map_err(|e| e.to_string())?;
    if rgba.len() != len {
        return Err("image data has the wrong length".into());
    }
    Ok(rgba)
}

struct SystemClipboard {
    clipboard: arboard::Clipboard,
}

impl SystemClipboard {
    fn new() -> Result<Self, arboard::Error> {
        Ok(Self { clipboard: arboard::Clipboard::new()? })
    }
}

impl Backend for SystemClipboard {
    fn change_count(&mut self) -> Option<u64> {
        os_change_count()
    }

    fn read(&mut self) -> Option<ClipboardData> {
        if let Ok(text) = self.clipboard.get_text()
            && !text.is_empty()
            && text.len() <= MAX_TEXT_BYTES
        {
            return Some(ClipboardData::Text(text));
        }
        // Without a change counter we would decode images on every poll.
        os_change_count()?;
        let image = self.clipboard.get_image().ok()?;
        encode_image(image.width, image.height, &image.bytes)
    }

    fn write(&mut self, data: &ClipboardData) -> Result<(), String> {
        let result = match data {
            ClipboardData::Text(text) => self.clipboard.set_text(text.as_str()),
            ClipboardData::Image { width, height, rgba_lz4 } => {
                let rgba = decode_image(*width, *height, rgba_lz4)?;
                self.clipboard.set_image(arboard::ImageData {
                    width: *width as usize,
                    height: *height as usize,
                    bytes: rgba.into(),
                })
            }
        };
        result.map_err(|e| e.to_string())
    }
}

#[cfg(target_os = "macos")]
fn os_change_count() -> Option<u64> {
    let count = objc2::rc::autoreleasepool(|_| objc2_app_kit::NSPasteboard::generalPasteboard().changeCount());
    Some(count as u64)
}

#[cfg(windows)]
fn os_change_count() -> Option<u64> {
    // SAFETY: takes no arguments and only reads a counter.
    Some(u64::from(unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() }))
}

#[cfg(not(any(target_os = "macos", windows)))]
fn os_change_count() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An in-memory clipboard. `counter: false` mimics an OS without a change counter.
    struct Fake {
        counter: bool,
        count: u64,
        contents: Option<ClipboardData>,
        writes: u32,
    }

    impl Fake {
        fn new(counter: bool) -> Self {
            Self { counter, count: 0, contents: None, writes: 0 }
        }
    }

    impl Backend for &mut Fake {
        fn change_count(&mut self) -> Option<u64> {
            self.counter.then_some(self.count)
        }
        fn read(&mut self) -> Option<ClipboardData> {
            self.contents.clone()
        }
        fn write(&mut self, data: &ClipboardData) -> Result<(), String> {
            self.contents = Some(data.clone());
            self.count += 2; // some OSes bump the counter more than once per write
            self.writes += 1;
            Ok(())
        }
    }

    fn copy(fake: &mut Fake, text: &str) {
        fake.contents = Some(ClipboardData::Text(text.into()));
        fake.count += 1;
    }

    fn text(s: &str) -> ClipboardData {
        ClipboardData::Text(s.into())
    }

    #[test]
    fn sends_local_changes_once() {
        let mut fake = Fake::new(true);
        copy(&mut fake, "before the session");
        let mut sync = Syncer::new(&mut fake);
        assert_eq!(sync.poll(), None, "contents from before the session stay local");

        copy(sync.backend, "hello");
        assert_eq!(sync.poll(), Some(text("hello")));
        assert_eq!(sync.poll(), None);

        copy(sync.backend, "hello"); // same text copied again
        assert_eq!(sync.poll(), None);

        copy(sync.backend, "world");
        assert_eq!(sync.poll(), Some(text("world")));
    }

    #[test]
    fn applied_contents_are_not_echoed() {
        let mut fake = Fake::new(true);
        let mut sync = Syncer::new(&mut fake);
        sync.apply(&text("from the peer"));
        assert_eq!(sync.backend.writes, 1);
        assert_eq!(sync.backend.contents, Some(text("from the peer")));
        assert_eq!(sync.poll(), None);

        // The OS touches the clipboard again without changing it: still no echo.
        sync.backend.count += 1;
        assert_eq!(sync.poll(), None);

        // A real local copy after that is sent.
        copy(sync.backend, "local");
        assert_eq!(sync.poll(), Some(text("local")));
    }

    #[test]
    fn works_without_a_change_counter() {
        let mut fake = Fake::new(false);
        copy(&mut fake, "already there");
        let mut sync = Syncer::new(&mut fake);
        assert_eq!(sync.poll(), None);
        copy(sync.backend, "new");
        assert_eq!(sync.poll(), Some(text("new")));
        assert_eq!(sync.poll(), None);
        sync.apply(&text("peer"));
        assert_eq!(sync.poll(), None);
    }

    #[test]
    fn images_round_trip_and_bad_sizes_are_rejected() {
        let rgba: Vec<u8> = (0..3 * 2 * 4).map(|i| i as u8).collect();
        let Some(ClipboardData::Image { width, height, rgba_lz4 }) = encode_image(3, 2, &rgba) else {
            panic!("expected an image");
        };
        assert_eq!((width, height), (3, 2));
        assert_eq!(decode_image(width, height, &rgba_lz4).unwrap(), rgba);

        assert!(decode_image(4, 2, &rgba_lz4).is_err(), "wrong size must not decode");
        assert!(decode_image(100_000, 100_000, &rgba_lz4).is_err(), "huge images are refused");
        assert!(encode_image(3, 3, &rgba).is_none(), "buffer must match the size");
    }
}
