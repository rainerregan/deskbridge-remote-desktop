//! DeskBridge's window: pick a host on your network (or type its address),
//! give its password, and connect. It starts `deskbridge-viewer`, one
//! window for each of the host's displays, and closes them again.

// No console window behind the real one.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod hosts;
mod secret;
mod session;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use deskbridge_protocol::icon::{self, Look};
use eframe::egui;

use hosts::{Finder, Row, RowState, Settings};
use session::{HostInfo, Log, Progress, Session, WindowState};

fn main() -> eframe::Result {
    let icon = egui::IconData { rgba: icon::rgba(64, Look::Colour), width: 64, height: 64 };
    let viewport = egui::ViewportBuilder::default()
        .with_title("DeskBridge")
        .with_inner_size([440.0, 620.0])
        .with_min_inner_size([380.0, 480.0])
        .with_icon(icon);
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native("DeskBridge", options, Box::new(|cc| Ok(Box::new(App::new(&cc.egui_ctx)))))
}

/// Where the window is between "pick a host" and "connected".
enum Stage {
    Idle,
    /// The viewer is asking the host for its displays, which also checks
    /// the password.
    Asking { address: String, answer: Receiver<Result<HostInfo, String>> },
    Open { name: String, session: Session, progress: Progress },
}

/// The line under the button: what just happened.
struct Notice {
    text: String,
    bad: bool,
}

struct App {
    settings: Settings,
    finder: Finder,
    address: String,
    password: String,
    remember: bool,
    stage: Stage,
    notice: Option<Notice>,
    log: Log,
    test: Option<SelfTest>,
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        style(ctx);
        let settings = Settings::load();
        let finder = {
            let ctx = ctx.clone();
            Finder::start(move || ctx.request_repaint())
        };
        finder.also_ask(&settings.hosts);
        let mut app = Self {
            address: String::new(),
            password: String::new(),
            remember: false,
            finder,
            stage: Stage::Idle,
            notice: None,
            log: Log::default(),
            test: SelfTest::from_env(),
            settings,
        };
        let last = app.settings.last.clone();
        if !last.is_empty() && app.test.is_none() {
            app.pick(&last);
        }
        app
    }

    /// Put a host's address in the form, with its password if remembered.
    fn pick(&mut self, address: &str) {
        self.address = address.to_string();
        match secret::load(address) {
            Some(password) => (self.password, self.remember) = (password, true),
            None => (self.password, self.remember) = (String::new(), false),
        }
        self.notice = None;
    }

    fn can_connect(&self) -> bool {
        matches!(self.stage, Stage::Idle) && !self.address.trim().is_empty() && !self.password.is_empty()
    }

    fn connect(&mut self, ctx: &egui::Context) {
        if !self.can_connect() {
            return;
        }
        let program = match session::viewer_program() {
            Ok(program) => program,
            Err(reason) => return self.notice = Some(Notice { text: reason, bad: true }),
        };
        let (address, password, log, ctx) = (self.address.trim().to_string(), self.password.clone(), self.log.clone(), ctx.clone());
        let (tx, answer) = mpsc::channel();
        self.stage = Stage::Asking { address: address.clone(), answer };
        self.notice = None;
        let ask = move || {
            let _ = tx.send(session::ask_displays(&program, &address, &password, &log));
            ctx.request_repaint();
        };
        if std::thread::Builder::new().name("ask-host".into()).spawn(ask).is_err() {
            self.stage = Stage::Idle;
            self.notice = Some(Notice { text: "This PC is out of threads; try again".into(), bad: true });
        }
    }

    /// The host answered: open the windows.
    fn open(&mut self, ctx: &egui::Context, address: &str, info: &HostInfo) {
        let displays = session::displays_to_open(info, self.settings.options.all_displays);
        let opened = session::viewer_program().and_then(|program| {
            let ctx = ctx.clone();
            let woke = move || ctx.request_repaint();
            Session::open(&program, address, &self.password, &displays, self.settings.options, &self.log, woke)
        });
        match opened {
            Ok(session) => {
                self.settings.connected_to(address, &info.name);
                self.finder.also_ask(&self.settings.hosts);
                if self.remember && self.test.is_none() {
                    secret::save(address, &self.password);
                } else if self.test.is_none() {
                    secret::forget(address);
                }
                self.stage = Stage::Open { name: info.name.clone(), session, progress: Progress::default() };
                // Out of the way of the windows that are about to open.
                if self.test.is_none() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
            }
            Err(reason) => {
                self.stage = Stage::Idle;
                self.notice = Some(Notice { text: reason, bad: true });
            }
        }
    }

    fn disconnect(&mut self) {
        if let Stage::Open { name, session, .. } = &mut self.stage {
            session.close();
            self.notice = Some(Notice { text: format!("Disconnected from {name}."), bad: false });
            self.stage = Stage::Idle;
        }
    }

    /// Move on when the host has answered or the windows have closed.
    fn advance(&mut self, ctx: &egui::Context) {
        match &mut self.stage {
            Stage::Idle => {}
            Stage::Asking { address, answer } => match answer.try_recv() {
                Ok(Ok(info)) => {
                    let address = address.clone();
                    self.open(ctx, &address, &info);
                }
                Ok(Err(reason)) => {
                    self.stage = Stage::Idle;
                    self.notice = Some(Notice { text: reason, bad: true });
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.stage = Stage::Idle;
                    self.notice = Some(Notice { text: "The viewer stopped without an answer".into(), bad: true });
                }
            },
            Stage::Open { name, session, progress } => {
                *progress = session.progress();
                if progress.all_closed() {
                    self.notice = Some(match progress.first_failure() {
                        Some(reason) => Notice { text: reason.to_string(), bad: true },
                        None => Notice { text: format!("Disconnected from {name}."), bad: false },
                    });
                    self.stage = Stage::Idle;
                    // Back in front, to connect again or see what went wrong.
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                } else {
                    ctx.request_repaint_after(Duration::from_millis(300));
                }
            }
        }
    }

    fn host_list(&mut self, ui: &mut egui::Ui) -> bool {
        let mut connect = false;
        ui.horizontal(|ui| {
            ui.strong("On this network");
            if !self.finder.searched() {
                ui.spinner();
            }
        });
        let rows = hosts::rows(&self.finder.found(), &self.settings.hosts);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(92.0);
            if rows.is_empty() {
                let text = if self.finder.searched() {
                    "No host has answered yet. Start DeskBridge on the Mac, or type its address below."
                } else {
                    "Looking for hosts\u{2026}"
                };
                ui.weak(text);
                return;
            }
            egui::ScrollArea::vertical().max_height(150.0).auto_shrink([false, true]).show(ui, |ui| {
                for row in &rows {
                    connect |= self.host_row(ui, row);
                }
            });
        });
        connect
    }

    /// One host of the list. True when it was double-clicked: connect.
    fn host_row(&mut self, ui: &mut egui::Ui, row: &Row) -> bool {
        let mut connect = false;
        ui.horizontal(|ui| {
            let (dot, note) = match row.state {
                RowState::Here => (egui::Color32::from_rgb(52, 168, 83), ""),
                RowState::OtherVersion => (egui::Color32::from_rgb(230, 150, 30), "another version of DeskBridge"),
                RowState::Silent => (ui.visuals().weak_text_color(), "not answering"),
            };
            // Drawn, not typed: the window's font has no round dot.
            let (space, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
            ui.painter().circle_filled(space.center(), 4.5, dot);
            let selected = hosts::same_address(&self.address, &row.address);
            let label = ui.selectable_label(selected, &row.name);
            if label.clicked() {
                self.pick(&row.address);
            }
            connect = label.double_clicked();
            ui.weak(if note.is_empty() { row.address.clone() } else { format!("{}  \u{00b7}  {note}", row.address) });
            if row.saved {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Forget").on_hover_text("Take this host and its password off the list").clicked() {
                        secret::forget(&row.address);
                        self.settings.forget(&row.address);
                        self.finder.also_ask(&self.settings.hosts);
                    }
                });
            }
        });
        connect
    }

    /// The form: host list, address, password, options, the button.
    fn connect_ui(&mut self, ui: &mut egui::Ui) {
        let asking = matches!(self.stage, Stage::Asking { .. });
        let mut connect = false;
        ui.add_enabled_ui(!asking, |ui| {
            connect |= self.host_list(ui);
            ui.add_space(4.0);
            egui::Grid::new("form").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                ui.label("Address");
                ui.add(egui::TextEdit::singleline(&mut self.address).hint_text("192.168.1.23").desired_width(f32::INFINITY));
                ui.end_row();
                ui.label("Password");
                let field = egui::TextEdit::singleline(&mut self.password).password(true).desired_width(f32::INFINITY);
                let typed = ui.add(field.hint_text("shown by DeskBridge on the Mac"));
                connect |= typed.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
                ui.end_row();
            });
            if secret::AVAILABLE {
                ui.checkbox(&mut self.remember, "Remember the password on this PC");
            }
            ui.add_space(2.0);
            let options = &mut self.settings.options;
            let before = *options;
            ui.checkbox(&mut options.all_displays, "Open a window for every display");
            ui.checkbox(&mut options.view_only, "Only watch (no mouse or keyboard)");
            ui.horizontal(|ui| {
                ui.checkbox(&mut options.sound, "Sound");
                ui.checkbox(&mut options.clipboard, "Clipboard");
                ui.checkbox(&mut options.files, "Files");
            });
            if *options != before {
                self.settings.save();
            }
        });
        ui.add_space(6.0);
        let label = if asking { "Connecting\u{2026}" } else { "Connect" };
        let button = egui::Button::new(egui::RichText::new(label).size(17.0).strong());
        let size = [ui.available_width(), 40.0];
        if ui.add_enabled_ui(self.can_connect(), |ui| ui.add_sized(size, button)).inner.clicked() {
            connect = true;
        }
        if connect {
            self.connect(ui.ctx());
        }
    }

    /// While windows are open: what they show, and the way out.
    fn connected_ui(&mut self, ui: &mut egui::Ui) {
        let Stage::Open { name, progress, .. } = &self.stage else { return };
        ui.strong(format!("Connected to {name}"));
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            for (display, state) in &progress.windows {
                let text = match state {
                    WindowState::Connecting => "connecting\u{2026}".to_string(),
                    WindowState::Connected => "open in its own window".to_string(),
                    WindowState::Closed => "closed".to_string(),
                    WindowState::Failed(reason) => reason.clone(),
                };
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!("Display {display}"));
                    ui.weak(text);
                });
            }
        });
        ui.weak("Ctrl+Alt+Enter in a window makes it fill its monitor. Closing this window closes them all.");
        ui.add_space(6.0);
        let button = egui::Button::new(egui::RichText::new("Disconnect").size(17.0).strong());
        if ui.add_sized([ui.available_width(), 40.0], button).clicked() {
            self.disconnect();
        }
    }

    fn details(&self, ui: &mut egui::Ui) {
        let lines = self.log.lines();
        if lines.is_empty() {
            return;
        }
        ui.collapsing("Details", |ui| {
            egui::ScrollArea::vertical().max_height(140.0).stick_to_bottom(true).show(ui, |ui| {
                for line in &lines {
                    ui.label(egui::RichText::new(line).monospace().size(11.0));
                }
            });
        });
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.advance(ctx);
        if let Some(mut test) = self.test.take() {
            test.step(self, ctx);
            self.test = Some(test);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(4.0);
            ui.heading("DeskBridge");
            ui.weak("See and control your Mac from this PC.");
            ui.add_space(8.0);
            if matches!(self.stage, Stage::Open { .. }) {
                self.connected_ui(ui);
            } else {
                self.connect_ui(ui);
            }
            if let Some(notice) = &self.notice {
                let colour = if notice.bad { ui.visuals().error_fg_color } else { ui.visuals().text_color() };
                ui.colored_label(colour, &notice.text);
            }
            ui.add_space(4.0);
            self.details(ui);
        });
    }
}

/// Roomier and a little larger than the toolkit's defaults.
fn style(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.interact_size.y = 24.0;
        for (text, font) in &mut style.text_styles {
            font.size = match text {
                egui::TextStyle::Heading => 24.0,
                egui::TextStyle::Small => 12.0,
                egui::TextStyle::Monospace => 13.0,
                _ => 15.0,
            };
        }
    });
}

/// Drives the window by itself and saves pictures of it, so it can be
/// checked without anyone clicking. Set `DESKBRIDGE_UI_TEST` to a folder
/// for the pictures, `DESKBRIDGE_UI_TEST_HOST` to the host's address and
/// `DESKBRIDGE_PASSWORD` to its password.
struct SelfTest {
    folder: PathBuf,
    host: String,
    password: String,
    step: u8,
    since: Instant,
    report: Vec<String>,
}

impl SelfTest {
    fn from_env() -> Option<Self> {
        let folder = PathBuf::from(std::env::var_os("DESKBRIDGE_UI_TEST").filter(|folder| !folder.is_empty())?);
        Some(Self {
            folder,
            host: std::env::var("DESKBRIDGE_UI_TEST_HOST").unwrap_or_default(),
            password: std::env::var("DESKBRIDGE_PASSWORD").unwrap_or_default(),
            step: 0,
            since: Instant::now(),
            report: Vec::new(),
        })
    }

    fn picture(&self, ctx: &egui::Context, name: &str) {
        let (path, wake) = (self.folder.join(name), ctx.clone());
        let save = move |image: Arc<egui::ColorImage>| {
            let [width, height] = image.resolution();
            let _ = std::fs::write(&path, icon::png_of(width as u32, height as u32, image.as_raw()));
            wake.request_repaint();
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(save)));
    }

    fn next(&mut self, note: String) {
        self.report.push(note);
        self.step += 1;
        self.since = Instant::now();
    }

    fn step(&mut self, app: &mut App, ctx: &egui::Context) {
        ctx.request_repaint_after(Duration::from_millis(100));
        let waited = self.since.elapsed();
        match self.step {
            0 if waited > Duration::from_millis(3500) => {
                let rows = hosts::rows(&app.finder.found(), &app.settings.hosts);
                let list: Vec<String> = rows.iter().map(|row| format!("{} at {} ({:?})", row.name, row.address, row.state)).collect();
                self.picture(ctx, "1-start.png");
                self.next(format!("hosts listed: {}", if list.is_empty() { "none".into() } else { list.join("; ") }));
            }
            1 if waited > Duration::from_millis(700) => {
                (app.address, app.password) = (self.host.clone(), self.password.clone());
                app.connect(ctx);
                self.next(format!("asked to connect to {}", self.host));
            }
            2 => {
                let settled = match &app.stage {
                    Stage::Open { progress, .. } => {
                        !progress.windows.is_empty()
                            && progress.windows.iter().all(|(_, state)| *state != WindowState::Connecting)
                    }
                    Stage::Idle => true,
                    Stage::Asking { .. } => false,
                };
                if settled || waited > Duration::from_secs(25) {
                    let state = match &app.stage {
                        Stage::Open { name, progress, .. } => format!("connected to {name}: {:?}", progress.windows),
                        Stage::Idle => "not connected".to_string(),
                        Stage::Asking { .. } => "still asking after 25 s".to_string(),
                    };
                    let notice = app.notice.as_ref().map_or("none", |notice| notice.text.as_str());
                    self.next(format!("{state}; notice: {notice}"));
                }
            }
            3 if waited > Duration::from_millis(2500) => {
                self.picture(ctx, "2-connected.png");
                self.next("pictured the connected window".into());
            }
            4 if waited > Duration::from_millis(700) => {
                app.disconnect();
                self.next("disconnected".into());
            }
            5 if waited > Duration::from_millis(1000) => {
                self.picture(ctx, "3-after.png");
                let notice = app.notice.as_ref().map_or("none", |notice| notice.text.as_str());
                self.next(format!("after: notice: {notice}; details: {} lines", app.log.lines().len()));
            }
            6 if waited > Duration::from_millis(700) => {
                let _ = std::fs::write(self.folder.join("report.txt"), self.report.join("\n"));
                self.step += 1;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            _ => {}
        }
    }
}
