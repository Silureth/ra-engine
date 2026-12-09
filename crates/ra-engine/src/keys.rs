//! Keyboard translation: winit keys to the Windows virtual-key codes
//! (WM_KEYDOWN/WM_KEYUP) and Windows-1252 characters (WM_CHAR) the game
//! expects.

use winit::keyboard::KeyCode;

/// The Windows virtual-key code of a physical key.
pub fn virtual_key(code: KeyCode) -> Option<i32> {
    use KeyCode::*;
    let vk = match code {
        KeyA => 0x41,
        KeyB => 0x42,
        KeyC => 0x43,
        KeyD => 0x44,
        KeyE => 0x45,
        KeyF => 0x46,
        KeyG => 0x47,
        KeyH => 0x48,
        KeyI => 0x49,
        KeyJ => 0x4A,
        KeyK => 0x4B,
        KeyL => 0x4C,
        KeyM => 0x4D,
        KeyN => 0x4E,
        KeyO => 0x4F,
        KeyP => 0x50,
        KeyQ => 0x51,
        KeyR => 0x52,
        KeyS => 0x53,
        KeyT => 0x54,
        KeyU => 0x55,
        KeyV => 0x56,
        KeyW => 0x57,
        KeyX => 0x58,
        KeyY => 0x59,
        KeyZ => 0x5A,
        Digit0 => 0x30,
        Digit1 => 0x31,
        Digit2 => 0x32,
        Digit3 => 0x33,
        Digit4 => 0x34,
        Digit5 => 0x35,
        Digit6 => 0x36,
        Digit7 => 0x37,
        Digit8 => 0x38,
        Digit9 => 0x39,
        Numpad0 => 0x60,
        Numpad1 => 0x61,
        Numpad2 => 0x62,
        Numpad3 => 0x63,
        Numpad4 => 0x64,
        Numpad5 => 0x65,
        Numpad6 => 0x66,
        Numpad7 => 0x67,
        Numpad8 => 0x68,
        Numpad9 => 0x69,
        NumpadMultiply => 0x6A,
        NumpadAdd => 0x6B,
        NumpadSubtract => 0x6D,
        NumpadDecimal => 0x6E,
        NumpadDivide => 0x6F,
        NumpadEnter | Enter => 0x0D,
        F1 => 0x70,
        F2 => 0x71,
        F3 => 0x72,
        F4 => 0x73,
        F5 => 0x74,
        F6 => 0x75,
        F7 => 0x76,
        F8 => 0x77,
        F9 => 0x78,
        F10 => 0x79,
        F11 => 0x7A,
        F12 => 0x7B,
        Backspace => 0x08,
        Tab => 0x09,
        ShiftLeft | ShiftRight => 0x10,
        ControlLeft | ControlRight => 0x11,
        AltLeft | AltRight => 0x12,
        Pause => 0x13,
        CapsLock => 0x14,
        Escape => 0x1B,
        Space => 0x20,
        PageUp => 0x21,
        PageDown => 0x22,
        End => 0x23,
        Home => 0x24,
        ArrowLeft => 0x25,
        ArrowUp => 0x26,
        ArrowRight => 0x27,
        ArrowDown => 0x28,
        PrintScreen => 0x2C,
        Insert => 0x2D,
        Delete => 0x2E,
        Semicolon => 0xBA,
        Equal => 0xBB,
        Comma => 0xBC,
        Minus => 0xBD,
        Period => 0xBE,
        Slash => 0xBF,
        Backquote => 0xC0,
        BracketLeft => 0xDB,
        Backslash => 0xDC,
        BracketRight => 0xDD,
        Quote => 0xDE,
        _ => return None,
    };
    Some(vk)
}

/// The WM_CHAR a key produces regardless of layout text: Enter,
/// Backspace, Escape and Tab, and Ctrl+letter (control codes 1..=26).
pub fn control_char(vk: i32, ctrl: bool) -> Option<i32> {
    match vk {
        0x0D | 0x08 | 0x1B | 0x09 => Some(vk),
        0x41..=0x5A if ctrl => Some(vk - 0x40),
        _ => None,
    }
}

/// A typed character as the Windows-1252 code the fonts and scripts use.
pub fn cp1252(c: char) -> Option<i32> {
    const HIGH: [u16; 32] = [
        0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x8D,
        0x017D, 0x8F, 0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A,
        0x0153, 0x9D, 0x017E, 0x0178,
    ];
    let u = c as u32;
    match u {
        0x20..=0x7E | 0xA0..=0xFF => Some(u as i32),
        _ => HIGH.iter().position(|&h| h as u32 == u).map(|i| 0x80 + i as i32),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_the_keys_scripts_test_for() {
        assert_eq!(virtual_key(KeyCode::Space), Some(32));
        assert_eq!(virtual_key(KeyCode::ShiftLeft), Some(16));
        assert_eq!(virtual_key(KeyCode::Escape), Some(27));
        assert_eq!(virtual_key(KeyCode::KeyI), Some('I' as i32));
        assert_eq!(virtual_key(KeyCode::F12), Some(123));
        assert_eq!(control_char('A' as i32, true), Some(1));
        assert_eq!(control_char('A' as i32, false), None);
        assert_eq!(control_char(13, false), Some(13));
        assert_eq!(cp1252('é'), Some(0xE9));
        assert_eq!(cp1252('’'), Some(0x92));
        assert_eq!(cp1252('\u{7}'), None);
    }
}
