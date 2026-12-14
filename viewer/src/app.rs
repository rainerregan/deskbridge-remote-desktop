//! The viewer window: draws the host screen and turns local mouse and
//! keyboard events into protocol messages.

use std::collections::HashSet;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use deskbridge_files::Transfers;
use deskbridge_protocol::{InputEvent, MouseButton, ViewerMsg};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Fullscreen, Window, WindowId};

use crate::keymap;
use crate::screen::Screen;
use crate::transfer;

const BACKGROUND: u32 = 0x00_1E_1E_1E;
/// Touchpad pixels that make one wheel notch.
const PIXELS_PER_LINE: f64 = 40.0;
/// How long a short notice stays in the title.
const NOTICE_FOR: Duration = Duration::from_secs(5);
/// How long the window size must hold still before the host hears of it.
const VIEWPORT_SETTLE: Duration = Duration::from_millis(400);

pub enum UserEvent {
    FrameReady,
    /// Connected, or connected again, to the host with this name.
    Connected(String),
    /// The connection was lost, for this reason. Reconnecting follows.
    Disconnected(String),
    /// Reconnect attempt number n failed; trying again.
    Reconnecting(u32),
    /// The host turned the viewer away; the window closes with this reason.
    Fatal(String),
    /// The file transfer status line changed.
    TransferStatus,
    /// A key the key grab took from Windows (see `keygrab`).
    #[cfg_attr(not(windows), allow(dead_code))]
    GrabbedKey { code: KeyCode, pressed: bool },
}

/// File transfer, if it's on, and its status line.
pub struct Files {
    pub transfers: Option<Arc<Transfers>>,
    pub status: Arc<transfer::Status>,
}

#[derive(Default)]
pub struct Stats {
    pub updates: AtomicU64,
    pub bytes: AtomicU64,
    /// The last ping's round trip, in microseconds; 0 until the first answer.
    pub rtt_us: AtomicU64,
}

pub struct Options {
    pub host_name: String,
    /// Which of the host's displays this window shows, for the title: empty
    /// when the host has only one.
    pub display: String,
    /// The most pixels the host sends of this display. The window opens at
    /// that size, or as much of it as fits.
    pub pixels: Option<(u32, u32)>,
    pub view_only: bool,
    pub swap_ctrl_cmd: bool,
    /// Send Windows-key shortcuts to the host while the window is in front.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub grab_win_key: bool,
}

pub struct App {
    options: Options,
    screen: Arc<Mutex<Screen>>,
    tx: Sender<ViewerMsg>,
    stats: Arc<Stats>,
    files: Files,
    #[cfg_attr(not(windows), allow(dead_code))]
    proxy: EventLoopProxy<UserEvent>,
    #[cfg(windows)]
    keygrab: Option<crate::keygrab::KeyGrab>,
    /// While the connection is down: what the title says instead of the stats.
    link_down: Option<String>,
    /// The window size the host last heard, and when to tell it a new one.
    viewport_sent: Option<(u32, u32)>,
    viewport_due: Option<Instant>,
    /// Paths of a drop still arriving (one event per file).
    dropped: Vec<PathBuf>,
    dragging_files: bool,

    window: Option<Rc<Window>>,
    surface: Option<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
    scaler: Scaler,
    /// Where the host image sits in the window (x, y, width, height), in pixels.
    image_rect: Option<(u32, u32, u32, u32)>,
    sized_to_host: bool,

    pending_move: Option<(f32, f32)>,
    held_keys: HashSet<u16>,
    ctrl_down: bool,
    alt_down: bool,

    title_updated: Instant,
    last_stats: (u64, u64),
    stats_text: String,
    pub exit_reason: Option<String>,
}

impl App {
    pub fn new(
        options: Options,
        screen: Arc<Mutex<Screen>>,
        tx: Sender<ViewerMsg>,
        stats: Arc<Stats>,
        files: Files,
        proxy: EventLoopProxy<UserEvent>,
    ) -> Self {
        Self {
            options,
            screen,
            tx,
            stats,
            files,
            proxy,
            #[cfg(windows)]
            keygrab: None,
            link_down: None,
            viewport_sent: None,
            viewport_due: None,
            dropped: Vec::new(),
            dragging_files: false,
            window: None,
            surface: None,
            scaler: Scaler::new(),
            image_rect: None,
            sized_to_host: false,
            pending_move: None,
            held_keys: HashSet::new(),
            ctrl_down: false,
            alt_down: false,
            title_updated: Instant::now(),
            last_stats: (0, 0),
            stats_text: String::new(),
            exit_reason: None,
        }
    }

    /// Ctrl+Alt+D: bring over the files copied on the host.
    fn fetch_copied_files(&mut self) {
        match &self.files.transfers {
            Some(transfers) => {
                transfers.request();
                let text = format!("Asking {} for its copied files", self.options.host_name);
                self.files.status.set(text, Some(transfer::SHOW_RESULT_FOR));
            }
            None => self.files.status.set("File transfer is off (--no-files)".into(), Some(NOTICE_FOR)),
        }
        self.render_title();
    }

    /// Ctrl+Alt+X: stop every file transfer.
    fn cancel_transfers(&mut self) {
        let stopped = self.files.transfers.as_ref().map_or(0, |t| t.cancel_all("cancelled"));
        if stopped == 0 {
            self.files.status.set("No file transfer to cancel".into(), Some(NOTICE_FOR));
        }
        self.render_title();
    }

    /// Send what was dropped on the window, once all of its paths arrived.
    fn send_dropped(&mut self) {
        let paths = std::mem::take(&mut self.dropped);
        match &self.files.transfers {
            Some(transfers) => {
                transfers.send(paths);
            }
            None => self.files.status.set("File transfer is off (--no-files)".into(), Some(NOTICE_FOR)),
        }
        self.render_title();
    }

    fn send_input(&self, event: InputEvent) {
        if !self.options.view_only {
            let _ = self.tx.send(ViewerMsg::Input(event));
        }
    }

    fn flush_pointer(&mut self) {
        if let Some((x, y)) = self.pending_move.take() {
            self.send_input(InputEvent::MouseMove { x, y });
        }
    }

    /// Window position to a 0..1 fraction of the host display.
    fn to_host(&self, pos: PhysicalPosition<f64>) -> Option<(f32, f32)> {
        let (x, y, w, h) = self.image_rect?;
        let fx = (pos.x - f64::from(x)) / f64::from(w.max(2) - 1);
        let fy = (pos.y - f64::from(y)) / f64::from(h.max(2) - 1);
        Some((fx.clamp(0.0, 1.0) as f32, fy.clamp(0.0, 1.0) as f32))
    }

    fn on_key(&mut self, code: KeyCode, pressed: bool) {
        match code {
            KeyCode::ControlLeft | KeyCode::ControlRight => self.ctrl_down = pressed,
            KeyCode::AltLeft | KeyCode::AltRight => self.alt_down = pressed,
            _ => {}
        }
        // The viewer's own shortcuts are not sent to the host.
        if pressed && self.ctrl_down && self.alt_down {
            match code {
                KeyCode::Enter => {
                    if let Some(window) = &self.window {
                        let next = match window.fullscreen() {
                            Some(_) => None,
                            None => Some(Fullscreen::Borderless(None)),
                        };
                        window.set_fullscreen(next);
                    }
                    return;
                }
                KeyCode::KeyD => return self.fetch_copied_files(),
                KeyCode::KeyX => return self.cancel_transfers(),
                _ => {}
            }
        }

        let Some(mut usage) = keymap::hid_usage(code) else { return };
        if self.options.swap_ctrl_cmd {
            usage = keymap::swap_ctrl_cmd(usage);
        }
        if pressed {
            self.held_keys.insert(usage);
        } else if !self.held_keys.remove(&usage) {
            return; // its press was swallowed (hotkey) or happened before focus
        }
        self.flush_pointer();
        self.send_input(InputEvent::Key { usage, pressed });
    }

    fn release_everything(&mut self) {
        self.held_keys.clear();
        self.ctrl_down = false;
        self.alt_down = false;
        #[cfg(windows)]
        if let Some(keygrab) = &self.keygrab {
            keygrab.reset();
        }
        self.send_input(InputEvent::ReleaseAll);
    }

    /// Take Windows-key shortcuts while this window is in front.
    #[cfg(windows)]
    fn start_keygrab(&mut self, window: &Window) {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if !self.options.grab_win_key || self.options.view_only {
            return;
        }
        let hwnd = match window.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
            _ => return,
        };
        match crate::keygrab::KeyGrab::start(hwnd, self.proxy.clone()) {
            Ok(keygrab) => {
                log::info!("while this window is in front, the Windows key and its shortcuts go to the host");
                self.keygrab = Some(keygrab);
            }
            Err(e) => log::warn!("the Windows key stays with this PC: {e}"),
        }
    }

    /// Tell the host the window size, once it has held still for a moment.
    fn send_viewport(&mut self) {
        let Some(window) = &self.window else { return };
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 || self.viewport_sent == Some((size.width, size.height)) {
            return;
        }
        self.viewport_sent = Some((size.width, size.height));
        let _ = self.tx.send(ViewerMsg::Viewport { width: size.width, height: size.height });
    }

    /// Once the host's size is known, make the window as big as the host's
    /// pixels, or as much of that as fits on the monitor. A Retina Mac then
    /// sends every pixel from the start, instead of its point size.
    fn fit_window_to_host(&mut self) {
        if self.sized_to_host {
            return;
        }
        let pixels = self.options.pixels.unwrap_or_else(|| {
            let screen = self.screen.lock().unwrap();
            (screen.width, screen.height)
        });
        let Some(window) = &self.window else { return };
        if pixels.0 == 0 || pixels.1 == 0 {
            return;
        }
        self.sized_to_host = true;
        let Some(monitor) = window.current_monitor() else { return };
        let room = monitor.size();
        let (width, height) = window_size(pixels, (room.width, room.height));
        // The frame around the inside: title bar and borders.
        let (inner, outer) = (window.inner_size(), window.outer_size());
        let frame = (outer.width.saturating_sub(inner.width), outer.height.saturating_sub(inner.height));
        let _ = window.request_inner_size(PhysicalSize::new(width, height));
        // A window that grew may now run off the monitor, behind the taskbar.
        if let Ok(at) = window.outer_position() {
            let monitor_at = monitor.position();
            let (x, y) = keep_on_monitor(
                (at.x, at.y),
                (width + frame.0, height + frame.1),
                (monitor_at.x, monitor_at.y),
                (room.width, room.height),
            );
            if (x, y) != (at.x, at.y) {
                window.set_outer_position(PhysicalPosition::new(x, y));
            }
        }
    }

    fn redraw(&mut self) {
        let dim = self.link_down.is_some();
        let Self { window, surface, scaler, screen, image_rect, .. } = self;
        let (Some(window), Some(surface)) = (window.as_ref(), surface.as_mut()) else { return };
        let size = window.inner_size();
        let (Some(win_w), Some(win_h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return;
        };
        if let Err(e) = surface.resize(win_w, win_h) {
            log::warn!("cannot resize the drawing surface: {e}");
            return;
        }
        let mut buffer = match surface.buffer_mut() {
            Ok(b) => b,
            Err(e) => {
                log::warn!("cannot draw: {e}");
                return;
            }
        };
        let (win_w, win_h) = (size.width, size.height);

        let screen = screen.lock().unwrap();
        if screen.width == 0 || screen.height == 0 {
            buffer.fill(BACKGROUND);
        } else {
            let scale = (f64::from(win_w) / f64::from(screen.width))
                .min(f64::from(win_h) / f64::from(screen.height));
            let w = ((f64::from(screen.width) * scale).round() as u32).clamp(1, win_w);
            let h = ((f64::from(screen.height) * scale).round() as u32).clamp(1, win_h);
            let (x, y) = ((win_w - w) / 2, (win_h - h) / 2);
            *image_rect = Some((x, y, w, h));

            let pixels: &[u32] =
                if (w, h) == (screen.width, screen.height) { &screen.pixels } else { scaler.scale(&screen, w, h) };

            let (w, x, y, win_w) = (w as usize, x as usize, y as usize, win_w as usize);
            for (row, chunk) in buffer.chunks_exact_mut(win_w).enumerate() {
                match row.checked_sub(y).filter(|&r| r < h as usize) {
                    Some(r) => {
                        chunk[..x].fill(BACKGROUND);
                        chunk[x..x + w].copy_from_slice(&pixels[r * w..][..w]);
                        chunk[x + w..].fill(BACKGROUND);
                    }
                    None => chunk.fill(BACKGROUND),
                }
            }
        }
        drop(screen);
        if dim {
            // Half brightness: the picture is stale until the host is back.
            buffer.iter_mut().for_each(|px| *px = (*px >> 1) & 0x7F_7F7F);
        }
        if let Err(e) = buffer.present() {
            log::warn!("cannot present: {e}");
        }
    }

    /// Once a second: measure the frame rate and bandwidth.
    fn update_stats(&mut self) {
        let elapsed = self.title_updated.elapsed().as_secs_f64();
        let now = (self.stats.updates.load(Ordering::Relaxed), self.stats.bytes.load(Ordering::Relaxed));
        let fps = (now.0 - self.last_stats.0) as f64 / elapsed;
        let mbps = (now.1 - self.last_stats.1) as f64 * 8.0 / elapsed / 1e6;
        let (w, h) = {
            let s = self.screen.lock().unwrap();
            (s.width, s.height)
        };
        let mode = if self.options.view_only { " (view only)" } else { "" };
        let ping = match self.stats.rtt_us.load(Ordering::Relaxed) {
            0 => String::new(),
            us => format!(" - {} ms ping", us.div_ceil(1000)),
        };
        self.stats_text = format!("{w}x{h} - {fps:.0} fps - {mbps:.1} Mbit/s{ping}{mode}");
        self.title_updated = Instant::now();
        self.last_stats = now;
        self.render_title();
    }

    /// Connection or file transfer status (if any), host, stats.
    fn render_title(&self) {
        let Some(window) = &self.window else { return };
        if let Some(down) = &self.link_down {
            window.set_title(&format!("{down} - DeskBridge"));
            return;
        }
        let status = if self.dragging_files {
            Some(format!("Drop to send to {}", self.options.host_name))
        } else {
            self.files.status.current()
        };
        let options = &self.options;
        let parts =
            [status.as_deref(), Some(&options.host_name), Some(&options.display), Some(&self.stats_text), Some("DeskBridge")];
        let title: Vec<&str> = parts.into_iter().flatten().filter(|part| !part.is_empty()).collect();
        window.set_title(&title.join(" - "));
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attributes = Window::default_attributes()
            .with_title(format!("{} - DeskBridge", self.options.host_name))
            .with_inner_size(LogicalSize::new(1280.0, 800.0));
        let window = match event_loop.create_window(attributes) {
            Ok(w) => Rc::new(w),
            Err(e) => {
                self.exit_reason = Some(format!("cannot open a window: {e}"));
                event_loop.exit();
                return;
            }
        };
        let surface = softbuffer::Context::new(window.clone())
            .and_then(|context| softbuffer::Surface::new(&context, window.clone()));
        match surface {
            Ok(surface) => self.surface = Some(surface),
            Err(e) => {
                self.exit_reason = Some(format!("cannot draw into the window: {e}"));
                event_loop.exit();
                return;
            }
        }
        #[cfg(windows)]
        self.start_keygrab(&window);
        self.window = Some(window);
        self.viewport_due = Some(Instant::now() + VIEWPORT_SETTLE);
        self.fit_window_to_host();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(_) => {
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
                self.viewport_due = Some(Instant::now() + VIEWPORT_SETTLE);
            }
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Focused(false) => self.release_everything(),
            WindowEvent::KeyboardInput { event, is_synthetic, .. } => {
                // Synthetic events replay keys already held when focus arrives.
                if let (false, PhysicalKey::Code(code)) = (is_synthetic, event.physical_key) {
                    self.on_key(code, event.state == ElementState::Pressed);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(pos) = self.to_host(position) {
                    self.pending_move = Some(pos);
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    winit::event::MouseButton::Left => MouseButton::Left,
                    winit::event::MouseButton::Right => MouseButton::Right,
                    winit::event::MouseButton::Middle => MouseButton::Middle,
                    winit::event::MouseButton::Back => MouseButton::Back,
                    winit::event::MouseButton::Forward => MouseButton::Forward,
                    winit::event::MouseButton::Other(_) => return,
                };
                self.flush_pointer(); // click where the pointer is now
                self.send_input(InputEvent::MouseButton { button, pressed: state == ElementState::Pressed });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x, y),
                    MouseScrollDelta::PixelDelta(p) => ((p.x / PIXELS_PER_LINE) as f32, (p.y / PIXELS_PER_LINE) as f32),
                };
                self.flush_pointer();
                self.send_input(InputEvent::Scroll { dx, dy });
            }
            WindowEvent::HoveredFile(_) if !self.dragging_files => {
                self.dragging_files = true;
                self.render_title();
            }
            WindowEvent::HoveredFileCancelled => {
                self.dragging_files = false;
                self.render_title();
            }
            WindowEvent::DroppedFile(path) => {
                self.dragging_files = false;
                self.dropped.push(path);
            }
            _ => {}
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::FrameReady => {
                self.fit_window_to_host();
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            UserEvent::Connected(host_name) => {
                if self.link_down.take().is_some() {
                    log::info!("reconnected to {host_name}");
                }
                self.options.host_name = host_name;
                // A new host session knows nothing yet: tell it the window size.
                self.viewport_sent = None;
                self.viewport_due = Some(Instant::now());
                self.render_title();
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            UserEvent::Disconnected(reason) => {
                self.release_everything();
                self.stats.rtt_us.store(0, Ordering::Relaxed);
                self.link_down = Some(format!("Reconnecting to {} ({reason})", self.options.host_name));
                self.render_title();
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            UserEvent::Reconnecting(attempt) => {
                self.link_down = Some(format!("Reconnecting to {} (try {attempt})", self.options.host_name));
                self.render_title();
            }
            UserEvent::Fatal(reason) => {
                self.exit_reason = Some(reason);
                event_loop.exit();
            }
            UserEvent::TransferStatus => self.render_title(),
            UserEvent::GrabbedKey { code, pressed } => {
                // Say what went where, so a shortcut that does nothing can be
                // told apart from one that never left this PC. Not on repeats.
                let is_win = matches!(code, KeyCode::SuperLeft | KeyCode::SuperRight);
                if pressed && !is_win && keymap::hid_usage(code).is_some_and(|usage| !self.held_keys.contains(&usage)) {
                    let mac = if self.options.swap_ctrl_cmd { format!(" as Control+{code:?}") } else { String::new() };
                    log::info!("Win+{code:?} went to the host{mac}");
                }
                self.on_key(code, pressed);
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Pointer moves are coalesced to one per event-loop pass.
        self.flush_pointer();
        if !self.dropped.is_empty() {
            self.send_dropped();
        }
        if self.title_updated.elapsed() >= Duration::from_secs(1) {
            self.update_stats();
        }
        if self.viewport_due.is_some_and(|due| Instant::now() >= due) {
            self.viewport_due = None;
            self.send_viewport();
        }
        let wake = self.title_updated + Duration::from_secs(1);
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.viewport_due.map_or(wake, |due| due.min(wake))));
    }
}

/// The window for a host display of `pixels`, on a monitor of `room`: as big
/// as the display's pixels (no point stretching them), or as much of that as
/// leaves room around it.
fn window_size(pixels: (u32, u32), room: (u32, u32)) -> (u32, u32) {
    let scale = (f64::from(room.0) * 0.9 / f64::from(pixels.0))
        .min(f64::from(room.1) * 0.85 / f64::from(pixels.1))
        .min(1.0);
    ((f64::from(pixels.0) * scale).round() as u32, (f64::from(pixels.1) * scale).round() as u32)
}

/// Where to put a window of `size` (frame included) that is at `at`, so
/// it stays on the monitor at `monitor_at` of `room`. The bottom twentieth
/// is left free for the taskbar.
fn keep_on_monitor(at: (i32, i32), size: (u32, u32), monitor_at: (i32, i32), room: (u32, u32)) -> (i32, i32) {
    let usable_height = room.1 - room.1 / 20;
    let fit = |at: i32, size: u32, start: i32, room: u32| {
        let last = start + i32::try_from(room.saturating_sub(size)).unwrap_or(0);
        at.min(last).max(start)
    };
    (fit(at.0, size.0, monitor_at.0, room.0), fit(at.1, size.1, monitor_at.1, usable_height))
}

/// How to scale an image `from` pixels wide to `to` pixels wide. Lanczos
/// keeps shrunken text sharpest; enlarging, it would ring around letters,
/// so Catmull-Rom does that. Several threads share the work: on a desktop
/// PC a Retina screen takes 4 to 8 ms either way.
fn filter(from: u32, to: u32) -> FilterType {
    if to < from { FilterType::Lanczos3 } else { FilterType::CatmullRom }
}

/// Scales the host image to the window, caching the result until either changes.
struct Scaler {
    resizer: Resizer,
    out: Vec<u32>,
    key: Option<(u64, u32, u32)>,
}

impl Scaler {
    fn new() -> Self {
        Self { resizer: Resizer::new(), out: Vec::new(), key: None }
    }

    fn scale(&mut self, screen: &Screen, w: u32, h: u32) -> &[u32] {
        let key = Some((screen.generation, w, h));
        if self.key != key {
            self.out.resize(w as usize * h as usize, 0);
            let src = ImageRef::new(screen.width, screen.height, bytemuck::cast_slice(&screen.pixels), PixelType::U8x4)
                .expect("screen buffer matches its size");
            let mut dst = Image::from_slice_u8(w, h, bytemuck::cast_slice_mut(&mut self.out), PixelType::U8x4)
                .expect("output buffer matches its size");
            // The fourth byte is padding, not alpha.
            let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(filter(screen.width, w))).use_alpha(false);
            if let Err(e) = self.resizer.resize(&src, &mut dst, &options) {
                log::warn!("cannot scale the image: {e}");
            }
            self.key = key;
        }
        &self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_opens_as_big_as_the_hosts_pixels_allow() {
        // A Retina MacBook (3024x1964 pixels) on a 1440p monitor: bigger
        // than its 1512x982 points, so the host sends every pixel.
        assert_eq!(window_size((3024, 1964), (2560, 1440)), (1885, 1224));
        assert_eq!(window_size((3024, 1964), (1920, 1080)), (1413, 918));
        // An ordinary 1080p display fits as it is: never stretched.
        assert_eq!(window_size((1920, 1080), (2560, 1440)), (1920, 1080));
        assert_eq!(window_size((1920, 1080), (3440, 1440)), (1920, 1080));
    }

    #[test]
    fn a_window_that_grew_is_moved_back_onto_its_monitor() {
        let (monitor_at, room) = ((0, 0), (2560, 1440));
        // Where Windows put it, 1885x1224 inside plus its frame would run
        // off the bottom: it moves up, as little as it can.
        assert_eq!(keep_on_monitor((242, 265), (1901, 1263), monitor_at, room), (242, 105));
        // One that fits stays where it is.
        assert_eq!(keep_on_monitor((242, 100), (1528, 1021), monitor_at, room), (242, 100));
        // A monitor to the left of the main one, and a window too big for it.
        assert_eq!(keep_on_monitor((-500, 40), (3000, 2000), (-2560, 0), room), (-2560, 0));
        assert_eq!(keep_on_monitor((-100, 40), (1901, 1263), (-2560, 0), room), (-1901, 40));
    }

    #[test]
    fn shrinking_and_enlarging_use_different_filters() {
        assert_eq!(filter(3024, 1885), FilterType::Lanczos3);
        assert_eq!(filter(1512, 1885), FilterType::CatmullRom);
    }
}
