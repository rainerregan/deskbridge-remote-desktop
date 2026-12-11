//! File transfer between the DeskBridge host and viewer, in either direction.
//!
//! - The viewer starts every transfer: files dropped on its window
//!   ([`Transfers::send`]) or the files copied on the host, which it asks for
//!   ([`Transfers::request`]). A receiver refuses transfers it didn't ask for
//!   unless it accepts uploads (the host does).
//! - The receiver writes into a hidden staging folder inside the destination
//!   and moves the items into place only once all of them arrived, so a
//!   stopped transfer leaves nothing behind. A taken name gets " (1)".
//! - The receiver confirms what it wrote, and the sender stays at most
//!   [`WINDOW`] bytes ahead. A big transfer then can't fill the connection
//!   and hold up the screen, sound and input queued behind it.
//! - Names from the other side are made valid on both Windows and macOS and
//!   can't climb out of the destination folder.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use deskbridge_protocol::FileMsg;

/// File contents travel in messages of this size.
const CHUNK: usize = 128 * 1024;
/// How far a sender may run ahead of what the receiver has confirmed.
pub const WINDOW: u64 = 1024 * 1024;
/// Least time between two progress events of one transfer.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Sending,
    Receiving,
}

/// What happened to a transfer, for the window title or the log.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Started { id: u32, direction: Direction, files: u64, bytes: u64 },
    Progress { id: u32, direction: Direction, done: u64, total: u64 },
    /// All of it arrived. `folder` is where the receiving side saved it and
    /// `names` are the top-level items there.
    Saved { id: u32, direction: Direction, folder: String, names: Vec<String> },
    /// It stopped, and the receiver kept nothing.
    Failed { id: u32, direction: Direction, reason: String },
}

/// Lists the files to send when the peer asks for them, or says why not.
pub type CopiedFiles = Box<dyn Fn() -> Result<Vec<PathBuf>, String> + Send + Sync>;

pub struct Config {
    /// Where arriving files go. `None` refuses them.
    pub save_to: Option<PathBuf>,
    /// Take transfers this side didn't ask for (the host takes uploads).
    pub accept_unrequested: bool,
    /// Answers [`FileMsg::Request`]. `None` refuses.
    pub copied_files: Option<CopiedFiles>,
    /// The reason given when refusing, e.g. "file transfer is off on the Mac".
    pub refusal: String,
}

/// The transfers of one connection. Dropping it stops them all and deletes
/// what was partly received.
pub struct Transfers {
    inner: Arc<Inner>,
}

impl Transfers {
    /// `out` sends a message to the peer and returns false once the
    /// connection is gone. `events` reports what happens.
    pub fn new(
        config: Config,
        out: impl Fn(FileMsg) -> bool + Send + Sync + 'static,
        events: impl Fn(Event) + Send + Sync + 'static,
    ) -> Self {
        let inner = Inner {
            config,
            out: Box::new(out),
            events: Box::new(events),
            next_id: AtomicU32::new(1),
            sending: Mutex::default(),
            progress: Condvar::new(),
            receiving: Mutex::default(),
        };
        Self { inner: Arc::new(inner) }
    }

    /// Send files and folders to the peer. Returns the transfer's id.
    pub fn send(&self, paths: Vec<PathBuf>) -> u32 {
        let id = self.inner.fresh_id();
        self.inner.start_sending(id, paths);
        id
    }

    /// Ask the peer for the files copied on it. Returns the transfer's id.
    pub fn request(&self) -> u32 {
        let id = self.inner.fresh_id();
        lock(&self.inner.receiving).requested.insert(id);
        self.inner.out(FileMsg::Request { id });
        id
    }

    /// Act on a message from the peer.
    pub fn handle(&self, msg: FileMsg) {
        self.inner.handle(msg);
    }

    /// Stop every transfer, both ways. Returns how many there were.
    pub fn cancel_all(&self, reason: &str) -> usize {
        self.inner.cancel_all(reason)
    }
}

impl Drop for Transfers {
    fn drop(&mut self) {
        self.inner.cancel_all("the connection closed");
    }
}

struct Inner {
    config: Config,
    out: Box<dyn Fn(FileMsg) -> bool + Send + Sync>,
    events: Box<dyn Fn(Event) + Send + Sync>,
    next_id: AtomicU32,
    /// Transfers this side sends. A sending thread stops once its entry is gone.
    sending: Mutex<HashMap<u32, Outgoing>>,
    /// Signalled when the receiver confirms bytes, or a transfer stops.
    progress: Condvar,
    receiving: Mutex<Receiving>,
}

struct Outgoing {
    confirmed: u64,
    total: u64,
    reported: Instant,
}

#[derive(Default)]
struct Receiving {
    /// Asked for and not started yet.
    requested: HashSet<u32>,
    active: HashMap<u32, Incoming>,
}

/// Why a sending thread stopped early.
enum Halt {
    /// Stopped elsewhere (cancelled, or the receiver gave up), already reported.
    Quiet,
    Error(String),
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Inner {
    fn out(&self, msg: FileMsg) -> bool {
        (self.out)(msg)
    }

    fn emit(&self, event: Event) {
        (self.events)(event);
    }

    fn in_use(&self, id: u32) -> bool {
        let receiving = lock(&self.receiving);
        lock(&self.sending).contains_key(&id) || receiving.requested.contains(&id) || receiving.active.contains_key(&id)
    }

    fn fresh_id(&self) -> u32 {
        loop {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            if !self.in_use(id) {
                return id;
            }
        }
    }

    fn handle(self: &Arc<Self>, msg: FileMsg) {
        match msg {
            FileMsg::Request { id } => self.serve_request(id),
            FileMsg::Received { id, bytes } => self.confirmed(id, bytes),
            FileMsg::Saved { id, folder, names } => {
                if lock(&self.sending).remove(&id).is_some() {
                    self.progress.notify_all();
                    self.emit(Event::Saved { id, direction: Direction::Sending, folder, names });
                }
            }
            FileMsg::Cancel { id, reason } => self.stopped_by_peer(id, reason),
            FileMsg::Start { id, files, bytes, .. } => self.start_receiving(id, files, bytes),
            msg @ (FileMsg::Folder { .. } | FileMsg::File { .. } | FileMsg::Data { .. } | FileMsg::Finish { .. }) => {
                self.receive(msg);
            }
        }
    }

    // ---- Sending ----

    fn serve_request(self: &Arc<Self>, id: u32) {
        if self.in_use(id) {
            self.out(FileMsg::Cancel { id, reason: format!("transfer {id} is already running") });
            return;
        }
        let listed = match &self.config.copied_files {
            Some(list) => list(),
            None => Err(self.config.refusal.clone()),
        };
        match listed {
            Ok(paths) if !paths.is_empty() => self.start_sending(id, paths),
            Ok(_) => self.refuse(id, Direction::Sending, "no files are copied".into()),
            Err(reason) => self.refuse(id, Direction::Sending, reason),
        }
    }

    fn refuse(&self, id: u32, direction: Direction, reason: String) {
        self.out(FileMsg::Cancel { id, reason: reason.clone() });
        self.emit(Event::Failed { id, direction, reason });
    }

    fn start_sending(self: &Arc<Self>, id: u32, paths: Vec<PathBuf>) {
        lock(&self.sending).insert(id, Outgoing { confirmed: 0, total: 0, reported: Instant::now() });
        let inner = self.clone();
        let spawned = thread::Builder::new().name("file-send".into()).spawn(move || {
            if let Err(Halt::Error(reason)) = inner.send_files(id, &paths) {
                inner.fail_sending(id, reason);
            }
        });
        if let Err(e) = spawned {
            self.fail_sending(id, e.to_string());
        }
    }

    fn fail_sending(&self, id: u32, reason: String) {
        if lock(&self.sending).remove(&id).is_some() {
            self.progress.notify_all();
            self.refuse(id, Direction::Sending, reason);
        }
    }

    fn send_files(&self, id: u32, paths: &[PathBuf]) -> Result<(), Halt> {
        let plan = Plan::scan(paths).map_err(Halt::Error)?;
        match lock(&self.sending).get_mut(&id) {
            Some(outgoing) => outgoing.total = plan.bytes,
            None => return Err(Halt::Quiet),
        }
        self.emit(Event::Started { id, direction: Direction::Sending, files: plan.files, bytes: plan.bytes });
        self.send_when_ready(id, 0, FileMsg::Start { id, items: plan.items, files: plan.files, bytes: plan.bytes })?;

        let mut sent = 0u64;
        let mut buf = vec![0; CHUNK];
        for entry in plan.entries {
            let Kind::File { size, modified } = entry.kind else {
                self.send_when_ready(id, sent, FileMsg::Folder { id, path: entry.path })?;
                continue;
            };
            let cannot_read = |e: io::Error| Halt::Error(format!("cannot read {}: {e}", entry.source.display()));
            let mut file = File::open(&entry.source).map_err(cannot_read)?;
            self.send_when_ready(id, sent, FileMsg::File { id, path: entry.path, size, modified })?;
            let mut left = size;
            while left > 0 {
                let len = usize::try_from(left).map_or(CHUNK, |left| left.min(CHUNK));
                file.read_exact(&mut buf[..len]).map_err(|e| match e.kind() {
                    io::ErrorKind::UnexpectedEof => {
                        Halt::Error(format!("{} got shorter while it was being sent", entry.source.display()))
                    }
                    _ => cannot_read(e),
                })?;
                self.send_when_ready(id, sent, FileMsg::Data { id, bytes: buf[..len].to_vec() })?;
                sent += len as u64;
                left -= len as u64;
            }
        }
        self.send_when_ready(id, sent, FileMsg::Finish { id })
    }

    /// Wait until the receiver is less than [`WINDOW`] behind `sent`, then send.
    fn send_when_ready(&self, id: u32, sent: u64, msg: FileMsg) -> Result<(), Halt> {
        let mut sending = lock(&self.sending);
        loop {
            match sending.get(&id) {
                None => return Err(Halt::Quiet),
                Some(outgoing) if sent.saturating_sub(outgoing.confirmed) < WINDOW => break,
                Some(_) => {
                    sending = self
                        .progress
                        .wait_timeout(sending, Duration::from_secs(1))
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
            }
        }
        drop(sending);
        if self.out(msg) { Ok(()) } else { Err(Halt::Error("the connection closed".into())) }
    }

    fn confirmed(&self, id: u32, bytes: u64) {
        let event = {
            let mut sending = lock(&self.sending);
            let Some(outgoing) = sending.get_mut(&id) else { return };
            outgoing.confirmed = outgoing.confirmed.max(bytes);
            (outgoing.reported.elapsed() >= PROGRESS_EVERY).then(|| {
                outgoing.reported = Instant::now();
                Event::Progress { id, direction: Direction::Sending, done: outgoing.confirmed, total: outgoing.total }
            })
        };
        self.progress.notify_all();
        if let Some(event) = event {
            self.emit(event);
        }
    }

    // ---- Receiving ----

    fn start_receiving(&self, id: u32, files: u64, bytes: u64) {
        let mut receiving = lock(&self.receiving);
        if receiving.active.contains_key(&id) {
            return;
        }
        let requested = receiving.requested.remove(&id);
        let created = if !requested && !self.config.accept_unrequested {
            Err("this transfer wasn't asked for".to_string())
        } else if let Some(folder) = &self.config.save_to {
            Incoming::create(folder, id, bytes).map_err(|e| format!("cannot save in {}: {e}", folder.display()))
        } else {
            Err(self.config.refusal.clone())
        };
        match created {
            Ok(incoming) => {
                receiving.active.insert(id, incoming);
                drop(receiving);
                self.emit(Event::Started { id, direction: Direction::Receiving, files, bytes });
            }
            Err(reason) => {
                drop(receiving);
                self.refuse(id, Direction::Receiving, reason);
            }
        }
    }

    fn receive(&self, msg: FileMsg) {
        let id = match &msg {
            FileMsg::Folder { id, .. } | FileMsg::File { id, .. } | FileMsg::Data { id, .. } | FileMsg::Finish { id } => {
                *id
            }
            _ => return,
        };
        let mut receiving = lock(&self.receiving);
        // Chunks still on their way after a transfer stopped are dropped.
        let Some(incoming) = receiving.active.get_mut(&id) else { return };
        match incoming.apply(msg) {
            Ok(Step::Continue) => {}
            Ok(Step::Wrote { done, total, report }) => {
                drop(receiving);
                self.out(FileMsg::Received { id, bytes: done });
                if report {
                    self.emit(Event::Progress { id, direction: Direction::Receiving, done, total });
                }
            }
            Ok(Step::Finished) => {
                let incoming = receiving.active.remove(&id).expect("present above");
                drop(receiving);
                match incoming.finish() {
                    Ok((folder, names)) => {
                        self.out(FileMsg::Saved { id, folder: folder.clone(), names: names.clone() });
                        self.emit(Event::Saved { id, direction: Direction::Receiving, folder, names });
                    }
                    Err(reason) => self.refuse(id, Direction::Receiving, reason),
                }
            }
            Err(reason) => {
                let incoming = receiving.active.remove(&id).expect("present above");
                drop(receiving);
                incoming.discard();
                self.refuse(id, Direction::Receiving, reason);
            }
        }
    }

    // ---- Stopping ----

    fn stopped_by_peer(&self, id: u32, reason: String) {
        if lock(&self.sending).remove(&id).is_some() {
            self.progress.notify_all();
            self.emit(Event::Failed { id, direction: Direction::Sending, reason });
            return;
        }
        let (requested, incoming) = {
            let mut receiving = lock(&self.receiving);
            (receiving.requested.remove(&id), receiving.active.remove(&id))
        };
        let known = requested || incoming.is_some();
        if let Some(incoming) = incoming {
            incoming.discard();
        }
        if known {
            self.emit(Event::Failed { id, direction: Direction::Receiving, reason });
        }
    }

    fn cancel_all(&self, reason: &str) -> usize {
        let sending: Vec<u32> = lock(&self.sending).drain().map(|(id, _)| id).collect();
        self.progress.notify_all();
        let (requested, active) = {
            let mut receiving = lock(&self.receiving);
            (std::mem::take(&mut receiving.requested), std::mem::take(&mut receiving.active))
        };
        let count = sending.len() + requested.len() + active.len();
        for id in sending {
            self.refuse(id, Direction::Sending, reason.to_string());
        }
        for id in requested {
            self.refuse(id, Direction::Receiving, reason.to_string());
        }
        for (id, incoming) in active {
            incoming.discard();
            self.refuse(id, Direction::Receiving, reason.to_string());
        }
        count
    }
}

/// What to send, found by walking the chosen files and folders.
#[derive(Default)]
struct Plan {
    entries: Vec<Entry>,
    items: u32,
    files: u64,
    bytes: u64,
}

struct Entry {
    source: PathBuf,
    /// Names from the transfer's top level down.
    path: Vec<String>,
    kind: Kind,
}

enum Kind {
    Folder,
    File { size: u64, modified: Option<u64> },
}

impl Plan {
    fn scan(paths: &[PathBuf]) -> Result<Plan, String> {
        let mut plan = Plan::default();
        let mut taken = HashSet::new();
        for source in paths {
            // Follows a link the user picked; links inside folders are skipped.
            let meta = fs::metadata(source).map_err(|e| format!("cannot read {}: {e}", source.display()))?;
            let name = source
                .file_name()
                .ok_or_else(|| format!("cannot send {}: pick files or folders, not a whole drive", source.display()))?;
            let name = safe_name(&name.to_string_lossy());
            // Same-named items from different folders both arrive.
            let name = (0..)
                .map(|n| if n == 0 { name.clone() } else { format!("{name} ({n})") })
                .find(|n| taken.insert(n.clone()))
                .expect("some name is free");
            plan.items += 1;
            plan.add(source, vec![name], &meta)?;
        }
        Ok(plan)
    }

    fn add(&mut self, source: &Path, path: Vec<String>, meta: &Metadata) -> Result<(), String> {
        let cannot_read = |e: io::Error| format!("cannot read {}: {e}", source.display());
        if meta.is_dir() {
            let mut children = fs::read_dir(source).and_then(Iterator::collect::<io::Result<Vec<_>>>).map_err(cannot_read)?;
            children.sort_by_key(fs::DirEntry::file_name);
            self.entries.push(Entry { source: source.to_path_buf(), path: path.clone(), kind: Kind::Folder });
            for child in children {
                let name = child.file_name();
                // Links can point anywhere, even in a loop. Finder's .DS_Store
                // files would only be clutter on Windows.
                if child.file_type().map_err(cannot_read)?.is_symlink() || name == ".DS_Store" {
                    continue;
                }
                let meta = child.metadata().map_err(cannot_read)?;
                let mut child_path = path.clone();
                child_path.push(safe_name(&name.to_string_lossy()));
                self.add(&child.path(), child_path, &meta)?;
            }
        } else if meta.is_file() {
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .and_then(|d| u64::try_from(d.as_millis()).ok());
            self.files += 1;
            self.bytes += meta.len();
            self.entries.push(Entry { source: source.to_path_buf(), path, kind: Kind::File { size: meta.len(), modified } });
        }
        Ok(())
    }
}

/// A transfer being received into its staging folder.
struct Incoming {
    folder: PathBuf,
    staging: PathBuf,
    /// Top-level items, in the order they arrived.
    top: Vec<String>,
    file: Option<OpenFile>,
    total: u64,
    done: u64,
    reported: Instant,
}

struct OpenFile {
    file: File,
    /// The path within the transfer, for messages.
    name: String,
    left: u64,
    modified: Option<u64>,
}

enum Step {
    Continue,
    Wrote { done: u64, total: u64, report: bool },
    Finished,
}

impl Incoming {
    fn create(folder: &Path, id: u32, total: u64) -> io::Result<Self> {
        fs::create_dir_all(folder)?;
        let staging = folder.join(format!(".deskbridge-partial-{}-{id}", std::process::id()));
        if fs::symlink_metadata(&staging).is_ok() {
            remove_patiently(&staging)?;
        }
        fs::create_dir(&staging)?;
        Ok(Self {
            folder: folder.to_path_buf(),
            staging,
            top: Vec::new(),
            file: None,
            total,
            done: 0,
            reported: Instant::now(),
        })
    }

    /// Where `path` goes in the staging folder. Each name is cleaned, so it
    /// can't lead outside.
    fn place(&mut self, path: &[String]) -> Result<PathBuf, String> {
        let first = safe_name(path.first().ok_or("an item without a name arrived")?);
        if !self.top.contains(&first) {
            self.top.push(first);
        }
        Ok(path.iter().fold(self.staging.clone(), |dir, name| dir.join(safe_name(name))))
    }

    fn apply(&mut self, msg: FileMsg) -> Result<Step, String> {
        match msg {
            FileMsg::Folder { path, .. } => {
                self.check_no_open_file()?;
                let dir = self.place(&path)?;
                fs::create_dir_all(&dir).map_err(|e| format!("cannot create folder {}: {e}", path.join("/")))?;
                Ok(Step::Continue)
            }
            FileMsg::File { path, size, modified, .. } => {
                self.check_no_open_file()?;
                let target = self.place(&path)?;
                let name = path.join("/");
                let file = target
                    .parent()
                    .map_or(Ok(()), fs::create_dir_all)
                    .and_then(|()| File::create(&target))
                    .map_err(|e| format!("cannot create {name}: {e}"))?;
                self.file = Some(OpenFile { file, name, left: size, modified });
                if size == 0 {
                    self.close_file();
                }
                Ok(Step::Continue)
            }
            FileMsg::Data { bytes, .. } => {
                let open = self.file.as_mut().ok_or("file contents arrived outside a file")?;
                let len = bytes.len() as u64;
                if len > open.left || self.done + len > self.total {
                    return Err("more data arrived than was announced".into());
                }
                open.file.write_all(&bytes).map_err(|e| format!("cannot write {}: {e}", open.name))?;
                open.left -= len;
                self.done += len;
                if open.left == 0 {
                    self.close_file();
                }
                let report = self.reported.elapsed() >= PROGRESS_EVERY;
                if report {
                    self.reported = Instant::now();
                }
                Ok(Step::Wrote { done: self.done, total: self.total, report })
            }
            FileMsg::Finish { .. } => {
                self.check_no_open_file()?;
                Ok(Step::Finished)
            }
            _ => Ok(Step::Continue),
        }
    }

    fn check_no_open_file(&self) -> Result<(), String> {
        match &self.file {
            Some(open) => Err(format!("{} arrived incomplete", open.name)),
            None => Ok(()),
        }
    }

    fn close_file(&mut self) {
        if let Some(open) = self.file.take()
            && let Some(ms) = open.modified
            && let Err(e) = open.file.set_modified(UNIX_EPOCH + Duration::from_millis(ms))
        {
            log::debug!("cannot keep the date of {}: {e}", open.name);
        }
    }

    /// Move everything into the destination folder.
    fn finish(self) -> Result<(String, Vec<String>), String> {
        let mut names = Vec::new();
        for name in &self.top {
            let from = self.staging.join(name);
            let to = free_path(&self.folder, name, from.is_dir());
            if let Err(e) = rename_patiently(&from, &to) {
                let reason = format!("cannot move {name} into {}: {e}", self.folder.display());
                self.discard();
                return Err(reason);
            }
            names.push(to.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        }
        let _ = remove_patiently(&self.staging);
        Ok((self.folder.display().to_string(), names))
    }

    /// Delete everything received so far.
    fn discard(self) {
        let Incoming { file, staging, .. } = self;
        drop(file); // Windows can't delete an open file
        if let Err(e) = remove_patiently(&staging) {
            log::warn!("cannot delete the partly received {}: {e}", staging.display());
        }
    }
}

/// `name` made valid as a single file name on both Windows and macOS: no
/// separators or characters Windows forbids, no "." or "..", no trailing
/// dots or spaces, and no device names such as CON.
pub fn safe_name(name: &str) -> String {
    let mut name: String =
        name.chars().map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect();
    name.truncate(name.trim_end_matches(['.', ' ']).len());
    if name.is_empty() {
        return "_".into();
    }
    let device = name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let numbered = |prefix: &str| device.len() == 4 && device.starts_with(prefix) && matches!(device.as_bytes()[3], b'1'..=b'9');
    if ["CON", "PRN", "AUX", "NUL"].contains(&device.as_str()) || numbered("COM") || numbered("LPT") {
        name.insert(0, '_');
    }
    name
}

/// `name` in `folder`, or the first free of "name (1)", "name (2)"…, with
/// the number before a file's extension.
fn free_path(folder: &Path, name: &str, is_dir: bool) -> PathBuf {
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 && !is_dir => name.split_at(dot),
        _ => (name, ""),
    };
    (0..)
        .map(|n| if n == 0 { folder.join(name) } else { folder.join(format!("{stem} ({n}){ext}")) })
        .find(|path| fs::symlink_metadata(path).is_err())
        .expect("some name is free")
}

/// Windows virus scanners briefly lock files that were just written, which
/// makes renaming or deleting their folder fail for a moment.
fn patiently(mut op: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    for _ in 0..20 {
        match op() {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => thread::sleep(Duration::from_millis(100)),
            result => return result,
        }
    }
    op()
}

fn rename_patiently(from: &Path, to: &Path) -> io::Result<()> {
    patiently(|| fs::rename(from, to))
}

fn remove_patiently(path: &Path) -> io::Result<()> {
    patiently(|| fs::remove_dir_all(path))
}

/// The user's Downloads folder, or their home folder if there's none.
pub fn downloads_folder() -> PathBuf {
    dirs::download_dir().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from("."))
}

/// "report.pdf", "report.pdf and Photos", "report.pdf and 2 more".
pub fn names_text(names: &[String]) -> String {
    match names {
        [] => "nothing".into(),
        [one] => one.clone(),
        [first, second] => format!("{first} and {second}"),
        [first, rest @ ..] => format!("{first} and {} more", rest.len()),
    }
}

/// "1 file", "3 files".
pub fn files_text(files: u64) -> String {
    if files == 1 { "1 file".into() } else { format!("{files} files") }
}

/// A size for people: "840 bytes", "12.5 MB".
pub fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} bytes");
    }
    let mut value = bytes as f64;
    let mut unit = "";
    for next in UNITS {
        if value < 1000.0 {
            break;
        }
        value /= 1000.0;
        unit = next;
    }
    if value < 10.0 { format!("{value:.1} {unit}") } else { format!("{value:.0} {unit}") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{self, Receiver};
    use std::time::SystemTime;

    struct Side {
        transfers: Transfers,
        outbox: Receiver<FileMsg>,
        events: Receiver<Event>,
    }

    fn side(config: Config) -> Side {
        let (out, outbox) = mpsc::channel();
        let (event_tx, events) = mpsc::channel();
        let transfers = Transfers::new(config, move |msg| out.send(msg).is_ok(), move |event| {
            let _ = event_tx.send(event);
        });
        Side { transfers, outbox, events }
    }

    fn viewer(save_to: &Path) -> Side {
        side(Config {
            save_to: Some(save_to.to_path_buf()),
            accept_unrequested: false,
            copied_files: None,
            refusal: "off on the PC".into(),
        })
    }

    fn host(save_to: &Path, copied: Option<CopiedFiles>) -> Side {
        side(Config {
            save_to: Some(save_to.to_path_buf()),
            accept_unrequested: true,
            copied_files: copied,
            refusal: "off on the Mac".into(),
        })
    }

    /// Deliver messages both ways until `done` holds for the events so far.
    fn pump(viewer: &Side, host: &Side, done: impl Fn(&[Event], &[Event]) -> bool) -> (Vec<Event>, Vec<Event>) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let (mut viewer_events, mut host_events) = (Vec::new(), Vec::new());
        loop {
            let mut idle = true;
            for msg in viewer.outbox.try_iter() {
                host.transfers.handle(msg);
                idle = false;
            }
            for msg in host.outbox.try_iter() {
                viewer.transfers.handle(msg);
                idle = false;
            }
            viewer_events.extend(viewer.events.try_iter());
            host_events.extend(host.events.try_iter());
            if done(&viewer_events, &host_events) {
                return (viewer_events, host_events);
            }
            assert!(Instant::now() < deadline, "stuck: viewer saw {viewer_events:?}, host saw {host_events:?}");
            if idle {
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn saved(events: &[Event], direction: Direction) -> Option<Vec<String>> {
        events.iter().find_map(|e| match e {
            Event::Saved { direction: d, names, .. } if *d == direction => Some(names.clone()),
            _ => None,
        })
    }

    fn failed(events: &[Event], direction: Direction) -> Option<String> {
        events.iter().find_map(|e| match e {
            Event::Failed { direction: d, reason, .. } if *d == direction => Some(reason.clone()),
            _ => None,
        })
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("deskbridge-files-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Bytes that differ from position to position, so a misplaced chunk shows.
    fn pattern(len: usize, seed: u32) -> Vec<u8> {
        let mut x = seed.wrapping_mul(2_654_435_761) | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect()
    }

    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> =
            fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[test]
    fn folders_and_files_arrive_intact() {
        let root = temp_dir("intact");
        let (src, dst) = (root.join("pc"), root.join("mac"));
        let photos = src.join("Photos");
        fs::create_dir_all(photos.join("Nested")).unwrap();
        fs::create_dir_all(photos.join("Empty folder")).unwrap();
        let big = pattern(3 * 1024 * 1024 + 17, 1); // more than the window
        fs::write(photos.join("big.bin"), &big).unwrap();
        fs::write(photos.join("empty.txt"), b"").unwrap();
        fs::write(photos.join("Nested").join("deep.txt"), b"deep").unwrap();
        fs::write(src.join("report.pdf"), b"%PDF").unwrap();
        let date = UNIX_EPOCH + Duration::from_millis(1_600_000_000_123);
        File::options().write(true).open(src.join("report.pdf")).unwrap().set_modified(date).unwrap();

        let (viewer, host) = (viewer(&src), host(&dst, None));
        viewer.transfers.send(vec![photos.clone(), src.join("report.pdf")]);
        let (viewer_events, host_events) = pump(&viewer, &host, |v, _| saved(v, Direction::Sending).is_some());

        assert_eq!(saved(&viewer_events, Direction::Sending).unwrap(), ["Photos", "report.pdf"]);
        assert!(host_events.contains(&Event::Started {
            id: 1,
            direction: Direction::Receiving,
            files: 4,
            bytes: big.len() as u64 + 8
        }));
        assert_eq!(listing(&dst), ["Photos", "report.pdf"], "nothing else, no staging folder");
        assert_eq!(listing(&dst.join("Photos")), ["Empty folder", "Nested", "big.bin", "empty.txt"]);
        assert!(fs::read(dst.join("Photos/big.bin")).unwrap() == big);
        assert_eq!(fs::read(dst.join("Photos/Nested/deep.txt")).unwrap(), b"deep");
        assert_eq!(fs::read(dst.join("Photos/empty.txt")).unwrap(), b"");
        let modified: SystemTime = fs::metadata(dst.join("report.pdf")).unwrap().modified().unwrap();
        assert_eq!(modified, date, "the file's date is kept");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn taken_names_get_a_number() {
        let root = temp_dir("taken");
        let (src, dst) = (root.join("pc"), root.join("mac"));
        fs::create_dir_all(src.join("Photos")).unwrap();
        fs::write(src.join("report.pdf"), b"new").unwrap();
        fs::create_dir_all(dst.join("Photos")).unwrap();
        fs::write(dst.join("report.pdf"), b"old").unwrap();
        fs::write(dst.join("report (1).pdf"), b"older").unwrap();

        let (viewer, host) = (viewer(&src), host(&dst, None));
        viewer.transfers.send(vec![src.join("report.pdf"), src.join("Photos")]);
        let (viewer_events, _) = pump(&viewer, &host, |v, _| saved(v, Direction::Sending).is_some());

        assert_eq!(saved(&viewer_events, Direction::Sending).unwrap(), ["report (2).pdf", "Photos (1)"]);
        assert_eq!(fs::read(dst.join("report.pdf")).unwrap(), b"old");
        assert_eq!(fs::read(dst.join("report (2).pdf")).unwrap(), b"new");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copied_files_come_only_when_asked_for() {
        let root = temp_dir("download");
        let (mac, pc) = (root.join("mac"), root.join("pc"));
        fs::create_dir_all(&mac).unwrap();
        fs::create_dir_all(&pc).unwrap();
        fs::write(mac.join("notes.txt"), b"from the mac").unwrap();
        let copied = mac.join("notes.txt");

        let (viewer, host) = (viewer(&pc), host(&mac, Some(Box::new(move || Ok(vec![copied.clone()])))));
        viewer.transfers.request();
        let (viewer_events, _) = pump(&viewer, &host, |v, _| saved(v, Direction::Receiving).is_some());
        assert_eq!(saved(&viewer_events, Direction::Receiving).unwrap(), ["notes.txt"]);
        assert_eq!(fs::read(pc.join("notes.txt")).unwrap(), b"from the mac");

        // A host that sends without being asked is refused.
        viewer.transfers.handle(FileMsg::Start { id: 99, items: 1, files: 1, bytes: 1 });
        viewer.transfers.handle(FileMsg::File { id: 99, path: vec!["pushed.exe".into()], size: 1, modified: None });
        viewer.transfers.handle(FileMsg::Data { id: 99, bytes: vec![0] });
        viewer.transfers.handle(FileMsg::Finish { id: 99 });
        let refusal = FileMsg::Cancel { id: 99, reason: "this transfer wasn't asked for".into() };
        assert!(viewer.outbox.try_iter().any(|m| m == refusal));
        assert_eq!(listing(&pc), ["notes.txt"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn nothing_copied_is_explained() {
        let root = temp_dir("nothing");
        let (viewer, host) = (viewer(&root), host(&root, Some(Box::new(|| Err("copy files in Finder first".into())))));
        viewer.transfers.request();
        let (viewer_events, _) = pump(&viewer, &host, |v, _| failed(v, Direction::Receiving).is_some());
        assert_eq!(failed(&viewer_events, Direction::Receiving).unwrap(), "copy files in Finder first");

        let off = host_without_files(&root);
        viewer.transfers.send(vec![root.clone()]);
        let (viewer_events, _) = pump(&viewer, &off, |v, _| failed(v, Direction::Sending).is_some());
        assert_eq!(failed(&viewer_events, Direction::Sending).unwrap(), "off on the Mac");
        fs::remove_dir_all(root).unwrap();
    }

    fn host_without_files(_: &Path) -> Side {
        side(Config { save_to: None, accept_unrequested: true, copied_files: None, refusal: "off on the Mac".into() })
    }

    #[test]
    fn hostile_names_stay_inside_the_folder() {
        let root = temp_dir("hostile");
        let dst = root.join("mac");
        let host = host(&dst, None);
        let path = |names: &[&str]| names.iter().map(|n| (*n).to_string()).collect::<Vec<_>>();
        for msg in [
            FileMsg::Start { id: 1, items: 3, files: 3, bytes: 3 },
            FileMsg::File { id: 1, path: path(&["..", "evil.txt"]), size: 1, modified: None },
            FileMsg::Data { id: 1, bytes: vec![1] },
            FileMsg::File { id: 1, path: path(&["/etc", "passwd"]), size: 1, modified: None },
            FileMsg::Data { id: 1, bytes: vec![2] },
            FileMsg::File { id: 1, path: path(&["C:\\Windows", "CON"]), size: 1, modified: None },
            FileMsg::Data { id: 1, bytes: vec![3] },
            FileMsg::Finish { id: 1 },
        ] {
            host.transfers.handle(msg);
        }
        let saved_names = host.events.try_iter().find_map(|e| match e {
            Event::Saved { names, .. } => Some(names),
            _ => None,
        });
        assert_eq!(saved_names.unwrap(), ["_", "_etc", "C__Windows"]);
        assert_eq!(listing(&root), ["mac"], "nothing landed outside the folder");
        assert_eq!(fs::read(dst.join("_").join("evil.txt")).unwrap(), [1]);
        assert_eq!(fs::read(dst.join("C__Windows").join("_CON")).unwrap(), [3]);

        // More data than announced stops the transfer and keeps nothing.
        for msg in [
            FileMsg::Start { id: 2, items: 1, files: 1, bytes: 2 },
            FileMsg::File { id: 2, path: path(&["x"]), size: 2, modified: None },
            FileMsg::Data { id: 2, bytes: vec![0; 5] },
        ] {
            host.transfers.handle(msg);
        }
        assert_eq!(failed(&host.events.try_iter().collect::<Vec<_>>(), Direction::Receiving).unwrap(),
            "more data arrived than was announced");
        assert_eq!(listing(&dst), ["C__Windows", "_", "_etc"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn senders_wait_for_the_receiver_and_cancelling_keeps_nothing() {
        let root = temp_dir("cancel");
        let (src, dst) = (root.join("pc"), root.join("mac"));
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("movie.mp4"), pattern(8 * 1024 * 1024, 2)).unwrap();
        let (viewer, host) = (viewer(&src), host(&dst, None));
        viewer.transfers.send(vec![src.join("movie.mp4")]);

        // Without confirmations the sender stops after one window.
        thread::sleep(Duration::from_millis(500));
        let sent: Vec<FileMsg> = viewer.outbox.try_iter().collect();
        let data = sent.iter().filter(|m| matches!(m, FileMsg::Data { .. })).count();
        assert_eq!(data as u64, WINDOW / CHUNK as u64);
        for msg in sent {
            host.transfers.handle(msg);
        }
        let _: Vec<_> = host.outbox.try_iter().collect(); // confirmations, withheld
        assert_eq!(listing(&dst).len(), 1, "the staging folder");

        assert_eq!(viewer.transfers.cancel_all("stopped on the PC"), 1);
        let (_, host_events) = pump(&viewer, &host, |_, h| failed(h, Direction::Receiving).is_some());
        assert_eq!(failed(&host_events, Direction::Receiving).unwrap(), "stopped on the PC");
        assert!(listing(&dst).is_empty(), "the partial file is gone");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn names_are_made_safe() {
        for (name, safe) in [
            ("report.pdf", "report.pdf"),
            ("..", "_"),
            (".", "_"),
            ("", "_"),
            ("a/b\\c", "a_b_c"),
            ("what? *now*", "what_ _now_"),
            ("trailing. ", "trailing"),
            ("con", "_con"),
            ("NUL.txt", "_NUL.txt"),
            ("COM1", "_COM1"),
            ("COMPUTER", "COMPUTER"),
            (".env", ".env"),
            ("tab\there", "tab_here"),
        ] {
            assert_eq!(safe_name(name), safe, "{name:?}");
        }
        assert_eq!(size_text(840), "840 bytes");
        assert_eq!(size_text(12_500_000), "12 MB");
        assert_eq!(size_text(1_500_000_000), "1.5 GB");
    }
}
