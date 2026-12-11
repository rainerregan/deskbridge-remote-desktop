//! Captures everything this machine plays (its sound output) as stereo chunks.
//!
//! - macOS: ScreenCaptureKit. It records the system mix whatever the output
//!   device is, and needs no permission beyond the Screen Recording one the
//!   screen capture already has. macOS 13 or later.
//! - Windows: WASAPI loopback, through cpal.

use anyhow::Result;
use deskbridge_protocol::AudioChunk;

type ChunkHandler = Box<dyn FnMut(AudioChunk) + Send>;

/// Captures until dropped.
pub struct AudioCapture {
    _inner: platform::Capture,
}

/// Start capturing. `on_chunk` is called on a capture thread with each slice
/// of sound, typically every 10 to 20 ms while something plays.
pub fn start(on_chunk: impl FnMut(AudioChunk) + Send + 'static) -> Result<AudioCapture> {
    Ok(AudioCapture { _inner: platform::start(Box::new(on_chunk))? })
}

#[cfg(windows)]
mod platform {
    use std::sync::mpsc;
    use std::thread;

    use anyhow::{Context, Result, anyhow, bail};
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{Device, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig};
    use deskbridge_protocol::AudioChunk;

    use super::ChunkHandler;

    /// The stream lives on its own thread, which ends when this is dropped.
    pub struct Capture {
        _stop: mpsc::Sender<()>,
    }

    pub fn start(on_chunk: ChunkHandler) -> Result<Capture> {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        thread::Builder::new().name("sound-capture".into()).spawn(move || match open(on_chunk) {
            Ok((stream, description)) => {
                let _ = ready_tx.send(Ok(description));
                let _ = stop_rx.recv(); // returns when the Capture is dropped
                drop(stream);
                log::info!("stopped capturing sound");
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
            }
        })?;
        let description = ready_rx.recv().map_err(|_| anyhow!("the sound capture thread stopped"))??;
        log::info!("capturing sound from {description}");
        Ok(Capture { _stop: stop_tx })
    }

    fn open(on_chunk: ChunkHandler) -> Result<(Stream, String)> {
        let device = cpal::default_host().default_output_device().context("there is no sound output device")?;
        let supported = device.default_output_config().context("cannot read the sound output format")?;
        let config = supported.config();
        let name = device.description().map_or_else(|_| "the sound output".to_string(), |d| d.to_string());
        let description = format!("{name} ({} Hz, {} channels)", config.sample_rate, config.channels);
        // Recording from an output device gives its loopback: everything it plays.
        let stream = match supported.sample_format() {
            SampleFormat::F32 => build::<f32>(&device, config, on_chunk),
            SampleFormat::I16 => build::<i16>(&device, config, on_chunk),
            SampleFormat::I32 => build::<i32>(&device, config, on_chunk),
            SampleFormat::U16 => build::<u16>(&device, config, on_chunk),
            other => bail!("unsupported sound format {other:?}"),
        }?;
        stream.play().context("cannot start sound capture")?;
        Ok((stream, description))
    }

    fn build<T>(device: &Device, config: StreamConfig, mut on_chunk: ChunkHandler) -> Result<Stream>
    where
        T: SizedSample,
        f32: FromSample<T>,
    {
        let (rate, channels) = (config.sample_rate, usize::from(config.channels));
        let mut samples = Vec::new();
        let stream = device.build_input_stream::<T, _, _>(
            config,
            move |data: &[T], _| {
                samples.clear();
                samples.extend(data.iter().map(|&s| f32::from_sample(s)));
                on_chunk(AudioChunk::from_interleaved(rate, channels, &samples));
            },
            // Glitches (xruns) are routine, e.g. when capture starts.
            |e| match e.kind() {
                cpal::ErrorKind::Xrun => log::debug!("sound capture: {e}"),
                _ => log::warn!("sound capture: {e}"),
            },
            None,
        )?;
        Ok(stream)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ptr::{self, NonNull};
    use std::slice;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Receiver, sync_channel};
    use std::time::Duration;

    use anyhow::{Context, Result, anyhow};
    use block2::RcBlock;
    use deskbridge_protocol::AudioChunk;
    use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
    use objc2::rc::Retained;
    use objc2::runtime::{NSObjectProtocol, ProtocolObject};
    use objc2::{AnyThread, DefinedClass, define_class, msg_send};
    use objc2_core_audio_types::{
        AudioBuffer, AudioBufferList, kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved,
        kAudioFormatLinearPCM,
    };
    use objc2_core_foundation::CFRetained;
    use objc2_core_media::{
        CMAudioFormatDescriptionGetStreamBasicDescription, CMBlockBuffer, CMSampleBuffer, CMTime,
    };
    use objc2_foundation::{NSArray, NSError, NSObject};
    use objc2_screen_capture_kit::{
        SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamOutput, SCStreamOutputType,
    };

    use super::ChunkHandler;

    const SAMPLE_RATE: u32 = 48_000;
    /// How long to wait for ScreenCaptureKit to answer.
    const TIMEOUT: Duration = Duration::from_secs(5);

    pub struct Capture {
        stream: Retained<SCStream>,
        _output: Retained<AudioOutput>,
        _queue: DispatchRetained<DispatchQueue>,
    }

    struct Ivars {
        on_chunk: Mutex<ChunkHandler>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "DeskBridgeAudioOutput"]
        #[ivars = Ivars]
        struct AudioOutput;

        unsafe impl NSObjectProtocol for AudioOutput {}

        unsafe impl SCStreamOutput for AudioOutput {
            #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
            #[allow(non_snake_case)]
            unsafe fn stream_didOutputSampleBuffer_ofType(
                &self,
                _stream: &SCStream,
                sample_buffer: &CMSampleBuffer,
                of_type: SCStreamOutputType,
            ) {
                if of_type != SCStreamOutputType::Audio {
                    return; // the stream's (tiny, unused) video
                }
                if let Some(chunk) = unsafe { read_chunk(sample_buffer) } {
                    let mut on_chunk = self.ivars().on_chunk.lock().unwrap_or_else(|e| e.into_inner());
                    on_chunk(chunk);
                }
            }
        }
    );

    impl AudioOutput {
        fn new(on_chunk: ChunkHandler) -> Retained<Self> {
            let this = Self::alloc().set_ivars(Ivars { on_chunk: Mutex::new(on_chunk) });
            unsafe { msg_send![super(this), init] }
        }
    }

    fn describe(error: &NSError) -> String {
        error.localizedDescription().to_string()
    }

    fn shareable_content() -> Result<Retained<SCShareableContent>> {
        let (tx, rx) = sync_channel(1);
        let handler = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
            let result = if !error.is_null() {
                Err(describe(unsafe { &*error }))
            } else {
                unsafe { Retained::retain(content) }.ok_or_else(|| "no shareable content".to_string())
            };
            let _ = tx.send(result);
        });
        unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };
        rx.recv_timeout(TIMEOUT).map_err(|_| anyhow!("ScreenCaptureKit did not answer"))?.map_err(|e| anyhow!(e))
    }

    type Completion = Receiver<Result<(), String>>;

    fn completion() -> (RcBlock<dyn Fn(*mut NSError)>, Completion) {
        let (tx, rx) = sync_channel(1);
        let handler = RcBlock::new(move |error: *mut NSError| {
            let _ = tx.send(if error.is_null() { Ok(()) } else { Err(describe(unsafe { &*error })) });
        });
        (handler, rx)
    }

    fn wait(done: &Completion) -> Result<()> {
        done.recv_timeout(TIMEOUT).map_err(|_| anyhow!("ScreenCaptureKit did not answer"))?.map_err(|e| anyhow!(e))
    }

    pub fn start(on_chunk: ChunkHandler) -> Result<Capture> {
        let content = shareable_content().context("cannot list displays for sound capture")?;
        // Sound is captured system-wide; the stream just needs some display.
        let display = unsafe { content.displays() }.firstObject().context("ScreenCaptureKit lists no display")?;
        unsafe {
            let filter =
                SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &NSArray::new());
            let config = SCStreamConfiguration::new();
            config.setCapturesAudio(true);
            config.setSampleRate(SAMPLE_RATE as isize);
            config.setChannelCount(2);
            config.setExcludesCurrentProcessAudio(true);
            // Every stream also captures video: keep it as small and slow as possible.
            config.setWidth(2);
            config.setHeight(2);
            config.setMinimumFrameInterval(CMTime::new(1, 1));
            let stream = SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), &filter, &config, None);

            let output = AudioOutput::new(on_chunk);
            let queue = DispatchQueue::new("DeskBridgeAudio", DispatchQueueAttr::SERIAL);
            let protocol: &ProtocolObject<dyn SCStreamOutput> = ProtocolObject::from_ref(&*output);
            // The video gets a handler too, or ScreenCaptureKit logs every dropped frame.
            for kind in [SCStreamOutputType::Audio, SCStreamOutputType::Screen] {
                stream
                    .addStreamOutput_type_sampleHandlerQueue_error(protocol, kind, Some(&queue))
                    .map_err(|e| anyhow!("cannot capture sound: {}", describe(&e)))?;
            }
            let (handler, done) = completion();
            stream.startCaptureWithCompletionHandler(Some(&handler));
            drop(handler);
            wait(&done).context("cannot start sound capture (it needs macOS 13 or later)")?;
            log::info!("capturing the Mac's sound ({SAMPLE_RATE} Hz stereo)");
            Ok(Capture { stream, _output: output, _queue: queue })
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            let (handler, done) = completion();
            unsafe { self.stream.stopCaptureWithCompletionHandler(Some(&handler)) };
            drop(handler);
            match wait(&done) {
                Ok(()) => log::info!("stopped capturing sound"),
                Err(e) => log::warn!("stopping sound capture: {e:#}"),
            }
        }
    }

    /// Room for up to 8 channels' buffers after the list header.
    #[repr(C)]
    struct BufferList {
        count: u32,
        buffers: [AudioBuffer; 8],
    }

    /// The samples of one buffer, which ScreenCaptureKit fills with 32-bit floats.
    unsafe fn samples(buffer: &AudioBuffer) -> &[f32] {
        if buffer.mData.is_null() {
            &[]
        } else {
            unsafe { slice::from_raw_parts(buffer.mData.cast::<f32>(), buffer.mDataByteSize as usize / 4) }
        }
    }

    unsafe fn read_chunk(sample_buffer: &CMSampleBuffer) -> Option<AudioChunk> {
        static UNSUPPORTED_LOGGED: AtomicBool = AtomicBool::new(false);
        unsafe {
            let format = sample_buffer.format_description()?;
            let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(&format).as_ref()?;
            let is_f32 = asbd.mFormatID == kAudioFormatLinearPCM
                && asbd.mFormatFlags & kAudioFormatFlagIsFloat != 0
                && asbd.mBitsPerChannel == 32;
            if !is_f32 {
                if !UNSUPPORTED_LOGGED.swap(true, Ordering::Relaxed) {
                    log::warn!(
                        "unexpected sound format from ScreenCaptureKit (format {:#x}, flags {:#x}, {} bits)",
                        asbd.mFormatID,
                        asbd.mFormatFlags,
                        asbd.mBitsPerChannel
                    );
                }
                return None;
            }

            let empty = AudioBuffer { mNumberChannels: 0, mDataByteSize: 0, mData: ptr::null_mut() };
            let mut list = BufferList { count: 0, buffers: [empty; 8] };
            let mut block: *mut CMBlockBuffer = ptr::null_mut();
            let status = sample_buffer.audio_buffer_list_with_retained_block_buffer(
                ptr::null_mut(),
                (&raw mut list).cast::<AudioBufferList>(),
                size_of::<BufferList>(),
                None,
                None,
                0,
                &mut block,
            );
            // Owns the sample memory; released when this function returns.
            let _block = NonNull::new(block).map(|b| CFRetained::from_raw(b));
            if status != 0 {
                return None;
            }
            let buffers = &list.buffers[..(list.count as usize).min(list.buffers.len())];
            let rate = asbd.mSampleRate.round() as u32;
            if asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0 {
                // One buffer per channel.
                let left = samples(buffers.first()?);
                let right = buffers.get(1).map_or(left, |b| samples(b));
                let frames = left.len().min(right.len());
                Some(AudioChunk::from_frames(rate, (0..frames).map(|i| [left[i], right[i]])))
            } else {
                let channels = asbd.mChannelsPerFrame as usize;
                Some(AudioChunk::from_interleaved(rate, channels, samples(buffers.first()?)))
            }
        }
    }
}
