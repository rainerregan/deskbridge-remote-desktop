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
use deskbridge_protocol::secure::{KeyExchange, Role, SecureReader, SecureWriter};
use deskbridge_protocol::{
    ClipboardData, DEFAULT_PORT, HostHandshake, HostMsg, PEER_TIMEOUT, PING_INTERVAL, PROTOCOL_VERSION,
    ViewerHandshake, ViewerMsg, read_msg, write_msg,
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
    host: String,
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
}

struct Welcome {
    host_name: String,
    host_os: String,
}

/// The two encrypted halves of the connection.
type Reader = SecureReader<BufReader<TcpStream>>;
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

    let addr = resolve(&args.host)?;
    let password = match &args.password {
        Some(p) => p.clone(),
        None => prompt_password()?,
    };
    let conn = connect(addr, &password)?;
    log::info!("connected to {} ({}); the connection is encrypted", conn.welcome.host_name, conn.welcome.host_os);

    if let Some(path) = &args.snapshot {
        snapshot(conn, path, &args)
    } else if args.fetch || !args.send.is_empty() {
        transfer_once(conn, &args)
    } else {
        run_window(conn, addr, password, &args)
    }
}

fn connect(addr: SocketAddr, password: &str) -> Result<Connection> {
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .with_context(|| format!("cannot reach the host at {addr}; is deskbridge-host running there?"))?;
    stream.set_nodelay(true)?;
    let (welcome, reader, writer) = handshake(&stream, password)?;
    Ok(Connection { stream, reader, writer, welcome })
}

/// Whether connecting again could help: the network failed, rather than the
/// host turning the viewer away (wrong password, another version).
fn worth_retrying(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() != ErrorKind::InvalidData))
}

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
    stream.set_read_timeout(Some(PEER_TIMEOUT))?;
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
fn handshake(stream: &TcpStream, password: &str) -> Result<(Welcome, Reader, Writer)> {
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

    let (mut reader, writer) = keys.into_channel(
        BufReader::with_capacity(1 << 20, stream.try_clone()?),
        BufWriter::new(stream.try_clone()?),
    );
    let HostMsg::Welcome { host_name, host_os } = reader.recv()? else {
        bail!("unexpected first message from the host");
    };
    stream.set_read_timeout(None)?;
    Ok((Welcome { host_name, host_os }, reader, writer))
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
        stream.set_read_timeout(Some(Duration::from_millis(250)))?;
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

fn run_window(first: Connection, addr: SocketAddr, password: String, args: &Args) -> Result<()> {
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
        view_only: args.view_only,
        swap_ctrl_cmd: first.welcome.host_os == "macos" && !args.no_swap_ctrl_cmd,
        grab_win_key: !args.local_win_key,
    };
    let closed = Arc::new(AtomicBool::new(false));
    let link = Link {
        addr,
        password,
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
        let started = stream
            .set_read_timeout(Some(PEER_TIMEOUT))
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
                Ok(HostMsg::Welcome { .. }) => continue,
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
            match connect(self.addr, &self.password) {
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
