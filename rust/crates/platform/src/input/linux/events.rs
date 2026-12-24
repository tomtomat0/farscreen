//! Turns the steps of `map.rs`, which are in the units of `SendInput`, into what X11 and the
//! portal take: evdev-like buttons, keysyms and whole characters. Pure.

use crate::input::map::{Step, flags};
use farscreen_model::PointerButton;

/// An X11 keysym. The portal uses the same numbers.
pub(crate) type Keysym = u32;

pub(crate) mod keysym {
    pub const SHIFT_L: u32 = 0xffe1;
    pub const ISO_LEVEL3_SHIFT: u32 = 0xfe03;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Event {
    /// Pixels, right and down positive.
    Move {
        dx: i32,
        dy: i32,
    },
    /// 120 is one notch. `v > 0` scrolls up, `h > 0` scrolls right.
    Wheel {
        v: i32,
        h: i32,
    },
    Button {
        button: PointerButton,
        down: bool,
    },
    Key {
        key: Keysym,
        down: bool,
    },
    /// Typed: pressed and let go.
    Char(char),
}

impl Event {
    pub fn is_keyboard(&self) -> bool {
        matches!(self, Self::Key { .. } | Self::Char(_))
    }
}

/// The keysym of the virtual-key codes that `map::key_code` and the modifiers use.
fn key(vk: u16) -> Option<Keysym> {
    Some(match vk {
        0x0d => 0xff0d, // Return
        0x1b => 0xff1b, // Escape
        0x08 => 0xff08, // BackSpace
        0x09 => 0xff09, // Tab
        0x20 => 0x0020, // space
        0x2e => 0xffff, // Delete
        0x26 => 0xff52, // Up
        0x28 => 0xff54, // Down
        0x25 => 0xff51, // Left
        0x27 => 0xff53, // Right
        0x24 => 0xff50, // Home
        0x23 => 0xff57, // End
        0x21 => 0xff55, // Page_Up
        0x22 => 0xff56, // Page_Down
        // XF86AudioPlay is what keyboards send for play and pause.
        0xb3 => 0x1008_ff14,
        0xb0 => 0x1008_ff17, // XF86AudioNext
        0xb1 => 0x1008_ff16, // XF86AudioPrev
        0xaf => 0x1008_ff13, // XF86AudioRaiseVolume
        0xae => 0x1008_ff11, // XF86AudioLowerVolume
        0xad => 0x1008_ff12, // XF86AudioMute
        0x74 => 0xffc2,      // F5
        0x7a => 0xffc8,      // F11
        0xa2 => 0xffe3,      // Control_L
        0xa4 => 0xffe9,      // Alt_L
        0xa0 => keysym::SHIFT_L,
        0x5b => 0xffeb, // Super_L
        _ => return None,
    })
}

pub(crate) fn events(steps: &[Step]) -> Vec<Event> {
    let mut out = Vec::with_capacity(steps.len());
    // The first half of a surrogate pair waits here for the second.
    let mut high = None;
    for step in steps {
        match *step {
            Step::Mouse {
                dx,
                dy,
                data,
                flags: f,
            } => match f {
                flags::MOVE => out.push(Event::Move { dx, dy }),
                flags::WHEEL => out.push(Event::Wheel { v: data, h: 0 }),
                flags::HWHEEL => out.push(Event::Wheel { v: 0, h: data }),
                f => out.extend(button(f)),
            },
            Step::Key { vk, flags: f } => {
                let down = f & flags::KEY_UP == 0;
                out.extend(key(vk).map(|key| Event::Key { key, down }));
            }
            // Pressing and letting go come together; one of them is enough here.
            Step::Unit { up: true, .. } => {}
            Step::Unit { unit, up: false } => {
                let units = [high.take(), Some(unit)];
                if let Some(Ok(c)) = char::decode_utf16(units.into_iter().flatten()).next() {
                    out.push(Event::Char(c));
                } else {
                    high = Some(unit);
                }
            }
        }
    }
    out
}

fn button(f: u32) -> Option<Event> {
    let (button, down) = match f {
        flags::LEFT_DOWN => (PointerButton::Left, true),
        flags::LEFT_UP => (PointerButton::Left, false),
        flags::RIGHT_DOWN => (PointerButton::Right, true),
        flags::RIGHT_UP => (PointerButton::Right, false),
        flags::MIDDLE_DOWN => (PointerButton::Middle, true),
        flags::MIDDLE_UP => (PointerButton::Middle, false),
        _ => return None,
    };
    Some(Event::Button { button, down })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::map::{Action, discrete_action, steps};
    use farscreen_model::{Command, KeyModifier, PointerAction, RemoteKey};

    fn of(action: Action) -> Vec<Event> {
        events(&steps(&action))
    }

    #[test]
    fn every_remote_key_and_modifier_has_a_keysym() {
        use KeyModifier::*;
        for &key in RemoteKey::ALL {
            let command = Command::InputKey {
                key,
                modifiers: Some(vec![Ctrl, Alt, Shift, Meta]),
            };
            let events = of(discrete_action(&command).unwrap());
            assert_eq!(events.len(), 10, "{key}");
            assert_eq!(
                events[0],
                Event::Key {
                    key: 0xffe3,
                    down: true
                }
            );
            assert_eq!(
                events[9],
                Event::Key {
                    key: 0xffe3,
                    down: false
                }
            );
        }
    }

    #[test]
    fn text_becomes_whole_characters_and_line_breaks_become_keys() {
        let enter = |down| Event::Key { key: 0xff0d, down };
        assert_eq!(
            of(Action::Text("aß\n😀".into())),
            [
                Event::Char('a'),
                Event::Char('ß'),
                enter(true),
                enter(false),
                Event::Char('😀'),
            ]
        );
    }

    #[test]
    fn motion_wheel_and_buttons_keep_their_directions() {
        assert_eq!(
            of(Action::Move { dx: 3, dy: -4 }),
            [Event::Move { dx: 3, dy: -4 }]
        );
        assert_eq!(
            of(Action::Wheel { v: -120, h: 7 }),
            [Event::Wheel { v: -120, h: 0 }, Event::Wheel { v: 0, h: 7 }]
        );
        let button = PointerButton::Right;
        let press = |down| Event::Button { button, down };
        assert_eq!(
            of(Action::Button(button, PointerAction::Double)),
            [press(true), press(false), press(true), press(false)]
        );
    }
}
