//! DeskBridge host: run this on the machine you want to control (your Mac).
//! It shares one display over TCP and replays the viewer's mouse and keyboard.

#[cfg(not(any(target_os = "macos", windows)))]
compile_error!("the DeskBridge host supports macOS and Windows");

mod audio;
mod encode;
mod input;
mod keymap;

use std::io::{self, BufReader, BufWriter, Write};
use std::net::{IpAddr, Shutdown, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;
use deskbridge_files::{Config, Direction, Event, Transfers, files_text, names_text, size_text};
use deskbridge_protocol::secure::{KeyExchange, Role, SecureReader, SecureWriter, SessionKeys};
use deskbridge_protocol::{
    AudioChunk, ClipboardData, DEFAULT_PORT, FrameUpdate, HostHandshake, HostMsg, PROTOCOL_VERSION,
    ViewerHandshake, ViewerMsg, read_msg, write_msg,
};
use xcap::{FrameBufferPool, Monitor, OutputSize, VideoRecorderOptions};

use audio::AudioCapture;
use encode::{Codec, Encoder};
use input::{DisplayArea, Injector};

/// Share this machine's screen with a DeskBridge viewer on your network.
#[derive(Parser, Debug)]
#[command(version)]
struct Args {
    /// Address to listen on. 0.0.0.0 accepts connections from your whole network.
    #[arg(long, default_value = "0.0.0.0")]
    bind: IpAddr,
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,
    /// Password viewers must give. Without one, a random password is printed at startup.
    #[arg(long, env = "DESKBRIDGE_PASSWORD", hide_env_values = true)]
    password: Option<String>,
    /// Which display to share (see --list-displays). Defaults to the main display.
    #[arg(long)]
    display: Option<usize>,
    /// Print the available displays and exit.
    #[arg(long)]
    list_displays: bool,
    /// Frame rate cap.
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=120))]
    fps: u32,
    /// How changed screen regions are compressed.
    #[arg(long, value_enum, default_value_t = Codec::Auto)]
    codec: Codec,
    /// JPEG quality (1-100) for the jpeg and auto codecs.
    #[arg(long, default_value_t = 75, value_parser = clap::value_parser!(u8).range(1..=100))]
    quality: u8,
    /// Send every physical pixel of a Retina display instead of its point size.
    /// Sharper when the viewer window is large, but 4x the data.
    #[arg(long)]
    native_resolution: bool,
    /// Show the screen but ignore the viewer's mouse and keyboard.
    /// Combine with --no-clipboard for a pure watch mode.
    #[arg(long)]
    view_only: bool,
    /// Don't share the clipboard with the viewer.
    #[arg(long)]
    no_clipboard: bool,
    /// Don't send this machine's sound to the viewer.
    #[arg(long)]
    no_audio: bool,
    /// Don't exchange files with the viewer.
    #[arg(long)]
    no_files: bool,
    /// Where files sent from the viewer are saved. Defaults to your Downloads folder.
    #[arg(long, value_name = "FOLDER")]
    save_to: Option<PathBuf>,
    /// Lines scrolled per mouse-wheel notch. Defaults to 3 on macOS, 1 on Windows.
    #[arg(long)]
    scroll_speed: Option<f32>,
}

/// Frames the host may send ahead of the viewer's acks. Keeping this small
/// stops a slow link from building up seconds of stale frames.
const MAX_FRAMES_IN_FLIGHT: u64 = 2;

/// Sound chunks (10-20 ms each) that may wait for the connection. When it
/// stalls for longer, newer sound is dropped instead of building up delay.
const AUDIO_QUEUE: usize = 32;

/// The encrypted sending half of the connection, shared by the screen,
/// clipboard and sound senders.
type Writer = SecureWriter<BufWriter<TcpStream>>;

fn lock(writer: &Mutex<Writer>) -> MutexGuard<'_, Writer> {
    writer.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Send one message right away.
fn send(writer: &Mutex<Writer>, msg: &HostMsg) -> io::Result<()> {
    let mut w = lock(writer);
    w.send(msg)?;
    w.flush()
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();

    #[cfg(windows)]
    unsafe {
        // Physical pixels everywhere, so capture and mouse coordinates agree.
        use windows_sys::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
        };
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let monitors = Monitor::all().context("cannot list displays")?;
    if args.list_displays {
        for (i, m) in monitors.iter().enumerate() {
            println!("{i}: {}", describe_monitor(m));
        }
        return Ok(());
    }
    let index = match args.display {
        Some(i) => i,
        None => monitors.iter().position(|m| m.is_primary().unwrap_or(false)).unwrap_or(0),
    };
    let monitor = monitors
        .get(index)
        .with_context(|| format!("there is no display {index}; see --list-displays"))?
        .clone();

    let password = args.password.clone().unwrap_or_else(random_password);
    let listener = TcpListener::bind((args.bind, args.port))
        .with_context(|| format!("cannot listen on {}:{}", args.bind, args.port))?;
    let lan_ip = if args.bind.is_unspecified() {
        lan_ip().map_or_else(|| "<this machine's IP>".to_string(), |ip| ip.to_string())
    } else {
        args.bind.to_string()
    };

    println!();
    println!("DeskBridge host is ready");
    println!("  Display:  {index}: {}", describe_monitor(&monitor));
    println!("  Address:  {lan_ip}:{}", args.port);
    if args.password.is_some() {
        println!("  Password: (as given)");
    } else {
        println!("  Password: {password}");
    }
    println!();
    println!("On your PC, run:");
    println!("  deskbridge-viewer {lan_ip} --password <password>");
    println!();

    for conn in listener.incoming() {
        let stream = match conn {
            Ok(s) => s,
            Err(e) => {
                log::warn!("accept failed: {e}");
                continue;
            }
        };
        let peer = stream.peer_addr().map_or_else(|_| "?".into(), |a| a.to_string());
        log::info!("connection from {peer}");
        match run_session(stream, &args, &password, &monitor) {
            Ok(()) => log::info!("{peer} disconnected"),
            Err(e) => log::warn!("session with {peer} ended: {e:#}"),
        }
    }
    Ok(())
}

/// State the capture loop and the input thread share.
struct Shared {
    acked: AtomicU64,
    full_frame_requested: AtomicBool,
    alive: AtomicBool,
}

fn run_session(stream: TcpStream, args: &Args, password: &str, monitor: &Monitor) -> Result<()> {
    stream.set_nodelay(true)?;
    let keys = authenticate(&stream, password)?;
    let (reader, mut writer) = keys.into_channel(
        BufReader::new(stream.try_clone()?),
        BufWriter::with_capacity(1 << 20, stream.try_clone()?),
    );
    writer.send(&HostMsg::Welcome { host_name: host_name(), host_os: std::env::consts::OS.to_string() })?;
    writer.flush()?;

    let shared = Arc::new(Shared {
        acked: AtomicU64::new(0),
        full_frame_requested: AtomicBool::new(false),
        alive: AtomicBool::new(true),
    });

    let injector = if args.view_only {
        None
    } else {
        let area = DisplayArea {
            x: f64::from(monitor.x()?),
            y: f64::from(monitor.y()?),
            width: f64::from(monitor.width()?),
            height: f64::from(monitor.height()?),
        };
        let scroll = args.scroll_speed.unwrap_or(if cfg!(target_os = "macos") { 3.0 } else { 1.0 });
        match Injector::new(area, scroll) {
            Ok(i) => Some(i),
            Err(e) => {
                log::warn!("viewer input is disabled: {e:#}");
                None
            }
        }
    };

    // Local clipboard changes travel to the capture loop, which owns the socket writer.
    let (clipboard_out_tx, clipboard_out) = mpsc::channel::<ClipboardData>();
    let clipboard_in = if args.no_clipboard {
        None
    } else {
        deskbridge_clipboard::start(move |data| {
            let _ = clipboard_out_tx.send(data);
        })
        .map_err(|e| log::warn!("clipboard sharing is off: {e}"))
        .ok()
    };

    let writer = Arc::new(Mutex::new(writer));

    // Sound starts when the viewer asks for it (see input_loop).
    let (audio_tx, audio_rx) = mpsc::sync_channel::<AudioChunk>(AUDIO_QUEUE);
    let audio_thread = {
        let (writer, shared) = (writer.clone(), shared.clone());
        thread::Builder::new().name("sound-send".into()).spawn(move || send_audio(&audio_rx, &writer, &shared))?
    };

    let transfers = file_transfers(args, &writer);

    let input_thread = {
        let shared = shared.clone();
        let clipboard_in = clipboard_in.clone();
        let audio_tx = (!args.no_audio).then_some(audio_tx);
        thread::Builder::new()
            .name("input".into())
            .spawn(move || input_loop(reader, &shared, injector, clipboard_in, audio_tx, transfers))?
    };

    let result = stream_screen(&writer, args, monitor, &shared, &clipboard_out);

    shared.alive.store(false, Ordering::Release);
    let _ = stream.shutdown(Shutdown::Both); // unblocks the input thread
    let _ = input_thread.join();
    let _ = audio_thread.join();
    drop(clipboard_in); // stops the clipboard thread
    result
}

const THIS_MACHINE: &str = if cfg!(target_os = "macos") { "the Mac" } else { "the host" };

/// Files dropped on the viewer arrive here; the viewer can ask for the
/// files copied here.
fn file_transfers(args: &Args, writer: &Arc<Mutex<Writer>>) -> Transfers {
    let on = !args.no_files;
    let config = Config {
        save_to: on.then(|| args.save_to.clone().unwrap_or_else(deskbridge_files::downloads_folder)),
        accept_unrequested: true,
        copied_files: on.then(|| Box::new(copied_files) as deskbridge_files::CopiedFiles),
        refusal: format!("file transfer is turned off on {THIS_MACHINE} (--no-files)"),
    };
    let writer = writer.clone();
    Transfers::new(config, move |msg| send(&writer, &HostMsg::Files(msg)).is_ok(), log_transfer)
}

fn copied_files() -> Result<Vec<PathBuf>, String> {
    let files = deskbridge_clipboard::copied_files()?;
    if files.is_empty() {
        return Err(if cfg!(target_os = "macos") {
            "no files are copied on the Mac: select them in Finder and press Ctrl+C (that's ⌘C) first".into()
        } else {
            "no files are copied on the host: select them in Explorer and press Ctrl+C first".into()
        });
    }
    Ok(files)
}

fn log_transfer(event: Event) {
    match event {
        Event::Started { direction: Direction::Receiving, files, bytes, .. } => {
            log::info!("files: receiving {} ({}) from the viewer", files_text(files), size_text(bytes));
        }
        Event::Started { direction: Direction::Sending, files, bytes, .. } => {
            log::info!("files: sending {} ({}) copied here to the viewer", files_text(files), size_text(bytes));
        }
        Event::Saved { direction: Direction::Receiving, folder, names, .. } => {
            log::info!("files: saved {} in {folder}", names_text(&names));
        }
        Event::Saved { direction: Direction::Sending, folder, names, .. } => {
            log::info!("files: the viewer saved {} in {folder}", names_text(&names));
        }
        Event::Failed { direction, reason, .. } => {
            let what = if direction == Direction::Receiving { "receiving" } else { "sending" };
            log::warn!("files: {what} stopped: {reason}");
        }
        Event::Progress { .. } => {}
    }
}

/// Sends captured sound as it arrives. Sound skips the frame flow control:
/// the viewer's buffer covers the moments a large frame holds up the line.
fn send_audio(chunks: &Receiver<AudioChunk>, writer: &Mutex<Writer>, shared: &Shared) {
    while shared.alive.load(Ordering::Acquire) {
        let chunk = match chunks.recv_timeout(Duration::from_millis(200)) {
            Ok(chunk) => chunk,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let mut w = lock(writer);
        let sent = std::iter::once(chunk)
            .chain(chunks.try_iter())
            .try_for_each(|chunk| w.send(&HostMsg::Audio(chunk)))
            .and_then(|()| w.flush());
        if sent.is_err() {
            return;
        }
    }
}

/// Run the password-authenticated key exchange. On success both sides hold
/// the same session keys and have proved to each other that they know the
/// password, which itself never crosses the network.
fn authenticate(stream: &TcpStream, password: &str) -> Result<SessionKeys> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let (exchange, spake) = KeyExchange::start(Role::Host, password);
    let mut w = stream;
    write_msg(&mut w, &HostHandshake::Challenge { version: PROTOCOL_VERSION, spake })?;
    w.flush()?;

    let mut buf = Vec::new();
    let ViewerHandshake::Hello { version, spake, proof } = read_msg(&mut &*stream, &mut buf)
        .context("the viewer's greeting was unreadable (is it an older version?)")?;
    let outcome = if version != PROTOCOL_VERSION {
        Err(format!("host speaks protocol {PROTOCOL_VERSION}, viewer speaks {version}"))
    } else {
        match exchange.finish(&spake) {
            Ok(keys) if keys.verify_peer_proof(&proof) => Ok(keys),
            Ok(_) => Err("wrong password".to_string()),
            Err(e) => Err(e.to_string()),
        }
    };
    let keys = match outcome {
        Ok(keys) => keys,
        Err(reason) => {
            let _ = write_msg(&mut w, &HostHandshake::Refused { reason: reason.clone() });
            let _ = w.flush();
            // Slow down password guessing: connections are served one at a time.
            thread::sleep(Duration::from_secs(2));
            bail!("refused viewer: {reason}");
        }
    };

    write_msg(&mut w, &HostHandshake::Accepted { proof: keys.proof() })?;
    w.flush()?;
    stream.set_read_timeout(None)?;
    log::info!("viewer authenticated; the connection is encrypted");
    Ok(keys)
}

fn input_loop(
    mut reader: SecureReader<BufReader<TcpStream>>,
    shared: &Shared,
    mut injector: Option<Injector>,
    clipboard: Option<Sender<ClipboardData>>,
    audio: Option<SyncSender<AudioChunk>>,
    transfers: Transfers,
) {
    let mut capture: Option<AudioCapture> = None;
    loop {
        match reader.recv::<ViewerMsg>() {
            Ok(ViewerMsg::Ack { seq }) => {
                shared.acked.fetch_max(seq, Ordering::AcqRel);
            }
            Ok(ViewerMsg::Input(event)) => {
                if let Some(injector) = injector.as_mut()
                    && let Err(e) = injector.handle(event)
                {
                    log::debug!("could not replay {event:?}: {e:#}");
                }
            }
            Ok(ViewerMsg::RequestFullFrame) => {
                shared.full_frame_requested.store(true, Ordering::Release);
            }
            Ok(ViewerMsg::Clipboard(data)) => {
                if let Some(clipboard) = &clipboard {
                    let _ = clipboard.send(data);
                }
            }
            Ok(ViewerMsg::SetAudio { enabled: false }) => capture = None,
            Ok(ViewerMsg::SetAudio { enabled: true }) => {
                if capture.is_none()
                    && let Some(audio) = &audio
                {
                    let audio = audio.clone();
                    // A full queue means the connection is stalled: drop sound
                    // rather than play it late.
                    match audio::start(move |chunk| {
                        let _ = audio.try_send(chunk);
                    }) {
                        Ok(c) => capture = Some(c),
                        Err(e) => log::warn!("sound is off: {e:#}"),
                    }
                }
            }
            Ok(ViewerMsg::Files(msg)) => transfers.handle(msg),
            Err(e) => {
                log::debug!("input stream closed: {e}");
                break;
            }
        }
    }
    shared.alive.store(false, Ordering::Release);
    drop(capture);
    drop(transfers); // stops transfers and deletes partly received files
    // Dropping the injector releases any keys or buttons still held.
}

fn stream_screen(
    writer: &Mutex<Writer>,
    args: &Args,
    monitor: &Monitor,
    shared: &Shared,
    clipboard: &Receiver<ClipboardData>,
) -> Result<()> {
    let pool = FrameBufferPool::new(3);
    let options = VideoRecorderOptions::default()
        .fps(args.fps)
        // The viewer draws its own (local) pointer, which never lags.
        .captures_cursor(false)
        .output_size(if args.native_resolution { OutputSize::Native } else { OutputSize::Logical })
        .channel_capacity(1)
        .buffer_pool(pool.clone());
    let (recorder, frames) = monitor
        .video_recorder_with_options(options)
        .context("cannot start screen capture (on macOS, allow Screen Recording for your terminal app)")?;
    recorder.start().context("cannot start screen capture")?;
    let _awake = KeepAwake::start();

    let mut encoder = Encoder::new(args.codec, args.quality);
    let mut seq = 0u64;
    let mut stats = Stats::new();

    let result = loop {
        if !shared.alive.load(Ordering::Acquire) {
            break Ok(());
        }
        // Clipboard changes are not held back by frame flow control.
        if let Err(e) = clipboard.try_iter().try_for_each(|data| send(writer, &HostMsg::Clipboard(data))) {
            break Err(e).context("viewer connection lost");
        }
        if seq >= shared.acked.load(Ordering::Acquire) + MAX_FRAMES_IN_FLIGHT {
            thread::sleep(Duration::from_millis(1));
            continue;
        }
        if shared.full_frame_requested.swap(false, Ordering::AcqRel) {
            encoder.request_full();
        }

        let received = frames.recv_timeout(Duration::from_millis(50));
        let now = Instant::now();
        let rects = match received {
            Ok(frame) if frame.raw.len() == frame.width as usize * frame.height as usize * 4 => {
                let (rects, old) = encoder.encode_frame(frame.width, frame.height, frame.raw, now);
                if let Some(old) = old {
                    pool.recycle(old);
                }
                rects
            }
            Ok(_) => continue, // not an 8-bit RGBA frame
            Err(RecvTimeoutError::Timeout) => encoder.refresh(now),
            Err(RecvTimeoutError::Disconnected) => break Err(anyhow::anyhow!("screen capture stopped")),
        };
        if rects.is_empty() {
            continue;
        }

        seq += 1;
        let (width, height) = encoder.size();
        let bytes: usize = rects.iter().map(|r| r.data.len()).sum();
        let update = HostMsg::Frame(FrameUpdate { seq, width, height, rects });
        if let Err(e) = send(writer, &update) {
            break Err(e).context("viewer connection lost");
        }
        stats.record(bytes, now.elapsed());
    };
    let _ = recorder.stop();
    result
}

/// Logs throughput every few seconds while a viewer is connected.
struct Stats {
    since: Instant,
    frames: u32,
    bytes: usize,
    encode_time: Duration,
}

impl Stats {
    fn new() -> Self {
        Self { since: Instant::now(), frames: 0, bytes: 0, encode_time: Duration::ZERO }
    }

    fn record(&mut self, bytes: usize, encode_time: Duration) {
        self.frames += 1;
        self.bytes += bytes;
        self.encode_time += encode_time;
        let elapsed = self.since.elapsed();
        if elapsed >= Duration::from_secs(5) {
            let secs = elapsed.as_secs_f64();
            log::info!(
                "{:.1} updates/s, {:.1} Mbit/s, {:.1} ms to encode and send each",
                f64::from(self.frames) / secs,
                self.bytes as f64 * 8.0 / secs / 1e6,
                self.encode_time.as_secs_f64() * 1e3 / f64::from(self.frames),
            );
            *self = Self::new();
        }
    }
}

/// Keeps the Mac's display awake while a viewer is connected, so the screen
/// does not sleep or lock mid-session. Does nothing elsewhere.
struct KeepAwake(Option<std::process::Child>);

impl KeepAwake {
    fn start() -> Self {
        if !cfg!(target_os = "macos") {
            return Self(None);
        }
        // -d: no display sleep, -i: no idle sleep, -w: stop when we exit.
        let pid = std::process::id().to_string();
        let child = std::process::Command::new("caffeinate")
            .args(["-d", "-i", "-w", &pid])
            .spawn()
            .map_err(|e| log::warn!("could not run caffeinate: {e}"))
            .ok();
        Self(child)
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn describe_monitor(m: &Monitor) -> String {
    let name = m.friendly_name().or_else(|_| m.name()).unwrap_or_else(|_| "display".into());
    format!(
        "{name}, {}x{} at scale {}{}",
        m.width().unwrap_or(0),
        m.height().unwrap_or(0),
        m.scale_factor().unwrap_or(1.0),
        if m.is_primary().unwrap_or(false) { " (main)" } else { "" }
    )
}

/// 12 characters from an alphabet without look-alikes, grouped for reading aloud.
fn random_password() -> String {
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    (0..3)
        .map(|_| {
            (0..4)
                .map(|_| ALPHABET[rand::random_range(0..ALPHABET.len())] as char)
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("-")
}

/// The address other machines on the LAN reach us at. Connecting a UDP
/// socket sends nothing; it only makes the OS pick the outgoing interface.
fn lan_ip() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?; // TEST-NET-1, never routed to anyone
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

fn host_name() -> String {
    #[cfg(target_os = "macos")]
    let output = std::process::Command::new("scutil").args(["--get", "ComputerName"]).output();
    #[cfg(not(target_os = "macos"))]
    let output = std::process::Command::new("hostname").output();
    output
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "host".into())
}
