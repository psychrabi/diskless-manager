//! Types and points on the visible desktop.

use super::desktop::VisibleDesktop;
use anyhow::Result;
use std::collections::BTreeSet;
use std::ptr::null_mut;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, GetKeyboardLayout, MapVirtualKeyExW, SendInput, VkKeyScanExW, INPUT, INPUT_0,
    INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_WHEEL, MOUSEINPUT, VK_CAPITAL, VK_PAUSE, VK_SHIFT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, SM_SWAPBUTTON,
};

/// Set in the scan code of keys that PC keyboards send with an E0 prefix.
const EXTENDED: u16 = 0x80;
const PAUSE: u16 = 0xc6;
const WHEEL_STEP: i32 = 120;
/// Left, middle and right button: pressed and released.
const BUTTONS: [(u32, u32); 3] = [
    (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
    (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
];
/// Bits 3 to 6 of a VNC button mask are wheel up, down, left and right.
const WHEEL: [(u32, i32); 4] = [
    (MOUSEEVENTF_WHEEL, WHEEL_STEP),
    (MOUSEEVENTF_WHEEL, -WHEEL_STEP),
    (MOUSEEVENTF_HWHEEL, -WHEEL_STEP),
    (MOUSEEVENTF_HWHEEL, WHEEL_STEP),
];
/// Control, Alt and the Windows keys, left and right.
const SHORTCUT_KEYS: [u16; 6] = [0x1d, 0x9d, 0x38, 0xb8, 0xdb, 0xdc];
const SHIFT_KEYS: [u16; 2] = [0x2a, 0x36];

/// One viewer's keyboard and mouse. Dropping it releases everything held.
pub struct Input {
    desktop: VisibleDesktop,
    held: BTreeSet<u16>,
    buttons: u8,
}

impl Input {
    pub fn new() -> Result<Self> {
        Ok(Self {
            desktop: VisibleDesktop::new(),
            held: BTreeSet::new(),
            buttons: 0,
        })
    }

    /// Windows refuses input for a moment while it switches desktops. Losing
    /// that input is better than disconnecting the viewer.
    fn send(&mut self, events: &[INPUT]) {
        if self.desktop.follow().is_ok() {
            // SAFETY: the pointer and count describe `events`.
            unsafe {
                SendInput(
                    events.len() as u32,
                    events.as_ptr(),
                    size_of::<INPUT>() as i32,
                )
            };
        }
    }

    /// Move to `position` on a screen of `size` and apply the button mask.
    pub fn point(&mut self, position: (u16, u16), size: (u32, u32), buttons: u8) -> Result<()> {
        // SAFETY: plain query.
        let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
        let mut events = vec![mouse(
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
            (absolute(position.0, size.0), absolute(position.1, size.1)),
            0,
        )];
        let changed = buttons ^ self.buttons;
        for bit in 0..BUTTONS.len() {
            if changed & (1 << bit) != 0 {
                // The viewer means the main button, wherever the user has it.
                let button = if swapped { 2 - bit } else { bit };
                let (down, up) = BUTTONS[button];
                let pressed = buttons & (1 << bit) != 0;
                events.push(mouse(if pressed { down } else { up }, (0, 0), 0));
            }
        }
        for (index, (wheel, step)) in WHEEL.into_iter().enumerate() {
            if changed & buttons & (1 << (index + 3)) != 0 {
                events.push(mouse(wheel, (0, 0), step));
            }
        }
        self.buttons = buttons;
        self.send(&events);
        Ok(())
    }

    pub fn key(&mut self, code: u16, down: bool) -> Result<()> {
        if down {
            self.held.insert(code);
        } else {
            self.held.remove(&code);
        }
        let event = if code == PAUSE {
            keyboard(VK_PAUSE, 0, 0, down)
        } else {
            let extended = if code & EXTENDED != 0 {
                KEYEVENTF_EXTENDEDKEY
            } else {
                0
            };
            keyboard(0, code & !EXTENDED, KEYEVENTF_SCANCODE | extended, down)
        };
        self.send(&[event]);
        Ok(())
    }

    /// Type a character the viewer sent without saying which key it was, as
    /// on-screen keyboards do.
    pub fn character(&mut self, keysym: u32, down: bool) -> Result<()> {
        if let Some(code) = key_for_keysym(keysym) {
            return self.key(code, down);
        }
        let Some(character) = character_for_keysym(keysym) else {
            return Ok(());
        };
        let mut units = [0; 2];
        let units = character.encode_utf16(&mut units);
        if let [unit] = &*units {
            if let Some(events) = self.layout_key(*unit, down) {
                self.send(&events);
                return Ok(());
            }
        }
        let events: Vec<_> = units
            .iter()
            .map(|unit| keyboard(0, *unit, KEYEVENTF_UNICODE, down))
            .collect();
        self.send(&events);
        Ok(())
    }

    /// The key that types `unit` on the user's keyboard layout. Shortcuts need
    /// it, and PowerShell ignores characters that come without a key.
    fn layout_key(&self, unit: u16, down: bool) -> Option<Vec<INPUT>> {
        // SAFETY: plain queries; without a window Windows uses our own layout.
        let (found, scan, capitals) = unsafe {
            let thread = GetWindowThreadProcessId(GetForegroundWindow(), null_mut());
            let layout = GetKeyboardLayout(thread);
            let found = VkKeyScanExW(unit, layout);
            let scan = MapVirtualKeyExW(found as u32 & 0xff, MAPVK_VK_TO_VSC, layout);
            (found, scan as u16, GetKeyState(VK_CAPITAL.into()) & 1 != 0)
        };
        if found == -1 {
            return None;
        }
        let key = keyboard(found as u16 & 0xff, scan, 0, down);
        if SHORTCUT_KEYS.iter().any(|held| self.held.contains(held)) {
            return Some(vec![key]);
        }
        let shift = match found >> 8 {
            // Caps Lock turns Shift around for letters.
            state @ (0 | 1) => (state == 1) != (capitals && is_letter_key(found as u16 & 0xff)),
            _ => return None,
        };
        let shift_held = SHIFT_KEYS.iter().any(|held| self.held.contains(held));
        match (shift, shift_held) {
            (false, true) => None,
            (true, false) if down => Some(vec![
                keyboard(VK_SHIFT, 0, 0, true),
                key,
                keyboard(VK_SHIFT, 0, 0, false),
            ]),
            _ => Some(vec![key]),
        }
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        for code in std::mem::take(&mut self.held) {
            let _ = self.key(code, false);
        }
        let held: Vec<_> = (0..BUTTONS.len())
            .filter(|bit| self.buttons & (1 << bit) != 0)
            // Released on both sides, as the user may have swapped them since.
            .flat_map(|bit| [BUTTONS[bit].1, BUTTONS[2 - bit].1])
            .map(|release| mouse(release, (0, 0), 0))
            .collect();
        if !held.is_empty() {
            self.send(&held);
        }
    }
}

fn is_letter_key(key: u16) -> bool {
    (u16::from(b'A')..=u16::from(b'Z')).contains(&key)
}

fn mouse(flags: u32, (dx, dy): (i32, i32), wheel: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: wheel as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn keyboard(key: u16, scan: u16, flags: u32, down: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                wScan: scan,
                dwFlags: flags | if down { 0 } else { KEYEVENTF_KEYUP },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// Windows divides each side of the main monitor into 65536 steps and rounds
/// down, so rounding up here lands on exactly the pixel meant.
fn absolute(value: u16, size: u32) -> i32 {
    let size = size.max(1);
    let value = u32::from(value).min(size - 1);
    (value * 65536).div_ceil(size) as i32
}

/// The key for a PC scan code, as viewers send it: extended keys have the high
/// bit set. This is also how [`Input::key`] names keys.
pub fn key_for_scan_code(code: u32) -> Option<u16> {
    u16::try_from(code)
        .ok()
        .filter(|code| (1..=0xff).contains(code) && code & !EXTENDED != 0)
}

/// The key for an X11 keysym that is not a character.
fn key_for_keysym(keysym: u32) -> Option<u16> {
    Some(match keysym {
        0xff08 => 0x0e,
        0xff09 => 0x0f,
        0xff0d => 0x1c,
        0xff1b => 0x01,
        0xff50 => 0xc7,
        0xff51 => 0xcb,
        0xff52 => 0xc8,
        0xff53 => 0xcd,
        0xff54 => 0xd0,
        0xff55 => 0xc9,
        0xff56 => 0xd1,
        0xff57 => 0xcf,
        0xff63 => 0xd2,
        0xffbe..=0xffc7 => (keysym - 0xffbe) as u16 + 0x3b,
        0xffc8 => 0x57,
        0xffc9 => 0x58,
        0xffe1 => 0x2a,
        0xffe2 => 0x36,
        0xffe3 => 0x1d,
        0xffe4 => 0x9d,
        0xffe9 => 0x38,
        0xffea => 0xb8,
        0xffeb => 0xdb,
        0xffff => 0xd3,
        _ => return None,
    })
}

/// X11 keysyms are Latin-1 characters, or Unicode with a marker bit.
fn character_for_keysym(keysym: u32) -> Option<char> {
    match keysym {
        0x20..=0x7e | 0xa0..=0xff => char::from_u32(keysym),
        0x0100_0000..=0x0110_ffff => char::from_u32(keysym - 0x0100_0000),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pixel_is_reachable() {
        for size in [1, 800, 1080, 1366, 1920, 3840] {
            for value in 0..size {
                let step = i64::from(absolute(value as u16, size));
                assert_eq!(step * i64::from(size) / 65536, i64::from(value));
            }
        }
        // A viewer may point outside a screen that just became smaller.
        assert_eq!(absolute(5000, 1920), absolute(1919, 1920));
    }

    #[test]
    fn scan_codes_are_single_keys() {
        assert_eq!(key_for_scan_code(0x1e), Some(0x1e));
        assert_eq!(key_for_scan_code(0xd3), Some(0xd3));
        for code in [0, 0x80, 0x1_001e] {
            assert_eq!(key_for_scan_code(code), None, "{code:#x}");
        }
    }

    #[test]
    fn keysyms_are_keys_or_characters() {
        assert_eq!(key_for_keysym(0xffbe), Some(0x3b));
        assert_eq!(key_for_keysym(0xffc7), Some(0x44));
        assert_eq!(character_for_keysym('é'.into()), Some('é'));
        assert_eq!(character_for_keysym(0x0100_20ac), Some('€'));
        assert_eq!(character_for_keysym(0xff0d), None);
    }
}
