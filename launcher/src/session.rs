//! Running the viewer for the window: one `deskbridge-viewer` process for
//! each display that is shown. The window asks the viewer for the host's
//! displays first, which also tells it whether the password is right.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// What the viewer's `--list-displays --status-lines` reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInfo {
    pub name: String,
    pub os: String,
    pub displays: Vec<Display>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Display {
    pub index: u32,
    pub width: u32,
    pub height: u32,
    pub main: bool,
    /// The display a viewer gets when it asks for none.
    pub shown_by_default: bool,
    pub name: String,
}

/// What the user ticked in the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub all_displays: bool,
    pub view_only: bool,
    pub sound: bool,
    pub clipboard: bool,
    pub files: bool,
}

/// The last lines the viewers wrote, for the window's details.
#[derive(Clone, Default)]
pub struct Log(Arc<Mutex<VecDeque<String>>>);

impl Log {
    const KEPT: usize = 400;

    pub fn add(&self, line: impl Into<String>) {
        let mut lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if lines.len() == Self::KEPT {
            lines.pop_front();
        }
        lines.push_back(line.into());
    }

    pub fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).iter().cloned().collect()
    }
}

/// The viewer program, which sits beside this one.
pub fn viewer_program() -> Result<PathBuf, String> {
    let name = if cfg!(windows) { "deskbridge-viewer.exe" } else { "deskbridge-viewer" };
    let folder = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf));
    let program = folder.map(|folder| folder.join(name)).filter(|program| program.is_file());
    program.ok_or_else(|| format!("{name} has to be in the same folder as this program"))
}

/// A viewer command that shows no console window of its own.
fn viewer(program: &Path, password: &str) -> Command {
    let mut command = Command::new(program);
    // In the environment, not on the command line, where other programs could read it.
    command.env("DESKBRIDGE_PASSWORD", password).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Ask the host at `address` for its displays. An error is the viewer's
/// own words, such as "the host refused the connection: wrong password".
pub fn ask_displays(program: &Path, address: &str, password: &str, log: &Log) -> Result<HostInfo, String> {
    let output = viewer(program, password)
        .args([address, "--list-displays", "--status-lines"])
        .output()
        .map_err(|e| format!("cannot start the viewer: {e}"))?;
    let errors = String::from_utf8_lossy(&output.stderr);
    for line in errors.lines().filter(|line| !line.trim().is_empty()) {
        log.add(line);
    }
    if !output.status.success() {
        return Err(error_line(&errors).unwrap_or_else(|| "the viewer could not connect".into()));
    }
    parse_displays(&String::from_utf8_lossy(&output.stdout)).ok_or_else(|| "the host's answer made no sense".into())
}

/// What the viewer gave as its reason for stopping, without the "Error: ".
fn error_line(errors: &str) -> Option<String> {
    errors.lines().rev().find_map(|line| line.trim().strip_prefix("Error: ")).map(sentence)
}

/// "cannot reach the host" as the start of a sentence.
fn sentence(text: &str) -> String {
    let mut letters = text.trim().chars();
    letters.next().map_or_else(String::new, |first| first.to_uppercase().chain(letters).collect())
}

/// Reads the tab-separated lines of `--list-displays --status-lines`.
pub fn parse_displays(output: &str) -> Option<HostInfo> {
    let mut info = HostInfo { name: String::new(), os: String::new(), displays: Vec::new() };
    for line in output.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        match fields[..] {
            ["name", os, name] => (info.os, info.name) = (os.to_string(), name.to_string()),
            ["display", index, width, height, main, shown, name] => info.displays.push(Display {
                index: index.parse().ok()?,
                width: width.parse().ok()?,
                height: height.parse().ok()?,
                main: main == "1",
                shown_by_default: shown == "1",
                name: name.to_string(),
            }),
            _ => {}
        }
    }
    (!info.name.is_empty() && !info.displays.is_empty()).then_some(info)
}

/// The viewer's arguments for one window. Sound, the clipboard and files
/// go through the `first` window only, so nothing arrives twice.
pub fn viewer_args(address: &str, display: Option<u32>, first: bool, options: Options) -> Vec<String> {
    let mut args = vec![address.to_string(), "--status-lines".to_string()];
    if let Some(index) = display {
        args.extend(["--display".to_string(), index.to_string()]);
    }
    let flags = [
        (options.view_only, "--view-only"),
        (!first || !options.sound, "--no-audio"),
        (!first || !options.clipboard, "--no-clipboard"),
        (!first || !options.files, "--no-files"),
    ];
    args.extend(flags.iter().filter(|(on, _)| *on).map(|(_, flag)| flag.to_string()));
    args
}

/// The displays to open windows for: all of them, the default one first,
/// or just the default one.
pub fn displays_to_open(info: &HostInfo, all: bool) -> Vec<u32> {
    let default = info.displays.iter().find(|d| d.shown_by_default).or(info.displays.first()).map(|d| d.index);
    let mut indexes: Vec<u32> = default.into_iter().collect();
    if all {
        indexes.extend(info.displays.iter().map(|d| d.index).filter(|index| Some(*index) != default));
    }
    indexes
}

/// One viewer window.
struct Window {
    display: u32,
    child: Child,
    connected: Arc<AtomicBool>,
    /// Why it stopped, in the viewer's words, if it said.
    error: Arc<Mutex<Option<String>>>,
    ended: bool,
}

/// How a session stands.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Progress {
    /// (display, state) for each window that was opened.
    pub windows: Vec<(u32, WindowState)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowState {
    Connecting,
    Connected,
    Closed,
    Failed(String),
}

impl Progress {
    pub fn all_closed(&self) -> bool {
        self.windows.iter().all(|(_, state)| matches!(state, WindowState::Closed | WindowState::Failed(_)))
    }

    pub fn first_failure(&self) -> Option<&str> {
        self.windows.iter().find_map(|(_, state)| match state {
            WindowState::Failed(reason) => Some(reason.as_str()),
            _ => None,
        })
    }
}

/// The viewer windows open on one host. Closing the session closes them.
pub struct Session {
    windows: Vec<Window>,
}

impl Session {
    /// Open a viewer window for each of `displays`. `woke` is called
    /// whenever a viewer says something, so the window can redraw.
    pub fn open(
        program: &Path,
        address: &str,
        password: &str,
        displays: &[u32],
        options: Options,
        log: &Log,
        woke: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let woke: Arc<dyn Fn() + Send + Sync> = Arc::new(woke);
        let mut session = Self { windows: Vec::new() };
        for (position, &display) in displays.iter().enumerate() {
            let args = viewer_args(address, Some(display), position == 0, options);
            let mut child = viewer(program, password)
                .args(&args)
                .spawn()
                .map_err(|e| format!("cannot start the viewer: {e}"))?;
            let connected = Arc::new(AtomicBool::new(false));
            let error = Arc::new(Mutex::new(None));
            if let Some(output) = child.stdout.take() {
                let (connected, woke) = (connected.clone(), woke.clone());
                follow(output, move |line| {
                    if line.starts_with("connected\t") {
                        connected.store(true, Ordering::Release);
                        woke();
                    }
                });
            }
            if let Some(output) = child.stderr.take() {
                let (error, log, woke) = (error.clone(), log.clone(), woke.clone());
                follow(output, move |line| {
                    if let Some(reason) = line.trim().strip_prefix("Error: ") {
                        *error.lock().unwrap_or_else(PoisonError::into_inner) = Some(sentence(reason));
                    }
                    log.add(format!("display {display}: {line}"));
                    woke();
                });
            }
            session.windows.push(Window { display, child, connected, error, ended: false });
        }
        Ok(session)
    }

    /// Look at each window's viewer: still going, or gone, and why.
    pub fn progress(&mut self) -> Progress {
        let windows = self.windows.iter_mut().map(|window| {
            let state = match window.child.try_wait() {
                Ok(None) if window.connected.load(Ordering::Acquire) => WindowState::Connected,
                Ok(None) => WindowState::Connecting,
                Ok(Some(status)) => {
                    window.ended = true;
                    let reason = window.error.lock().unwrap_or_else(PoisonError::into_inner).clone();
                    match reason {
                        Some(reason) if !status.success() => WindowState::Failed(reason),
                        None if !status.success() && !window.connected.load(Ordering::Acquire) => {
                            WindowState::Failed("The viewer stopped before it connected".into())
                        }
                        _ => WindowState::Closed,
                    }
                }
                Err(e) => WindowState::Failed(format!("Lost track of the viewer: {e}")),
            };
            (window.display, state)
        });
        Progress { windows: windows.collect() }
    }

    /// Close every window that is still open.
    pub fn close(&mut self) {
        for window in &mut self.windows {
            if !window.ended {
                let _ = window.child.kill();
                let _ = window.child.wait();
                window.ended = true;
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

/// Hand each line `output` produces to `each`, on a thread of its own.
fn follow(output: impl Read + Send + 'static, each: impl Fn(&str) + Send + 'static) {
    let read = move || {
        for line in BufReader::new(output).lines() {
            match line {
                Ok(line) => each(&line),
                Err(_) => break,
            }
        }
    };
    let _ = std::thread::Builder::new().name("viewer-output".into()).spawn(read);
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_ON: Options = Options { all_displays: true, view_only: false, sound: true, clipboard: true, files: true };

    fn two_displays() -> HostInfo {
        parse_displays(
            "name\tmacos\tRainer's MacBook Pro\n\
             display\t0\t1512\t982\t1\t0\tBuilt-in Retina Display\n\
             display\t1\t2560\t1440\t0\t1\tDeskBridge 1\n",
        )
        .unwrap()
    }

    #[test]
    fn the_viewers_display_list_is_understood() {
        let info = two_displays();
        assert_eq!((info.name.as_str(), info.os.as_str(), info.displays.len()), ("Rainer's MacBook Pro", "macos", 2));
        let second = &info.displays[1];
        assert_eq!((second.index, second.width, second.height, second.main), (1, 2560, 1440, false));
        assert!(second.shown_by_default && second.name == "DeskBridge 1");
        assert_eq!(parse_displays("name\tmacos\tMac\n"), None, "a host shows at least one display");
        assert_eq!(parse_displays("display\tx\t1\t1\t1\t1\tD\nname\tmacos\tMac\n"), None);
        assert_eq!(parse_displays(""), None);
    }

    #[test]
    fn the_default_display_opens_first_and_alone_unless_all_are_wanted() {
        let info = two_displays();
        assert_eq!(displays_to_open(&info, true), [1, 0]);
        assert_eq!(displays_to_open(&info, false), [1]);
    }

    #[test]
    fn only_the_first_window_gets_sound_clipboard_and_files() {
        assert_eq!(viewer_args("192.168.1.23", Some(1), true, ALL_ON), ["192.168.1.23", "--status-lines", "--display", "1"]);
        assert_eq!(
            viewer_args("mac:6000", Some(0), false, ALL_ON),
            ["mac:6000", "--status-lines", "--display", "0", "--no-audio", "--no-clipboard", "--no-files"]
        );
        let quiet = Options { view_only: true, sound: false, ..ALL_ON };
        assert_eq!(viewer_args("mac", None, true, quiet), ["mac", "--status-lines", "--view-only", "--no-audio"]);
    }

    #[test]
    fn the_viewers_last_error_is_what_the_user_is_told() {
        let errors = "[INFO] trying\nError: the host refused the connection: wrong password\n";
        assert_eq!(error_line(errors).as_deref(), Some("The host refused the connection: wrong password"));
        assert_eq!(error_line("[INFO] fine\n"), None);
    }

    #[test]
    fn a_session_is_over_when_every_window_is() {
        use WindowState::{Closed, Connected, Connecting, Failed};
        let progress = Progress { windows: vec![(0, Connected), (1, Connecting)] };
        assert!(!progress.all_closed() && progress.first_failure().is_none());
        let progress = Progress { windows: vec![(0, Closed), (1, Failed("Display 1 already has a viewer".into()))] };
        assert!(progress.all_closed());
        assert_eq!(progress.first_failure(), Some("Display 1 already has a viewer"));
    }

    #[test]
    fn the_log_keeps_only_the_latest_lines() {
        let log = Log::default();
        for n in 0..Log::KEPT + 5 {
            log.add(format!("line {n}"));
        }
        let lines = log.lines();
        assert_eq!((lines.len(), lines[0].as_str()), (Log::KEPT, "line 5"));
    }
}
