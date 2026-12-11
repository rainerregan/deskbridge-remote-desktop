//! VideoToolbox's H.264 encoder (macOS), on the Mac's media engine.
//!
//! The low-latency mode Apple added for video calls hands back every frame
//! as soon as it is encoded and keeps each one near the target size, so one
//! big frame can't hold up the next. Where it isn't available, a regular
//! real-time session without frame reordering does the job.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetH264ParameterSetAtIndex, kCMTimeInvalid, kCMVideoCodecType_H264,
};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferGetHeightOfPlane, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferPool,
    CVPixelBufferUnlockBaseAddress, kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferTransferFunction_ITU_R_709_2,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVPixelBufferHeightKey, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
};
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTSessionSetProperty, kVTCompressionPropertyKey_AllowFrameReordering,
    kVTCompressionPropertyKey_AverageBitRate, kVTCompressionPropertyKey_ColorPrimaries,
    kVTCompressionPropertyKey_ExpectedFrameRate, kVTCompressionPropertyKey_H264EntropyMode,
    kVTCompressionPropertyKey_MaxFrameDelayCount, kVTCompressionPropertyKey_MaxKeyFrameInterval,
    kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_RealTime,
    kVTCompressionPropertyKey_TransferFunction, kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
    kVTCompressionPropertyKey_YCbCrMatrix, kVTEncodeFrameOptionKey_ForceKeyFrame, kVTH264EntropyMode_CABAC,
    kVTProfileLevel_H264_ConstrainedHigh_AutoLevel, kVTProfileLevel_H264_High_AutoLevel,
    kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
    kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
};

use crate::{Settings, color, h264};

/// How long to wait for an encoded frame before asking for it outright.
const NUDGE_AFTER: Duration = Duration::from_millis(20);
/// How long a frame may take at most.
const GIVE_UP_AFTER: Duration = Duration::from_secs(2);

/// Where the output callback leaves each encoded frame.
#[derive(Default)]
struct Outbox {
    frames: Mutex<Vec<Result<Option<Vec<u8>>, String>>>,
    ready: Condvar,
}

/// Called by VideoToolbox, possibly on its own thread, once per frame.
unsafe extern "C-unwind" fn on_output(
    refcon: *mut c_void,
    _frame_refcon: *mut c_void,
    status: i32,
    flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    // SAFETY: `refcon` is the encoder's boxed outbox, which outlives the session.
    let outbox = unsafe { &*refcon.cast::<Outbox>() };
    let frame = if status != 0 {
        Err(format!("VideoToolbox error {status}"))
    } else if flags.contains(VTEncodeInfoFlags::FrameDropped) || sample.is_null() {
        Ok(None)
    } else {
        // SAFETY: VideoToolbox passes a valid sample buffer for the call.
        unsafe { annexb(&*sample) }.map(Some).map_err(|e| format!("{e:#}"))
    };
    outbox.frames.lock().unwrap_or_else(PoisonError::into_inner).push(frame);
    outbox.ready.notify_all();
}

/// The access unit in an encoded sample as Annex B, with SPS and PPS in
/// front of keyframes.
unsafe fn annexb(sample: &CMSampleBuffer) -> Result<Vec<u8>> {
    let block = unsafe { sample.data_buffer() }.context("the encoder gave a frame without data")?;
    let len = unsafe { block.data_length() };
    let mut avcc = vec![0u8; len];
    if len > 0 {
        let dest = NonNull::new(avcc.as_mut_ptr().cast()).expect("a non-empty Vec has a pointer");
        let status = unsafe { block.copy_data_bytes(0, len, dest) };
        ensure!(status == 0, "cannot read the encoded frame (error {status})");
    }
    let format = unsafe { sample.format_description() }.context("the encoded frame has no format")?;
    let (mut sets, mut length_size) = (0usize, 0i32);
    let status = unsafe {
        CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            &format,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut sets,
            &mut length_size,
        )
    };
    ensure!(status == 0, "cannot read the H.264 parameter sets (error {status})");

    let mut frame = Vec::with_capacity(len + 16);
    h264::length_prefixed_to_annexb(&avcc, length_size as usize, &mut frame)?;
    if !h264::is_keyframe(&frame) || h264::has_parameter_sets(&frame) {
        return Ok(frame);
    }
    let mut out = Vec::with_capacity(frame.len() + 64);
    for index in 0..sets {
        let (mut data, mut size) = (ptr::null::<u8>(), 0usize);
        let status = unsafe {
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                &format,
                index,
                &mut data,
                &mut size,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        ensure!(status == 0 && !data.is_null(), "cannot read H.264 parameter set {index} (error {status})");
        out.extend_from_slice(&h264::START_CODE);
        out.extend_from_slice(unsafe { std::slice::from_raw_parts(data, size) });
    }
    out.extend_from_slice(&frame);
    Ok(out)
}

pub struct Encoder {
    session: CFRetained<VTCompressionSession>,
    /// Boxed so the callback's pointer to it stays put.
    outbox: Box<Outbox>,
    width: u32,
    height: u32,
    name: String,
    start: Instant,
    last_pts: i64,
}

impl Encoder {
    pub fn new(width: u32, height: u32, settings: Settings) -> Result<Self> {
        let outbox = Box::new(Outbox::default());
        let (ew, eh) = color::even_size(width, height);
        let (session, low_latency) = match create_session(ew, eh, &outbox, true) {
            Ok(session) => (session, true),
            Err(e) => {
                log::info!("low-latency H.264 is not available here ({e:#}); using the regular real-time encoder");
                (create_session(ew, eh, &outbox, false)?, false)
            }
        };
        configure(&session, settings, low_latency);
        let status = unsafe { session.prepare_to_encode_frames() };
        if status != 0 {
            log::debug!("VideoToolbox could not prepare ahead (error {status})");
        }
        let hardware = unsafe { copy_bool(&session, kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder) };
        let name = format!(
            "VideoToolbox{}{}",
            match hardware {
                Some(true) => " on the media engine",
                Some(false) => " in software",
                None => "",
            },
            if low_latency { ", low-latency mode" } else { "" }
        );
        Ok(Self { session, outbox, width, height, name, start: Instant::now(), last_pts: -1 })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn encode(&mut self, rgba: &[u8], keyframe: bool) -> Result<Option<Vec<u8>>> {
        let pool = unsafe { self.session.pixel_buffer_pool() }.context("the encoder has no pixel buffers")?;
        let mut raw: *mut CVPixelBuffer = ptr::null_mut();
        let status = unsafe { CVPixelBufferPool::create_pixel_buffer(None, &pool, NonNull::from(&mut raw)) };
        let raw = NonNull::new(raw).filter(|_| status == 0).with_context(|| format!("no pixel buffer (error {status})"))?;
        // SAFETY: the pool returned a new buffer that we now own.
        let buffer = unsafe { CFRetained::from_raw(raw) };
        fill(&buffer, rgba, self.width, self.height)?;

        let pts = i64::try_from(self.start.elapsed().as_micros()).unwrap_or(i64::MAX).max(self.last_pts + 1);
        self.last_pts = pts;
        let time = unsafe { CMTime::new(pts, 1_000_000) };
        let options = keyframe.then(|| {
            let keys: [&CFString; 1] = [unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame }];
            let values: [&CFType; 1] = [CFBoolean::new(true)];
            CFDictionary::<CFString, CFType>::from_slices(&keys, &values)
        });
        self.outbox.frames.lock().unwrap_or_else(PoisonError::into_inner).clear();
        let status = unsafe {
            self.session.encode_frame(
                &buffer,
                time,
                kCMTimeInvalid,
                options.as_deref().map(|o| o.as_opaque()),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        ensure!(status == 0, "VideoToolbox refused a frame (error {status})");
        self.wait_for(time)
    }

    /// Wait for the frame just submitted. Low-latency mode hands it back at
    /// once; otherwise ask the session to finish it.
    fn wait_for(&self, time: CMTime) -> Result<Option<Vec<u8>>> {
        let started = Instant::now();
        let mut nudged = false;
        let mut frames = self.outbox.frames.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if !frames.is_empty() {
                return frames.remove(0).map_err(|e| anyhow!(e));
            }
            if started.elapsed() >= GIVE_UP_AFTER {
                bail!("the H.264 encoder did not return a frame");
            }
            if !nudged && started.elapsed() >= NUDGE_AFTER {
                nudged = true;
                drop(frames);
                let _ = unsafe { self.session.complete_frames(time) };
                frames = self.outbox.frames.lock().unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            frames = self.outbox.ready.wait_timeout(frames, NUDGE_AFTER).unwrap_or_else(PoisonError::into_inner).0;
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // Stops the callbacks before the outbox they write to goes away.
        unsafe { self.session.invalidate() };
    }
}

fn create_session(width: u32, height: u32, outbox: &Outbox, low_latency: bool) -> Result<CFRetained<VTCompressionSession>> {
    let yes: &CFType = CFBoolean::new(true);
    let spec_key = if low_latency {
        unsafe { kVTVideoEncoderSpecification_EnableLowLatencyRateControl }
    } else {
        unsafe { kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder }
    };
    let spec = CFDictionary::<CFString, CFType>::from_slices(&[spec_key], &[yes]);

    let format = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange as i32);
    let w = CFNumber::new_i32(width as i32);
    let h = CFNumber::new_i32(height as i32);
    let surface = CFDictionary::<CFString, CFType>::empty();
    let keys: [&CFString; 4] = unsafe {
        [
            kCVPixelBufferPixelFormatTypeKey,
            kCVPixelBufferWidthKey,
            kCVPixelBufferHeightKey,
            kCVPixelBufferIOSurfacePropertiesKey,
        ]
    };
    let values: [&CFType; 4] = [&format, &w, &h, &surface];
    let source = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);

    let mut raw: *mut VTCompressionSession = ptr::null_mut();
    let status = unsafe {
        VTCompressionSession::create(
            None,
            width as i32,
            height as i32,
            kCMVideoCodecType_H264,
            Some(spec.as_opaque()),
            Some(source.as_opaque()),
            None,
            Some(on_output),
            ptr::from_ref(outbox).cast_mut().cast(),
            NonNull::from(&mut raw),
        )
    };
    let raw = NonNull::new(raw).filter(|_| status == 0);
    let raw = raw.with_context(|| format!("VideoToolbox could not start an H.264 encoder (error {status})"))?;
    // SAFETY: VTCompressionSessionCreate returns a session we own.
    Ok(unsafe { CFRetained::from_raw(raw) })
}

fn configure(session: &VTCompressionSession, settings: Settings, low_latency: bool) {
    let set = |key: &CFString, value: &CFType, what: &str| {
        let status = unsafe { VTSessionSetProperty(session, key, Some(value)) };
        if status != 0 {
            log::debug!("VideoToolbox did not take {what} (error {status})");
        }
    };
    let yes: &CFType = CFBoolean::new(true);
    let no: &CFType = CFBoolean::new(false);
    let fps = settings.fps.max(1);
    unsafe {
        set(kVTCompressionPropertyKey_RealTime, yes, "real-time mode");
        set(kVTCompressionPropertyKey_AllowFrameReordering, no, "no frame reordering");
        let profile = if low_latency {
            kVTProfileLevel_H264_ConstrainedHigh_AutoLevel
        } else {
            kVTProfileLevel_H264_High_AutoLevel
        };
        set(kVTCompressionPropertyKey_ProfileLevel, profile, "the profile");
        set(kVTCompressionPropertyKey_H264EntropyMode, kVTH264EntropyMode_CABAC, "CABAC");
        set(kVTCompressionPropertyKey_AverageBitRate, &CFNumber::new_i64(i64::from(settings.bitrate)), "the bitrate");
        set(kVTCompressionPropertyKey_ExpectedFrameRate, &CFNumber::new_i32(fps as i32), "the frame rate");
        // Keyframes only when asked for: the connection loses nothing.
        let interval = CFNumber::new_i32(i32::try_from(fps.saturating_mul(3600)).unwrap_or(i32::MAX));
        set(kVTCompressionPropertyKey_MaxKeyFrameInterval, &interval, "the keyframe interval");
        set(kVTCompressionPropertyKey_MaxFrameDelayCount, &CFNumber::new_i32(0), "no frame delay");
        set(kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2, "BT.709 colors");
        set(kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2, "BT.709 primaries");
        set(kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2, "BT.709 transfer");
    }
}

/// A boolean session property, if the session reports it.
unsafe fn copy_bool(session: &VTCompressionSession, key: &CFString) -> Option<bool> {
    let mut value: *const CFBoolean = ptr::null();
    let status = unsafe {
        objc2_video_toolbox::VTSessionCopyProperty(session, key, None, ptr::from_mut(&mut value).cast())
    };
    let value = NonNull::new(value.cast_mut()).filter(|_| status == 0)?;
    // SAFETY: a Copy function hands over a reference we now own.
    let value = unsafe { CFRetained::from_raw(value) };
    Some(value.as_bool())
}

/// Convert an RGBA frame into an NV12 pixel buffer.
fn fill(buffer: &CVPixelBuffer, rgba: &[u8], width: u32, height: u32) -> Result<()> {
    let status = unsafe { CVPixelBufferLockBaseAddress(buffer, CVPixelBufferLockFlags::empty()) };
    ensure!(status == 0, "cannot write to the pixel buffer (error {status})");
    let result = (|| {
        let y = CVPixelBufferGetBaseAddressOfPlane(buffer, 0).cast::<u8>();
        let uv = CVPixelBufferGetBaseAddressOfPlane(buffer, 1).cast::<u8>();
        ensure!(!y.is_null() && !uv.is_null(), "the pixel buffer is not NV12");
        let (y_stride, uv_stride) =
            (CVPixelBufferGetBytesPerRowOfPlane(buffer, 0), CVPixelBufferGetBytesPerRowOfPlane(buffer, 1));
        let (y_rows, uv_rows) = (CVPixelBufferGetHeightOfPlane(buffer, 0), CVPixelBufferGetHeightOfPlane(buffer, 1));
        let (ew, eh) = color::even_size(width, height);
        ensure!(
            y_rows >= eh as usize && uv_rows >= eh as usize / 2 && y_stride >= ew as usize && uv_stride >= ew as usize,
            "the pixel buffer is smaller than the {width}x{height} frame"
        );
        // SAFETY: the buffer is locked, and each plane is its rows times its stride.
        let (y, uv) = unsafe {
            (std::slice::from_raw_parts_mut(y, y_stride * y_rows), std::slice::from_raw_parts_mut(uv, uv_stride * uv_rows))
        };
        color::rgba_to_nv12(rgba, width, height, y, y_stride, uv, uv_stride);
        Ok(())
    })();
    unsafe { CVPixelBufferUnlockBaseAddress(buffer, CVPixelBufferLockFlags::empty()) };
    result
}
