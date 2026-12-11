//! winit's physical key codes to USB HID usage IDs.

use deskbridge_protocol::hid;
use winit::keyboard::KeyCode;

pub fn hid_usage(code: KeyCode) -> Option<u16> {
    use KeyCode as K;
    Some(match code {
        K::KeyA => hid::A,
        K::KeyB => hid::A + 1,
        K::KeyC => hid::A + 2,
        K::KeyD => hid::A + 3,
        K::KeyE => hid::A + 4,
        K::KeyF => hid::A + 5,
        K::KeyG => hid::A + 6,
        K::KeyH => hid::A + 7,
        K::KeyI => hid::A + 8,
        K::KeyJ => hid::A + 9,
        K::KeyK => hid::A + 10,
        K::KeyL => hid::A + 11,
        K::KeyM => hid::A + 12,
        K::KeyN => hid::A + 13,
        K::KeyO => hid::A + 14,
        K::KeyP => hid::A + 15,
        K::KeyQ => hid::A + 16,
        K::KeyR => hid::A + 17,
        K::KeyS => hid::A + 18,
        K::KeyT => hid::A + 19,
        K::KeyU => hid::A + 20,
        K::KeyV => hid::A + 21,
        K::KeyW => hid::A + 22,
        K::KeyX => hid::A + 23,
        K::KeyY => hid::A + 24,
        K::KeyZ => hid::Z,
        K::Digit1 => hid::DIGIT1,
        K::Digit2 => hid::DIGIT1 + 1,
        K::Digit3 => hid::DIGIT1 + 2,
        K::Digit4 => hid::DIGIT1 + 3,
        K::Digit5 => hid::DIGIT1 + 4,
        K::Digit6 => hid::DIGIT1 + 5,
        K::Digit7 => hid::DIGIT1 + 6,
        K::Digit8 => hid::DIGIT1 + 7,
        K::Digit9 => hid::DIGIT1 + 8,
        K::Digit0 => hid::DIGIT0,
        K::Enter => hid::ENTER,
        K::Escape => hid::ESCAPE,
        K::Backspace => hid::BACKSPACE,
        K::Tab => hid::TAB,
        K::Space => hid::SPACE,
        K::Minus => hid::MINUS,
        K::Equal => hid::EQUAL,
        K::BracketLeft => hid::BRACKET_LEFT,
        K::BracketRight => hid::BRACKET_RIGHT,
        K::Backslash => hid::BACKSLASH,
        K::Semicolon => hid::SEMICOLON,
        K::Quote => hid::QUOTE,
        K::Backquote => hid::BACKQUOTE,
        K::Comma => hid::COMMA,
        K::Period => hid::PERIOD,
        K::Slash => hid::SLASH,
        K::CapsLock => hid::CAPS_LOCK,
        K::F1 => hid::F1,
        K::F2 => hid::F1 + 1,
        K::F3 => hid::F1 + 2,
        K::F4 => hid::F1 + 3,
        K::F5 => hid::F1 + 4,
        K::F6 => hid::F1 + 5,
        K::F7 => hid::F1 + 6,
        K::F8 => hid::F1 + 7,
        K::F9 => hid::F1 + 8,
        K::F10 => hid::F1 + 9,
        K::F11 => hid::F1 + 10,
        K::F12 => hid::F12,
        K::F13 => hid::F13,
        K::F14 => hid::F13 + 1,
        K::F15 => hid::F13 + 2,
        K::F16 => hid::F13 + 3,
        K::F17 => hid::F13 + 4,
        K::F18 => hid::F13 + 5,
        K::F19 => hid::F13 + 6,
        K::F20 => hid::F13 + 7,
        K::F21 => hid::F13 + 8,
        K::F22 => hid::F13 + 9,
        K::F23 => hid::F13 + 10,
        K::F24 => hid::F24,
        K::PrintScreen => hid::PRINT_SCREEN,
        K::ScrollLock => hid::SCROLL_LOCK,
        K::Pause => hid::PAUSE,
        K::Insert => hid::INSERT,
        K::Home => hid::HOME,
        K::PageUp => hid::PAGE_UP,
        K::Delete => hid::DELETE,
        K::End => hid::END,
        K::PageDown => hid::PAGE_DOWN,
        K::ArrowRight => hid::ARROW_RIGHT,
        K::ArrowLeft => hid::ARROW_LEFT,
        K::ArrowDown => hid::ARROW_DOWN,
        K::ArrowUp => hid::ARROW_UP,
        K::NumLock => hid::NUM_LOCK,
        K::NumpadDivide => hid::NUMPAD_DIVIDE,
        K::NumpadMultiply => hid::NUMPAD_MULTIPLY,
        K::NumpadSubtract => hid::NUMPAD_SUBTRACT,
        K::NumpadAdd => hid::NUMPAD_ADD,
        K::NumpadEnter => hid::NUMPAD_ENTER,
        K::Numpad1 => hid::NUMPAD1,
        K::Numpad2 => hid::NUMPAD1 + 1,
        K::Numpad3 => hid::NUMPAD1 + 2,
        K::Numpad4 => hid::NUMPAD1 + 3,
        K::Numpad5 => hid::NUMPAD1 + 4,
        K::Numpad6 => hid::NUMPAD1 + 5,
        K::Numpad7 => hid::NUMPAD1 + 6,
        K::Numpad8 => hid::NUMPAD1 + 7,
        K::Numpad9 => hid::NUMPAD9,
        K::Numpad0 => hid::NUMPAD0,
        K::NumpadDecimal => hid::NUMPAD_DECIMAL,
        K::NumpadEqual => hid::NUMPAD_EQUAL,
        K::NumpadComma => hid::NUMPAD_COMMA,
        K::IntlBackslash => hid::INTL_BACKSLASH,
        K::IntlRo => hid::INTL_RO,
        K::IntlYen => hid::INTL_YEN,
        K::KanaMode => hid::KANA_MODE,
        K::Lang1 => hid::LANG1,
        K::Lang2 => hid::LANG2,
        K::ContextMenu => hid::CONTEXT_MENU,
        K::AudioVolumeMute => hid::AUDIO_MUTE,
        K::AudioVolumeUp => hid::AUDIO_VOLUME_UP,
        K::AudioVolumeDown => hid::AUDIO_VOLUME_DOWN,
        K::ControlLeft => hid::CONTROL_LEFT,
        K::ShiftLeft => hid::SHIFT_LEFT,
        K::AltLeft => hid::ALT_LEFT,
        K::SuperLeft => hid::META_LEFT,
        K::ControlRight => hid::CONTROL_RIGHT,
        K::ShiftRight => hid::SHIFT_RIGHT,
        K::AltRight => hid::ALT_RIGHT,
        K::SuperRight => hid::META_RIGHT,
        _ => return None,
    })
}

/// Swap Control and the Windows/Command key, so PC muscle memory
/// (Ctrl+C, Ctrl+V, Ctrl+Tab...) does the same thing on a Mac.
pub fn swap_ctrl_cmd(usage: u16) -> u16 {
    match usage {
        hid::CONTROL_LEFT => hid::META_LEFT,
        hid::CONTROL_RIGHT => hid::META_RIGHT,
        hid::META_LEFT => hid::CONTROL_LEFT,
        hid::META_RIGHT => hid::CONTROL_RIGHT,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_and_digits_follow_hid_order() {
        assert_eq!(hid_usage(KeyCode::KeyM), Some(0x10));
        assert_eq!(hid_usage(KeyCode::KeyZ), Some(0x1D));
        assert_eq!(hid_usage(KeyCode::Digit9), Some(0x26));
        assert_eq!(hid_usage(KeyCode::Numpad8), Some(0x60));
        assert_eq!(hid_usage(KeyCode::F10), Some(0x43));
        assert_eq!(hid_usage(KeyCode::F20), Some(0x6F));
    }

    #[test]
    fn swap_is_its_own_inverse() {
        for usage in [hid::CONTROL_LEFT, hid::META_RIGHT, hid::A] {
            assert_eq!(swap_ctrl_cmd(swap_ctrl_cmd(usage)), usage);
        }
        assert_eq!(swap_ctrl_cmd(hid::CONTROL_LEFT), hid::META_LEFT);
    }
}
