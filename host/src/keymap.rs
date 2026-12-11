//! USB HID usage IDs (what the viewer sends) to the host OS's native key codes.

use deskbridge_protocol::hid;

/// HID usage to a macOS virtual key code (`kVK_*` from Carbon's Events.h).
pub fn mac_keycode(usage: u16) -> Option<u16> {
    // kVK codes for A..Z, in alphabetical order.
    const LETTERS: [u16; 26] = [
        0x00, 0x0B, 0x08, 0x02, 0x0E, 0x03, 0x05, 0x04, 0x22, 0x26, 0x28, 0x25, 0x2E, 0x2D, 0x1F,
        0x23, 0x0C, 0x0F, 0x01, 0x11, 0x20, 0x09, 0x0D, 0x07, 0x10, 0x06,
    ];
    // kVK codes for the digits 1..9 then 0 (HID order).
    const DIGITS: [u16; 10] = [0x12, 0x13, 0x14, 0x15, 0x17, 0x16, 0x1A, 0x1C, 0x19, 0x1D];
    // kVK codes for F1..F12.
    const F1_F12: [u16; 12] = [0x7A, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6D, 0x67, 0x6F];
    // kVK codes for F13..F20 (macOS has no F21..F24).
    const F13_F20: [u16; 8] = [0x69, 0x6B, 0x71, 0x6A, 0x40, 0x4F, 0x50, 0x5A];
    // kVK codes for keypad 1..9 then 0 (HID order).
    const NUMPAD: [u16; 10] = [0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5B, 0x5C, 0x52];

    Some(match usage {
        hid::A..=hid::Z => LETTERS[(usage - hid::A) as usize],
        hid::DIGIT1..=hid::DIGIT0 => DIGITS[(usage - hid::DIGIT1) as usize],
        hid::F1..=hid::F12 => F1_F12[(usage - hid::F1) as usize],
        hid::F13..=0x6F => F13_F20[(usage - hid::F13) as usize],
        hid::NUMPAD1..=hid::NUMPAD0 => NUMPAD[(usage - hid::NUMPAD1) as usize],
        hid::ENTER => 0x24,
        hid::ESCAPE => 0x35,
        hid::BACKSPACE => 0x33,
        hid::TAB => 0x30,
        hid::SPACE => 0x31,
        hid::MINUS => 0x1B,
        hid::EQUAL => 0x18,
        hid::BRACKET_LEFT => 0x21,
        hid::BRACKET_RIGHT => 0x1E,
        hid::BACKSLASH | hid::NON_US_HASH => 0x2A,
        hid::SEMICOLON => 0x29,
        hid::QUOTE => 0x27,
        hid::BACKQUOTE => 0x32,
        hid::COMMA => 0x2B,
        hid::PERIOD => 0x2F,
        hid::SLASH => 0x2C,
        hid::CAPS_LOCK => 0x39,
        // PC-only keys land where Apple keyboards put the equivalents.
        hid::PRINT_SCREEN => 0x69, // F13
        hid::SCROLL_LOCK => 0x6B,  // F14
        hid::PAUSE => 0x71,        // F15
        hid::INSERT => 0x72,       // Help
        hid::HOME => 0x73,
        hid::PAGE_UP => 0x74,
        hid::DELETE => 0x75, // forward delete
        hid::END => 0x77,
        hid::PAGE_DOWN => 0x79,
        hid::ARROW_RIGHT => 0x7C,
        hid::ARROW_LEFT => 0x7B,
        hid::ARROW_DOWN => 0x7D,
        hid::ARROW_UP => 0x7E,
        hid::NUM_LOCK => 0x47, // keypad Clear
        hid::NUMPAD_DIVIDE => 0x4B,
        hid::NUMPAD_MULTIPLY => 0x43,
        hid::NUMPAD_SUBTRACT => 0x4E,
        hid::NUMPAD_ADD => 0x45,
        hid::NUMPAD_ENTER => 0x4C,
        hid::NUMPAD_DECIMAL => 0x41,
        hid::NUMPAD_EQUAL => 0x51,
        hid::NUMPAD_COMMA => 0x5F,
        hid::INTL_BACKSLASH => 0x0A, // ISO section key
        hid::CONTEXT_MENU => 0x6E,
        hid::AUDIO_MUTE => 0x4A,
        hid::AUDIO_VOLUME_UP => 0x48,
        hid::AUDIO_VOLUME_DOWN => 0x49,
        hid::INTL_RO => 0x5E,
        hid::INTL_YEN => 0x5D,
        hid::KANA_MODE | hid::LANG1 => 0x68,
        hid::LANG2 => 0x66,
        hid::CONTROL_LEFT => 0x3B,
        hid::SHIFT_LEFT => 0x38,
        hid::ALT_LEFT => 0x3A,  // Option
        hid::META_LEFT => 0x37, // Command
        hid::CONTROL_RIGHT => 0x3E,
        hid::SHIFT_RIGHT => 0x3C,
        hid::ALT_RIGHT => 0x3D,
        hid::META_RIGHT => 0x36,
        _ => return None,
    })
}

/// HID usage to a Windows virtual-key code (`VK_*`).
pub fn windows_vk(usage: u16) -> Option<u16> {
    // VK codes for letters and digits are their ASCII values.
    Some(match usage {
        hid::A..=hid::Z => 0x41 + (usage - hid::A),
        hid::DIGIT1..=0x26 => 0x31 + (usage - hid::DIGIT1),
        hid::DIGIT0 => 0x30,
        hid::F1..=hid::F12 => 0x70 + (usage - hid::F1),
        hid::F13..=hid::F24 => 0x7C + (usage - hid::F13),
        hid::NUMPAD1..=hid::NUMPAD9 => 0x61 + (usage - hid::NUMPAD1),
        hid::NUMPAD0 => 0x60,
        hid::ENTER | hid::NUMPAD_ENTER => 0x0D,
        hid::ESCAPE => 0x1B,
        hid::BACKSPACE => 0x08,
        hid::TAB => 0x09,
        hid::SPACE => 0x20,
        hid::MINUS => 0xBD,
        hid::EQUAL => 0xBB,
        hid::BRACKET_LEFT => 0xDB,
        hid::BRACKET_RIGHT => 0xDD,
        hid::BACKSLASH | hid::NON_US_HASH => 0xDC,
        hid::SEMICOLON => 0xBA,
        hid::QUOTE => 0xDE,
        hid::BACKQUOTE => 0xC0,
        hid::COMMA => 0xBC,
        hid::PERIOD => 0xBE,
        hid::SLASH => 0xBF,
        hid::CAPS_LOCK => 0x14,
        hid::PRINT_SCREEN => 0x2C,
        hid::SCROLL_LOCK => 0x91,
        hid::PAUSE => 0x13,
        hid::INSERT => 0x2D,
        hid::HOME => 0x24,
        hid::PAGE_UP => 0x21,
        hid::DELETE => 0x2E,
        hid::END => 0x23,
        hid::PAGE_DOWN => 0x22,
        hid::ARROW_RIGHT => 0x27,
        hid::ARROW_LEFT => 0x25,
        hid::ARROW_DOWN => 0x28,
        hid::ARROW_UP => 0x26,
        hid::NUM_LOCK => 0x90,
        hid::NUMPAD_DIVIDE => 0x6F,
        hid::NUMPAD_MULTIPLY => 0x6A,
        hid::NUMPAD_SUBTRACT => 0x6D,
        hid::NUMPAD_ADD => 0x6B,
        hid::NUMPAD_DECIMAL => 0x6E,
        hid::INTL_BACKSLASH => 0xE2,
        hid::CONTEXT_MENU => 0x5D,
        hid::AUDIO_MUTE => 0xAD,
        hid::AUDIO_VOLUME_DOWN => 0xAE,
        hid::AUDIO_VOLUME_UP => 0xAF,
        hid::CONTROL_LEFT => 0xA2,
        hid::SHIFT_LEFT => 0xA0,
        hid::ALT_LEFT => 0xA4,
        hid::META_LEFT => 0x5B,
        hid::CONTROL_RIGHT => 0xA3,
        hid::SHIFT_RIGHT => 0xA1,
        hid::ALT_RIGHT => 0xA5,
        hid::META_RIGHT => 0x5C,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_table_spot_checks() {
        assert_eq!(mac_keycode(hid::A), Some(0x00)); // kVK_ANSI_A
        assert_eq!(mac_keycode(hid::A + 2), Some(0x08)); // C
        assert_eq!(mac_keycode(hid::A + 21), Some(0x09)); // V
        assert_eq!(mac_keycode(hid::Z), Some(0x06));
        assert_eq!(mac_keycode(hid::DIGIT1 + 4), Some(0x17)); // 5
        assert_eq!(mac_keycode(hid::DIGIT0), Some(0x1D));
        assert_eq!(mac_keycode(hid::F1 + 4), Some(0x60)); // F5
        assert_eq!(mac_keycode(hid::F13 + 7), Some(0x5A)); // F20
        assert_eq!(mac_keycode(hid::F13 + 8), None); // F21 does not exist
        assert_eq!(mac_keycode(hid::NUMPAD1 + 6), Some(0x59)); // keypad 7
        assert_eq!(mac_keycode(hid::NUMPAD1 + 7), Some(0x5B)); // keypad 8
        assert_eq!(mac_keycode(hid::META_LEFT), Some(0x37)); // Command
    }

    #[test]
    fn windows_table_spot_checks() {
        assert_eq!(windows_vk(hid::A), Some(b'A' as u16));
        assert_eq!(windows_vk(hid::Z), Some(b'Z' as u16));
        assert_eq!(windows_vk(hid::DIGIT1), Some(b'1' as u16));
        assert_eq!(windows_vk(hid::DIGIT1 + 8), Some(b'9' as u16));
        assert_eq!(windows_vk(hid::DIGIT0), Some(b'0' as u16));
        assert_eq!(windows_vk(hid::F12), Some(0x7B));
        assert_eq!(windows_vk(hid::F24), Some(0x87));
        assert_eq!(windows_vk(hid::NUMPAD9), Some(0x69));
    }

    #[test]
    fn every_common_key_maps_on_both() {
        let common = (hid::A..=hid::CAPS_LOCK)
            .chain(hid::F1..=hid::ARROW_UP)
            .chain(hid::CONTROL_LEFT..=hid::META_RIGHT);
        for usage in common {
            assert!(mac_keycode(usage).is_some(), "mac missing {usage:#x}");
            assert!(windows_vk(usage).is_some(), "windows missing {usage:#x}");
        }
    }
}
