//! DeskBridge host: run this on the machine you want to control (your Mac).
//! It shares its displays over TCP, one viewer per display, and replays each
//! viewer's mouse and keyboard.

#[cfg(not(any(target_os = "macos", windows)))]
compile_error!("the DeskBridge host supports macOS and Windows");

mod audio;
mod encode;
mod input;
mod keymap;
mod menubar;
mod virtual_display;

use std::collections::HashSet;
use std::io::{self, BufReader, BufWriter, Write};
use std::net::{IpAddr, Shutdown, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;
use deskbridge_files::{Config, Direction, Event, Transfers, files_text, names_text, size_text};
use deskbridge_protocol::discovery::{self, DISCOVERY_PORT};
use deskbridge_protocol::secure::{KeyExchange, Role, SecureReader, SecureWriter, SessionKeys};
use deskbridge_protocol::{
    AudioChunk, ClipboardData, DEFAULT_PORT, DISPLAY_WAIT, DisplayInfo, FrameUpdate, HostHandshake, HostMsg,
    PEER_TIMEOUT, PROTOCOL_VERSION, VideoFrame, ViewerHandshake, ViewerMsg, read_msg, write_msg,
};
use xcap::{Frame, FrameBufferPool, FrameReceiver, Monitor, OutputSize, VideoRecorder, VideoRecorderOptions};

use audio::AudioCapture;
use encode::{Codec, Encoder, Update, VideoOptions};
use input::{DisplayArea, Injector};
use virtual_display::VirtualDisplay;

/// Share this machine's screen with a DeskBridge viewer on your network.
#[derive(Parser, Debug, Clone)]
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
    /// Which display a viewer gets unless it asks for another (see
    /// --list-displays). Defaults to the main display.
    #[arg(long)]
    display: Option<usize>,
    /// Add a software display of this many pixels to the Mac while the host
    /// runs, such as 2560x1440 to match a monitor on the PC. macOS treats it
    /// as a second monitor; a viewer shows it with --display or
    /// --all-displays. Repeat the option for more than one.
    #[arg(long, value_name = "WIDTHxHEIGHT", value_parser = parse_size)]
    virtual_display: Vec<(u32, u32)>,
    /// Print the available displays and exit.
    #[arg(long)]
    list_displays: bool,
    /// Frame rate cap.
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..=120))]
    fps: u32,
    /// How changed screen regions are compressed.
    #[arg(long, value_enum, default_value_t = Codec::Auto)]
    codec: Codec,
    /// JPEG quality (1-100) for the jpeg and auto codecs.
    #[arg(long, default_value_t = 75, value_parser = clap::value_parser!(u8).range(1..=100))]
    quality: u8,
    /// Video bitrate in Mbit/s while the screen moves (auto codec, with a
    /// viewer that decodes video). Defaults to 0.15 bit per pixel per frame:
    /// 53 on a Retina MacBook screen, 13 at its point size.
    #[arg(long, value_name = "MBIT", value_parser = clap::value_parser!(u32).range(1..=500))]
    bitrate: Option<u32>,
    /// How much detail to send from a Retina display (macOS).
    #[arg(long, value_enum, default_value_t = Resolution::Auto)]
    resolution: Resolution,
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
    /// Don't answer viewers that look for hosts on the network. They can
    /// still connect by address.
    #[arg(long)]
    no_discovery: bool,
    /// Run in the Mac's menu bar instead of a terminal: the host stays
    /// ready, and its icon shows the address and password. The DeskBridge
    /// app does this by itself.
    #[arg(long)]
    menu_bar: bool,
    /// With --menu-bar: build the menu, report it, and exit (for testing).
    #[arg(long, hide = true, requires = "menu_bar")]
    check: bool,
    /// Send a scrolling test page instead of the screen (for testing).
    #[arg(long, hide = true)]
    test_pattern: bool,
    /// Write the app's icon into FOLDER in every size a Mac app needs, and
    /// exit (for packaging).
    #[arg(long, hide = true, value_name = "FOLDER")]
    write_icons: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
enum Resolution {
    /// The point size while the viewer window shows the screen no bigger
    /// than that, every pixel once it shows it bigger.
    Auto,
    /// The display's size in points: a quarter of the pixels on Retina.
    Points,
    /// Every physical pixel: sharpest, but 4x the data on Retina.
    Native,
}

/// The size in points of the `--test-pattern` page: a 14-inch MacBook Pro
/// screen, which has twice as many pixels each way.
const TEST_PAGE: (u32, u32) = (1512, 982);

/// Frames the host may send ahead of the viewer's acks. Keeping this small
/// stops a slow link from building up seconds of stale frames.
const MAX_FRAMES_IN_FLIGHT: u64 = 2;

/// Sound chunks (10-20 ms each) and ping answers that may wait for the
/// connection. When it stalls for longer, newer ones are dropped instead of
/// building up delay.
const EXTRAS_QUEUE: usize = 32;

/// What the extras thread sends besides the screen.
enum Extra {
    Audio(AudioChunk),
    Pong(u64),
}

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
    let args = Args::parse();
    let mut logger = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));
    // An app has no terminal to write its log to.
    #[cfg(target_os = "macos")]
    if !args.check
        && let Some(file) = menubar::log_file()
    {
        logger.target(env_logger::Target::Pipe(Box::new(file)));
    }
    logger.init();
    if let Some(folder) = &args.write_icons {
        return write_icons(folder);
    }

    #[cfg(windows)]
    unsafe {
        // Physical pixels everywhere, so capture and mouse coordinates agree.
        use windows_sys::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
        };
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    #[cfg(target_os = "macos")]
    if args.menu_bar || (menubar::started_as_an_app() && !args.list_displays) {
        return menubar::run(args);
    }
    #[cfg(not(target_os = "macos"))]
    if args.menu_bar {
        bail!("only a Mac has a menu bar; start the host without --menu-bar");
    }
    run_in_terminal(args)
}

/// The sizes of a Mac app's icon, under the names `iconutil` expects.
fn icon_files() -> Vec<(String, u32)> {
    let mut files = Vec::new();
    for points in [16, 32, 128, 256, 512] {
        files.push((format!("icon_{points}x{points}.png"), points));
        files.push((format!("icon_{points}x{points}@2x.png"), points * 2));
    }
    files
}

fn write_icons(folder: &std::path::Path) -> Result<()> {
    use deskbridge_protocol::icon::{Look, png};
    std::fs::create_dir_all(folder).with_context(|| format!("cannot make {}", folder.display()))?;
    for (name, pixels) in icon_files() {
        let path = folder.join(name);
        std::fs::write(&path, png(pixels, Look::Colour)).with_context(|| format!("cannot write {}", path.display()))?;
    }
    Ok(())
}

/// The host as a command: print how to connect, then serve until stopped.
fn run_in_terminal(args: Args) -> Result<()> {
    // Software displays stay until the host exits.
    let mut software = Vec::new();
    for (&(width, height), number) in args.virtual_display.iter().zip(1..) {
        match VirtualDisplay::create(width, height, number) {
            Ok(display) if display.monitor(Duration::from_secs(5)).is_some() => {
                log::info!("added a {width}x{height} software display");
                software.push(display);
            }
            Ok(_) => log::warn!("macOS made a {width}x{height} software display but does not list it; going on without it"),
            Err(e) => log::warn!("no {width}x{height} software display: {e:#}"),
        }
    }

    let monitors = Monitor::all().context("cannot list displays")?;
    let describe = |m: &Monitor| {
        let added = software.iter().any(|display| m.id().ok() == Some(display.id()));
        format!("{}{}", describe_monitor(m), if added { " (software)" } else { "" })
    };
    if args.list_displays {
        for (i, m) in monitors.iter().enumerate() {
            println!("{i}: {}", describe(m));
        }
        return Ok(());
    }
    let default = default_display(&args, &monitors)?;

    let password = args.password.clone().unwrap_or_else(random_password);
    let listener = TcpListener::bind((args.bind, args.port))
        .with_context(|| format!("cannot listen on {}:{}", args.bind, args.port))?;
    let lan_ip = if args.bind.is_unspecified() {
        discovery::lan_ip().map_or_else(|| "<this machine's IP>".to_string(), |ip| ip.to_string())
    } else {
        args.bind.to_string()
    };

    println!();
    println!("DeskBridge host is ready");
    for (i, m) in monitors.iter().enumerate() {
        let label = if i == 0 { "Displays:" } else { "" };
        let shown = if i == default && monitors.len() > 1 { "  <- shown unless the viewer asks for another" } else { "" };
        println!("  {label:<9} {i}: {}{shown}", describe(m));
    }
    println!("  Address:  {lan_ip}:{}", args.port);
    if args.password.is_some() {
        println!("  Password: (as given)");
    } else {
        println!("  Password: {password}");
    }
    println!();
    println!("On your PC, run:");
    println!("  deskbridge-viewer {lan_ip} --password <password>");
    if monitors.len() > 1 {
        println!("  (add --all-displays for a window per display, or --display N for one of them)");
    }
    println!();

    answer_discovery(&args);
    let hub = Arc::new(Hub::new(args, password, || {}));
    accept_viewers(&listener, &hub);
    Ok(())
}

/// What the thread that accepts viewers, the sessions, and whatever
/// controls the host (the menu bar on a Mac) have in common.
struct Hub {
    /// The options and password the next viewer is served with. Sessions
    /// keep those they started with.
    options: Mutex<Arc<Args>>,
    password: Mutex<String>,
    seats: Seats,
    viewers: Mutex<Vec<Viewer>>,
    next_viewer: AtomicU64,
    /// Called when a viewer comes or goes.
    on_change: Box<dyn Fn() + Send + Sync>,
}

/// A viewer that is being served.
struct Viewer {
    id: u64,
    display: u32,
    peer: String,
    /// Its connection, to hang up on it.
    stream: TcpStream,
}

/// Takes its viewer off the hub's list when the session ends.
struct Serving<'a> {
    hub: &'a Hub,
    id: u64,
}

impl Hub {
    fn new(args: Args, password: String, on_change: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            options: Mutex::new(Arc::new(args)),
            password: Mutex::new(password),
            seats: Seats::default(),
            viewers: Mutex::default(),
            next_viewer: AtomicU64::new(1),
            on_change: Box::new(on_change),
        }
    }

    fn options(&self) -> Arc<Args> {
        self.options.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn password(&self) -> String {
        self.password.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Serve the next viewers with other options, or another password.
    /// Viewers that are connected are dropped: they come back by themselves
    /// and get what was set here (or are asked for the new password).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn change(&self, options: Option<Args>, password: Option<String>) {
        if let Some(options) = options {
            *self.options.lock().unwrap_or_else(PoisonError::into_inner) = Arc::new(options);
        }
        if let Some(password) = password {
            *self.password.lock().unwrap_or_else(PoisonError::into_inner) = password;
        }
        self.hang_up();
    }

    /// End every session. The viewers reconnect unless told otherwise.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn hang_up(&self) {
        for viewer in self.viewers.lock().unwrap_or_else(PoisonError::into_inner).iter() {
            let _ = viewer.stream.shutdown(Shutdown::Both);
        }
    }

    /// The viewers being served: each one's display and address.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn viewers(&self) -> Vec<(u32, String)> {
        let viewers = self.viewers.lock().unwrap_or_else(PoisonError::into_inner);
        viewers.iter().map(|viewer| (viewer.display, viewer.peer.clone())).collect()
    }

    fn serving(&self, display: u32, peer: &str, stream: &TcpStream) -> io::Result<Serving<'_>> {
        let id = self.next_viewer.fetch_add(1, Ordering::Relaxed);
        let viewer = Viewer { id, display, peer: peer.to_string(), stream: stream.try_clone()? };
        self.viewers.lock().unwrap_or_else(PoisonError::into_inner).push(viewer);
        (self.on_change)();
        Ok(Serving { hub: self, id })
    }
}

impl Drop for Serving<'_> {
    fn drop(&mut self) {
        self.hub.viewers.lock().unwrap_or_else(PoisonError::into_inner).retain(|viewer| viewer.id != self.id);
        (self.hub.on_change)();
    }
}

/// Tell viewers that look for hosts on the network that this one is here.
fn answer_discovery(args: &Args) {
    if args.no_discovery {
        return;
    }
    let socket = match UdpSocket::bind((args.bind, DISCOVERY_PORT)) {
        Ok(socket) => socket,
        Err(e) => {
            log::info!("viewers have to be given this host's address: it cannot answer their search ({e})");
            return;
        }
    };
    let (name, port) = (host_name(), args.port);
    let answer = move || {
        if let Err(e) = discovery::answer_questions(&socket, &name, std::env::consts::OS, port) {
            log::warn!("stopped answering viewers' searches: {e}");
        }
    };
    if let Err(e) = thread::Builder::new().name("discovery".into()).spawn(answer) {
        log::warn!("cannot answer viewers' searches: {e}");
    }
}

/// Serve every viewer that connects, for as long as the host runs.
fn accept_viewers(listener: &TcpListener, hub: &Arc<Hub>) {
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
        // Viewers are greeted one at a time, which keeps password guessing
        // slow. After that each display's viewer has its own thread.
        let args = hub.options();
        let session = match greet(stream, &args, &hub.password()) {
            Ok(Some(session)) => session,
            Ok(None) => {
                log::info!("told {peer} which displays there are");
                continue;
            }
            Err(e) => {
                log::warn!("turned {peer} away: {e:#}");
                continue;
            }
        };
        let hub = hub.clone();
        let serve = move || {
            let display = session.display;
            let Some(_seat) = hub.seats.take(session.display_id, DISPLAY_WAIT) else {
                log::info!("display {display} still has a viewer; turned {peer} away");
                session.turn_away(format!("display {display} already has a viewer"), true);
                return;
            };
            let _serving = match hub.serving(display, &peer, &session.stream) {
                Ok(serving) => serving,
                Err(e) => return log::warn!("cannot serve {peer}: {e}"),
            };
            match run_session(session, &args) {
                Ok(()) => log::info!("{peer} disconnected from display {display}"),
                Err(e) => log::warn!("session with {peer} on display {display} ended: {e:#}"),
            }
        };
        if let Err(e) = thread::Builder::new().name("session".into()).spawn(serve) {
            log::warn!("cannot start a session: {e}");
        }
    }
}

/// Parses a display size such as `2560x1440`.
fn parse_size(text: &str) -> Result<(u32, u32), String> {
    let (width, height) =
        text.split_once(['x', 'X']).ok_or("give the size as WIDTHxHEIGHT in pixels, such as 2560x1440")?;
    let pixels = |s: &str| s.trim().parse::<u32>().map_err(|_| format!("'{s}' is not a number of pixels"));
    let (width, height) = (pixels(width)?, pixels(height)?);
    if !(640..=7680).contains(&width) || !(480..=4320).contains(&height) {
        return Err("a display can be from 640x480 to 7680x4320 pixels".into());
    }
    Ok((width, height))
}

/// The display a viewer gets when it doesn't ask for one.
fn default_display(args: &Args, monitors: &[Monitor]) -> Result<usize> {
    match args.display {
        Some(index) if index < monitors.len() => Ok(index),
        Some(index) => Err(no_such_display(index, monitors.len())),
        None => Ok(monitors.iter().position(|m| m.is_primary().unwrap_or(false)).unwrap_or(0)),
    }
}

fn no_such_display(index: usize, count: usize) -> anyhow::Error {
    match count {
        1 => anyhow::anyhow!("there is no display {index}: this host has one display, number 0"),
        _ => anyhow::anyhow!("there is no display {index}: this host has displays 0 to {}", count.saturating_sub(1)),
    }
}

/// The displays that have a viewer. Each takes one viewer at a time.
#[derive(Default)]
struct Seats {
    taken: Mutex<HashSet<u32>>,
    freed: Condvar,
}

/// One display's place for a viewer, given back when dropped.
struct Seat<'a> {
    seats: &'a Seats,
    display_id: u32,
}

impl Seats {
    /// Take the place at display `display_id`, waiting up to `patience` for
    /// the viewer that has it to leave.
    fn take(&self, display_id: u32, patience: Duration) -> Option<Seat<'_>> {
        let taken = self.taken.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut taken, _) = self
            .freed
            .wait_timeout_while(taken, patience, |taken| taken.contains(&display_id))
            .unwrap_or_else(PoisonError::into_inner);
        // Not `then_some`: a seat made and dropped here would free the
        // display under the viewer that has it.
        taken.insert(display_id).then(|| Seat { seats: self, display_id })
    }
}

impl Drop for Seat<'_> {
    fn drop(&mut self) {
        self.seats.taken.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.display_id);
        self.seats.freed.notify_all();
    }
}

/// A viewer that proved it knows the password and said what it wants.
struct Session {
    stream: TcpStream,
    reader: SecureReader<BufReader<TcpStream>>,
    writer: Writer,
    /// The display to show, as --list-displays numbers it.
    display: u32,
    /// The system's own number for that display, which stays the same when
    /// other displays come and go.
    display_id: u32,
    displays: Vec<DisplayInfo>,
    /// Whether the viewer takes part in clipboard sharing and file transfer.
    clipboard: bool,
    files: bool,
}

impl Session {
    /// Tell the viewer why it gets no session, and hang up.
    fn turn_away(mut self, reason: String, try_again: bool) {
        let _ = self.writer.send(&HostMsg::Refused { reason, try_again }).and_then(|()| self.writer.flush());
    }
}

/// Authenticate a new connection and find the display it asks for. `None`
/// is a viewer that only asked which displays there are, and got its answer.
fn greet(stream: TcpStream, args: &Args, password: &str) -> Result<Option<Session>> {
    stream.set_nodelay(true)?;
    let keys = authenticate(&stream, password)?;
    let (mut reader, mut writer) = keys.into_channel(
        BufReader::new(stream.try_clone()?),
        BufWriter::with_capacity(1 << 20, stream.try_clone()?),
    );
    let (display, clipboard, files) = match reader.recv().context("the viewer did not say what to show")? {
        ViewerMsg::Start { display, clipboard, files } => (display, clipboard, files),
        ViewerMsg::ListDisplays => {
            let monitors = Monitor::all().context("cannot list displays")?;
            let default = default_display(args, &monitors).unwrap_or(0) as u32;
            let displays = monitors.iter().zip(0..).map(|(m, index)| display_info(m, index, args)).collect();
            let host_os = std::env::consts::OS.to_string();
            writer.send(&HostMsg::Displays { host_name: host_name(), host_os, default, displays })?;
            writer.flush()?;
            return Ok(None);
        }
        _ => bail!("the viewer did not start by saying what to show"),
    };
    let chosen = Monitor::all().context("cannot list displays").and_then(|monitors| {
        let index = match display {
            Some(index) => index as usize,
            None => default_display(args, &monitors)?,
        };
        let monitor = monitors.get(index).ok_or_else(|| no_such_display(index, monitors.len()))?;
        let displays = monitors.iter().zip(0..).map(|(m, index)| display_info(m, index, args)).collect();
        Ok((index as u32, monitor.id()?, displays))
    });
    let mut session =
        Session { stream, reader, writer, display: 0, display_id: 0, displays: Vec::new(), clipboard, files };
    match chosen {
        Ok((display, display_id, displays)) => {
            (session.display, session.display_id, session.displays) = (display, display_id, displays);
            Ok(Some(session))
        }
        Err(e) => {
            session.turn_away(format!("{e:#}"), false);
            Err(e)
        }
    }
}

/// What a viewer is told about a display. With `--test-pattern` every
/// display is the test page.
fn display_info(m: &Monitor, index: u32, args: &Args) -> DisplayInfo {
    let (width, height, scale) = if args.test_pattern {
        (TEST_PAGE.0, TEST_PAGE.1, 2.0)
    } else {
        // Only a Mac captures at a size other than the display's pixels.
        let scale = if cfg!(target_os = "macos") { m.scale_factor().unwrap_or(1.0) } else { 1.0 };
        (m.width().unwrap_or(0), m.height().unwrap_or(0), scale)
    };
    let (pixel_width, pixel_height) = pixel_size((width, height), scale, args.resolution);
    DisplayInfo {
        index,
        name: m.friendly_name().or_else(|_| m.name()).unwrap_or_else(|_| "display".into()),
        width,
        height,
        pixel_width,
        pixel_height,
        main: m.is_primary().unwrap_or(false),
    }
}

/// The most pixels the host sends of a display of `points` at `scale`.
fn pixel_size(points: (u32, u32), scale: f32, resolution: Resolution) -> (u32, u32) {
    let scale = if resolution == Resolution::Points { 1.0 } else { f64::from(scale.max(1.0)) };
    let pixels = |points: u32| (f64::from(points) * scale).round() as u32;
    (pixels(points.0), pixels(points.1))
}

/// State the capture loop and the input thread share.
struct Shared {
    acked: AtomicU64,
    full_frame_requested: AtomicBool,
    alive: AtomicBool,
    /// The viewer's window size as `width << 32 | height`, 0 until it says.
    viewport: AtomicU64,
    /// The viewer can decode H.264.
    video: AtomicBool,
}

impl Shared {
    fn viewport(&self) -> Option<(u32, u32)> {
        let packed = self.viewport.load(Ordering::Acquire);
        (packed != 0).then_some(((packed >> 32) as u32, packed as u32))
    }
}

fn run_session(session: Session, args: &Args) -> Result<()> {
    let Session { stream, reader, mut writer, display, display_id, displays, clipboard, files } = session;
    let monitor = Monitor::all()
        .context("cannot list displays")?
        .into_iter()
        .find(|m| m.id().ok() == Some(display_id))
        .with_context(|| format!("display {display} is gone"))?;
    let monitor = &monitor;
    let host_os = std::env::consts::OS.to_string();
    writer.send(&HostMsg::Welcome { host_name: host_name(), host_os, display, displays })?;
    writer.flush()?;
    log::info!("showing display {display}: {}", describe_monitor(monitor));

    let shared = Arc::new(Shared {
        acked: AtomicU64::new(0),
        full_frame_requested: AtomicBool::new(false),
        alive: AtomicBool::new(true),
        viewport: AtomicU64::new(0),
        video: AtomicBool::new(false),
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
    let clipboard_in = if args.no_clipboard || !clipboard {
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
    let (extras_tx, extras_rx) = mpsc::sync_channel::<Extra>(EXTRAS_QUEUE);
    let extras_thread = {
        let (writer, shared) = (writer.clone(), shared.clone());
        thread::Builder::new().name("extras-send".into()).spawn(move || send_extras(&extras_rx, &writer, &shared))?
    };

    let transfers = file_transfers(args, &writer, files);

    let input_thread = {
        let shared = shared.clone();
        let clipboard_in = clipboard_in.clone();
        let audio_on = !args.no_audio;
        thread::Builder::new()
            .name("input".into())
            .spawn(move || input_loop(reader, &shared, injector, clipboard_in, extras_tx, audio_on, transfers))?
    };

    let result = stream_screen(&writer, args, monitor, &shared, &clipboard_out);

    shared.alive.store(false, Ordering::Release);
    let _ = stream.shutdown(Shutdown::Both); // unblocks the input thread
    let _ = input_thread.join();
    let _ = extras_thread.join();
    drop(clipboard_in); // stops the clipboard thread
    result
}

const THIS_MACHINE: &str = if cfg!(target_os = "macos") { "the Mac" } else { "the host" };

/// Files dropped on the viewer arrive here; the viewer can ask for the
/// files copied here.
fn file_transfers(args: &Args, writer: &Arc<Mutex<Writer>>, wanted: bool) -> Transfers {
    let on = !args.no_files && wanted;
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

/// Sends captured sound and ping answers as they arrive. Both skip the frame
/// flow control: the viewer's sound buffer covers the moments a large frame
/// holds up the line.
fn send_extras(extras: &Receiver<Extra>, writer: &Mutex<Writer>, shared: &Shared) {
    while shared.alive.load(Ordering::Acquire) {
        let first = match extras.recv_timeout(Duration::from_millis(200)) {
            Ok(extra) => extra,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let mut w = lock(writer);
        let sent = std::iter::once(first)
            .chain(extras.try_iter())
            .try_for_each(|extra| match extra {
                Extra::Audio(chunk) => w.send(&HostMsg::Audio(chunk)),
                Extra::Pong(sent_us) => w.send(&HostMsg::Pong { sent_us }),
            })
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
            // Slow down password guessing: viewers are greeted one at a time.
            thread::sleep(Duration::from_secs(2));
            bail!("refused viewer: {reason}");
        }
    };

    write_msg(&mut w, &HostHandshake::Accepted { proof: keys.proof() })?;
    w.flush()?;
    // The viewer pings every second, so this much silence means it's gone.
    stream.set_read_timeout(Some(PEER_TIMEOUT))?;
    log::info!("viewer authenticated; the connection is encrypted");
    Ok(keys)
}

fn input_loop(
    mut reader: SecureReader<BufReader<TcpStream>>,
    shared: &Shared,
    mut injector: Option<Injector>,
    clipboard: Option<Sender<ClipboardData>>,
    extras: SyncSender<Extra>,
    audio_on: bool,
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
                if capture.is_none() && audio_on {
                    let extras = extras.clone();
                    // A full queue means the connection is stalled: drop sound
                    // rather than play it late.
                    match audio::start(move |chunk| {
                        let _ = extras.try_send(Extra::Audio(chunk));
                    }) {
                        Ok(c) => capture = Some(c),
                        Err(e) => log::warn!("sound is off: {e:#}"),
                    }
                }
            }
            Ok(ViewerMsg::Files(msg)) => transfers.handle(msg),
            Ok(ViewerMsg::Ping { sent_us }) => {
                // Dropped when the queue is full: the line is stalled anyway.
                let _ = extras.try_send(Extra::Pong(sent_us));
            }
            Ok(ViewerMsg::Viewport { width, height }) => {
                shared.viewport.store((u64::from(width) << 32) | u64::from(height), Ordering::Release);
            }
            Ok(ViewerMsg::VideoSupport { h264 }) => {
                if !h264 {
                    log::info!("the viewer cannot decode video: moving content goes out as JPEG");
                }
                shared.video.store(h264, Ordering::Release);
            }
            // Only ever a connection's first message, which greet() has taken.
            Ok(ViewerMsg::Start { .. } | ViewerMsg::ListDisplays) => {}
            Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => {
                log::warn!(
                    "the viewer went silent for {} s (its PC may have gone to sleep or lost its network)",
                    PEER_TIMEOUT.as_secs()
                );
                break;
            }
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
    let points = if args.test_pattern { TEST_PAGE } else { (monitor.width()?, monitor.height()?) };
    // Only macOS captures at a Retina display's point size; elsewhere, and
    // on a non-Retina display, there is just the one size. The test page
    // acts like a Retina display.
    let can_switch = args.resolution == Resolution::Auto
        && (args.test_pattern || (cfg!(target_os = "macos") && monitor.scale_factor().unwrap_or(1.0) > 1.0));
    let start = |size: OutputSize| -> Result<Capture> {
        if args.test_pattern {
            Ok(Capture::Pattern(TestPattern::start(args.fps, size == OutputSize::Logical)))
        } else {
            start_capture(monitor, args.fps, size, &pool)
        }
    };
    let mut size = if args.resolution == Resolution::Native { OutputSize::Native } else { OutputSize::Logical };
    let mut capture = start(size)?;
    let _awake = KeepAwake::start();

    let video = VideoOptions { fps: args.fps, bitrate: args.bitrate.map(|mbit| mbit.saturating_mul(1_000_000)) };
    let mut encoder = Encoder::new(args.codec, args.quality, Some(video));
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
        if can_switch && let Some(viewport) = shared.viewport() {
            let wanted = wanted_size(size, viewport, points);
            if wanted != size {
                capture.stop();
                (capture, size) = match start(wanted) {
                    Ok(capture) => {
                        let detail = if wanted == OutputSize::Native { "every pixel" } else { "the point size" };
                        log::info!("the viewer window is {}x{}: sending {detail}", viewport.0, viewport.1);
                        (capture, wanted)
                    }
                    Err(e) => {
                        log::warn!("cannot change the capture size, keeping it: {e:#}");
                        shared.viewport.store(0, Ordering::Release); // don't retry until the window changes
                        (start(size)?, size)
                    }
                };
            }
        }
        if shared.full_frame_requested.swap(false, Ordering::AcqRel) {
            encoder.request_full();
        }
        encoder.allow_video(shared.video.load(Ordering::Acquire));

        let received = capture.recv_timeout(Duration::from_millis(50));
        let now = Instant::now();
        let update = match received {
            Ok(frame) if frame.raw.len() == frame.width as usize * frame.height as usize * 4 => {
                let (update, old) = encoder.encode_frame(frame.width, frame.height, frame.raw, now);
                if let Some(old) = old {
                    pool.recycle(old);
                }
                update
            }
            Ok(_) => continue, // not an 8-bit RGBA frame
            Err(RecvTimeoutError::Timeout) => Update { video: None, rects: encoder.refresh(now) },
            Err(RecvTimeoutError::Disconnected) => break Err(anyhow::anyhow!("screen capture stopped")),
        };
        if update.is_empty() {
            continue;
        }
        let video = update.video.is_some();
        match send_update(writer, &mut seq, encoder.size(), update) {
            Ok(bytes) => stats.record(bytes, video, now.elapsed()),
            Err(e) => break Err(e).context("viewer connection lost"),
        }
    };
    capture.stop();
    result
}

/// Send what changed: the video frame first, then any tiles. Both take the
/// next sequence number, so flow control counts captures, not messages.
/// Returns the bytes sent.
fn send_update(writer: &Mutex<Writer>, seq: &mut u64, (width, height): (u32, u32), update: Update) -> io::Result<usize> {
    *seq += 1;
    let mut bytes = 0;
    if let Some((h264, regions)) = update.video {
        bytes += h264.len();
        send(writer, &HostMsg::Video(VideoFrame { seq: *seq, width, height, h264, regions }))?;
    }
    if !update.rects.is_empty() {
        bytes += update.rects.iter().map(|r| r.data.len()).sum::<usize>();
        send(writer, &HostMsg::Frame(FrameUpdate { seq: *seq, width, height, rects: update.rects }))?;
    }
    Ok(bytes)
}

/// Where frames come from.
enum Capture {
    Screen(VideoRecorder, FrameReceiver),
    /// `--test-pattern`
    Pattern(TestPattern),
}

impl Capture {
    fn recv_timeout(&self, timeout: Duration) -> Result<Frame, RecvTimeoutError> {
        match self {
            Capture::Screen(_, frames) => frames.recv_timeout(timeout),
            Capture::Pattern(pattern) => pattern.frames.recv_timeout(timeout),
        }
    }

    fn stop(&self) {
        match self {
            Capture::Screen(recorder, _) => {
                let _ = recorder.stop();
            }
            Capture::Pattern(pattern) => pattern.stop.store(true, Ordering::Release),
        }
    }
}

/// A Retina-sized test page that, every 8 seconds, scrolls down for two,
/// rests, scrolls back up for two, rests, then animates a small box for 1.5.
/// Frames only come while something moves, as from a real screen.
struct TestPattern {
    frames: Receiver<Frame>,
    stop: Arc<AtomicBool>,
}

impl TestPattern {
    fn start(fps: u32, points: bool) -> Self {
        let (width, height, scale) = if points { (TEST_PAGE.0, TEST_PAGE.1, 1) } else { (TEST_PAGE.0 * 2, TEST_PAGE.1 * 2, 2) };
        let (tx, frames) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        log::info!("sending a {width}x{height} test pattern instead of the screen");
        thread::spawn(move || {
            let page = deskbridge_video::testing::desktop_page(width, height * 3, scale);
            let travel = f64::from(height * 2);
            let start = Instant::now();
            let period = 1_000_000_000 / u128::from(fps.max(1));
            let (mut last_top, mut frame_no) = (u32::MAX, 0u32);
            while !stopped.load(Ordering::Acquire) {
                frame_no = frame_no.wrapping_add(1);
                let into_period = start.elapsed().as_nanos() % period;
                thread::sleep(Duration::from_nanos((period - into_period) as u64));
                let t = start.elapsed().as_secs_f64() % 8.0;
                let (top, animate) = match t {
                    t if t < 2.0 => ((t / 2.0 * travel) as u32, false),
                    t if t < 3.0 => (travel as u32, false),
                    t if t < 5.0 => (((5.0 - t) / 2.0 * travel) as u32, false),
                    t if t < 6.0 => (0, false),
                    t if t < 7.5 => (0, true),
                    _ => (0, false),
                };
                if top == last_top && !animate {
                    continue;
                }
                last_top = top;
                let rows = (top * width * 4) as usize..((top + height) * width * 4) as usize;
                let mut raw = page[rows].to_vec();
                if animate {
                    let side = 128 * scale;
                    for y in 0..side {
                        for x in 0..side {
                            let i = (((200 * scale + y) * width + 900 * scale + x) * 4) as usize;
                            let v = (x * 7 + y * 13).wrapping_add(frame_no.wrapping_mul(29)) as u8;
                            raw[i..i + 3].copy_from_slice(&[v, v.wrapping_mul(3), 255 - v]);
                        }
                    }
                }
                // Waits while the host is busy: like screen capture, the
                // newest frame always arrives.
                if tx.send(Frame::new(width, height, raw)).is_err() {
                    return;
                }
            }
        });
        Self { frames, stop }
    }
}

fn start_capture(monitor: &Monitor, fps: u32, size: OutputSize, pool: &FrameBufferPool) -> Result<Capture> {
    let options = VideoRecorderOptions::default()
        .fps(fps)
        // The viewer shows its own (local) pointer, which never lags.
        .captures_cursor(false)
        .output_size(size)
        // Only the newest frame waits; older ones are dropped.
        .channel_capacity(1)
        .buffer_pool(pool.clone());
    let (recorder, frames) = monitor
        .video_recorder_with_options(options)
        .context("cannot start screen capture (on macOS, allow Screen Recording for your terminal app)")?;
    recorder.start().context("cannot start screen capture")?;
    Ok(Capture::Screen(recorder, frames))
}

/// The capture size for a viewer window of `viewport` pixels showing a
/// display that is `points` in size. Every pixel is worth sending as soon
/// as the window shows the screen bigger than its point size: stretching
/// the point size blurs it, while shrinking every pixel keeps it sharp. The
/// gap between the two thresholds keeps a window resized near the line from
/// restarting capture over and over.
fn wanted_size(current: OutputSize, viewport: (u32, u32), points: (u32, u32)) -> OutputSize {
    if points.0 == 0 || points.1 == 0 {
        return current;
    }
    let zoom = (f64::from(viewport.0) / f64::from(points.0)).min(f64::from(viewport.1) / f64::from(points.1));
    match current {
        OutputSize::Logical if zoom > 1.02 => OutputSize::Native,
        OutputSize::Native if zoom < 0.95 => OutputSize::Logical,
        other => other,
    }
}

/// Logs throughput every few seconds while a viewer is connected.
struct Stats {
    since: Instant,
    frames: u32,
    video_frames: u32,
    bytes: usize,
    encode_time: Duration,
}

impl Stats {
    fn new() -> Self {
        Self { since: Instant::now(), frames: 0, video_frames: 0, bytes: 0, encode_time: Duration::ZERO }
    }

    fn record(&mut self, bytes: usize, video: bool, encode_time: Duration) {
        self.frames += 1;
        self.video_frames += u32::from(video);
        self.bytes += bytes;
        self.encode_time += encode_time;
        let elapsed = self.since.elapsed();
        if elapsed >= Duration::from_secs(5) {
            let secs = elapsed.as_secs_f64();
            log::info!(
                "{:.1} updates/s ({} as video), {:.1} Mbit/s, {:.1} ms to encode and send each",
                f64::from(self.frames) / secs,
                self.video_frames,
                self.bytes as f64 * 8.0 / secs / 1e6,
                self.encode_time.as_secs_f64() * 1e3 / f64::from(self.frames),
            );
            *self = Self::new();
        }
    }
}

/// Keeps the Mac and its display awake while a viewer is connected, so the
/// screen does not sleep or lock mid-session. Does nothing elsewhere.
struct KeepAwake(Option<std::process::Child>);

impl KeepAwake {
    fn start() -> Self {
        if !cfg!(target_os = "macos") {
            return Self(None);
        }
        // -d: no display sleep, -i: no idle sleep, -s: no sleep at all while
        // on power, -w: stop when we exit. Closing the lid still sleeps.
        let pid = std::process::id().to_string();
        let child = std::process::Command::new("caffeinate")
            .args(["-d", "-i", "-s", "-w", &pid])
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_bigger_than_the_point_size_get_every_pixel() {
        let points = TEST_PAGE; // a 14-inch MacBook Pro
        // Shown 1:1, or smaller: the point size is plenty.
        assert_eq!(wanted_size(OutputSize::Logical, (1512, 982), points), OutputSize::Logical);
        assert_eq!(wanted_size(OutputSize::Native, (1200, 800), points), OutputSize::Logical);
        // The window a viewer opens on a 1440p monitor (zoom 1.25): every pixel.
        assert_eq!(wanted_size(OutputSize::Logical, (1885, 1224), points), OutputSize::Native);
        // Fullscreen on a 1440p monitor (zoom 1.47): every pixel.
        assert_eq!(wanted_size(OutputSize::Logical, (2560, 1440), points), OutputSize::Native);
        // A wide window is limited by its height.
        assert_eq!(wanted_size(OutputSize::Logical, (3840, 990), points), OutputSize::Logical);
        // Between the thresholds, nothing changes either way.
        assert_eq!(wanted_size(OutputSize::Logical, (1500, 975), points), OutputSize::Logical);
        assert_eq!(wanted_size(OutputSize::Native, (1500, 975), points), OutputSize::Native);
        assert_eq!(wanted_size(OutputSize::Native, (0, 0), (0, 0)), OutputSize::Native);
    }

    #[test]
    fn viewers_are_told_how_many_pixels_a_display_has() {
        // A Retina display, unless the host was told to send points only.
        assert_eq!(pixel_size((1512, 982), 2.0, Resolution::Auto), (3024, 1964));
        assert_eq!(pixel_size((1512, 982), 2.0, Resolution::Native), (3024, 1964));
        assert_eq!(pixel_size((1512, 982), 2.0, Resolution::Points), (1512, 982));
        // An ordinary display, or a software one.
        assert_eq!(pixel_size((2560, 1440), 1.0, Resolution::Auto), (2560, 1440));
        assert_eq!(pixel_size((2560, 1440), 0.0, Resolution::Auto), (2560, 1440));
    }

    #[test]
    fn each_display_takes_one_viewer_and_the_next_waits_its_turn() {
        let seats = Arc::new(Seats::default());
        let first = seats.take(7, Duration::ZERO).expect("a free display is taken at once");
        assert!(seats.take(8, Duration::ZERO).is_some(), "another display is free");
        assert!(seats.take(7, Duration::from_millis(20)).is_none(), "a taken display stays taken");

        // A viewer that waits gets the display as soon as the first leaves.
        let waiting = {
            let seats = seats.clone();
            thread::spawn(move || seats.take(7, Duration::from_secs(10)).is_some())
        };
        thread::sleep(Duration::from_millis(50));
        let asked = Instant::now();
        drop(first);
        assert!(waiting.join().unwrap());
        assert!(asked.elapsed() < Duration::from_secs(5), "it did not wait out its patience");
        // The waiting viewer's seat was given back when its thread ended.
        assert!(seats.take(7, Duration::ZERO).is_some());
    }

    #[test]
    fn the_app_icon_comes_in_every_size_a_mac_wants() {
        let files = icon_files();
        assert_eq!(files.len(), 10);
        assert!(files.contains(&("icon_16x16.png".to_string(), 16)));
        assert!(files.contains(&("icon_512x512@2x.png".to_string(), 1024)));
    }

    #[test]
    fn display_sizes_are_read_from_the_command_line() {
        assert_eq!(parse_size("2560x1440"), Ok((2560, 1440)));
        assert_eq!(parse_size("1920X1080"), Ok((1920, 1080)));
        assert!(parse_size("2560").is_err());
        assert!(parse_size("widexhigh").is_err());
        assert!(parse_size("100x100").is_err(), "too small to be a display");
        assert!(no_such_display(3, 2).to_string().contains("displays 0 to 1"));
        assert!(no_such_display(1, 1).to_string().contains("one display"));
    }
}
