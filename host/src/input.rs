//! Replays the viewer's mouse and keyboard events on this machine.

use std::collections::HashSet;

use anyhow::{Context, Result};
use deskbridge_protocol::{InputEvent, MouseButton};
use enigo::{Axis, Button, Direction, Enigo, Keyboard, Mouse, Settings};

use crate::keymap;

/// The shared display's position and size in the coordinate space the OS
/// pointer APIs use: global points on macOS, physical pixels on Windows.
#[derive(Clone, Copy, Debug)]
pub struct DisplayArea {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

pub struct Injector {
    enigo: Enigo,
    area: DisplayArea,
    /// Lines to scroll per wheel notch the viewer sends.
    scroll_speed: f32,
    scroll_carry: (f32, f32),
    held_keys: HashSet<u16>,
    held_buttons: HashSet<MouseButton>,
}

impl Injector {
    pub fn new(area: DisplayArea, scroll_speed: f32) -> Result<Self> {
        let enigo = Enigo::new(&Settings::default()).context(
            "cannot simulate input; on macOS, allow your terminal app under \
             System Settings > Privacy & Security > Accessibility, then restart it",
        )?;
        Ok(Self {
            enigo,
            area,
            scroll_speed,
            scroll_carry: (0.0, 0.0),
            held_keys: HashSet::new(),
            held_buttons: HashSet::new(),
        })
    }

    pub fn handle(&mut self, event: InputEvent) -> Result<()> {
        match event {
            InputEvent::MouseMove { x, y } => {
                let x = self.area.x + f64::from(x.clamp(0.0, 1.0)) * (self.area.width - 1.0);
                let y = self.area.y + f64::from(y.clamp(0.0, 1.0)) * (self.area.height - 1.0);
                self.move_pointer(x, y)?;
            }
            InputEvent::MouseButton { button, pressed } => {
                if pressed {
                    self.held_buttons.insert(button);
                } else if !self.held_buttons.remove(&button) {
                    return Ok(()); // never pressed here (e.g. released after a ReleaseAll)
                }
                self.enigo.button(enigo_button(button), direction(pressed))?;
            }
            InputEvent::Scroll { dx, dy } => {
                // Viewer: positive = content moves right/down. enigo: positive = scroll right/down.
                let (cx, cy) = &mut self.scroll_carry;
                *cx -= dx * self.scroll_speed;
                *cy -= dy * self.scroll_speed;
                let (whole_x, whole_y) = (cx.trunc(), cy.trunc());
                *cx -= whole_x;
                *cy -= whole_y;
                if whole_y != 0.0 {
                    self.enigo.scroll(whole_y as i32, Axis::Vertical)?;
                }
                if whole_x != 0.0 {
                    self.enigo.scroll(whole_x as i32, Axis::Horizontal)?;
                }
            }
            InputEvent::Key { usage, pressed } => {
                let Some(code) = native_key(usage) else {
                    log::debug!("no key mapping for HID usage {usage:#04x}");
                    return Ok(());
                };
                if pressed {
                    self.held_keys.insert(code); // repeats are re-sent as presses, like a held key
                } else if !self.held_keys.remove(&code) {
                    return Ok(());
                }
                self.press_key(code, pressed)?;
            }
            InputEvent::ReleaseAll => self.release_all(),
        }
        Ok(())
    }

    pub fn release_all(&mut self) {
        for code in std::mem::take(&mut self.held_keys) {
            let _ = self.press_key(code, false);
        }
        for button in std::mem::take(&mut self.held_buttons) {
            let _ = self.enigo.button(enigo_button(button), Direction::Release);
        }
    }

    #[cfg(target_os = "macos")]
    fn press_key(&mut self, keycode: u16, pressed: bool) -> Result<()> {
        // `raw` posts the kVK code and keeps Command/Option/Shift/Control flags in step.
        Ok(self.enigo.raw(keycode, direction(pressed))?)
    }

    #[cfg(windows)]
    fn press_key(&mut self, vk: u16, pressed: bool) -> Result<()> {
        Ok(self.enigo.key(enigo::Key::Other(u32::from(vk)), direction(pressed))?)
    }

    #[cfg(target_os = "macos")]
    fn move_pointer(&mut self, x: f64, y: f64) -> Result<()> {
        // enigo turns this into a drag event while a button is held, which macOS needs.
        Ok(self.enigo.move_mouse(x.round() as i32, y.round() as i32, enigo::Coordinate::Abs)?)
    }

    #[cfg(windows)]
    fn move_pointer(&mut self, x: f64, y: f64) -> Result<()> {
        // Absolute moves across the whole virtual desktop, so displays other
        // than the primary one work too.
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE,
            MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, SendInput,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
        };
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        anyhow::ensure!(vw > 1 && vh > 1, "could not read the virtual screen size");
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: ((x - f64::from(vx)) * 65535.0 / f64::from(vw - 1)).round() as i32,
                    dy: ((y - f64::from(vy)) * 65535.0 / f64::from(vh - 1)).round() as i32,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let sent = unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
        anyhow::ensure!(sent == 1, "SendInput rejected the mouse move");
        Ok(())
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
    }
}

fn native_key(usage: u16) -> Option<u16> {
    if cfg!(target_os = "macos") { keymap::mac_keycode(usage) } else { keymap::windows_vk(usage) }
}

fn direction(pressed: bool) -> Direction {
    if pressed { Direction::Press } else { Direction::Release }
}

fn enigo_button(button: MouseButton) -> Button {
    match button {
        MouseButton::Left => Button::Left,
        MouseButton::Right => Button::Right,
        MouseButton::Middle => Button::Middle,
        MouseButton::Back => Button::Back,
        MouseButton::Forward => Button::Forward,
    }
}
