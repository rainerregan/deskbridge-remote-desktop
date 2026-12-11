//! DeskBridge viewer: run this on the machine you sit at (your PC). It shows
//! the host's screen in a window and sends your mouse and keyboard to it.

mod app;
mod audio;
mod keymap;
mod screen;
mod transfer;

use std::io::{BufReader, BufWriter, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use deskbridge_files::{Config, Direction, Event, Transfers, names_text, size_text};
use deskbridge_protocol::secure::{KeyExchange, Role, SecureReader, SecureWriter};
use deskbridge_protocol::{
    ClipboardData, DEFAULT_PORT, HostHandshake, HostMsg, PROTOCOL_VERSION, ViewerHandshake, ViewerMsg, read_msg,
    write_msg,
};
use winit::event_loop::{EventLoop, EventLoopProxy};

use app::{App, Files, Options, Stats, UserEvent};
use screen::{Screen, apply_update};

/// Show and control a DeskBridge host's screen.
///
/// In the window: drop files on it to send them to the host. Ctrl+Alt+D
/// brings over the files copied on the host, Ctrl+Alt+X cancels file
/// transfers, Ctrl+Alt+Enter toggles fullscreen.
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

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();

    let addr = resolve(&args.host)?;
    let password = match &args.password {
        Some(p) => p.clone(),
        None => prompt_password()?,
    };
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .with_context(|| format!("cannot reach the host at {addr}; is deskbridge-host running there?"))?;
    stream.set_nodelay(true)?;
    let (welcome, reader, writer) = handshake(&stream, &password)?;
    log::info!("connected to {} ({}); the connection is encrypted", welcome.host_name, welcome.host_os);

    if let Some(path) = &args.snapshot {
        snapshot(&stream, reader, writer, path, &args)
    } else if args.fetch || !args.send.is_empty() {
        transfer_once(&stream, reader, writer, &welcome, &args)
    } else {
        run_window(stream, reader, writer, welcome, &args)
    }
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
fn transfer_once(stream: &TcpStream, reader: Reader, writer: Writer, welcome: &Welcome, args: &Args) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new().name("send".into()).spawn(move || send_loop(writer, rx))?;
    let (events_tx, events) = mpsc::channel();
    let transfers = Arc::new(file_transfers(args, tx, move |event| {
        let _ = events_tx.send(event);
    }));
    {
        let transfers = transfers.clone();
        thread::Builder::new().name("receive".into()).spawn(move || {
            let mut reader = reader;
            while let Ok(msg) = reader.recv() {
                if let HostMsg::Files(msg) = msg {
                    transfers.handle(msg);
                }
            }
            transfers.cancel_all("the connection closed");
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
    let HostHandshake::Challenge { version, spake: host_spake } = read_msg(&mut &*stream, &mut buf)
        .context("the host's greeting was unreadable; are both programs built from the same version?")?
    else {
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
fn snapshot(stream: &TcpStream, mut reader: Reader, mut writer: Writer, path: &Path, args: &Args) -> Result<()> {
    let start = Instant::now();
    if !args.no_audio {
        writer.send(&ViewerMsg::SetAudio { enabled: true })?;
        writer.flush()?;
    }
    let screen = Mutex::new(Screen::new());
    let (mut received, mut bytes) = (0, 0usize);
    let mut sound = SoundTally::default();
    while received < args.snapshot_updates {
        let update = match reader.recv()? {
            HostMsg::Frame(update) => update,
            HostMsg::Audio(chunk) => {
                sound.add(&chunk);
                continue;
            }
            _ => continue,
        };
        bytes += reader.last_len();
        if !apply_update(&screen, &update) {
            writer.send(&ViewerMsg::RequestFullFrame)?;
        }
        writer.send(&ViewerMsg::Ack { seq: update.seq })?;
        writer.flush()?;
        received += 1;
        log::info!(
            "update {}: {} rects, {} KiB, {:?}",
            update.seq,
            update.rects.len(),
            reader.last_len() / 1024,
            update.rects.iter().map(|r| r.encoding).collect::<std::collections::BTreeSet<_>>()
        );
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

fn run_window(stream: TcpStream, reader: Reader, writer: Writer, welcome: Welcome, args: &Args) -> Result<()> {
    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let screen = Arc::new(Mutex::new(Screen::new()));
    let stats = Arc::new(Stats::default());
    let (tx, rx) = mpsc::channel();

    thread::Builder::new().name("send".into()).spawn(move || send_loop(writer, rx))?;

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
    let player = if args.no_audio {
        None
    } else {
        match audio::Player::start() {
            Ok(player) => {
                let _ = tx.send(ViewerMsg::SetAudio { enabled: true });
                Some(player)
            }
            Err(e) => {
                log::warn!("sound is off: {e:#}");
                None
            }
        }
    };
    let status = Arc::new(transfer::Status::default());
    let transfers = (!args.no_files).then(|| {
        let (status, host) = (status.clone(), welcome.host_name.clone());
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
    {
        let (screen, stats, tx) = (screen.clone(), stats.clone(), tx.clone());
        let outlets = Outlets { clipboard, player, transfers: transfers.clone() };
        thread::Builder::new()
            .name("receive".into())
            .spawn(move || receive_loop(reader, &screen, &stats, &tx, outlets, proxy))?;
    }

    let options = Options {
        host_name: welcome.host_name,
        view_only: args.view_only,
        swap_ctrl_cmd: welcome.host_os == "macos" && !args.no_swap_ctrl_cmd,
    };
    let files = Files { transfers: transfers.clone(), status };
    let mut app = App::new(options, screen, tx, stats, files);
    event_loop.run_app(&mut app)?;
    if let Some(transfers) = transfers {
        transfers.cancel_all("the viewer closed"); // deletes partly received files
    }
    let _ = stream.shutdown(Shutdown::Both);
    if let Some(reason) = app.exit_reason {
        bail!("{reason}");
    }
    Ok(())
}

/// Where the receive loop passes on what isn't a screen update.
struct Outlets {
    clipboard: Option<Sender<ClipboardData>>,
    player: Option<audio::Player>,
    transfers: Option<Arc<Transfers>>,
}

fn receive_loop(
    mut reader: Reader,
    screen: &Mutex<Screen>,
    stats: &Stats,
    tx: &Sender<ViewerMsg>,
    outlets: Outlets,
    proxy: EventLoopProxy<UserEvent>,
) {
    let reason = loop {
        let update = match reader.recv() {
            Ok(HostMsg::Frame(update)) => update,
            Ok(HostMsg::Clipboard(data)) => {
                if let Some(clipboard) = &outlets.clipboard {
                    let _ = clipboard.send(data);
                }
                continue;
            }
            Ok(HostMsg::Audio(chunk)) => {
                stats.bytes.fetch_add(reader.last_len() as u64, Ordering::Relaxed);
                if let Some(player) = &outlets.player {
                    player.push(&chunk);
                }
                continue;
            }
            Ok(HostMsg::Files(msg)) => {
                stats.bytes.fetch_add(reader.last_len() as u64, Ordering::Relaxed);
                if let Some(transfers) = &outlets.transfers {
                    transfers.handle(msg);
                }
                continue;
            }
            Ok(HostMsg::Welcome { .. }) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break "the host closed the connection".into(),
            Err(e) => break format!("connection lost: {e}"),
        };
        stats.updates.fetch_add(1, Ordering::Relaxed);
        stats.bytes.fetch_add(reader.last_len() as u64, Ordering::Relaxed);
        if !apply_update(screen, &update) {
            let _ = tx.send(ViewerMsg::RequestFullFrame);
        }
        let _ = tx.send(ViewerMsg::Ack { seq: update.seq });
        if proxy.send_event(UserEvent::FrameReady).is_err() {
            return; // window closed
        }
    };
    let _ = proxy.send_event(UserEvent::Disconnected(reason));
}

fn send_loop(mut writer: Writer, rx: Receiver<ViewerMsg>) {
    while let Ok(msg) = rx.recv() {
        // Batch whatever else is queued into the same flush.
        let batch = std::iter::once(msg).chain(rx.try_iter());
        for msg in batch {
            if writer.send(&msg).is_err() {
                return;
            }
        }
        if writer.flush().is_err() {
            return;
        }
    }
}
