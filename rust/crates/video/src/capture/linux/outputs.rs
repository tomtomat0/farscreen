//! Asks the Wayland compositor how a monitor is turned.
//!
//! The portal for wlroots tells that with every picture, but not yet with the one that it gives away too
//! early (see `Unfinished` in `pipewire.rs`). It does say where the monitor is, and the compositor knows the
//! rest. The few requests are written by hand, on a connection of their own.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A compositor answers within milliseconds, and a picture waits for this.
const LIMIT: Duration = Duration::from_millis(300);

const OUTPUT: &str = "wl_output";
/// Only this one knows places on the desktop: with wlroots the output itself says that it is at 0, 0.
const PLACES: &str = "zxdg_output_manager_v1";

// Objects.
const DISPLAY: u32 = 1;
const REGISTRY: u32 = 2;
const LISTED: u32 = 3;
const MANAGER: u32 = 4;
// Requests.
const DISPLAY_SYNC: u16 = 0;
const DISPLAY_GET_REGISTRY: u16 = 1;
const REGISTRY_BIND: u16 = 0;
const GET_XDG_OUTPUT: u16 = 1;
// Events.
const DISPLAY_ERROR: u16 = 0;
const REGISTRY_GLOBAL: u16 = 0;
const OUTPUT_GEOMETRY: u16 = 0;
const LOGICAL_POSITION: u16 = 0;

/// The `wl_output.transform` of the monitor whose upper left corner is here on the desktop. None if there is
/// no such monitor or if the compositor does not tell.
pub(super) fn transform_at(place: (i32, i32)) -> Option<u32> {
    #[cfg(test)]
    let socket = tests::SOCKET.lock().clone().or_else(socket);
    #[cfg(not(test))]
    let socket = socket();
    let monitors = ask(&socket?).inspect_err(
        |err| tracing::debug!(%err, "the compositor does not say how the screen is turned"),
    );
    let monitors = monitors.ok()?;
    let found = monitors.iter().find(|m| m.place == Some(place));
    found.and_then(|m| m.transform)
}

fn socket() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let name = set("WAYLAND_DISPLAY").unwrap_or_else(|| "wayland-0".into());
    // An absolute name replaces the folder.
    Some(PathBuf::from(set("XDG_RUNTIME_DIR").unwrap_or_default()).join(name))
}

#[derive(Default)]
struct Monitor {
    place: Option<(i32, i32)>,
    transform: Option<u32>,
}

fn ask(socket: &Path) -> io::Result<Vec<Monitor>> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(LIMIT))?;
    stream.set_write_timeout(Some(LIMIT))?;
    send(
        &mut stream,
        DISPLAY,
        DISPLAY_GET_REGISTRY,
        &[number(REGISTRY)],
    )?;
    send(&mut stream, DISPLAY, DISPLAY_SYNC, &[number(LISTED)])?;
    let (mut outputs, mut manager) = (Vec::new(), None);
    loop {
        let (object, event, body) = receive(&mut stream)?;
        if (object, event) == (REGISTRY, REGISTRY_GLOBAL) {
            let name = word(&body, 0)?;
            match text(&body, 4)? {
                (kind, _) if kind == OUTPUT.as_bytes() => outputs.push(name),
                (kind, _) if kind == PLACES.as_bytes() => manager = Some(name),
                _ => {}
            }
        } else if object == LISTED {
            break;
        }
    }
    let manager = manager.ok_or(io::ErrorKind::Unsupported)?;
    let mut bind = |name, kind, id| {
        let body = [number(name), string(kind), number(1), number(id)];
        send(&mut stream, REGISTRY, REGISTRY_BIND, &body)
    };
    // Each output has the next number, and then all their places follow in the same order.
    let count = outputs.len() as u32;
    let first = MANAGER + 1;
    bind(manager, PLACES, MANAGER)?;
    for (name, id) in outputs.iter().zip(first..) {
        bind(*name, OUTPUT, id)?;
    }
    for output in first..first + count {
        let body = [number(output + count), number(output)];
        send(&mut stream, MANAGER, GET_XDG_OUTPUT, &body)?;
    }
    let done = first + 2 * count;
    send(&mut stream, DISPLAY, DISPLAY_SYNC, &[number(done)])?;
    let mut monitors: Vec<_> = outputs.iter().map(|_| Monitor::default()).collect();
    loop {
        let (object, event, body) = receive(&mut stream)?;
        if object == done {
            return Ok(monitors);
        }
        let Some(index) = object.checked_sub(first).filter(|n| *n < 2 * count) else {
            continue;
        };
        let monitor = &mut monitors[(index % count) as usize];
        if index < count && event == OUTPUT_GEOMETRY {
            // After its place, its size, the kind of its pixels, its maker and its model.
            let (_, model) = text(&body, 20)?;
            let (_, transform) = text(&body, model)?;
            monitor.transform = Some(word(&body, transform)?);
        } else if index >= count && event == LOGICAL_POSITION {
            monitor.place = Some((word(&body, 0)? as i32, word(&body, 4)? as i32));
        }
    }
}

fn number(n: u32) -> Vec<u8> {
    n.to_ne_bytes().to_vec()
}

/// With its length and a zero at the end, filled up to whole words.
fn string(text: &str) -> Vec<u8> {
    let mut all = number(text.len() as u32 + 1);
    all.extend(text.as_bytes());
    all.push(0);
    all.resize(all.len().next_multiple_of(4), 0);
    all
}

fn word(body: &[u8], at: usize) -> io::Result<u32> {
    let word = body.get(at..).and_then(|rest| rest.first_chunk());
    Ok(u32::from_ne_bytes(*word.ok_or(io::ErrorKind::InvalidData)?))
}

/// The text at this place, and where the next thing begins.
fn text(body: &[u8], at: usize) -> io::Result<(&[u8], usize)> {
    let length = word(body, at)? as usize;
    let text = body.get(at + 4..).and_then(|rest| rest.get(..length));
    let text = text.ok_or(io::ErrorKind::InvalidData)?;
    let next = at + 4 + length.next_multiple_of(4);
    Ok((text.strip_suffix(&[0]).unwrap_or_default(), next))
}

fn send(stream: &mut UnixStream, object: u32, request: u16, body: &[Vec<u8>]) -> io::Result<()> {
    let body = body.concat();
    let size = (body.len() as u32 + 8) << 16;
    let head = [number(object), number(size | u32::from(request))].concat();
    stream.write_all(&[head, body].concat())
}

/// The next event. One that says that we did something wrong is an error.
fn receive(stream: &mut UnixStream) -> io::Result<(u32, u16, Vec<u8>)> {
    let mut head = [0; 8];
    stream.read_exact(&mut head)?;
    let (object, rest) = (word(&head, 0)?, word(&head, 4)?);
    let size = (rest >> 16) as usize;
    let mut body = vec![0; size.checked_sub(8).ok_or(io::ErrorKind::InvalidData)?];
    stream.read_exact(&mut body)?;
    match (object, rest as u16) {
        (DISPLAY, DISPLAY_ERROR) => Err(io::ErrorKind::InvalidData.into()),
        (object, event) => Ok((object, event, body)),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU32, Ordering};

    use parking_lot::Mutex;

    use super::*;

    /// The compositor of the test that runs, in place of the real one.
    pub static SOCKET: Mutex<Option<PathBuf>> = Mutex::new(None);

    /// Where a monitor is and how it is turned.
    type Screen = (i32, i32, u32);

    /// A compositor with these monitors, for as many connections as somebody makes. With wlroots every
    /// output says of itself that it is at 0, 0.
    pub fn compositor(screens: &'static [Screen], tells_places: bool) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("farscreen-outputs-{}-{number}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                let _ = serve(stream, screens, tells_places);
            }
        });
        path
    }

    fn serve(mut stream: UnixStream, screens: &[Screen], tells_places: bool) -> io::Result<()> {
        // What each object of the client stands for.
        let mut objects = std::collections::HashMap::new();
        loop {
            let mut head = [0; 8];
            stream.read_exact(&mut head)?;
            let (object, rest) = (word(&head, 0)?, word(&head, 4)?);
            let mut body = vec![0; (rest >> 16) as usize - 8];
            stream.read_exact(&mut body)?;
            match (object, rest as u16) {
                (DISPLAY, DISPLAY_GET_REGISTRY) => {
                    let registry = word(&body, 0)?;
                    let places = tells_places.then_some(PLACES);
                    let others = ["wl_compositor", "wl_output_of_another_kind"];
                    let globals = others.into_iter().chain(places);
                    let globals = globals.chain(screens.iter().map(|_| OUTPUT));
                    // The outputs have the last numbers.
                    for (name, kind) in globals.enumerate() {
                        let name = name as u32 + 10;
                        let body = [number(name), string(kind), number(4)];
                        send(&mut stream, registry, REGISTRY_GLOBAL, &body)?;
                    }
                }
                (DISPLAY, DISPLAY_SYNC) => send(&mut stream, word(&body, 0)?, 0, &[number(0)])?,
                (REGISTRY, REGISTRY_BIND) => {
                    let name = word(&body, 0)?;
                    let (kind, next) = text(&body, 4)?;
                    let id = word(&body, next + 4)?;
                    // As libwayland wants it.
                    assert_eq!(id as usize, MANAGER as usize + objects.len());
                    let screen = (name as usize).wrapping_sub(12 + usize::from(tells_places));
                    objects.insert(id, screen);
                    if kind == OUTPUT.as_bytes() {
                        let (.., transform) = screens[screen];
                        let size = [number(0), number(0), number(500), number(300), number(0)];
                        let names = [string("Maker"), string("Model 1"), number(transform)];
                        let body = [size.concat(), names.concat()];
                        send(&mut stream, id, OUTPUT_GEOMETRY, &body)?;
                        // Its mode.
                        send(&mut stream, id, 1, &[1, 1280, 720, 60000].map(number))?;
                    }
                }
                (MANAGER, GET_XDG_OUTPUT) => {
                    let (id, output) = (word(&body, 0)?, word(&body, 4)?);
                    assert_eq!(id as usize, MANAGER as usize + objects.len());
                    let (x, y, _) = screens[objects[&output]];
                    objects.insert(id, 0);
                    let place = [number(x as u32), number(y as u32)];
                    send(&mut stream, id, LOGICAL_POSITION, &place)?;
                    // Its size.
                    send(&mut stream, id, 1, &[number(720), number(1280)])?;
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn a_monitor_is_found_by_its_place() {
        const SCREENS: &[Screen] = &[(0, 0, 0), (-720, 40, 3), (1280, 0, 6)];
        let socket = compositor(SCREENS, true);
        let monitors = ask(&socket).unwrap();
        let found: Vec<_> = monitors.iter().map(|m| (m.place, m.transform)).collect();
        let wanted = SCREENS
            .iter()
            .map(|(x, y, turn)| (Some((*x, *y)), Some(*turn)));
        assert_eq!(found, wanted.collect::<Vec<_>>());
        std::fs::remove_file(socket).unwrap();
    }

    #[test]
    fn a_compositor_that_does_not_tell_the_places_is_no_help() {
        let socket = compositor(&[(0, 0, 1)], false);
        assert!(ask(&socket).is_err());
        std::fs::remove_file(&socket).unwrap();
        assert!(ask(&socket).is_err());
    }
}
