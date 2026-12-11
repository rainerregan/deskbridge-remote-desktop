//! USB HID keyboard usage IDs (usage page 0x07): the layout-independent
//! "which physical key" codes both ends agree on.

pub const A: u16 = 0x04; // A..Z are 0x04..=0x1D in alphabetical order
pub const Z: u16 = 0x1D;
pub const DIGIT1: u16 = 0x1E; // 1..9 are 0x1E..=0x26, then 0 is 0x27
pub const DIGIT0: u16 = 0x27;
pub const ENTER: u16 = 0x28;
pub const ESCAPE: u16 = 0x29;
pub const BACKSPACE: u16 = 0x2A;
pub const TAB: u16 = 0x2B;
pub const SPACE: u16 = 0x2C;
pub const MINUS: u16 = 0x2D;
pub const EQUAL: u16 = 0x2E;
pub const BRACKET_LEFT: u16 = 0x2F;
pub const BRACKET_RIGHT: u16 = 0x30;
pub const BACKSLASH: u16 = 0x31;
pub const NON_US_HASH: u16 = 0x32;
pub const SEMICOLON: u16 = 0x33;
pub const QUOTE: u16 = 0x34;
pub const BACKQUOTE: u16 = 0x35;
pub const COMMA: u16 = 0x36;
pub const PERIOD: u16 = 0x37;
pub const SLASH: u16 = 0x38;
pub const CAPS_LOCK: u16 = 0x39;
pub const F1: u16 = 0x3A; // F1..F12 are 0x3A..=0x45
pub const F12: u16 = 0x45;
pub const PRINT_SCREEN: u16 = 0x46;
pub const SCROLL_LOCK: u16 = 0x47;
pub const PAUSE: u16 = 0x48;
pub const INSERT: u16 = 0x49;
pub const HOME: u16 = 0x4A;
pub const PAGE_UP: u16 = 0x4B;
pub const DELETE: u16 = 0x4C;
pub const END: u16 = 0x4D;
pub const PAGE_DOWN: u16 = 0x4E;
pub const ARROW_RIGHT: u16 = 0x4F;
pub const ARROW_LEFT: u16 = 0x50;
pub const ARROW_DOWN: u16 = 0x51;
pub const ARROW_UP: u16 = 0x52;
pub const NUM_LOCK: u16 = 0x53;
pub const NUMPAD_DIVIDE: u16 = 0x54;
pub const NUMPAD_MULTIPLY: u16 = 0x55;
pub const NUMPAD_SUBTRACT: u16 = 0x56;
pub const NUMPAD_ADD: u16 = 0x57;
pub const NUMPAD_ENTER: u16 = 0x58;
pub const NUMPAD1: u16 = 0x59; // Numpad 1..9 are 0x59..=0x61, then 0 is 0x62
pub const NUMPAD9: u16 = 0x61;
pub const NUMPAD0: u16 = 0x62;
pub const NUMPAD_DECIMAL: u16 = 0x63;
pub const INTL_BACKSLASH: u16 = 0x64;
pub const CONTEXT_MENU: u16 = 0x65;
pub const NUMPAD_EQUAL: u16 = 0x67;
pub const F13: u16 = 0x68; // F13..F24 are 0x68..=0x73
pub const F24: u16 = 0x73;
pub const AUDIO_MUTE: u16 = 0x7F;
pub const AUDIO_VOLUME_UP: u16 = 0x80;
pub const AUDIO_VOLUME_DOWN: u16 = 0x81;
pub const NUMPAD_COMMA: u16 = 0x85;
pub const INTL_RO: u16 = 0x87;
pub const KANA_MODE: u16 = 0x88;
pub const INTL_YEN: u16 = 0x89;
pub const LANG1: u16 = 0x90;
pub const LANG2: u16 = 0x91;
pub const CONTROL_LEFT: u16 = 0xE0;
pub const SHIFT_LEFT: u16 = 0xE1;
pub const ALT_LEFT: u16 = 0xE2;
pub const META_LEFT: u16 = 0xE3; // Windows key / Command key
pub const CONTROL_RIGHT: u16 = 0xE4;
pub const SHIFT_RIGHT: u16 = 0xE5;
pub const ALT_RIGHT: u16 = 0xE6;
pub const META_RIGHT: u16 = 0xE7;
