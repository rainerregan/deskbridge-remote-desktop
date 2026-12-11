//! While the viewer window is in front, the Windows key and the shortcuts
//! made with it (Win+arrows, Win+D, Win+Tab...) go to the host instead of to
//! Windows. With a Mac host the Windows key is Control, so Win+←/→ switches
//! desktops and Win+↑ opens Mission Control.
//!
//! Windows acts on those shortcuts before any window sees them, so this
//! takes them with a low-level keyboard hook. The hook runs on a thread of
//! its own: Windows holds up every key press on the machine until the hook
//! answers, and the window's thread is sometimes busy drawing.
//!
//! The viewer doesn't register for raw input (winit's device events). With
//! it registered, Windows 11 stopped calling this hook whenever the viewer
//! window was in front, which is exactly when it's needed, while it kept
//! calling it for other windows.

use std::collections::HashMap;

/// Decides which key events to take from Windows. Kept apart from the hook
/// so it can be tested.
#[derive(Default)]
pub struct Grabber {
    /// Keys whose press was taken, by scancode, and whether each is a
    /// Windows key. Their release is taken too, wherever focus is by then.
    taken: HashMap<u32, bool>,
}

impl Grabber {
    /// Whether to take this key event from Windows and send it to the host
    /// instead. Presses are taken only while the viewer is in front: the
    /// Windows keys themselves, and any key pressed while one is held.
    pub fn take(&mut self, scancode: u32, is_win_key: bool, pressed: bool, viewer_in_front: bool) -> bool {
        if !pressed {
            return self.taken.remove(&scancode).is_some();
        }
        if self.taken.contains_key(&scancode) {
            return true; // auto-repeat of a key already taken
        }
        let win_held = self.taken.values().any(|&is_win| is_win);
        let take = viewer_in_front && (is_win_key || win_held);
        if take {
            self.taken.insert(scancode, is_win_key);
        }
        take
    }

    /// Forget what's held, for when the viewer loses focus (its keys were
    /// released on the host already).
    pub fn reset(&mut self) {
        self.taken.clear();
    }
}

#[cfg(windows)]
pub use hook::KeyGrab;

#[cfg(windows)]
mod hook {
    use std::cell::RefCell;
    use std::sync::{Arc, Mutex, PoisonError, mpsc};
    use std::thread::{self, JoinHandle};

    use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_LWIN, VK_RWIN};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetForegroundWindow, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED,
        MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL,
        WM_KEYDOWN, WM_QUIT, WM_SYSKEYDOWN,
    };
    use winit::event_loop::EventLoopProxy;
    use winit::keyboard::PhysicalKey;
    use winit::platform::scancode::PhysicalKeyExtScancode;

    use super::Grabber;
    use crate::app::UserEvent;

    /// The hook's state, on the hook thread.
    struct Hooked {
        window: isize,
        proxy: EventLoopProxy<UserEvent>,
        grabber: Arc<Mutex<Grabber>>,
    }

    thread_local! {
        static HOOKED: RefCell<Option<Hooked>> = const { RefCell::new(None) };
    }

    /// The installed hook. Dropping it removes the hook.
    pub struct KeyGrab {
        thread_id: u32,
        thread: Option<JoinHandle<()>>,
        grabber: Arc<Mutex<Grabber>>,
    }

    impl KeyGrab {
        /// Take Windows-key shortcuts while `window` (an HWND) is in front,
        /// delivering them as [`UserEvent::GrabbedKey`].
        pub fn start(window: isize, proxy: EventLoopProxy<UserEvent>) -> Result<Self, String> {
            let grabber = Arc::new(Mutex::new(Grabber::default()));
            let (ready_tx, ready) = mpsc::channel();
            let shared = grabber.clone();
            let thread = thread::Builder::new()
                .name("keygrab".into())
                .spawn(move || {
                    HOOKED.with(|h| *h.borrow_mut() = Some(Hooked { window, proxy, grabber: shared }));
                    // SAFETY: plain Win32 calls; `msg` outlives each call that writes to it.
                    unsafe {
                        let mut msg: MSG = std::mem::zeroed();
                        // Creates this thread's message queue, so WM_QUIT can reach it.
                        PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
                        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), GetModuleHandleW(std::ptr::null()), 0);
                        let _ = ready_tx.send((GetCurrentThreadId(), !hook.is_null()));
                        if hook.is_null() {
                            return;
                        }
                        // Hooks are called from inside this loop.
                        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {}
                        UnhookWindowsHookEx(hook);
                    }
                })
                .map_err(|e| e.to_string())?;
            match ready.recv() {
                Ok((thread_id, true)) => Ok(Self { thread_id, thread: Some(thread), grabber }),
                _ => {
                    let _ = thread.join();
                    Err("Windows refused the keyboard hook".into())
                }
            }
        }

        pub fn reset(&self) {
            self.grabber.lock().unwrap_or_else(PoisonError::into_inner).reset();
        }
    }

    impl Drop for KeyGrab {
        fn drop(&mut self) {
            // SAFETY: posting to a thread id we created; it has a message queue.
            unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) };
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// What enigo, and so a DeskBridge host, puts in `dwExtraInfo` of the
    /// keys it injects (`enigo::EVENT_MARKER`).
    const HOST_MARKER: usize = 100;

    unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            // SAFETY: for WH_KEYBOARD_LL with HC_ACTION, lparam points to a KBDLLHOOKSTRUCT.
            let key = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            // Keys a DeskBridge host on this same PC injected are left alone,
            // or they would come straight back. Other injected keys count as
            // typed: keyboard tools (PowerToys, AutoHotkey, a keyboard's own
            // app) inject the keys they remap.
            let from_host = key.flags & LLKHF_INJECTED != 0 && key.dwExtraInfo == HOST_MARKER;
            if !from_host && take(key, wparam as u32) {
                return 1;
            }
        }
        // SAFETY: passing the hook's own arguments on, as Windows expects.
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }

    fn take(key: &KBDLLHOOKSTRUCT, message: u32) -> bool {
        HOOKED.with(|hooked| {
            let hooked = hooked.borrow();
            let Some(hooked) = hooked.as_ref() else { return false };
            let pressed = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
            let scancode = key.scanCode | if key.flags & LLKHF_EXTENDED != 0 { 0xE000 } else { 0 };
            let is_win_key = key.vkCode == u32::from(VK_LWIN) || key.vkCode == u32::from(VK_RWIN);
            // SAFETY: no arguments; returns a window handle or null.
            let in_front = unsafe { GetForegroundWindow() } as isize == hooked.window;
            let taken =
                hooked.grabber.lock().unwrap_or_else(PoisonError::into_inner).take(scancode, is_win_key, pressed, in_front);
            if taken && let PhysicalKey::Code(code) = PhysicalKey::from_scancode(scancode) {
                let _ = hooked.proxy.send_event(UserEvent::GrabbedKey { code, pressed });
            }
            taken
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIN: u32 = 0xE05B;
    const RIGHT: u32 = 0xE04D;
    const D: u32 = 0x20;

    #[test]
    fn win_and_what_is_pressed_with_it_are_taken_while_in_front() {
        let mut g = Grabber::default();
        assert!(g.take(WIN, true, true, true));
        assert!(g.take(RIGHT, false, true, true));
        assert!(g.take(RIGHT, false, true, true), "auto-repeat");
        assert!(g.take(RIGHT, false, false, true));
        assert!(g.take(WIN, true, false, true));
        // Without Win, ordinary keys stay with the window.
        assert!(!g.take(D, false, true, true));
        assert!(!g.take(D, false, false, true));
    }

    #[test]
    fn nothing_is_taken_while_another_window_is_in_front() {
        let mut g = Grabber::default();
        assert!(!g.take(WIN, true, true, false));
        assert!(!g.take(RIGHT, false, true, false));
        assert!(!g.take(WIN, true, false, false));
    }

    #[test]
    fn releases_follow_their_presses_wherever_focus_went() {
        let mut g = Grabber::default();
        assert!(g.take(WIN, true, true, true));
        assert!(g.take(D, false, true, true));
        // Focus moved away (Win+D showed the desktop): the releases are still ours.
        assert!(g.take(WIN, true, false, false));
        assert!(g.take(D, false, false, false));
        // A press elsewhere after Win was let go is not.
        assert!(!g.take(D, false, true, false));
    }

    #[test]
    fn reset_forgets_held_keys() {
        let mut g = Grabber::default();
        assert!(g.take(WIN, true, true, true));
        g.reset();
        assert!(!g.take(D, false, true, true), "Win no longer counts as held");
        assert!(!g.take(WIN, true, false, true));
    }
}
