//! The real sink: `SendInput`. Never used by tests.

use super::map::Step;
use super::worker::Sink;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MOUSE_EVENT_FLAGS, MOUSEINPUT, MapVirtualKeyW, SendInput,
    VIRTUAL_KEY,
};

/// Long texts go out in parts.
const CHUNK: usize = 200;

pub(crate) struct SendInputSink;

impl Sink for SendInputSink {
    fn send(&self, steps: &[Step]) -> usize {
        let inputs: Vec<INPUT> = steps.iter().map(to_input).collect();
        let size = size_of::<INPUT>() as i32;
        let mut sent = 0;
        for part in inputs.chunks(CHUNK) {
            // SAFETY: `part` is a slice of initialised INPUT structures of the given size.
            let n = unsafe { SendInput(part, size) } as usize;
            sent += n;
            if n < part.len() {
                break;
            }
        }
        sent
    }
}

fn to_input(step: &Step) -> INPUT {
    match *step {
        Step::Mouse {
            dx,
            dy,
            data,
            flags,
        } => INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    // Wheel deltas are signed; the field is the same 32 bits.
                    mouseData: data as u32,
                    dwFlags: MOUSE_EVENT_FLAGS(flags),
                    ..Default::default()
                },
            },
        },
        Step::Key { vk, flags } => {
            // SAFETY: a pure lookup in the keyboard layout.
            let scan = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) } as u16;
            keyboard(vk, scan, KEYBD_EVENT_FLAGS(flags))
        }
        Step::Unit { unit, up } => {
            let flags = if up {
                KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
            } else {
                KEYEVENTF_UNICODE
            };
            keyboard(0, unit, flags)
        }
    }
}

fn keyboard(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}
