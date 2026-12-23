//! Telling GNOME that a start has ended although no window was opened for it.
//!
//! GTK 3 has no way to say this on Wayland: it hands the token over with a window. The request is
//! small enough to be written by hand, on a connection of its own.

use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::Duration,
};

const LIMIT: Duration = Duration::from_millis(500);

const DISPLAY: u32 = 1;
const REGISTRY: u32 = 2;
const LISTED: u32 = 3;
const GTK_SHELL: u32 = 4;
const DONE: u32 = 5;

// Requests.
const DISPLAY_SYNC: u16 = 0;
const DISPLAY_GET_REGISTRY: u16 = 1;
const REGISTRY_BIND: u16 = 0;
const SET_STARTUP_ID: u16 = 1;
// Events.
const REGISTRY_GLOBAL: u16 = 0;

/// False on a desktop that has no such request. Returns when the desktop has read it.
pub fn end(socket: &Path, token: &str) -> io::Result<bool> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(LIMIT))?;
    stream.set_write_timeout(Some(LIMIT))?;
    send(
        &mut stream,
        DISPLAY,
        DISPLAY_GET_REGISTRY,
        &number(REGISTRY),
    )?;
    send(&mut stream, DISPLAY, DISPLAY_SYNC, &number(LISTED))?;
    let mut shell = None;
    loop {
        let (object, event, body) = receive(&mut stream)?;
        match (object, event) {
            (REGISTRY, REGISTRY_GLOBAL) if body.get(8..19) == Some(b"gtk_shell1\0") => {
                shell = body.first_chunk::<4>().copied();
            }
            (LISTED, _) => break,
            (DISPLAY, 0) => return Err(io::ErrorKind::InvalidData.into()),
            _ => {}
        }
    }
    let Some(name) = shell else {
        return Ok(false);
    };
    let bind = [
        &name[..],
        &string("gtk_shell1"),
        &number(1),
        &number(GTK_SHELL),
    ]
    .concat();
    send(&mut stream, REGISTRY, REGISTRY_BIND, &bind)?;
    send(&mut stream, GTK_SHELL, SET_STARTUP_ID, &string(token))?;
    send(&mut stream, DISPLAY, DISPLAY_SYNC, &number(DONE))?;
    loop {
        match receive(&mut stream)? {
            (DONE, ..) => return Ok(true),
            (DISPLAY, 0, _) => return Err(io::ErrorKind::InvalidData.into()),
            _ => {}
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

fn send(stream: &mut UnixStream, object: u32, request: u16, body: &[u8]) -> io::Result<()> {
    let size = (body.len() as u32 + 8) << 16;
    let head = [number(object), number(size | u32::from(request))].concat();
    stream.write_all(&[&head, body].concat())
}

fn receive(stream: &mut UnixStream) -> io::Result<(u32, u16, Vec<u8>)> {
    let mut head = [0; 8];
    stream.read_exact(&mut head)?;
    let [object, rest] = [0, 4].map(|at| {
        let word = [head[at], head[at + 1], head[at + 2], head[at + 3]];
        u32::from_ne_bytes(word)
    });
    let size = (rest >> 16) as usize;
    let mut body = vec![0; size.checked_sub(8).ok_or(io::ErrorKind::InvalidData)?];
    stream.read_exact(&mut body)?;
    Ok((object, rest as u16, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::net::UnixListener, thread};

    /// A desktop that lists these globals. Returns the ids of the starts that were ended.
    fn desktop(globals: &'static [&'static str]) -> (io::Result<bool>, Vec<String>) {
        let name = format!("farscreen-start-{}-{}", std::process::id(), globals.len());
        let socket = std::env::temp_dir().join(name);
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut ended = Vec::new();
            while let Ok((object, request, body)) = receive(&mut stream) {
                let word = |at: usize| u32::from_ne_bytes(body[at..at + 4].try_into().unwrap());
                match (object, request) {
                    (DISPLAY, DISPLAY_GET_REGISTRY) => {
                        for (name, global) in globals.iter().enumerate() {
                            let name = name as u32 + 10;
                            let body = [number(name), string(global), number(7)].concat();
                            send(&mut stream, word(0), REGISTRY_GLOBAL, &body).unwrap();
                        }
                    }
                    (DISPLAY, DISPLAY_SYNC) => {
                        send(&mut stream, word(0), 0, &number(0)).unwrap();
                    }
                    (REGISTRY, REGISTRY_BIND) => {
                        assert_eq!(globals[word(0) as usize - 10], "gtk_shell1");
                        assert_eq!(word(body.len() - 4), GTK_SHELL);
                    }
                    (GTK_SHELL, SET_STARTUP_ID) => {
                        let text = &body[4..4 + word(0) as usize - 1];
                        ended.push(String::from_utf8(text.to_vec()).unwrap());
                    }
                    other => panic!("{other:?}"),
                }
            }
            ended
        });
        let result = end(&socket, "feef57ff-c74e");
        std::fs::remove_file(&socket).unwrap();
        (result, server.join().unwrap())
    }

    #[test]
    fn the_start_with_this_token_ends() {
        let (result, ended) = desktop(&["wl_compositor", "gtk_shell1", "wl_seat"]);
        assert!(result.unwrap());
        assert_eq!(ended, ["feef57ff-c74e"]);
    }

    #[test]
    fn other_desktops_are_asked_nothing() {
        let (result, ended) = desktop(&["wl_compositor", "org_kde_plasma_shell"]);
        assert!(!result.unwrap());
        assert!(ended.is_empty());
    }
}
