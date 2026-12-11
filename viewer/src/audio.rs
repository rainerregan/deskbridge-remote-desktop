//! Plays the host's sound on this machine's default output device.
//!
//! Sound arrives in bursts, and the host's clock runs a little faster or
//! slower than ours, so it passes through a small buffer ([`Playback`]):
//! - Playback starts once the target amount is buffered (60 ms at first).
//! - The playback speed is nudged by up to 0.5% to hold the buffer at its
//!   target. The same resampling converts between sample rates.
//! - When the buffer runs dry while sound is still coming, the target grows
//!   by 20 ms, up to 300 ms, so it happens less often.
//! - When a stall makes a backlog arrive at once, the late part is skipped.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;

use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use deskbridge_protocol::AudioChunk;

const START_LATENCY_MS: f64 = 60.0;
const LATENCY_STEP_MS: f64 = 20.0;
const MAX_LATENCY_MS: f64 = 300.0;
/// A backlog this far beyond the target is skipped rather than played late.
const SKIP_AFTER_MS: f64 = 150.0;
/// A gap in the sound longer than this means the host went quiet, not that
/// its sound was late.
const SILENCE_GAP_MS: f64 = 500.0;
const MAX_SPEED_CHANGE: f64 = 0.005;

/// The buffer between the network and the sound device.
pub struct Playback {
    queue: VecDeque<[f32; 2]>,
    src_rate: u32,
    dst_rate: u32,
    /// Position between `queue[0]` and `queue[1]`, for resampling.
    pos: f64,
    target_ms: f64,
    average_ms: f64,
    playing: bool,
    /// Output frames since sound last arrived.
    since_push: u64,
    /// Output frames of silence since the buffer last ran dry, if it did.
    starved: Option<u64>,
}

impl Playback {
    pub fn new(dst_rate: u32) -> Self {
        Self {
            queue: VecDeque::new(),
            src_rate: 0,
            dst_rate: dst_rate.max(1),
            pos: 0.0,
            target_ms: START_LATENCY_MS,
            average_ms: 0.0,
            playing: false,
            since_push: 0,
            starved: None,
        }
    }

    fn buffered_ms(&self) -> f64 {
        if self.src_rate == 0 { 0.0 } else { self.queue.len() as f64 * 1000.0 / f64::from(self.src_rate) }
    }

    fn output_ms(&self, frames: u64) -> f64 {
        frames as f64 * 1000.0 / f64::from(self.dst_rate)
    }

    /// Queue sound from the host. Returns the new buffer target if late sound
    /// made it grow.
    pub fn push(&mut self, chunk: &AudioChunk) -> Option<f64> {
        if chunk.sample_rate == 0 || chunk.frame_count() == 0 {
            return None;
        }
        if chunk.sample_rate != self.src_rate {
            self.queue.clear();
            self.pos = 0.0;
            self.src_rate = chunk.sample_rate;
            self.playing = false;
            self.starved = None;
        }
        let mut raised = None;
        if let Some(starved) = self.starved.take()
            && self.output_ms(starved) < SILENCE_GAP_MS
            && self.target_ms < MAX_LATENCY_MS
        {
            self.target_ms = (self.target_ms + LATENCY_STEP_MS).min(MAX_LATENCY_MS);
            raised = Some(self.target_ms);
        }
        self.since_push = 0;
        self.queue.extend(chunk.frames());

        // After a stall the backlog arrives at once: skip what is too late.
        if self.buffered_ms() > self.target_ms + SKIP_AFTER_MS {
            let keep = (self.target_ms * f64::from(self.src_rate) / 1000.0) as usize;
            let skip = self.queue.len().saturating_sub(keep);
            self.queue.drain(..skip);
            self.pos = 0.0;
        }
        raised
    }

    /// Fill a device buffer of interleaved samples with `channels` per frame.
    pub fn fill(&mut self, out: &mut [f32], channels: usize) {
        out.fill(0.0);
        if channels == 0 || self.src_rate == 0 {
            return;
        }
        let frames = (out.len() / channels) as u64;
        self.since_push += frames;
        if !self.playing {
            // Start at the target, or when sound stopped coming with less
            // than that buffered (a short sound effect).
            let quiet = self.output_ms(self.since_push) >= self.target_ms;
            if self.buffered_ms() >= self.target_ms || (quiet && !self.queue.is_empty()) {
                self.playing = true;
                self.average_ms = self.buffered_ms();
            } else {
                if let Some(starved) = &mut self.starved {
                    *starved += frames;
                }
                return;
            }
        }

        self.average_ms += (self.buffered_ms() - self.average_ms) * 0.05;
        let error = ((self.average_ms - self.target_ms) / self.target_ms).clamp(-1.0, 1.0);
        let step = f64::from(self.src_rate) / f64::from(self.dst_rate) * (1.0 + error * MAX_SPEED_CHANGE);
        for (i, frame) in out.chunks_exact_mut(channels).enumerate() {
            if self.queue.len() < 2 {
                self.queue.clear();
                self.pos = 0.0;
                self.playing = false;
                self.starved = Some(frames - i as u64);
                return;
            }
            let (a, b, t) = (self.queue[0], self.queue[1], self.pos as f32);
            let left = a[0] + (b[0] - a[0]) * t;
            let right = a[1] + (b[1] - a[1]) * t;
            match frame {
                [mono] => *mono = (left + right) * 0.5,
                [l, r, ..] => (*l, *r) = (left, right),
                [] => {}
            }
            self.pos += step;
            while self.pos >= 1.0 && !self.queue.is_empty() {
                self.queue.pop_front();
                self.pos -= 1.0;
            }
        }
    }
}

fn lock(playback: &Mutex<Playback>) -> MutexGuard<'_, Playback> {
    playback.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Plays sound until dropped.
pub struct Player {
    playback: Arc<Mutex<Playback>>,
    _stop: mpsc::Sender<()>,
}

impl Player {
    /// Open the default output device.
    pub fn start() -> Result<Player> {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        // The stream stays on the thread that made it, which ends when the Player is dropped.
        thread::Builder::new().name("sound-play".into()).spawn(move || match open() {
            Ok((stream, playback, description)) => {
                let _ = ready_tx.send(Ok((playback, description)));
                let _ = stop_rx.recv();
                drop(stream);
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
            }
        })?;
        let (playback, description) = ready_rx.recv().map_err(|_| anyhow!("the sound thread stopped"))??;
        log::info!("playing the host's sound on {description}");
        Ok(Player { playback, _stop: stop_tx })
    }

    pub fn push(&self, chunk: &AudioChunk) {
        if let Some(ms) = lock(&self.playback).push(chunk) {
            log::info!("sound arrived late; buffering {ms:.0} ms of it from now on");
        }
    }
}

fn open() -> Result<(Stream, Arc<Mutex<Playback>>, String)> {
    let device = cpal::default_host().default_output_device().context("there is no sound output device")?;
    let supported = device.default_output_config().context("cannot read the sound output format")?;
    let config = supported.config();
    let name = device.description().map_or_else(|_| "the default output".to_string(), |d| d.to_string());
    let description = format!("{name} ({} Hz)", config.sample_rate);
    let playback = Arc::new(Mutex::new(Playback::new(config.sample_rate)));
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, config, playback.clone()),
        SampleFormat::I16 => build::<i16>(&device, config, playback.clone()),
        SampleFormat::I32 => build::<i32>(&device, config, playback.clone()),
        SampleFormat::U16 => build::<u16>(&device, config, playback.clone()),
        other => bail!("unsupported sound format {other:?}"),
    }?;
    stream.play().context("cannot start sound playback")?;
    Ok((stream, playback, description))
}

fn build<T>(device: &Device, config: StreamConfig, playback: Arc<Mutex<Playback>>) -> Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = usize::from(config.channels);
    let mut mix = Vec::new();
    let stream = device.build_output_stream::<T, _, _>(
        config,
        move |out: &mut [T], _| {
            mix.resize(out.len(), 0.0);
            lock(&playback).fill(&mut mix, channels);
            for (sample, &value) in out.iter_mut().zip(&mix) {
                *sample = T::from_sample(value);
            }
        },
        |e| match e.kind() {
            cpal::ErrorKind::Xrun => log::debug!("sound playback: {e}"),
            _ => log::warn!("sound playback: {e}"),
        },
        None,
    )?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    /// `ms` of stereo sound whose left channel counts up from `start`.
    fn chunk(rate: u32, ms: u32, start: usize) -> AudioChunk {
        let frames = (rate * ms / 1000) as usize;
        AudioChunk::from_frames(rate, (start..start + frames).map(|i| [(i % 1000) as f32 / 1000.0, -0.25]))
    }

    /// Run the device for `ms` in 10 ms callbacks; returns the stereo output.
    fn play(p: &mut Playback, ms: u32) -> Vec<f32> {
        let mut out = Vec::new();
        for _ in 0..ms / 10 {
            let mut buf = vec![0.0; (p.dst_rate / 100) as usize * 2];
            p.fill(&mut buf, 2);
            out.extend(buf);
        }
        out
    }

    #[test]
    fn waits_for_the_target_then_plays_sound_unchanged() {
        let mut p = Playback::new(RATE);
        let first = chunk(RATE, 30, 0);
        p.push(&first);
        assert!(play(&mut p, 10).iter().all(|&s| s == 0.0), "silent until 60 ms are buffered");

        p.push(&chunk(RATE, 30, 1440));
        let out = play(&mut p, 10);
        let expected: Vec<f32> = first.frames().take(480).flatten().collect();
        assert_eq!(&out[..], &expected[..], "same rate, buffer on target: samples pass through untouched");
    }

    #[test]
    fn converts_between_sample_rates() {
        let mut p = Playback::new(RATE);
        p.push(&chunk(44_100, 200, 0));
        play(&mut p, 100);
        // 100 ms at 48 kHz consumes ~4410 source frames, a little more
        // because the buffer is above its target.
        let left = p.queue.len();
        assert!((4380..=4415).contains(&left), "{left} frames left");
    }

    #[test]
    fn mono_and_surround_devices_get_the_right_channels() {
        let mut p = Playback::new(RATE);
        p.push(&AudioChunk::from_frames(RATE, std::iter::repeat_n([0.5, -0.5], 4800)));
        p.push(&AudioChunk::from_frames(RATE, std::iter::repeat_n([0.5, -0.5], 4800)));

        let mut mono = vec![1.0; 4];
        p.fill(&mut mono, 1);
        assert!(mono.iter().all(|s| s.abs() < 1e-3), "mono is the average of left and right");

        let mut surround = vec![1.0; 12];
        p.fill(&mut surround, 6);
        for frame in surround.chunks(6) {
            assert!((frame[0] - 0.5).abs() < 1e-3 && (frame[1] + 0.5).abs() < 1e-3);
            assert!(frame[2..].iter().all(|&s| s == 0.0));
        }
    }

    #[test]
    fn late_sound_raises_the_target_but_silence_does_not() {
        let mut p = Playback::new(RATE);
        p.push(&chunk(RATE, 60, 0));
        play(&mut p, 100); // plays 60 ms, then runs dry for 40 ms
        assert_eq!(p.push(&chunk(RATE, 10, 0)), Some(80.0), "a 40 ms gap means sound was late");

        p.push(&chunk(RATE, 80, 0));
        play(&mut p, 1200); // plays it all, then a long quiet spell
        assert_eq!(p.push(&chunk(RATE, 10, 0)), None, "the host simply went quiet");
        assert_eq!(p.target_ms, 80.0);
    }

    #[test]
    fn a_backlog_after_a_stall_is_skipped() {
        let mut p = Playback::new(RATE);
        p.push(&chunk(RATE, 500, 0));
        assert!((p.buffered_ms() - START_LATENCY_MS).abs() < 1.0, "{} ms buffered", p.buffered_ms());
        // The newest sound is kept: the first frame left is the one from 440 ms in.
        assert_eq!(p.queue[0], chunk(RATE, 500, 0).frames().nth(21_120).unwrap());
    }

    /// Plays 300 ms of silence through the real output device.
    #[test]
    #[ignore = "needs a sound output device; run with --ignored"]
    fn the_default_device_plays_what_arrives() {
        let player = Player::start().expect("cannot open the output device");
        let silence = AudioChunk::from_frames(RATE, std::iter::repeat_n([0.0, 0.0], 4800));
        for _ in 0..3 {
            player.push(&silence);
            thread::sleep(std::time::Duration::from_millis(100));
        }
        thread::sleep(std::time::Duration::from_millis(300));
        let p = lock(&player.playback);
        assert!(p.queue.is_empty(), "{:.0} ms still unplayed", p.buffered_ms());
        assert!(p.starved.is_some(), "the device kept asking for more after it ran out");
    }

    #[test]
    fn a_short_sound_plays_without_filling_the_buffer() {
        let mut p = Playback::new(RATE);
        p.push(&chunk(RATE, 20, 1));
        let out = play(&mut p, 100);
        assert!(out.iter().any(|&s| s != 0.0), "the 20 ms sound must not wait for more");
        assert!(p.queue.is_empty());
    }
}
