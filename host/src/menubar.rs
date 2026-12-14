//! The host in the Mac's menu bar: an icon that is always there, showing
//! the address and password a viewer needs, with switches for what is
//! shared. `deskbridge-host --menu-bar` runs it, and so does the DeskBridge
//! app, which is this program in an app's clothes.
//!
//! What needs no Mac to work out (what the menu says, what is remembered
//! between runs) is plain code up here and is tested everywhere. The menu
//! itself is in `mac`, below.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::net::IpAddr;
use std::path::{Path, PathBuf};

use deskbridge_protocol::DEFAULT_PORT;
use deskbridge_protocol::conf::Conf;

use crate::Args;

#[cfg(target_os = "macos")]
pub use mac::{log_file, run, started_as_an_app};

/// The sizes the menu offers for a second display, in pixels.
const SIZES: [(u32, u32); 4] = [(1920, 1080), (2560, 1440), (3440, 1440), (3840, 2160)];

/// What was chosen in the menu, kept from one run to the next.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Choices {
    /// The password viewers give, so it is the same after a restart.
    password: Option<String>,
    control: bool,
    sound: bool,
    clipboard: bool,
    files: bool,
    second_display: Option<(u32, u32)>,
}

impl Choices {
    /// What was saved, less whatever the command line turns off.
    fn starting(conf: &Conf, args: &Args) -> Self {
        let saved_size = conf.get("second_display").and_then(|size| crate::parse_size(size).ok());
        Self {
            password: conf.get("password").filter(|password| !password.is_empty()).map(str::to_string),
            control: conf.flag("control", true) && !args.view_only,
            sound: conf.flag("sound", true) && !args.no_audio,
            clipboard: conf.flag("clipboard", true) && !args.no_clipboard,
            files: conf.flag("files", true) && !args.no_files,
            second_display: saved_size.or(args.virtual_display.first().copied()),
        }
    }

    fn to_conf(&self) -> Conf {
        let mut conf = Conf::default();
        if let Some(password) = &self.password {
            conf.set("password", password);
        }
        for (key, on) in
            [("control", self.control), ("sound", self.sound), ("clipboard", self.clipboard), ("files", self.files)]
        {
            conf.set(key, on);
        }
        if let Some((width, height)) = self.second_display {
            conf.set("second_display", format!("{width}x{height}"));
        }
        conf
    }

    /// The options viewers are served with: the command line's, with the
    /// menu's switches on top.
    fn options(&self, args: &Args) -> Args {
        Args {
            view_only: !self.control,
            no_audio: !self.sound,
            no_clipboard: !self.clipboard,
            no_files: !self.files,
            ..args.clone()
        }
    }
}

/// The menu's first line: whether viewers can connect, and how many have.
fn status_line(problem: Option<&str>, viewers: usize) -> String {
    match (problem, viewers) {
        (Some(problem), _) => problem.to_string(),
        (None, 0) => "Ready for a viewer".to_string(),
        (None, 1) => "1 viewer connected".to_string(),
        (None, n) => format!("{n} viewers connected"),
    }
}

/// What to type on the PC to reach this Mac, if it is on a network.
fn address_text(ip: Option<IpAddr>, port: u16) -> Option<String> {
    let ip = ip?;
    Some(if port == DEFAULT_PORT { ip.to_string() } else { std::net::SocketAddr::new(ip, port).to_string() })
}

/// The display a menu item with this id stands for: `Some(None)` is "Off".
fn display_choice(id: &str) -> Option<Option<(u32, u32)>> {
    match id.strip_prefix("display-")? {
        "off" => Some(None),
        size => crate::parse_size(size).ok().map(Some),
    }
}

fn display_id(size: Option<(u32, u32)>) -> String {
    size.map_or_else(|| "display-off".to_string(), |(width, height)| format!("display-{width}x{height}"))
}

/// The app `program` is inside, if it is inside one.
fn bundle_of(program: &Path) -> Option<&Path> {
    let folder = program.parent()?;
    let bundle = folder.parent()?.parent()?;
    (folder.ends_with("Contents/MacOS") && bundle.extension().is_some_and(|ext| ext == "app")).then_some(bundle)
}

const LOGIN_LABEL: &str = "app.deskbridge.DeskBridge.login";

/// Where macOS looks for programs to start when this user logs in.
fn login_item_path(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents").join(format!("{LOGIN_LABEL}.plist"))
}

/// The launch agent that starts DeskBridge in the menu bar at login.
fn login_item(program: &Path) -> String {
    let arguments = match bundle_of(program) {
        // Through `open`, so the app starts as it does from a double-click.
        Some(bundle) => vec!["/usr/bin/open".to_string(), "-g".to_string(), bundle.display().to_string()],
        None => vec![program.display().to_string(), "--menu-bar".to_string()],
    };
    let escape = |text: &str| text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let arguments: String = arguments.iter().map(|arg| format!("        <string>{}</string>\n", escape(arg))).collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \x20   <key>Label</key>\n\
         \x20   <string>{LOGIN_LABEL}</string>\n\
         \x20   <key>ProgramArguments</key>\n\
         \x20   <array>\n\
         {arguments}\
         \x20   </array>\n\
         \x20   <key>RunAtLoad</key>\n\
         \x20   <true/>\n\
         \x20   <key>LimitLoadToSessionType</key>\n\
         \x20   <string>Aqua</string>\n\
         </dict>\n\
         </plist>\n"
    )
}

#[cfg(target_os = "macos")]
mod mac {
    use std::io::{self, IsTerminal, Write};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result, anyhow};
    use deskbridge_protocol::conf::{self, Conf};
    use deskbridge_protocol::discovery;
    use deskbridge_protocol::icon::{self, Look};
    use enigo::{Enigo, Settings};
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_foundation::NSString;
    use tray_icon::menu::{CheckMenuItem, IsMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu};
    use tray_icon::{Icon, TrayIcon, TrayIconBuilder};
    use winit::application::ApplicationHandler;
    use winit::event::{StartCause, WindowEvent};
    use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
    use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
    use winit::window::WindowId;
    use xcap::Monitor;

    use super::{
        Choices, SIZES, address_text, bundle_of, display_choice, display_id, login_item, login_item_path, status_line,
    };
    use crate::virtual_display::VirtualDisplay;
    use crate::{Args, Hub, accept_viewers, answer_discovery, random_password};

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        /// Whether this program may record the screen. Asks nobody.
        fn CGPreflightScreenCaptureAccess() -> bool;
        /// The same, but macOS asks the user the first time.
        fn CGRequestScreenCaptureAccess() -> bool;
    }

    const SCREEN_SETTINGS: &str = "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";
    const CONTROL_SETTINGS: &str = "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

    /// Whether this program runs as an app (from Finder, the Dock, or at
    /// login) and not as a command.
    pub fn started_as_an_app() -> bool {
        std::env::current_exe().is_ok_and(|program| bundle_of(&program).is_some())
    }

    fn home() -> PathBuf {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
    }

    fn log_path() -> PathBuf {
        home().join("Library/Logs/DeskBridge.log")
    }

    /// Where the log goes when there is no terminal to show it: a file that
    /// starts afresh with every run.
    pub fn log_file() -> Option<std::fs::File> {
        if !started_as_an_app() || io::stderr().is_terminal() {
            return None;
        }
        let path = log_path();
        std::fs::create_dir_all(path.parent()?).ok()?;
        std::fs::File::create(path).ok()
    }

    /// What wakes the menu bar: a click in the menu, or a viewer that came
    /// or went.
    enum Wake {
        Menu(MenuId),
        Changed,
    }

    /// The lines of the menu that change.
    struct Items {
        menu: Menu,
        status: MenuItem,
        address: MenuItem,
        password: MenuItem,
        sizes: Vec<(Option<(u32, u32)>, CheckMenuItem)>,
        control: CheckMenuItem,
        sound: CheckMenuItem,
        clipboard: CheckMenuItem,
        files: CheckMenuItem,
        screen: MenuItem,
        accessibility: MenuItem,
        login: CheckMenuItem,
        log: MenuItem,
    }

    fn menu_error(e: impl std::fmt::Display) -> anyhow::Error {
        anyhow!("cannot put DeskBridge in the menu bar: {e}")
    }

    impl Items {
        fn build() -> Result<Self> {
            let item = |id: &str, text: &str, enabled: bool| MenuItem::with_id(id, text, enabled, None);
            let check = |id: &str, text: &str| CheckMenuItem::with_id(id, text, true, false, None);
            let items = Self {
                menu: Menu::new(),
                status: item("status", "Starting\u{2026}", false),
                address: item("address", "Copy Address", false),
                password: item("password", "Copy Password", true),
                sizes: std::iter::once(None)
                    .chain(SIZES.map(Some))
                    .map(|size| {
                        let text = size.map_or_else(|| "Off".to_string(), |(w, h)| format!("{w} \u{00d7} {h}"));
                        (size, check(&display_id(size), &text))
                    })
                    .collect(),
                control: check("control", "Mouse and Keyboard Control"),
                sound: check("sound", "Sound"),
                clipboard: check("clipboard", "Clipboard"),
                files: check("files", "Files"),
                screen: item("allow-screen", "Screen Recording", false),
                accessibility: item("allow-control", "Accessibility", false),
                login: check("login", "Open at Login"),
                log: item("log", "Show Log", false),
            };
            let second = Submenu::new("Second Display", true);
            for (_, size) in &items.sizes {
                second.append(size).map_err(menu_error)?;
            }
            let new_password = item("new-password", "New Password", true);
            let quit = item("quit", "Quit DeskBridge", true);
            let share = MenuItem::new("Share with viewers:", false, None);
            let lines = [
                PredefinedMenuItem::separator(),
                PredefinedMenuItem::separator(),
                PredefinedMenuItem::separator(),
                PredefinedMenuItem::separator(),
                PredefinedMenuItem::separator(),
            ];
            let rows: [&dyn IsMenuItem; 20] = [
                &items.status,
                &items.address,
                &items.password,
                &new_password,
                &lines[0],
                &second,
                &lines[1],
                &share,
                &items.control,
                &items.sound,
                &items.clipboard,
                &items.files,
                &lines[2],
                &items.screen,
                &items.accessibility,
                &lines[3],
                &items.login,
                &items.log,
                &lines[4],
                &quit,
            ];
            items.menu.append_items(&rows).map_err(menu_error)?;
            Ok(items)
        }

        /// The menu as text, top to bottom, for the self-check. The
        /// password stays out of it: the check's output is public.
        fn text(&self) -> String {
            let ticked =
                |item: &CheckMenuItem| format!("{}{}", if item.is_checked() { "[x] " } else { "[ ] " }, item.text());
            let sizes: Vec<String> = self.sizes.iter().map(|(_, item)| ticked(item)).collect();
            [
                self.status.text(),
                self.address.text(),
                "Copy Password: (not shown here)".to_string(),
                format!("Second Display: {}", sizes.join(", ")),
                ticked(&self.control),
                ticked(&self.sound),
                ticked(&self.clipboard),
                ticked(&self.files),
                self.screen.text(),
                self.accessibility.text(),
                ticked(&self.login),
            ]
            .join(" | ")
        }
    }

    struct Bar {
        /// The options the host was started with.
        args: Args,
        choices: Choices,
        conf_path: PathBuf,
        hub: Arc<Hub>,
        /// Why viewers cannot connect, when they cannot.
        problem: Option<String>,
        listening: bool,
        second: Option<VirtualDisplay>,
        /// Since when the second display waits for macOS to list it.
        second_unlisted: Option<Instant>,
        /// Why the last second display didn't work, if it didn't.
        second_problem: Option<String>,
        tray: Option<TrayIcon>,
        items: Option<Items>,
        /// Whether macOS lets this program record the screen.
        may_see: bool,
        /// Whether macOS lets this program move the pointer and type.
        may_control: bool,
        check: Option<Check>,
        failed: Option<anyhow::Error>,
    }

    /// Put the host in the menu bar and serve viewers until it is quit.
    pub fn run(args: Args) -> Result<()> {
        // A check must not touch the settings of the person running it.
        let folder = match std::env::var_os("DESKBRIDGE_CONFIG") {
            None if args.check => std::env::temp_dir().join(format!("deskbridge-check-{}", std::process::id())),
            _ => conf::folder(),
        };
        let conf_path = folder.join("host.conf");
        let mut choices = Choices::starting(&Conf::load(&conf_path), &args);
        let password = args.password.clone().or(choices.password.clone()).unwrap_or_else(random_password);
        if args.password.is_none() {
            choices.password = Some(password.clone());
        }

        let mut builder = EventLoop::<Wake>::with_user_event();
        // No Dock icon and no menus of its own: only the icon in the menu bar.
        builder.with_activation_policy(ActivationPolicy::Accessory).with_default_menu(false);
        let event_loop = builder.build().context("cannot start the menu bar")?;

        let proxy = event_loop.create_proxy();
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            let _ = proxy.send_event(Wake::Menu(event.id));
        })));
        let proxy = event_loop.create_proxy();
        let hub = Hub::new(choices.options(&args), password, move || {
            let _ = proxy.send_event(Wake::Changed);
        });

        let mut bar = Bar {
            check: args.check.then(Check::default),
            args,
            choices,
            conf_path,
            hub: Arc::new(hub),
            problem: None,
            listening: false,
            second: None,
            second_unlisted: None,
            second_problem: None,
            tray: None,
            items: None,
            may_see: false,
            may_control: false,
            failed: None,
        };
        bar.save();
        event_loop.run_app(&mut bar).context("the menu bar stopped")?;
        bar.second = None;
        bar.failed.take().map_or(Ok(()), Err)
    }

    impl ApplicationHandler<Wake> for Bar {
        fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
            match cause {
                // The earliest moment macOS lets an icon into the menu bar.
                StartCause::Init => {
                    if let Err(e) = self.start() {
                        self.failed = Some(e);
                        return event_loop.exit();
                    }
                }
                StartCause::ResumeTimeReached { .. } => self.tick(event_loop),
                // Woken for a click or a viewer: the timer runs on as it was.
                _ => return,
            }
            let busy = self.check.is_some() || self.second_unlisted.is_some();
            let pace = if busy { Duration::from_millis(300) } else { Duration::from_secs(5) };
            event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + pace));
        }

        fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

        fn user_event(&mut self, event_loop: &ActiveEventLoop, event: Wake) {
            match event {
                Wake::Menu(id) => self.chosen(id.as_ref(), event_loop),
                Wake::Changed => self.refresh(),
            }
        }

        fn window_event(&mut self, _event_loop: &ActiveEventLoop, _window: WindowId, _event: WindowEvent) {}
    }

    impl Bar {
        fn start(&mut self) -> Result<()> {
            let items = Items::build()?;
            // 36 pixels drawn as 18 points: sharp on a Retina menu bar.
            let icon = Icon::from_rgba_with_scale(icon::rgba(36, Look::Template), 36, 36, 2.0).map_err(menu_error)?;
            let tray = TrayIconBuilder::new()
                .with_menu(Box::new(items.menu.clone()))
                .with_icon_templated(icon)
                .with_tooltip("DeskBridge")
                .build()
                .map_err(menu_error)?;
            (self.tray, self.items) = (Some(tray), Some(items));
            stay_lively();
            if self.check.is_none() {
                follow_the_app();
            }

            if let Some(size) = self.choices.second_display {
                self.show_second(Some(size));
            }
            self.listen();
            self.may_see = may_see_screen();
            self.may_control = may_control(false);
            if self.check.is_none() {
                // Ask now, while the user is at the Mac, and not when the
                // first viewer connects from another room.
                if !self.may_see {
                    // SAFETY: takes nothing and only shows the system's question.
                    unsafe { CGRequestScreenCaptureAccess() };
                }
                if self.choices.control && !self.may_control {
                    may_control(true);
                }
            }
            self.refresh();
            Ok(())
        }

        /// Every few seconds: the address may have changed, permission may
        /// have been given, the port may have come free.
        fn tick(&mut self, event_loop: &ActiveEventLoop) {
            if !self.listening {
                self.listen();
            }
            if !self.may_see {
                self.may_see = may_see_screen();
            }
            if !self.may_control {
                self.may_control = may_control(false);
            }
            self.look_for_second();
            self.refresh();
            if self.check.is_some() {
                self.check_step(event_loop);
            }
        }

        fn listen(&mut self) {
            let (bind, port) = (self.args.bind, self.args.port);
            let listener = match TcpListener::bind((bind, port)) {
                Ok(listener) => listener,
                Err(e) => {
                    if self.problem.is_none() {
                        log::warn!("cannot listen on {bind}:{port}: {e}");
                    }
                    self.problem = Some(if e.kind() == io::ErrorKind::AddrInUse {
                        format!("Port {port} is in use \u{2014} is DeskBridge running twice?")
                    } else {
                        format!("Cannot listen on port {port}: {e}")
                    });
                    return;
                }
            };
            let hub = self.hub.clone();
            let accept = move || accept_viewers(&listener, &hub);
            match std::thread::Builder::new().name("accept".into()).spawn(accept) {
                Ok(_) => {
                    (self.listening, self.problem) = (true, None);
                    log::info!("ready for viewers on port {port}");
                    answer_discovery(&self.args);
                }
                Err(e) => self.problem = Some(format!("Cannot serve viewers: {e}")),
            }
        }

        fn save(&self) {
            // The file holds the password: only this user may read it.
            if let Err(e) = self.choices.to_conf().save(&self.conf_path, true) {
                log::warn!("cannot save settings to {}: {e}", self.conf_path.display());
            }
        }

        /// What to type on the PC to reach this Mac.
        fn address(&self) -> Option<String> {
            let ip = if self.args.bind.is_unspecified() { discovery::lan_ip() } else { Some(self.args.bind) };
            address_text(ip, self.args.port)
        }

        /// Make the menu say how things are.
        fn refresh(&self) {
            let Some(items) = &self.items else { return };
            let status = status_line(self.problem.as_deref(), self.hub.viewers().len());
            items.status.set_text(&status);
            let address = self.address();
            items.address.set_enabled(address.is_some());
            items
                .address
                .set_text(address.map_or_else(|| "Not on a network".to_string(), |a| format!("Copy Address: {a}")));
            items.password.set_text(format!("Copy Password: {}", self.hub.password()));
            let shown = self.second.as_ref().and(self.choices.second_display);
            for (size, item) in &items.sizes {
                item.set_checked(*size == shown);
            }
            let Choices { control, sound, clipboard, files, .. } = self.choices;
            for (item, on) in
                [(&items.control, control), (&items.sound, sound), (&items.clipboard, clipboard), (&items.files, files)]
            {
                item.set_checked(on);
            }
            let permission = |item: &MenuItem, allowed: bool, name: &str| {
                item.set_enabled(!allowed);
                item.set_text(if allowed { format!("{name}: Allowed") } else { format!("Allow {name}\u{2026}") });
            };
            permission(&items.screen, self.may_see, "Screen Recording");
            permission(&items.accessibility, self.may_control, "Accessibility");
            items.login.set_checked(login_item_path(&home()).is_file());
            items.log.set_enabled(log_path().is_file());
            if let Some(tray) = &self.tray {
                let _ = tray.set_tooltip(Some(format!("DeskBridge \u{2014} {status}")));
            }
        }

        /// Something in the menu was clicked.
        fn chosen(&mut self, id: &str, event_loop: &ActiveEventLoop) {
            match id {
                "address" => {
                    if let Some(address) = self.address() {
                        copy(&address);
                    }
                }
                "password" => copy(&self.hub.password()),
                "new-password" => {
                    let password = random_password();
                    self.choices.password = Some(password.clone());
                    self.save();
                    // Viewers that are connected are dropped and need the new one.
                    self.hub.change(None, Some(password));
                    log::info!("the password was changed from the menu");
                }
                "control" | "sound" | "clipboard" | "files" => {
                    if let Some(items) = &self.items {
                        // macOS has already ticked or cleared the item.
                        self.choices.control = items.control.is_checked();
                        self.choices.sound = items.sound.is_checked();
                        self.choices.clipboard = items.clipboard.is_checked();
                        self.choices.files = items.files.is_checked();
                    }
                    self.save();
                    self.hub.change(Some(self.choices.options(&self.args)), None);
                    if self.choices.control && !self.may_control && self.check.is_none() {
                        self.may_control = may_control(true);
                    }
                }
                "allow-screen" => {
                    // SAFETY: takes nothing and only shows the system's question.
                    unsafe { CGRequestScreenCaptureAccess() };
                    open(SCREEN_SETTINGS);
                }
                "allow-control" => {
                    may_control(true);
                    open(CONTROL_SETTINGS);
                }
                "login" => {
                    let on = self.items.as_ref().is_some_and(|items| items.login.is_checked());
                    if let Err(e) = open_at_login(on) {
                        log::warn!("cannot change whether DeskBridge opens at login: {e}");
                    }
                }
                "log" => open(&log_path().display().to_string()),
                "quit" => {
                    self.second = None;
                    event_loop.exit();
                }
                other => {
                    if let Some(size) = display_choice(other) {
                        self.show_second(size);
                        self.choices.second_display = size;
                        self.save();
                        if self.second_unlisted.is_some() {
                            // Look again soon: viewers are told once macOS lists it.
                            let soon = Instant::now() + Duration::from_millis(300);
                            event_loop.set_control_flow(ControlFlow::WaitUntil(soon));
                        } else {
                            // Viewers come back and find the displays as they now are.
                            self.hub.hang_up();
                        }
                    }
                }
            }
            self.refresh();
        }

        /// Add the second display, change its size, or take it away.
        ///
        /// In an app, macOS updates its list of displays through the main
        /// thread's run loop, which is this thread. So the new display is
        /// looked for on the next ticks (`look_for_second`), not waited for
        /// here: waiting would keep it from ever being listed.
        fn show_second(&mut self, size: Option<(u32, u32)>) {
            // The old one goes first: two would be one too many.
            (self.second, self.second_unlisted, self.second_problem) = (None, None, None);
            let Some((width, height)) = size else { return };
            match VirtualDisplay::create(width, height, 1) {
                Ok(display) => {
                    log::info!("made a {width}x{height} second display (number {})", display.id());
                    self.second = Some(display);
                    self.second_unlisted = Some(Instant::now());
                }
                Err(e) => {
                    log::warn!("no {width}x{height} second display: {e:#}");
                    self.second_problem = Some(format!("{e:#}"));
                }
            }
        }

        /// Once macOS lists the new second display, tell viewers about it.
        fn look_for_second(&mut self) {
            let (Some(since), Some(display)) = (self.second_unlisted, &self.second) else { return };
            let id = display.id();
            if Monitor::all().is_ok_and(|all| all.iter().any(|m| m.id().ok() == Some(id))) {
                log::info!("macOS lists the second display, {:.1} s after it was made", since.elapsed().as_secs_f64());
                self.second_unlisted = None;
                // Viewers come back and find it among the displays.
                self.hub.hang_up();
            } else if since.elapsed() > Duration::from_secs(15) {
                log::warn!("macOS made the second display but does not list it");
                self.second_problem = Some("macOS made the display but does not list it".into());
                self.second_unlisted = None;
            }
        }
    }

    fn may_see_screen() -> bool {
        // SAFETY: takes nothing, returns a flag.
        unsafe { CGPreflightScreenCaptureAccess() }
    }

    /// Whether macOS lets this program move the pointer and type. With
    /// `ask`, macOS asks the user if it has not been decided.
    fn may_control(ask: bool) -> bool {
        Enigo::new(&Settings { open_prompt_to_get_permissions: ask, ..Settings::default() }).is_ok()
    }

    /// Tell macOS this program has work to do though it has no window, so
    /// it is not slowed down ("App Nap") while a viewer is watching.
    fn stay_lively() {
        // NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical
        const OPTIONS: u64 = 0x00ef_ffff | 0xff_0000_0000;
        let reason = NSString::from_str("Showing this Mac to DeskBridge viewers");
        // SAFETY: both messages are sent as Foundation declares them:
        // +[NSProcessInfo processInfo], and
        // -[NSProcessInfo beginActivityWithOptions:reason:], which takes a
        // 64-bit set of options and a string and returns an object.
        unsafe {
            let info: Retained<AnyObject> = msg_send![class!(NSProcessInfo), processInfo];
            let activity: Retained<AnyObject> =
                msg_send![&*info, beginActivityWithOptions: OPTIONS, reason: &*reason];
            // Never ended: it lasts as long as the program does.
            std::mem::forget(activity);
        }
    }

    /// Put `text` on the clipboard.
    fn copy(text: &str) {
        let copied = Command::new("/usr/bin/pbcopy").stdin(Stdio::piped()).spawn().and_then(|mut pbcopy| {
            if let Some(mut input) = pbcopy.stdin.take() {
                input.write_all(text.as_bytes())?;
            }
            pbcopy.wait()
        });
        if let Err(e) = copied {
            log::warn!("cannot copy to the clipboard: {e}");
        }
    }

    /// Open a file or a page of System Settings.
    fn open(what: &str) {
        if let Err(e) = Command::new("/usr/bin/open").arg(what).status() {
            log::warn!("cannot open {what}: {e}");
        }
    }

    /// If DeskBridge opens at login and the app has been moved since that
    /// was set, point the login item at where the app is now.
    fn follow_the_app() {
        let path = login_item_path(&home());
        let (Ok(now), Ok(program)) = (std::fs::read_to_string(&path), std::env::current_exe()) else { return };
        let wanted = login_item(&program);
        if now != wanted && std::fs::write(&path, wanted).is_ok() {
            log::info!("opening at login now starts {}", program.display());
        }
    }

    fn open_at_login(on: bool) -> io::Result<()> {
        let path = login_item_path(&home());
        if on {
            if let Some(folder) = path.parent() {
                std::fs::create_dir_all(folder)?;
            }
            std::fs::write(&path, login_item(&std::env::current_exe()?))
        } else {
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        }
    }

    /// `--menu-bar --check`: build the real menu on a real Mac, click
    /// through it without a hand on the mouse, say what happened, and exit.
    #[derive(Default)]
    struct Check {
        step: u32,
        notes: Vec<String>,
        failures: Vec<String>,
        displays: usize,
        password: String,
        /// When the step that waits for macOS began.
        since: Option<Instant>,
    }

    impl Check {
        fn expect(&mut self, ok: bool, what: &str) {
            if ok {
                self.notes.push(what.to_string());
            } else {
                self.failures.push(format!("NOT {what}"));
            }
        }
    }

    impl Bar {
        fn check_step(&mut self, event_loop: &ActiveEventLoop) {
            let Some(mut check) = self.check.take() else { return };
            let displays = || Monitor::all().map_or(0, |all| all.len());
            let saved = |bar: &Self| std::fs::read_to_string(&bar.conf_path).unwrap_or_default();
            // Some steps wait, tick after tick, for macOS to add or remove
            // the second display (or to give up).
            let waiting = match check.step {
                4 => self.second_unlisted.is_some(),
                6 => displays() != check.displays && check.since.is_some_and(|since| since.elapsed().as_secs() < 10),
                _ => false,
            };
            if waiting {
                self.check = Some(check);
                return;
            }
            match check.step {
                0 => {
                    check.notes.push(self.items.as_ref().map_or_else(|| "no menu".into(), Items::text));
                    check.expect(self.tray.is_some(), "the icon is in the menu bar");
                    check.expect(self.listening, "listening for viewers");
                    let port = self.args.port;
                    check.expect(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok(), "a viewer can reach it");
                    (check.displays, check.password) = (displays(), self.hub.password());
                }
                1 => {
                    if let Some(items) = &self.items {
                        items.sound.set_checked(false);
                    }
                    self.chosen("sound", event_loop);
                    check.expect(self.hub.options().no_audio, "turning Sound off stops sound for the next viewer");
                    check.expect(saved(self).contains("sound = false"), "the switch is remembered");
                }
                2 => {
                    self.chosen("new-password", event_loop);
                    let password = self.hub.password();
                    check.expect(password != check.password, "New Password changes the password");
                    check.expect(saved(self).contains(&password), "the new password is remembered");
                    use std::os::unix::fs::PermissionsExt;
                    let mode = std::fs::metadata(&self.conf_path).map_or(0, |file| file.permissions().mode() & 0o777);
                    check.expect(mode == 0o600, "only this user can read the settings file");
                }
                3 => {
                    self.chosen("display-1280x720", event_loop);
                    let made = self.second.is_some();
                    let why = self.second_problem.clone().unwrap_or_default();
                    check.expect(made, &format!("a second display can be added from the menu {why}"));
                    check.since = Some(Instant::now());
                }
                4 => {
                    let after = check.since.map_or(0.0, |since| since.elapsed().as_secs_f64());
                    let why = self.second_problem.clone().unwrap_or_default();
                    let listed = displays() == check.displays + 1;
                    check.expect(listed, &format!("macOS lists the second display (after {after:.1} s) {why}"));
                }
                5 => {
                    self.chosen("display-off", event_loop);
                    check.since = Some(Instant::now());
                }
                6 => {
                    let after = check.since.map_or(0.0, |since| since.elapsed().as_secs_f64());
                    check.expect(
                        displays() == check.displays,
                        &format!("Off takes the second display away (after {after:.1} s)"),
                    );
                    check.notes.push(format!(
                        "screen recording {}, accessibility {}",
                        if self.may_see { "allowed" } else { "not allowed" },
                        if self.may_control { "allowed" } else { "not allowed" },
                    ));
                }
                _ => {
                    let mut out = io::stdout();
                    let _ = write!(out, "\n::notice title=DeskBridge menu bar::{}\n", check.notes.join("; "));
                    if !check.failures.is_empty() {
                        let _ = write!(out, "\n::error title=DeskBridge menu bar::{}\n", check.failures.join("; "));
                        self.failed = Some(anyhow!("the menu bar check failed: {}", check.failures.join("; ")));
                    }
                    let _ = out.flush();
                    if std::env::var_os("DESKBRIDGE_CONFIG").is_none()
                        && let Some(folder) = self.conf_path.parent()
                    {
                        let _ = std::fs::remove_dir_all(folder);
                    }
                    self.second = None;
                    return event_loop.exit();
                }
            }
            check.step += 1;
            self.check = Some(check);
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    fn args(flags: &[&str]) -> Args {
        Args::parse_from(std::iter::once("deskbridge-host").chain(flags.iter().copied()))
    }

    #[test]
    fn what_the_menu_set_comes_back_after_a_restart() {
        let fresh = Choices::starting(&Conf::default(), &args(&[]));
        assert!(fresh.control && fresh.sound && fresh.clipboard && fresh.files);
        assert_eq!((fresh.password.as_deref(), fresh.second_display), (None, None));

        let chosen =
            Choices { password: Some("abcd-efgh-jkmn".into()), sound: false, second_display: Some((2560, 1440)), ..fresh };
        let again = Choices::starting(&Conf::parse(&chosen.to_conf().to_string()), &args(&[]));
        assert_eq!(again, chosen);
    }

    #[test]
    fn the_command_line_can_turn_things_off_but_the_menu_decides_the_rest() {
        let started = args(&["--view-only", "--no-files", "--virtual-display", "1920x1080", "--fps", "30"]);
        let choices = Choices::starting(&Conf::default(), &started);
        assert!(!choices.control && !choices.files && choices.sound && choices.clipboard);
        assert_eq!(choices.second_display, Some((1920, 1080)));

        let menu = Choices { control: true, sound: false, ..choices };
        let options = menu.options(&started);
        assert!(!options.view_only && options.no_audio && options.no_files && !options.no_clipboard);
        assert_eq!(options.fps, 30, "what the menu has no switch for stays as it was started");
    }

    #[test]
    fn the_first_line_says_whether_viewers_can_connect() {
        assert_eq!(status_line(None, 0), "Ready for a viewer");
        assert_eq!(status_line(None, 1), "1 viewer connected");
        assert_eq!(status_line(None, 2), "2 viewers connected");
        assert_eq!(status_line(Some("Port 5960 is in use"), 2), "Port 5960 is in use");
    }

    #[test]
    fn the_address_leaves_out_the_usual_port() {
        let ip: IpAddr = "192.168.1.23".parse().unwrap();
        assert_eq!(address_text(Some(ip), DEFAULT_PORT).as_deref(), Some("192.168.1.23"));
        assert_eq!(address_text(Some(ip), 6000).as_deref(), Some("192.168.1.23:6000"));
        assert_eq!(address_text(None, DEFAULT_PORT), None);
    }

    #[test]
    fn display_items_are_told_apart_by_their_size() {
        assert_eq!(display_choice("display-off"), Some(None));
        assert_eq!(display_choice("display-2560x1440"), Some(Some((2560, 1440))));
        assert_eq!(display_choice("display-huge"), None);
        assert_eq!(display_choice("sound"), None);
        for size in SIZES.map(Some).into_iter().chain([None]) {
            assert_eq!(display_choice(&display_id(size)), Some(size));
        }
    }

    #[test]
    fn opening_at_login_starts_the_app_or_the_bare_program() {
        let in_app = Path::new("/Applications/DeskBridge.app/Contents/MacOS/DeskBridge");
        assert_eq!(bundle_of(in_app), Some(Path::new("/Applications/DeskBridge.app")));
        let agent = login_item(in_app);
        assert!(agent.contains("<string>/usr/bin/open</string>\n        <string>-g</string>"));
        assert!(agent.contains("<string>/Applications/DeskBridge.app</string>") && !agent.contains("--menu-bar"));
        assert!(agent.contains("<key>RunAtLoad</key>\n    <true/>") && agent.ends_with("</plist>\n"));

        let bare = Path::new("/Users/me/Tools & more/deskbridge-host");
        assert_eq!(bundle_of(bare), None);
        assert_eq!(bundle_of(Path::new("/Users/me/DeskBridge.app/deskbridge-host")), None);
        let agent = login_item(bare);
        assert!(agent.contains("<string>/Users/me/Tools &amp; more/deskbridge-host</string>"));
        assert!(agent.contains("<string>--menu-bar</string>"));

        let path = login_item_path(Path::new("/Users/me"));
        assert!(path.ends_with("Library/LaunchAgents/app.deskbridge.DeskBridge.login.plist"));
    }
}
