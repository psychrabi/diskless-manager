//! Types and points on the client through the kernel's virtual input device,
//! which every desktop and the sign-in screen treat like a real one.

use anyhow::{Context, Result};
use evdev::uinput::VirtualDevice;
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, EventType, InputEvent, KeyCode, RelativeAxisCode,
    UinputAbsSetup,
};
use std::collections::BTreeSet;

const POINTER_RANGE: i32 = 65535;
const BUTTONS: [KeyCode; 3] = [KeyCode::BTN_LEFT, KeyCode::BTN_MIDDLE, KeyCode::BTN_RIGHT];
/// Bits 3 to 6 of a VNC button mask are wheel up, down, left and right.
const WHEEL: [(RelativeAxisCode, i32); 4] = [
    (RelativeAxisCode::REL_WHEEL, 1),
    (RelativeAxisCode::REL_WHEEL, -1),
    (RelativeAxisCode::REL_HWHEEL, -1),
    (RelativeAxisCode::REL_HWHEEL, 1),
];

/// One viewer's keyboard and mouse. Dropping it releases everything held.
pub struct Input {
    keyboard: VirtualDevice,
    pointer: VirtualDevice,
    held: BTreeSet<u16>,
    buttons: u8,
}

impl Input {
    pub fn new() -> Result<Self> {
        let _ = std::process::Command::new("modprobe")
            .arg("uinput")
            .status();
        let context = "could not create a virtual keyboard and mouse";
        let keys: AttributeSet<KeyCode> = (1..=248).map(KeyCode).collect();
        let keyboard = VirtualDevice::builder()
            .context(context)?
            .name("Diskless Client keyboard")
            .with_keys(&keys)?
            .build()
            .context(context)?;
        let axis = |code| UinputAbsSetup::new(code, AbsInfo::new(0, 0, POINTER_RANGE, 0, 0, 0));
        let pointer = VirtualDevice::builder()
            .context(context)?
            .name("Diskless Client pointer")
            .with_keys(&BUTTONS.into_iter().collect::<AttributeSet<_>>())?
            .with_absolute_axis(&axis(AbsoluteAxisCode::ABS_X))?
            .with_absolute_axis(&axis(AbsoluteAxisCode::ABS_Y))?
            .with_relative_axes(
                &WHEEL
                    .into_iter()
                    .map(|(code, _)| code)
                    .collect::<AttributeSet<_>>(),
            )?
            .build()
            .context(context)?;
        // The desktop needs a moment to notice a new keyboard and mouse.
        std::thread::sleep(std::time::Duration::from_millis(300));
        Ok(Self {
            keyboard,
            pointer,
            held: BTreeSet::new(),
            buttons: 0,
        })
    }

    /// Move to `position` on a screen of `size` and apply the button mask.
    pub fn point(&mut self, position: (u16, u16), size: (u32, u32), buttons: u8) -> Result<()> {
        let scale = |value: u16, size: u32| {
            let last = size.saturating_sub(1).max(1);
            (u32::from(value).min(last) as i64 * i64::from(POINTER_RANGE) / i64::from(last)) as i32
        };
        let absolute = EventType::ABSOLUTE.0;
        let mut events = vec![
            InputEvent::new(
                absolute,
                AbsoluteAxisCode::ABS_X.0,
                scale(position.0, size.0),
            ),
            InputEvent::new(
                absolute,
                AbsoluteAxisCode::ABS_Y.0,
                scale(position.1, size.1),
            ),
        ];
        let changed = buttons ^ self.buttons;
        for (bit, button) in BUTTONS.iter().enumerate() {
            if changed & (1 << bit) != 0 {
                let down = i32::from(buttons & (1 << bit) != 0);
                events.push(InputEvent::new(EventType::KEY.0, button.0, down));
            }
        }
        for (index, (axis, step)) in WHEEL.iter().enumerate() {
            let bit = 1 << (index + 3);
            if changed & buttons & bit != 0 {
                events.push(InputEvent::new(EventType::RELATIVE.0, axis.0, *step));
            }
        }
        self.buttons = buttons;
        self.pointer.emit(&events)?;
        Ok(())
    }

    pub fn key(&mut self, code: u16, down: bool) -> Result<()> {
        if down {
            self.held.insert(code);
        } else {
            self.held.remove(&code);
        }
        self.keyboard
            .emit(&[InputEvent::new(EventType::KEY.0, code, i32::from(down))])?;
        Ok(())
    }

    /// Type a character the viewer sent without saying which key it was, as
    /// on-screen keyboards do. Shift is pressed for the key when needed.
    pub fn character(&mut self, keysym: u32, down: bool) -> Result<()> {
        let Some((code, shift)) = key_for_character(keysym) else {
            return Ok(());
        };
        let left_shift = KeyCode::KEY_LEFTSHIFT.0;
        let add_shift = shift && down && !self.held.contains(&left_shift);
        if add_shift {
            self.key(left_shift, true)?;
        }
        self.key(code, down)?;
        if add_shift {
            self.key(left_shift, false)?;
        }
        Ok(())
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        for code in std::mem::take(&mut self.held) {
            let _ = self.key(code, false);
        }
        let _ = self.point_release();
    }
}

impl Input {
    fn point_release(&mut self) -> Result<()> {
        let events: Vec<_> = BUTTONS
            .iter()
            .map(|button| InputEvent::new(EventType::KEY.0, button.0, 0))
            .collect();
        self.pointer.emit(&events)?;
        Ok(())
    }
}

/// The Linux key for a PC scan code, as viewers send it: extended keys have the
/// high bit set. This identifies the physical key, so the client's own keyboard
/// layout applies.
pub fn key_for_scan_code(code: u32) -> Option<u16> {
    let code = u16::try_from(code).ok()?;
    Some(match code {
        // Linux numbered its keys after these scan codes.
        1..=83 | 86..=88 => code,
        0x70 => KeyCode::KEY_KATAKANAHIRAGANA.0,
        0x73 => KeyCode::KEY_RO.0,
        0x79 => KeyCode::KEY_HENKAN.0,
        0x7b => KeyCode::KEY_MUHENKAN.0,
        0x7d => KeyCode::KEY_YEN.0,
        0x9c => KeyCode::KEY_KPENTER.0,
        0x9d => KeyCode::KEY_RIGHTCTRL.0,
        0xa0 => KeyCode::KEY_MUTE.0,
        0xae => KeyCode::KEY_VOLUMEDOWN.0,
        0xb0 => KeyCode::KEY_VOLUMEUP.0,
        0xb5 => KeyCode::KEY_KPSLASH.0,
        0xb7 => KeyCode::KEY_SYSRQ.0,
        0xb8 => KeyCode::KEY_RIGHTALT.0,
        0xc6 => KeyCode::KEY_PAUSE.0,
        0xc7 => KeyCode::KEY_HOME.0,
        0xc8 => KeyCode::KEY_UP.0,
        0xc9 => KeyCode::KEY_PAGEUP.0,
        0xcb => KeyCode::KEY_LEFT.0,
        0xcd => KeyCode::KEY_RIGHT.0,
        0xcf => KeyCode::KEY_END.0,
        0xd0 => KeyCode::KEY_DOWN.0,
        0xd1 => KeyCode::KEY_PAGEDOWN.0,
        0xd2 => KeyCode::KEY_INSERT.0,
        0xd3 => KeyCode::KEY_DELETE.0,
        0xdb => KeyCode::KEY_LEFTMETA.0,
        0xdc => KeyCode::KEY_RIGHTMETA.0,
        0xdd => KeyCode::KEY_COMPOSE.0,
        _ => return None,
    })
}

/// The key and shift state that type an X11 keysym on a US keyboard.
fn key_for_character(keysym: u32) -> Option<(u16, bool)> {
    const ROWS: [(u16, &str, &str); 4] = [
        (2, "1234567890-=", "!@#$%^&*()_+"),
        (16, "qwertyuiop[]", "QWERTYUIOP{}"),
        (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
        (43, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
    ];
    let special = match keysym {
        0x20 => KeyCode::KEY_SPACE,
        0xff08 => KeyCode::KEY_BACKSPACE,
        0xff09 => KeyCode::KEY_TAB,
        0xff0d => KeyCode::KEY_ENTER,
        0xff1b => KeyCode::KEY_ESC,
        0xff50 => KeyCode::KEY_HOME,
        0xff51 => KeyCode::KEY_LEFT,
        0xff52 => KeyCode::KEY_UP,
        0xff53 => KeyCode::KEY_RIGHT,
        0xff54 => KeyCode::KEY_DOWN,
        0xff55 => KeyCode::KEY_PAGEUP,
        0xff56 => KeyCode::KEY_PAGEDOWN,
        0xff57 => KeyCode::KEY_END,
        0xffe1 => KeyCode::KEY_LEFTSHIFT,
        0xffe3 => KeyCode::KEY_LEFTCTRL,
        0xffe9 => KeyCode::KEY_LEFTALT,
        0xffeb => KeyCode::KEY_LEFTMETA,
        0xffff => KeyCode::KEY_DELETE,
        _ => {
            let character = char::from_u32(keysym).filter(char::is_ascii)?;
            return ROWS.iter().find_map(|(first, plain, shifted)| {
                let place = |row: &str| row.find(character).map(|index| first + index as u16);
                place(plain)
                    .map(|code| (code, false))
                    .or_else(|| place(shifted).map(|code| (code, true)))
            });
        }
    };
    Some((special.0, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_codes_name_the_physical_key() {
        for (code, key) in [
            (0x1e, KeyCode::KEY_A),
            (0x3b, KeyCode::KEY_F1),
            (0x58, KeyCode::KEY_F12),
            (0x9d, KeyCode::KEY_RIGHTCTRL),
            (0xd3, KeyCode::KEY_DELETE),
        ] {
            assert_eq!(key_for_scan_code(code), Some(key.0), "{code:#x}");
        }
        for code in [0, 0x54, 0xff, 0x1_001e] {
            assert_eq!(key_for_scan_code(code), None, "{code:#x}");
        }
    }

    #[test]
    fn characters_without_a_key_are_typed_on_a_us_layout() {
        for (character, key, shift) in [
            ('a', KeyCode::KEY_A, false),
            ('Z', KeyCode::KEY_Z, true),
            ('0', KeyCode::KEY_0, false),
            ('?', KeyCode::KEY_SLASH, true),
            ('~', KeyCode::KEY_GRAVE, true),
            ('|', KeyCode::KEY_BACKSLASH, true),
            ('}', KeyCode::KEY_RIGHTBRACE, true),
        ] {
            assert_eq!(
                key_for_character(character.into()),
                Some((key.0, shift)),
                "{character}"
            );
        }
        assert_eq!(key_for_character('é'.into()), None);
    }
}
