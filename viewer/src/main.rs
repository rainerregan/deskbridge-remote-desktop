//! DeskBridge viewer: run this on the machine you sit at (your PC). It shows
//! the host's screen in a window and sends your mouse and keyboard to it.

mod app;
mod audio;
#[cfg(any(windows, test))]
mod keygrab;
mod keymap;
mod screen;
mod transfer;

use std::io::{BufReader, BufWriter, ErrorKind, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use deskbridge_files::{Config, Direction, Event, Transfers, names_text, size_text};
use deskbridge_protocol::discovery;
use deskbridge_protocol::secure::{KeyExchange, Role, SecureReader, SecureWriter};
use deskbridge_protocol::{
    ClipboardData, DEFAULT_PORT, DISPLAY_WAIT, DisplayInfo, HostHandshake, HostMsg, PEER_TIMEOUT, PING_INTERVAL,
    PROTOCOL_VERSION, ViewerHandshake, ViewerMsg, read_msg, write_msg,
};
use winit::event_loop::{EventLoop, EventLoopProxy};

use app::{App, Files, Options, Stats, UserEvent};
use screen::{Screen, Video, apply_update};

/// How long to wait between reconnect attempts.
const RECONNECT_EVERY: Duration = Duration::from_secs(2);

/// Show and control a DeskBridge host's screen.
///
/// In the window: drop files on it to send them to the host. Ctrl+Alt+D
/// brings over the files copied on the host, Ctrl+Alt+X cancels file
/// transfers, Ctrl+Alt+Enter toggles fullscreen. The Windows key goes to the
/// host: on a Mac, Win+Left/Right switches desktops. If the connection
/// drops, the window stays open and reconnects.
#[derive(Parser, Debug)]
#[command(version)]
struct Args {
    /// Host address: an IP (192.168.1.23), a name (my-mac.local), optionally with :port.
    #[arg(required_unless_present = "find")]
    host: Option<String>,
    /// Look for hosts on this network, print their addresses, and exit.
    #[arg(long, conflicts_with_all = ["host", "snapshot", "send", "fetch", "all_displays"])]
    find: bool,
    /// Print the host's displays and exit. Needs the password, so it also
    /// checks that. It works while every display has a viewer.
    #[arg(long, conflicts_with_all = ["snapshot", "send", "fetch", "all_displays", "display"])]
    list_displays: bool,
    /// For the DeskBridge window, which starts this viewer: report on
    /// standard output in lines a program can read.
    #[arg(long, hide = true)]
    status_lines: bool,
    /// The host's password. Asked for if not given.
    #[arg(long, env = "DESKBRIDGE_PASSWORD", hide_env_values = true)]
    password: Option<String>,
    /// Keep Ctrl as Control on a Mac host. By default PC Ctrl acts as Command
    /// (so Ctrl+C copies) and the Windows key acts as Control.
    #[arg(long)]
    no_swap_ctrl_cmd: bool,
    /// Leave the Windows key and its shortcuts (Win+arrows, Win+D...) to
    /// this PC. By default they go to the host while the window is in front.
    #[arg(long)]
    local_win_key: bool,
    /// Only watch: send no mouse or keyboard input.
    /// Combine with --no-clipboard to share nothing with the host.
    #[arg(long)]
    view_only: bool,
    /// Don't share the clipboard with the host.
    #[arg(long)]
    no_clipboard: bool,
    /// Don't play the host's sound.
    #[arg(long)]
    no_audio: bool,
    /// Don't exchange files with the host.
    #[arg(long)]
    no_files: bool,
    /// Where files from the host are saved. Defaults to your Downloads folder.
    #[arg(long, value_name = "FOLDER")]
    save_to: Option<PathBuf>,
    /// Send these files or folders to the host and exit, without opening a window.
    #[arg(long, value_name = "PATH", num_args = 1.., conflicts_with_all = ["snapshot", "fetch", "no_files"])]
    send: Vec<PathBuf>,
    /// Save the files copied on the host (see --save-to) and exit, without opening a window.
    #[arg(long, conflicts_with_all = ["snapshot", "no_files"])]
    fetch: bool,
    /// Save the host screen to this PNG file and exit, without opening a window.
    #[arg(long, value_name = "FILE")]
    snapshot: Option<PathBuf>,
    /// With --snapshot: how many updates to receive before saving.
    #[arg(long, default_value_t = 1, requires = "snapshot")]
    snapshot_updates: u32,
    /// Which of the host's displays to show, as `deskbridge-host
    /// --list-displays` numbers them. Without it the host chooses: its main
    /// display, unless it was started with --display.
    #[arg(long, value_name = "N")]
    display: Option<u32>,
    /// Open a window for each of the host's displays, to put side by side.
    /// This window keeps the sound, the clipboard and file transfer. With
    /// --snapshot, saves one picture per display.
    #[arg(long, conflicts_with_all = ["display", "send", "fetch"])]
    all_displays: bool,
}

struct Welcome {
    host_name: String,
    host_os: String,
    /// The display this connection shows, and all the host has.
    display: u32,
    displays: Vec<DisplayInfo>,
}

impl Welcome {
    /// The most pixels the host sends of the display shown, if it said.
    fn pixels(&self) -> Option<(u32, u32)> {
        let shown = self.displays.iter().find(|d| d.index == self.display)?;
        Some((shown.pixel_width, shown.pixel_height)).filter(|&(w, h)| w > 0 && h > 0)
    }

    /// "display 1", for window titles; empty when the host has only one.
    fn display_label(&self) -> String {
        if self.displays.len() > 1 { format!("display {}", self.display) } else { String::new() }
    }
}

/// What a connection asks of the host: see [`ViewerMsg::Start`].
#[derive(Clone, Copy)]
struct Ask {
    display: Option<u32>,
    clipboard: bool,
    files: bool,
}

/// The two encrypted halves of the connection.
type Reader = SecureReader<BufReader<TcpStream>>;

/// How long `reader` waits for the host's next message before it gives up;
/// `None` is for ever. This goes to the reader's own copy of the socket:
/// on Windows each copy keeps the timeout it was made with, so one set on
/// another copy would never reach it.
fn set_patience(reader: &Reader, patience: Option<Duration>) -> std::io::Result<()> {
    reader.get_ref().get_ref().set_read_timeout(patience)
}
type Writer = SecureWriter<BufWriter<TcpStream>>;

/// One encrypted connection to the host.
struct Connection {
    stream: TcpStream,
    reader: Reader,
    writer: Writer,
    welcome: Welcome,
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();

    if args.find {
        return find_hosts(&args);
    }
    let addr = resolve(args.host())?;
    let password = match &args.password {
        Some(p) => p.clone(),
        None => prompt_password()?,
    };
    if args.list_displays {
        return list_displays(addr, &password, &args);
    }
    let transferring = args.fetch || !args.send.is_empty();
    let ask = Ask {
        display: args.display,
        clipboard: !args.no_clipboard && args.snapshot.is_none() && !transferring,
        files: !args.no_files && args.snapshot.is_none(),
    };
    let conn = connect(addr, &password, ask)?;
    let welcome = &conn.welcome;
    log::info!("connected to {} ({}); the connection is encrypted", welcome.host_name, welcome.host_os);
    if args.status_lines {
        println!("connected\t{}\t{}", welcome.display, welcome.host_name);
    }
    if welcome.displays.len() > 1 {
        let list: Vec<String> =
            welcome.displays.iter().map(|d| format!("{}: {} {}x{}", d.index, d.name, d.width, d.height)).collect();
        log::info!("showing display {} of {} ({})", welcome.display, welcome.displays.len(), list.join("; "));
    }
    // The other displays each get a viewer of their own.
    let companions: Vec<_> = if args.all_displays {
        let others = welcome.displays.iter().filter(|d| d.index != welcome.display);
        others.filter_map(|d| start_companion(&args, &password, d.index)).collect()
    } else {
        Vec::new()
    };

    if let Some(path) = &args.snapshot {
        let saved = snapshot(conn, path, &args);
        // Their pictures are part of this command's result.
        for mut companion in companions {
            let _ = companion.wait();
        }
        saved
    } else if transferring {
        transfer_once(conn, &args)
    } else {
        run_window(conn, addr, password, ask, &args)
    }
}

/// Start another viewer for the host's display `index`, in a window (or a
/// snapshot) of its own. The sound, the clipboard and file transfer stay
/// with this one, so nothing arrives twice.
fn start_companion(args: &Args, password: &str, index: u32) -> Option<std::process::Child> {
    let started = std::env::current_exe().and_then(|program| {
        std::process::Command::new(program)
            .args(companion_args(args, index))
            // Not on the command line, where other programs could read it.
            .env("DESKBRIDGE_PASSWORD", password)
            .spawn()
    });
    match started {
        Ok(child) => {
            log::info!("opened another viewer for display {index}");
            Some(child)
        }
        Err(e) => {
            log::warn!("cannot open a viewer for display {index}: {e}");
            None
        }
    }
}

/// The command line of the viewer that shows display `index` alongside this one.
fn companion_args(args: &Args, index: u32) -> Vec<std::ffi::OsString> {
    let mut out: Vec<std::ffi::OsString> = vec![args.host().into(), "--display".into(), index.to_string().into()];
    out.extend(["--no-audio", "--no-clipboard", "--no-files"].map(Into::into));
    let passed_on = [
        (args.view_only, "--view-only"),
        (args.no_swap_ctrl_cmd, "--no-swap-ctrl-cmd"),
        (args.local_win_key, "--local-win-key"),
    ];
    out.extend(passed_on.iter().filter(|(on, _)| *on).map(|(_, flag)| flag.into()));
    if let Some(path) = &args.snapshot {
        // shot.png becomes shot-display1.png
        let mut name = path.file_stem().unwrap_or_default().to_os_string();
        name.push(format!("-display{index}"));
        let mut path = path.with_file_name(name);
        path.set_extension("png");
        out.extend(["--snapshot".into(), path.into(), "--snapshot-updates".into(), args.snapshot_updates.to_string().into()]);
    }
    out
}

impl Args {
    /// The host's address as typed. Every mode but --find has one.
    fn host(&self) -> &str {
        self.host.as_deref().unwrap_or_default()
    }
}

/// `--find`: print the hosts that answer on this network.
fn find_hosts(args: &Args) -> Result<()> {
    let found = discovery::find(Duration::from_millis(1500), &[]);
    if found.is_empty() {
        bail!(
            "no DeskBridge host answered on this network. Check that the host is running, and that both \
             machines are on the same network; a host you know the address of can still be used directly"
        );
    }
    for host in found {
        if args.status_lines {
            println!("host\t{}\t{}\t{}\t{}", host.addr, host.protocol, host.os, host.name);
        } else {
            let note = if host.usable() { "" } else { "  (another version of DeskBridge: update both sides)" };
            println!("{:<21} {} ({}){note}", host.addr, host.name, host.os);
        }
    }
    Ok(())
}

/// `--list-displays`: print what the host could show.
fn list_displays(addr: SocketAddr, password: &str, args: &Args) -> Result<()> {
    let stream = reach(addr)?;
    let (mut reader, mut writer) = authenticate(&stream, password)?;
    writer.send(&ViewerMsg::ListDisplays)?;
    writer.flush()?;
    let HostMsg::Displays { host_name, host_os, default, displays } =
        reader.recv().context("the host did not list its displays")?
    else {
        bail!("unexpected answer from the host");
    };
    if args.status_lines {
        println!("name\t{host_os}\t{host_name}");
        for d in &displays {
            let (main, shown) = (u8::from(d.main), u8::from(d.index == default));
            println!("display\t{}\t{}\t{}\t{main}\t{shown}\t{}", d.index, d.width, d.height, d.name);
        }
        return Ok(());
    }
    println!("{host_name} ({host_os})");
    for d in &displays {
        let main = if d.main { " (main)" } else { "" };
        let shown = if d.index == default && displays.len() > 1 { "  <- shown unless you ask for another" } else { "" };
        let pixels = if (d.pixel_width, d.pixel_height) == (d.width, d.height) {
            String::new()
        } else {
            format!(" ({}x{} pixels)", d.pixel_width, d.pixel_height)
        };
        println!("{}: {}, {}x{}{pixels}{main}{shown}", d.index, d.name, d.width, d.height);
    }
    Ok(())
}

fn reach(addr: SocketAddr) -> Result<TcpStream> {
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .with_context(|| format!("cannot reach the host at {addr}; is deskbridge-host running there?"))?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

fn connect(addr: SocketAddr, password: &str, ask: Ask) -> Result<Connection> {
    let stream = reach(addr)?;
    let (welcome, reader, writer) = handshake(&stream, password, ask)?;
    Ok(Connection { stream, reader, writer, welcome })
}

/// Whether connecting again could help: the network failed or the display
/// is taken for now, rather than the host turning the viewer away for good
/// (wrong password, another version, no such display).
fn worth_retrying(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<TakenForNow>()
            || cause.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() != ErrorKind::InvalidData)
    })
}

/// The host's reason for turning the viewer away when trying again can help.
#[derive(Debug)]
struct TakenForNow(String);

impl std::fmt::Display for TakenForNow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the host cannot show that yet: {}", self.0)
    }
}

impl std::error::Error for TakenForNow {}

/// Why a connection ended, for the log and the title.
fn describe_loss(error: &std::io::Error) -> String {
    match error.kind() {
        ErrorKind::UnexpectedEof => "the host closed the connection".into(),
        ErrorKind::TimedOut | ErrorKind::WouldBlock => format!("no answer for {} s", PEER_TIMEOUT.as_secs()),
        _ => format!("connection lost: {error}"),
    }
}

fn micros_since(epoch: Instant) -> u64 {
    u64::try_from(epoch.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// The viewer side of file transfer: it saves what it asked for, and only that.
fn file_transfers(args: &Args, tx: Sender<ViewerMsg>, events: impl Fn(Event) + Send + Sync + 'static) -> Transfers {
    let config = Config {
        save_to: Some(args.save_to.clone().unwrap_or_else(deskbridge_files::downloads_folder)),
        accept_unrequested: false,
        copied_files: None,
        refusal: "file transfer is off on this PC".into(),
    };
    Transfers::new(config, move |msg| tx.send(ViewerMsg::Files(msg)).is_ok(), events)
}

/// Headless mode: send files to the host, or fetch the files copied there, then exit.
fn transfer_once(conn: Connection, args: &Args) -> Result<()> {
    let Connection { stream, reader, writer, welcome } = conn;
    set_patience(&reader, Some(PEER_TIMEOUT))?;
    let (tx, rx) = mpsc::channel();
    {
        let stream = stream.try_clone()?;
        thread::Builder::new().name("send".into()).spawn(move || {
            send_loop(writer, &rx, Instant::now(), || false);
            let _ = stream.shutdown(Shutdown::Both); // ends the receive side too
        })?;
    }
    let (events_tx, events) = mpsc::channel();
    let transfers = Arc::new(file_transfers(args, tx, move |event| {
        let _ = events_tx.send(event);
    }));
    {
        let transfers = transfers.clone();
        thread::Builder::new().name("receive".into()).spawn(move || {
            let mut reader = reader;
            let reason = loop {
                match reader.recv() {
                    Ok(HostMsg::Files(msg)) => transfers.handle(msg),
                    Ok(_) => {}
                    Err(e) => break describe_loss(&e),
                }
            };
            transfers.cancel_all(&reason);
        })?;
    }

    let start = Instant::now();
    if args.fetch {
        transfers.request();
    } else {
        transfers.send(args.send.clone());
    }
    let mut bytes = 0;
    let result = loop {
        let event = events.recv().map_err(|_| anyhow!("the transfer stopped"))?;
        match &event {
            Event::Started { bytes: total, .. } => {
                bytes = *total;
                log::info!("{}", transfer::describe(&event, &welcome.host_name).0);
            }
            Event::Progress { .. } => log::debug!("{}", transfer::describe(&event, &welcome.host_name).0),
            Event::Saved { direction, folder, names, .. } => {
                let seconds = start.elapsed().as_secs_f64();
                let rate = (bytes as f64 / seconds.max(0.001)) as u64;
                let place = match direction {
                    Direction::Sending => format!("{folder} on {}", welcome.host_name),
                    Direction::Receiving => folder.clone(),
                };
                println!(
                    "Saved {} ({}) in {place}, in {seconds:.1} s ({}/s)",
                    names_text(names),
                    size_text(bytes),
                    size_text(rate)
                );
                break Ok(());
            }
            Event::Failed { reason, .. } => break Err(anyhow!("{reason}")),
        }
    };
    let _ = stream.shutdown(Shutdown::Both);
    result
}

fn resolve(host: &str) -> Result<SocketAddr> {
    if let Ok(addr) = host.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, DEFAULT_PORT));
    }
    let with_port = if host.contains(':') { host.to_string() } else { format!("{host}:{DEFAULT_PORT}") };
    with_port
        .to_socket_addrs()
        .with_context(|| format!("cannot resolve {host}"))?
        .find(SocketAddr::is_ipv4)
        .with_context(|| format!("{host} has no IPv4 address"))
}

fn prompt_password() -> Result<String> {
    eprint!("Password: ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

/// Prove to each other that both sides know the password (without sending
/// it), agree on session keys, and switch to the encrypted channel.
/// Prove to the host that this viewer knows the password, and check that
/// the host does too. What follows is encrypted.
fn authenticate(stream: &TcpStream, password: &str) -> Result<(Reader, Writer)> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut buf = Vec::new();
    let greeting = read_msg(&mut &*stream, &mut buf).map_err(|e| {
        let unreadable = e.kind() == ErrorKind::InvalidData;
        anyhow::Error::from(e).context(if unreadable {
            "the host's greeting was unreadable; are both programs built from the same version?"
        } else {
            "the host did not greet the viewer"
        })
    })?;
    let HostHandshake::Challenge { version, spake: host_spake } = greeting else {
        bail!("the host did not start with a challenge");
    };
    if version != PROTOCOL_VERSION {
        bail!("the host speaks protocol {version}, this viewer speaks {PROTOCOL_VERSION}; rebuild both");
    }

    let (exchange, spake) = KeyExchange::start(Role::Viewer, password);
    let keys = exchange.finish(&host_spake).context("the host sent an invalid key exchange message")?;
    let mut w = stream;
    write_msg(&mut w, &ViewerHandshake::Hello { version: PROTOCOL_VERSION, spake, proof: keys.proof() })?;
    w.flush()?;
    match read_msg(&mut &*stream, &mut buf)? {
        HostHandshake::Accepted { proof } if keys.verify_peer_proof(&proof) => {}
        HostHandshake::Accepted { .. } => bail!(
            "the host could not prove it knows the password; something on your network may be impersonating it"
        ),
        HostHandshake::Refused { reason } => bail!("the host refused the connection: {reason}"),
        HostHandshake::Challenge { .. } => bail!("unexpected reply from the host"),
    }

    Ok(keys.into_channel(BufReader::with_capacity(1 << 20, stream.try_clone()?), BufWriter::new(stream.try_clone()?)))
}

fn handshake(stream: &TcpStream, password: &str, ask: Ask) -> Result<(Welcome, Reader, Writer)> {
    let (mut reader, mut writer) = authenticate(stream, password)?;
    let Ask { display, clipboard, files } = ask;
    writer.send(&ViewerMsg::Start { display, clipboard, files })?;
    writer.flush()?;
    // A display that has a viewer already keeps the next one waiting a while.
    set_patience(&reader, Some(DISPLAY_WAIT + Duration::from_secs(5)))?;
    let welcome = match reader.recv().context("the host did not start the session")? {
        HostMsg::Welcome { host_name, host_os, display, displays } => Welcome { host_name, host_os, display, displays },
        HostMsg::Refused { reason, try_again: true } => return Err(TakenForNow(reason).into()),
        HostMsg::Refused { reason, try_again: false } => bail!("the host refused the connection: {reason}"),
        _ => bail!("unexpected first message from the host"),
    };
    set_patience(&reader, None)?;
    Ok((welcome, reader, writer))
}

/// Sound received in `--snapshot` mode, which doesn't play it.
#[derive(Default)]
struct SoundTally {
    frames: usize,
    rate: u32,
    peak: f32,
}

impl SoundTally {
    fn add(&mut self, chunk: &deskbridge_protocol::AudioChunk) {
        self.frames += chunk.frame_count();
        self.rate = chunk.sample_rate;
        self.peak = chunk.frames().flatten().fold(self.peak, |p, s| p.max(s.abs()));
    }
}

/// Headless mode: receive a few updates, save the screen as PNG, exit. Then
/// listen one more second and report the sound that arrived (unplayed).
fn snapshot(conn: Connection, path: &Path, args: &Args) -> Result<()> {
    let Connection { stream, mut reader, mut writer, .. } = conn;
    let start = Instant::now();
    let mut video = Video::start();
    writer.send(&ViewerMsg::VideoSupport { h264: video.supported() })?;
    if !args.no_audio {
        writer.send(&ViewerMsg::SetAudio { enabled: true })?;
    }
    writer.flush()?;
    let screen = Mutex::new(Screen::new());
    let (mut received, mut bytes) = (0, 0usize);
    let mut sound = SoundTally::default();
    while received < args.snapshot_updates {
        let (seq, applied, what) = match reader.recv()? {
            HostMsg::Frame(update) => {
                let kinds = update.rects.iter().map(|r| r.encoding).collect::<std::collections::BTreeSet<_>>();
                let what = format!("{} rects {kinds:?}", update.rects.len());
                (update.seq, apply_update(&screen, &update), what)
            }
            HostMsg::Video(frame) => {
                let what = format!(
                    "video{}, {} regions",
                    if deskbridge_video::h264::is_keyframe(&frame.h264) { " keyframe" } else { "" },
                    frame.regions.len()
                );
                (frame.seq, video.apply(&screen, &frame), what)
            }
            HostMsg::Audio(chunk) => {
                sound.add(&chunk);
                continue;
            }
            _ => continue,
        };
        bytes += reader.last_len();
        if !applied {
            writer.send(&ViewerMsg::RequestFullFrame)?;
            if !video.supported() {
                writer.send(&ViewerMsg::VideoSupport { h264: false })?;
            }
        }
        writer.send(&ViewerMsg::Ack { seq })?;
        writer.flush()?;
        received += 1;
        log::info!("update {seq}: {what}, {} KiB", reader.last_len() / 1024);
    }
    let screen = screen.into_inner().unwrap();
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut encoder = png::Encoder::new(file, screen.width, screen.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&screen.to_rgb())?;
    println!(
        "Saved {}x{} screen to {} ({received} updates, {} KiB, {} ms)",
        screen.width,
        screen.height,
        path.display(),
        bytes / 1024,
        start.elapsed().as_millis()
    );
    if !args.no_audio {
        // Ends on the deadline, or on the first read timeout (the stream
        // is abandoned afterwards, so a half-read message doesn't matter).
        let until = Instant::now() + Duration::from_secs(1);
        set_patience(&reader, Some(Duration::from_millis(250)))?;
        while Instant::now() < until {
            match reader.recv() {
                Ok(HostMsg::Audio(chunk)) => sound.add(&chunk),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        if sound.frames > 0 {
            let seconds = sound.frames as f64 / f64::from(sound.rate.max(1));
            println!(
                "Sound: {seconds:.2} s received at {} Hz, peak level {:.0}%",
                sound.rate,
                sound.peak * 100.0
            );
        } else {
            println!("Sound: none received (nothing is playing on the host, or its sound is off)");
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
    Ok(())
}

fn run_window(first: Connection, addr: SocketAddr, password: String, ask: Ask, args: &Args) -> Result<()> {
    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    // No raw input: the window's own key and mouse events are all it needs,
    // and with raw input on, Windows didn't call the keyboard hook
    // (keygrab.rs) while the viewer was in front.
    event_loop.listen_device_events(winit::event_loop::DeviceEvents::Never);
    let screen = Arc::new(Mutex::new(Screen::new()));
    let stats = Arc::new(Stats::default());
    let (tx, rx) = mpsc::channel();

    let clipboard = if args.no_clipboard {
        None
    } else {
        let tx = tx.clone();
        deskbridge_clipboard::start(move |data| {
            let _ = tx.send(ViewerMsg::Clipboard(data));
        })
        .map_err(|e| log::warn!("clipboard sharing is off: {e}"))
        .ok()
    };
    // Sound is asked for on every connection (see Link::serve).
    let player = if args.no_audio {
        None
    } else {
        audio::Player::start().map_err(|e| log::warn!("sound is off: {e:#}")).ok()
    };
    let status = Arc::new(transfer::Status::default());
    let transfers = (!args.no_files).then(|| {
        let (status, host) = (status.clone(), first.welcome.host_name.clone());
        let proxy = Mutex::new(event_loop.create_proxy());
        Arc::new(file_transfers(args, tx.clone(), move |event| {
            let (text, lasts) = transfer::describe(&event, &host);
            if !matches!(event, Event::Progress { .. }) {
                log::info!("files: {text}");
            }
            status.set(text, lasts);
            let _ = proxy.lock().unwrap_or_else(PoisonError::into_inner).send_event(UserEvent::TransferStatus);
        }))
    });

    let options = Options {
        host_name: first.welcome.host_name.clone(),
        display: first.welcome.display_label(),
        pixels: first.welcome.pixels(),
        view_only: args.view_only,
        swap_ctrl_cmd: first.welcome.host_os == "macos" && !args.no_swap_ctrl_cmd,
        grab_win_key: !args.local_win_key,
    };
    let closed = Arc::new(AtomicBool::new(false));
    let link = Link {
        addr,
        password,
        ask,
        screen: screen.clone(),
        stats: stats.clone(),
        tx: tx.clone(),
        outlets: Outlets { clipboard, player, transfers: transfers.clone() },
        proxy: event_loop.create_proxy(),
        closed: closed.clone(),
        epoch: Instant::now(),
    };
    thread::Builder::new().name("link".into()).spawn(move || link.run(first, rx))?;

    let files = Files { transfers: transfers.clone(), status };
    let mut app = App::new(options, screen, tx, stats, files, event_loop.create_proxy());
    event_loop.run_app(&mut app)?;
    closed.store(true, Ordering::Release);
    if let Some(transfers) = transfers {
        transfers.cancel_all("the viewer closed"); // deletes partly received files
    }
    if let Some(reason) = app.exit_reason {
        bail!("{reason}");
    }
    Ok(())
}

/// Where the receive side passes on what isn't a screen update.
struct Outlets {
    clipboard: Option<Sender<ClipboardData>>,
    player: Option<audio::Player>,
    transfers: Option<Arc<Transfers>>,
}

/// Keeps the window connected to the host, one connection after another.
struct Link {
    addr: SocketAddr,
    password: String,
    ask: Ask,
    screen: Arc<Mutex<Screen>>,
    stats: Arc<Stats>,
    /// For acks and full-frame requests.
    tx: Sender<ViewerMsg>,
    outlets: Outlets,
    proxy: EventLoopProxy<UserEvent>,
    /// Set once the window has closed.
    closed: Arc<AtomicBool>,
    /// Ping times count from here.
    epoch: Instant,
}

impl Link {
    /// Serve each connection until it fails, then reconnect, until the
    /// window closes or the host turns the viewer away. `rx` holds what the
    /// window sends.
    fn run(self, first: Connection, mut rx: Receiver<ViewerMsg>) {
        let mut next = Some(first);
        // The PC's latest clipboard change while disconnected, sent on reconnecting.
        let mut clipboard = None;
        loop {
            let conn = match next.take() {
                Some(conn) => conn,
                None => match self.reconnect(&rx, &mut clipboard) {
                    Some(conn) => conn,
                    None => return,
                },
            };
            let (back, reason) = self.serve(conn, rx, clipboard.take());
            rx = back;
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            log::warn!("{reason}; reconnecting");
            if let Some(transfers) = &self.outlets.transfers {
                transfers.cancel_all("the connection was lost"); // deletes partly received files
            }
            if self.proxy.send_event(UserEvent::Disconnected(reason)).is_err() {
                return;
            }
        }
    }

    /// Run one connection until it ends. Returns the window's queue and why
    /// the connection ended.
    fn serve(
        &self,
        conn: Connection,
        rx: Receiver<ViewerMsg>,
        clipboard: Option<ClipboardData>,
    ) -> (Receiver<ViewerMsg>, String) {
        let Connection { stream, reader, mut writer, welcome } = conn;
        let _ = self.proxy.send_event(UserEvent::Connected(welcome.host_name));

        // A new host session starts from nothing: say what this viewer
        // decodes, ask for sound again, and pass on a clipboard change it missed.
        let mut video = Video::start();
        let mut hello = vec![ViewerMsg::VideoSupport { h264: video.supported() }];
        if self.outlets.player.is_some() {
            hello.push(ViewerMsg::SetAudio { enabled: true });
        }
        if let Some(data) = clipboard {
            hello.push(ViewerMsg::Clipboard(data));
        }
        let started = set_patience(&reader, Some(PEER_TIMEOUT))
            .and_then(|()| hello.iter().try_for_each(|msg| writer.send(msg)))
            .and_then(|()| writer.flush())
            .and_then(|()| stream.try_clone());
        let stream_for_sender = match started {
            Ok(stream) => stream,
            Err(e) => return (rx, describe_loss(&e)),
        };

        let receiving = Arc::new(AtomicBool::new(true));
        let sender = {
            let (receiving, closed, epoch) = (receiving.clone(), self.closed.clone(), self.epoch);
            thread::Builder::new()
                .name("send".into())
                .spawn(move || {
                    let stop = || !receiving.load(Ordering::Acquire) || closed.load(Ordering::Acquire);
                    send_loop(writer, &rx, epoch, stop);
                    // If sending failed first, this ends the receive side too.
                    let _ = stream_for_sender.shutdown(Shutdown::Both);
                    rx
                })
                .expect("the system can start a thread")
        };
        let reason = self.receive(reader, &mut video);
        receiving.store(false, Ordering::Release);
        let _ = stream.shutdown(Shutdown::Both);
        let rx = sender.join().expect("the send thread does not panic");
        (rx, reason)
    }

    /// Apply what the host sends until the connection fails. Returns why.
    fn receive(&self, mut reader: Reader, video: &mut Video) -> String {
        loop {
            let (seq, applied) = match reader.recv() {
                Ok(HostMsg::Frame(update)) => (update.seq, apply_update(&self.screen, &update)),
                Ok(HostMsg::Video(frame)) => (frame.seq, video.apply(&self.screen, &frame)),
                Ok(HostMsg::Clipboard(data)) => {
                    if let Some(clipboard) = &self.outlets.clipboard {
                        let _ = clipboard.send(data);
                    }
                    continue;
                }
                Ok(HostMsg::Audio(chunk)) => {
                    self.stats.bytes.fetch_add(reader.last_len() as u64, Ordering::Relaxed);
                    if let Some(player) = &self.outlets.player {
                        player.push(&chunk);
                    }
                    continue;
                }
                Ok(HostMsg::Files(msg)) => {
                    self.stats.bytes.fetch_add(reader.last_len() as u64, Ordering::Relaxed);
                    if let Some(transfers) = &self.outlets.transfers {
                        transfers.handle(msg);
                    }
                    continue;
                }
                Ok(HostMsg::Pong { sent_us }) => {
                    let rtt = micros_since(self.epoch).saturating_sub(sent_us);
                    self.stats.rtt_us.store(rtt.max(1), Ordering::Relaxed);
                    continue;
                }
                // These belong to the start of a connection, which is over.
                Ok(HostMsg::Welcome { .. } | HostMsg::Refused { .. } | HostMsg::Displays { .. }) => continue,
                Err(e) => return describe_loss(&e),
            };
            self.stats.updates.fetch_add(1, Ordering::Relaxed);
            self.stats.bytes.fetch_add(reader.last_len() as u64, Ordering::Relaxed);
            if !applied {
                let _ = self.tx.send(ViewerMsg::RequestFullFrame);
                if !video.supported() {
                    let _ = self.tx.send(ViewerMsg::VideoSupport { h264: false });
                }
            }
            let _ = self.tx.send(ViewerMsg::Ack { seq });
            if self.proxy.send_event(UserEvent::FrameReady).is_err() {
                return "the window closed".into();
            }
        }
    }

    /// Connect again every few seconds. Meanwhile, what the window queues is
    /// dropped, except the latest clipboard change. Returns `None` once the
    /// window closes or the host turns the viewer away.
    fn reconnect(&self, rx: &Receiver<ViewerMsg>, clipboard: &mut Option<ClipboardData>) -> Option<Connection> {
        for attempt in 1u32.. {
            let until = Instant::now() + RECONNECT_EVERY;
            while Instant::now() < until {
                if self.closed.load(Ordering::Acquire) {
                    return None;
                }
                match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(ViewerMsg::Clipboard(data)) => *clipboard = Some(data),
                    Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return None,
                }
            }
            match connect(self.addr, &self.password, self.ask) {
                Ok(conn) => return Some(conn),
                Err(e) if worth_retrying(&e) => {
                    log::info!("reconnect attempt {attempt}: {e:#}");
                    if self.proxy.send_event(UserEvent::Reconnecting(attempt)).is_err() {
                        return None;
                    }
                }
                Err(e) => {
                    let _ = self.proxy.send_event(UserEvent::Fatal(format!("{e:#}")));
                    return None;
                }
            }
        }
        None
    }
}

/// Send what the viewer queues, and a ping every [`PING_INTERVAL`], until a
/// write fails, `stop` says to, or every sender is gone.
fn send_loop(mut writer: Writer, rx: &Receiver<ViewerMsg>, epoch: Instant, stop: impl Fn() -> bool) {
    /// How often `stop` is asked while nothing is queued.
    const CHECK_STOP_EVERY: Duration = Duration::from_millis(200);
    let mut next_ping = Instant::now();
    while !stop() {
        if Instant::now() >= next_ping {
            next_ping = Instant::now() + PING_INTERVAL;
            let ping = ViewerMsg::Ping { sent_us: micros_since(epoch) };
            if writer.send(&ping).and_then(|()| writer.flush()).is_err() {
                return;
            }
        }
        let wait = next_ping.saturating_duration_since(Instant::now()).min(CHECK_STOP_EVERY);
        let first = match rx.recv_timeout(wait) {
            Ok(msg) => msg,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        // Batch whatever else is queued into the same flush.
        let sent = std::iter::once(first)
            .chain(rx.try_iter())
            .try_for_each(|msg| writer.send(&msg))
            .and_then(|()| writer.flush());
        if sent.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &[&str]) -> Args {
        Args::try_parse_from(["deskbridge-viewer"].iter().chain(line)).unwrap()
    }

    fn companion(line: &[&str], index: u32) -> Vec<String> {
        companion_args(&args(line), index).iter().map(|arg| arg.to_string_lossy().replace('\\', "/")).collect()
    }

    #[test]
    fn the_other_displays_get_viewers_without_sound_clipboard_or_the_password() {
        let line = companion(&["mac.local:6000", "--password", "secret", "--all-displays", "--view-only"], 1);
        assert_eq!(
            line,
            ["mac.local:6000", "--display", "1", "--no-audio", "--no-clipboard", "--no-files", "--view-only"]
        );
        // What the companion is started with must itself be a valid command line.
        let parsed = args(&line.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!((parsed.display, parsed.all_displays, parsed.no_audio), (Some(1), false, true));
    }

    #[test]
    fn a_snapshot_of_all_displays_saves_one_picture_each() {
        let line = companion(&["mac", "--all-displays", "--snapshot", "shots/desk.png", "--snapshot-updates", "5"], 2);
        assert_eq!(line[6..], ["--snapshot", "shots/desk-display2.png", "--snapshot-updates", "5"]);
    }

    #[test]
    fn all_displays_cannot_be_combined_with_one_display() {
        assert!(Args::try_parse_from(["deskbridge-viewer", "mac", "--all-displays", "--display", "1"]).is_err());
    }

    #[test]
    fn a_taken_display_is_worth_another_try_and_a_missing_one_is_not() {
        let taken = anyhow::Error::from(TakenForNow("display 1 already has a viewer".into()));
        assert!(worth_retrying(&taken));
        assert!(format!("{taken:#}").contains("display 1 already has a viewer"));
        assert!(!worth_retrying(&anyhow!("the host refused the connection: there is no display 4")));
        let dropped = anyhow::Error::from(std::io::Error::from(ErrorKind::ConnectionReset)).context("lost");
        assert!(worth_retrying(&dropped));
    }

    #[test]
    fn the_title_names_the_display_only_when_there_are_several() {
        let display = |index| DisplayInfo {
            index,
            name: "Display".into(),
            width: 1920,
            height: 1080,
            pixel_width: 1920 * (index + 1),
            pixel_height: 1080 * (index + 1),
            main: index == 0,
        };
        let mut welcome = Welcome { host_name: "mac".into(), host_os: "macos".into(), display: 0, displays: vec![display(0)] };
        assert_eq!(welcome.display_label(), "");
        assert_eq!(welcome.pixels(), Some((1920, 1080)));
        welcome.displays.push(display(1));
        welcome.display = 1;
        assert_eq!(welcome.display_label(), "display 1");
        assert_eq!(welcome.pixels(), Some((3840, 2160)));
        welcome.display = 7;
        assert_eq!(welcome.pixels(), None);
    }
}
