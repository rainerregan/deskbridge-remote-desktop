//! Media Foundation's H.264 encoder and decoder (Windows).
//!
//! Both are the transforms Windows ships, driven synchronously: one access
//! unit in, one picture out (low-latency mode stops them holding frames
//! back to reorder them).

use std::mem::ManuallyDrop;
use std::sync::OnceLock;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail, ensure};
use windows::Win32::Foundation::{HMODULE, VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIAdapter;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};
use windows::core::{GUID, Interface};

use crate::{Picture, Settings, color, h264};

/// 0 (fastest) to 100 (best): the software encoder trades quality for time.
const QUALITY_VS_SPEED: u32 = 33;

/// Media Foundation starts once per process, COM once per thread.
fn start() -> Result<()> {
    static STARTED: OnceLock<Result<(), String>> = OnceLock::new();
    // S_FALSE (already started) and RPC_E_CHANGED_MODE (another apartment
    // kind) both leave COM usable on this thread.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    STARTED
        .get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.map_err(|e| e.message()))
        .clone()
        .map_err(|e| anyhow!("Media Foundation did not start: {e}"))
}

fn variant_u32(value: u32) -> VARIANT {
    let mut v = VARIANT::default();
    unsafe {
        let inner = &mut *v.Anonymous.Anonymous;
        inner.vt = VT_UI4;
        inner.Anonymous.ulVal = value;
    }
    v
}

fn variant_bool(value: bool) -> VARIANT {
    let mut v = VARIANT::default();
    unsafe {
        let inner = &mut *v.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = if value { VARIANT_TRUE } else { VARIANT_FALSE };
    }
    v
}

/// Settings the encoder may not support are worth trying, not failing over.
fn try_set(codec: &ICodecAPI, key: &GUID, value: &VARIANT, what: &str) {
    if let Err(e) = unsafe { codec.SetValue(key, value) } {
        log::debug!("the H.264 encoder did not take {what}: {}", e.message());
    }
}

fn pack(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

fn video_type(subtype: &GUID) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        Ok(t)
    }
}

fn describe_frames(t: &IMFMediaType, width: u32, height: u32, fps: u32) -> Result<()> {
    unsafe {
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_0_255.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
    }
    Ok(())
}

/// A sample holding one memory buffer of `len` bytes, filled by `fill`.
fn memory_sample(len: usize, fill: impl FnOnce(&mut [u8])) -> Result<IMFSample> {
    let len32 = u32::try_from(len).context("a video buffer over 4 GB")?;
    unsafe {
        let buffer = MFCreateMemoryBuffer(len32)?;
        let mut data = std::ptr::null_mut();
        buffer.Lock(&mut data, None, None)?;
        fill(std::slice::from_raw_parts_mut(data, len));
        buffer.Unlock()?;
        buffer.SetCurrentLength(len32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        Ok(sample)
    }
}

/// An empty sample for a transform that wants the caller to provide them,
/// or `None` for one that provides its own.
fn output_sample(mft: &IMFTransform) -> Result<Option<IMFSample>> {
    let info = unsafe { mft.GetOutputStreamInfo(0)? };
    let provides = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0;
    if info.dwFlags & provides as u32 != 0 {
        return Ok(None);
    }
    let sample = memory_sample(info.cbSize.max(4096) as usize, |_| {})?;
    unsafe { sample.GetBufferByIndex(0)?.SetCurrentLength(0)? };
    Ok(Some(sample))
}

/// What one call to `ProcessOutput` gave.
enum Pulled {
    Sample(IMFSample),
    NeedInput,
    StreamChange,
}

fn pull(mft: &IMFTransform, ours: Option<&IMFSample>) -> Result<Pulled> {
    if let Some(sample) = ours {
        unsafe { sample.GetBufferByIndex(0)?.SetCurrentLength(0)? };
    }
    let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
        dwStreamID: 0,
        pSample: ManuallyDrop::new(ours.cloned()),
        dwStatus: 0,
        pEvents: ManuallyDrop::new(None),
    }];
    let mut status = 0;
    let result = unsafe { mft.ProcessOutput(0, &mut buffers, &mut status) };
    let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
    drop(unsafe { ManuallyDrop::take(&mut buffers[0].pEvents) });
    match result {
        Ok(()) => sample.map(Pulled::Sample).ok_or_else(|| anyhow!("the transform gave no sample")),
        Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(Pulled::NeedInput),
        Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => Ok(Pulled::StreamChange),
        Err(e) => Err(e.into()),
    }
}

/// Lock a sample's data as one contiguous slice for `read`.
fn with_bytes<T>(sample: &IMFSample, read: impl FnOnce(&[u8]) -> T) -> Result<T> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut data = std::ptr::null_mut();
        let mut len = 0;
        buffer.Lock(&mut data, None, Some(&mut len))?;
        let result = read(std::slice::from_raw_parts(data, len as usize));
        buffer.Unlock()?;
        Ok(result)
    }
}

pub struct Encoder {
    mft: IMFTransform,
    codec: Option<ICodecAPI>,
    output: Option<IMFSample>,
    width: u32,
    height: u32,
    /// The picture size: the frame's, rounded up to even numbers.
    even: (u32, u32),
    /// Sample durations and times are in 100 ns units.
    duration: i64,
    start: Instant,
    last_time: i64,
    /// SPS and PPS, for keyframes that come without them.
    parameter_sets: Vec<u8>,
}

impl Encoder {
    pub fn new(width: u32, height: u32, settings: Settings) -> Result<Self> {
        start()?;
        let (ew, eh) = color::even_size(width, height);
        let fps = settings.fps.max(1);
        let mft: IMFTransform = unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER) }
            .context("Windows has no H.264 encoder (an N edition without the Media Feature Pack?)")?;
        let codec = mft.cast::<ICodecAPI>().ok();
        if let Some(c) = &codec {
            try_set(c, &CODECAPI_AVLowLatencyMode, &variant_bool(true), "low-latency mode");
            let cbr = eAVEncCommonRateControlMode_CBR.0 as u32;
            try_set(c, &CODECAPI_AVEncCommonRateControlMode, &variant_u32(cbr), "constant bitrate");
            try_set(c, &CODECAPI_AVEncCommonMeanBitRate, &variant_u32(settings.bitrate), "the bitrate");
            try_set(c, &CODECAPI_AVEncMPVDefaultBPictureCount, &variant_u32(0), "no B-frames");
            // Keyframes only when asked for: the connection loses nothing.
            try_set(c, &CODECAPI_AVEncMPVGOPSize, &variant_u32(fps.saturating_mul(600)), "the keyframe interval");
            try_set(c, &CODECAPI_AVEncCommonQualityVsSpeed, &variant_u32(QUALITY_VS_SPEED), "the speed setting");
        }

        let output = video_type(&MFVideoFormat_H264)?;
        describe_frames(&output, ew, eh, fps)?;
        unsafe {
            output.SetUINT32(&MF_MT_AVG_BITRATE, settings.bitrate)?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            mft.SetOutputType(0, &output, 0).context("the H.264 encoder refused the output format")?;
        }
        let input = video_type(&MFVideoFormat_NV12)?;
        describe_frames(&input, ew, eh, fps)?;
        unsafe { mft.SetInputType(0, &input, 0) }
            .with_context(|| format!("the H.264 encoder refused {ew}x{eh} frames"))?;

        let parameter_sets = unsafe {
            let current = mft.GetOutputCurrentType(0)?;
            let mut data = std::ptr::null_mut();
            let mut len = 0;
            match current.GetAllocatedBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut data, &mut len) {
                Ok(()) => {
                    let blob = std::slice::from_raw_parts(data, len as usize).to_vec();
                    windows::Win32::System::Com::CoTaskMemFree(Some(data.cast()));
                    blob
                }
                Err(_) => Vec::new(),
            }
        };
        let out = output_sample(&mft)?;
        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        Ok(Self {
            mft,
            codec,
            output: out,
            width,
            height,
            even: (ew, eh),
            duration: 10_000_000 / i64::from(fps),
            start: Instant::now(),
            last_time: -1,
            parameter_sets,
        })
    }

    pub fn name(&self) -> &str {
        "Media Foundation (software)"
    }

    pub fn encode(&mut self, rgba: &[u8], keyframe: bool) -> Result<Option<Vec<u8>>> {
        let (ew, eh) = self.even;
        let stride = ew as usize;
        let luma_len = stride * eh as usize;
        let (width, height) = (self.width, self.height);
        let sample = memory_sample(luma_len * 3 / 2, |buf| {
            let (y, uv) = buf.split_at_mut(luma_len);
            color::rgba_to_nv12(rgba, width, height, y, stride, uv, stride);
        })?;
        let time = i64::try_from(self.start.elapsed().as_nanos() / 100).unwrap_or(i64::MAX).max(self.last_time + 1);
        self.last_time = time;
        unsafe {
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(self.duration)?;
        }
        if keyframe && let Some(c) = &self.codec {
            try_set(c, &CODECAPI_AVEncVideoForceKeyFrame, &variant_u32(1), "a keyframe request");
        }
        unsafe { self.mft.ProcessInput(0, &sample, 0) }.context("the H.264 encoder refused a frame")?;

        let mut out = Vec::new();
        loop {
            match pull(&self.mft, self.output.as_ref())? {
                Pulled::Sample(s) => with_bytes(&s, |bytes| out.extend_from_slice(bytes))?,
                Pulled::NeedInput => break,
                Pulled::StreamChange => bail!("the H.264 encoder changed its output format"),
            }
        }
        if out.is_empty() {
            return Ok(None);
        }
        if h264::is_keyframe(&out) && !h264::has_parameter_sets(&out) {
            out.splice(0..0, self.parameter_sets.iter().copied());
        }
        Ok(Some(out))
    }
}

/// Decoding on the graphics card: the decoder writes each picture into a
/// texture, copied back through `staging` for the viewer to draw.
struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// Kept alive for the decoder, which holds only a borrowed pointer.
    _manager: IMFDXGIDeviceManager,
    staging: Option<(ID3D11Texture2D, D3D11_TEXTURE2D_DESC)>,
}

impl Gpu {
    fn attach(mft: &IMFTransform) -> Result<Self> {
        unsafe {
            let aware = mft.GetAttributes()?.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0);
            ensure!(aware != 0, "the decoder cannot use Direct3D 11");
            let mut device = None;
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )?;
            let device = device.context("Direct3D 11 gave no device")?;
            // The decoder and this thread share the device.
            if let Ok(multithread) = device.cast::<ID3D11Multithread>() {
                let _ = multithread.SetMultithreadProtected(true);
            }
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.context("Media Foundation gave no device manager")?;
            manager.ResetDevice(&device, token)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            let context = device.GetImmediateContext()?;
            Ok(Self { device, context, _manager: manager, staging: None })
        }
    }

    /// Copy a decoded texture back and show it.
    fn present(&mut self, sample: &IMFSample, width: u32, height: u32, show: impl FnOnce(&Picture<'_>)) -> Result<()> {
        unsafe {
            let buffer = sample.GetBufferByIndex(0)?.cast::<IMFDXGIBuffer>()?;
            let mut raw = std::ptr::null_mut();
            buffer.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            let texture = ID3D11Texture2D::from_raw(raw);
            let index = buffer.GetSubresourceIndex()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            ensure!(desc.Format == DXGI_FORMAT_NV12, "the decoder gave a texture that is not NV12");
            let fits = self.staging.as_ref().is_some_and(|(_, d)| d.Width == desc.Width && d.Height == desc.Height);
            if !fits {
                let staging_desc = D3D11_TEXTURE2D_DESC {
                    Width: desc.Width,
                    Height: desc.Height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging = None;
                self.device.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
                self.staging = Some((staging.context("no staging texture")?, staging_desc));
            }
            let (staging, staging_desc) = self.staging.as_ref().expect("just made");
            self.context.CopySubresourceRegion(staging, 0, 0, 0, 0, &texture, index, None);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            let rows = staging_desc.Height as usize;
            let data = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * rows * 3 / 2);
            let picture = Picture {
                width: width.min(staging_desc.Width),
                height: height.min(staging_desc.Height),
                y: &data[..pitch * rows],
                y_stride: pitch,
                uv: &data[pitch * rows..],
                uv_stride: pitch,
            };
            show(&picture);
            self.context.Unmap(staging, 0);
            Ok(())
        }
    }
}

pub struct Decoder {
    mft: IMFTransform,
    gpu: Option<Gpu>,
    output: Option<IMFSample>,
    /// The size of the pictures coming out, once the decoder knows it.
    width: u32,
    height: u32,
    time: i64,
}

impl Decoder {
    pub fn new() -> Result<Self> {
        Self::with_gpu(true)
    }

    /// `gpu`: decode on the graphics card where it can.
    pub fn with_gpu(gpu: bool) -> Result<Self> {
        start()?;
        let mft: IMFTransform = unsafe { CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }
            .context("Windows has no H.264 decoder (an N edition without the Media Feature Pack?)")?;
        unsafe {
            if let Ok(attributes) = mft.GetAttributes() {
                // Hand out each picture at once rather than holding a few back.
                let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            }
        }
        let gpu = if gpu {
            Gpu::attach(&mft).map_err(|e| log::info!("H.264 decoding on the processor: {e:#}")).ok()
        } else {
            None
        };
        unsafe {
            let input = video_type(&MFVideoFormat_H264)?;
            mft.SetInputType(0, &input, 0).context("the H.264 decoder refused H.264")?;
        }
        let mut decoder = Self { mft, gpu, output: None, width: 0, height: 0, time: 0 };
        decoder.choose_output()?;
        unsafe {
            decoder.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            decoder.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        Ok(decoder)
    }

    pub fn name(&self) -> &str {
        if self.gpu.is_some() { "Media Foundation on the graphics card" } else { "Media Foundation on the processor" }
    }

    /// Pick NV12 output, and note the picture size if the stream gave it.
    fn choose_output(&mut self) -> Result<()> {
        for index in 0.. {
            let t = unsafe { self.mft.GetOutputAvailableType(0, index) }
                .map_err(|_| anyhow!("the H.264 decoder cannot output NV12"))?;
            if unsafe { t.GetGUID(&MF_MT_SUBTYPE)? } != MFVideoFormat_NV12 {
                continue;
            }
            unsafe { self.mft.SetOutputType(0, &t, 0)? };
            let size = unsafe { t.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
            (self.width, self.height) = ((size >> 32) as u32, size as u32);
            self.output = output_sample(&self.mft)?;
            return Ok(());
        }
        unreachable!("the loop returns or fails")
    }

    pub fn decode(&mut self, h264: &[u8], show: impl FnOnce(&Picture<'_>)) -> Result<bool> {
        ensure!(!h264.is_empty(), "an empty video frame");
        let sample = memory_sample(h264.len(), |buf| buf.copy_from_slice(h264))?;
        unsafe { sample.SetSampleTime(self.time)? };
        self.time += 1;
        unsafe { self.mft.ProcessInput(0, &sample, 0) }.context("the H.264 decoder refused a frame")?;

        let mut show = Some(show);
        loop {
            match pull(&self.mft, self.output.as_ref())? {
                Pulled::Sample(s) => {
                    // One picture per access unit; any extra would be stale.
                    if let Some(show) = show.take() {
                        self.present(&s, show)?;
                    }
                }
                Pulled::StreamChange => self.choose_output()?,
                Pulled::NeedInput => break,
            }
        }
        Ok(show.is_none())
    }

    fn present(&mut self, sample: &IMFSample, show: impl FnOnce(&Picture<'_>)) -> Result<()> {
        let (w, h) = (self.width as usize, self.height as usize);
        ensure!(w > 0 && h > 0, "the H.264 decoder gave a picture before its size");
        if let Some(gpu) = &mut self.gpu {
            return gpu.present(sample, self.width, self.height, show);
        }
        with_bytes(sample, |data| {
            ensure!(data.len() >= w * h * 3 / 2, "the decoded picture is smaller than {w}x{h}");
            let picture = Picture {
                width: self.width,
                height: self.height,
                y: &data[..w * h],
                y_stride: w,
                uv: &data[w * h..w * h * 3 / 2],
                uv_stride: w,
            };
            show(&picture);
            Ok(())
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A desktop-like test frame: flat panels, a gradient, and "text" that
    /// moves down by `scroll` pixels.
    fn frame(width: u32, height: u32, scroll: u32) -> Vec<u8> {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let px = if x < width / 5 {
                    [40, 44, 52, 255]
                } else if (y + scroll) % 24 < 2 && x % 7 < 5 {
                    [20, 20, 20, 255]
                } else if y < height / 3 {
                    [(x * 255 / width) as u8, (y * 255 / height) as u8, 200, 255]
                } else {
                    [250, 250, 250, 255]
                };
                rgba.extend_from_slice(&px);
            }
        }
        rgba
    }

    /// Peak signal-to-noise ratio of a decoded picture against the source, in dB.
    fn psnr(rgba: &[u8], width: u32, height: u32, picture: &Picture<'_>) -> f64 {
        let mut row = vec![0u32; width as usize];
        let mut squared = 0f64;
        for y in 0..height as usize {
            crate::nv12_row_to_xrgb(picture, y, 0, &mut row);
            for (x, px) in row.iter().enumerate() {
                let src = &rgba[(y * width as usize + x) * 4..][..3];
                for (shift, s) in [16, 8, 0].into_iter().zip(src) {
                    let d = f64::from((px >> shift) & 255) - f64::from(*s);
                    squared += d * d;
                }
            }
        }
        let mse = squared / f64::from(width * height * 3);
        10.0 * (255.0 * 255.0 / mse.max(1e-9)).log10()
    }

    #[test]
    fn frames_survive_encoding_and_decoding() {
        let (w, h) = (322, 182); // even, but not whole macroblocks
        let settings = Settings { fps: 60, bitrate: 8_000_000 };
        let mut encoder = Encoder::new(w, h, settings).unwrap();
        let mut gpu = Decoder::with_gpu(true).unwrap();
        let mut cpu = Decoder::with_gpu(false).unwrap();
        println!("decoding with {} and {}", gpu.name(), cpu.name());
        for i in 0..8 {
            let rgba = frame(w, h, i * 3);
            let au = encoder.encode(&rgba, i == 5).unwrap().expect("a frame comes out for every frame in");
            assert_eq!(h264::is_keyframe(&au), i == 0 || i == 5, "frame {i}");
            if i == 0 || i == 5 {
                assert!(h264::has_parameter_sets(&au), "keyframes carry SPS and PPS");
            }
            for decoder in [&mut gpu, &mut cpu] {
                let mut quality = 0.0;
                let shown = decoder
                    .decode(&au, |picture| {
                        assert!(picture.width >= w && picture.height >= h);
                        quality = psnr(&rgba, w, h, picture);
                    })
                    .unwrap();
                assert!(shown, "frame {i} came out of {} at once", decoder.name());
                // A broken stream or mismatched colors land far below this.
                assert!(quality > 25.0, "frame {i} decoded at {quality:.1} dB by {}", decoder.name());
            }
        }
    }

    #[test]
    #[ignore = "benchmark: cargo test --release -p deskbridge-video bench -- --ignored --nocapture"]
    fn bench_scrolling_video() {
        use std::time::Duration;
        for (w, h, s) in [(3024u32, 1964u32, 2u32), (1512, 982, 1)] {
            let page = crate::testing::desktop_page(w, h * 4, s);
            let at = |top: u32| &page[(top * w * 4) as usize..((top + h) * w * 4) as usize];
            let settings = Settings { fps: 60, bitrate: Settings::default_bitrate(w, h, 60) };
            let mut encoder = Encoder::new(w, h, settings).unwrap();
            let mut decoder = Decoder::new().unwrap();
            let mut cpu = Decoder::with_gpu(false).unwrap();
            let mut cpu_time = Duration::ZERO;

            // The conversion alone, which the Mac encoder does too.
            let (ew, eh) = color::even_size(w, h);
            let (mut y, mut uv) = (vec![0; (ew * eh) as usize], vec![0; (ew * eh / 2) as usize]);
            let start = Instant::now();
            for i in 0..10 {
                color::rgba_to_nv12(at(i * 7), w, h, &mut y, ew as usize, &mut uv, ew as usize);
            }
            let convert = start.elapsed() / 10;

            let frames = 60u32;
            let (mut enc_time, mut dec_time, mut back_time) = (Duration::ZERO, Duration::ZERO, Duration::ZERO);
            let (mut bytes, mut biggest, mut first, mut quality) = (0usize, 0usize, 0usize, 0f64);
            let mut pixels = vec![0u32; (w * h) as usize];
            for i in 0..=frames {
                // 30 points a frame, as the JPEG benchmark scrolled.
                let rgba = at(i * 30 * s);
                let t = Instant::now();
                let au = encoder.encode(rgba, false).unwrap().unwrap();
                let encoded = t.elapsed();
                let t = Instant::now();
                assert!(cpu.decode(&au, |_| {}).unwrap());
                if i > 0 {
                    cpu_time += t.elapsed();
                }
                let t = Instant::now();
                let (mut back, mut inside) = (Duration::ZERO, Duration::ZERO);
                decoder
                    .decode(&au, |picture| {
                        let entered = Instant::now();
                        for (row, line) in pixels.chunks_mut(w as usize).enumerate() {
                            crate::nv12_row_to_xrgb(picture, row, 0, line);
                        }
                        back = entered.elapsed();
                        if i % 10 == 5 {
                            quality += psnr(rgba, w, h, picture);
                        }
                        inside = entered.elapsed();
                    })
                    .unwrap();
                let decoded = t.elapsed() - inside;
                if i == 0 {
                    first = au.len();
                    continue;
                }
                enc_time += encoded;
                dec_time += decoded;
                back_time += back;
                bytes += au.len();
                biggest = biggest.max(au.len());
            }
            let n = frames as usize;
            println!(
                "{w}x{h} at {} Mbit/s: keyframe {} KB; scrolling {} KB a frame (largest {} KB) = {:.0} Mbit/s at 60 fps; {:.1} dB",
                settings.bitrate / 1_000_000,
                first / 1024,
                bytes / n / 1024,
                biggest / 1024,
                (bytes / n) as f64 * 8.0 * 60.0 / 1e6,
                quality / 6.0,
            );
            println!(
                "  per frame: RGBA to NV12 {:.1} ms, encode (with conversion) {:.1} ms, decode {:.1} ms with {} ({:.1} ms on the processor), NV12 to RGB (one thread) {:.1} ms",
                convert.as_secs_f64() * 1e3,
                enc_time.as_secs_f64() * 1e3 / n as f64,
                dec_time.as_secs_f64() * 1e3 / n as f64,
                decoder.name(),
                cpu_time.as_secs_f64() * 1e3 / n as f64,
                back_time.as_secs_f64() * 1e3 / n as f64,
            );
        }
    }
}
