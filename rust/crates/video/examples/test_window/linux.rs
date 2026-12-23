//! The window of test_window.rs on X11.

use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, ImageFormat,
    PropMode, StackMode, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

pub struct Window {
    conn: RustConnection,
    id: u32,
    gc: u32,
    depth: u8,
}

pub fn id(window: &Window) -> u32 {
    window.id
}

/// An ordinary window, which a window manager may move and frame.
pub fn open(size: (usize, usize)) -> anyhow::Result<Window> {
    let (conn, screen) = RustConnection::connect(None)?;
    let screen = &conn.setup().roots[screen];
    let (root, depth, visual) = (screen.root, screen.root_depth, screen.root_visual);
    let (id, gc) = (conn.generate_id()?, conn.generate_id()?);
    let (width, height) = (size.0 as u16, size.1 as u16);
    conn.create_window(
        depth,
        id,
        root,
        100,
        100,
        width,
        height,
        0,
        WindowClass::INPUT_OUTPUT,
        visual,
        &CreateWindowAux::new(),
    )?;
    conn.change_property8(
        PropMode::REPLACE,
        id,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        b"Farscreen test window",
    )?;
    conn.create_gc(gc, id, &CreateGCAux::new())?;
    conn.map_window(id)?;
    let window = Window {
        conn,
        id,
        gc,
        depth,
    };
    place(&window, size)?;
    Ok(window)
}

/// Nothing is asked of a window that only paints.
pub fn answer(window: &Window) -> anyhow::Result<()> {
    while window.conn.poll_for_event()?.is_some() {}
    Ok(())
}

pub fn wait_for_refresh() -> anyhow::Result<()> {
    std::thread::sleep(Duration::from_millis(1));
    Ok(())
}

pub fn close(window: Window) -> anyhow::Result<()> {
    window.conn.destroy_window(window.id)?.check()?;
    Ok(())
}

pub fn place(window: &Window, (width, height): (usize, usize)) -> anyhow::Result<()> {
    let values = ConfigureWindowAux::new()
        .width(width as u32)
        .height(height as u32)
        .stack_mode(StackMode::BELOW);
    window.conn.configure_window(window.id, &values)?.check()?;
    Ok(())
}

pub fn show(
    window: &Window,
    (width, height): (usize, usize),
    pixels: &[u32],
) -> anyhow::Result<()> {
    let (conn, format) = (&window.conn, ImageFormat::Z_PIXMAP);
    let bytes: Vec<u8> = pixels
        .iter()
        .flat_map(|pixel| pixel.to_le_bytes())
        .collect();
    let (width, height) = (width as u16, height as u16);
    conn.put_image(
        format,
        window.id,
        window.gc,
        width,
        height,
        0,
        0,
        0,
        window.depth,
        &bytes,
    )?;
    // Not faster than the server draws.
    conn.get_input_focus()?.reply()?;
    Ok(())
}
