//! The window of window.rs on X11. No window manager sees it, so it gets no frame, no place in the
//! list of windows and never the focus. The pictures are in memory shared with the X server.

use std::error::Error;
use std::os::fd::AsRawFd;
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, ImageFormat, StackMode,
    WindowClass,
};
use x11rb::rust_connection::RustConnection;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub struct Window {
    conn: RustConnection,
    id: u32,
    gc: u32,
    depth: u8,
    size: (u16, u16),
    segment: u32,
    pixels: *mut u32,
}

impl Window {
    pub fn open(width: usize, height: usize) -> Result<Self> {
        let (conn, screen) = RustConnection::connect(None)?;
        let screen = &conn.setup().roots[screen];
        let (root, depth, visual) = (screen.root, screen.root_depth, screen.root_visual);
        let (id, gc, segment) = (
            conn.generate_id()?,
            conn.generate_id()?,
            conn.generate_id()?,
        );
        let size = (u16::try_from(width)?, u16::try_from(height)?);
        let values = CreateWindowAux::new().override_redirect(1);
        conn.create_window(
            depth,
            id,
            root,
            0,
            0,
            size.0,
            size.1,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &values,
        )?
        .check()?;
        let below = ConfigureWindowAux::new().stack_mode(StackMode::BELOW);
        conn.configure_window(id, &below)?;
        conn.create_gc(gc, id, &CreateGCAux::new())?;
        conn.map_window(id)?.check()?;
        conn.shm_query_version()?.reply()?;
        let length = width * height * 4;
        let shared = conn
            .shm_create_segment(segment, u32::try_from(length)?, false)?
            .reply()?;
        // SAFETY: a new mapping of a file that the server made with this size.
        let pixels = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                shared.shm_fd.as_raw_fd(),
                0,
            )
        };
        if pixels == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error().into());
        }
        let pixels = pixels.cast();
        Ok(Self {
            conn,
            id,
            gc,
            depth,
            size,
            segment,
            pixels,
        })
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    /// Nothing is asked of a window that only paints.
    pub fn answer(&self) {
        while let Ok(Some(_)) = self.conn.poll_for_event() {}
    }

    pub fn pixels(&mut self) -> &mut [u32] {
        let length = usize::from(self.size.0) * usize::from(self.size.1);
        // SAFETY: the mapping has exactly this many pixels and lives as long as the program.
        unsafe { std::slice::from_raw_parts_mut(self.pixels, length) }
    }

    /// The server puts the picture up in one go, so a capture never sees half of one, and is done
    /// with the memory when this returns.
    pub fn show(&self) -> Result<()> {
        let (width, height) = self.size;
        let format = ImageFormat::Z_PIXMAP.into();
        self.conn
            .shm_put_image(
                self.id,
                self.gc,
                width,
                height,
                0,
                0,
                width,
                height,
                0,
                0,
                self.depth,
                format,
                false,
                self.segment,
                0,
            )?
            .check()?;
        Ok(())
    }

    pub fn has_focus(&self) -> bool {
        let asked = self.conn.get_input_focus().ok();
        let focus = asked.and_then(|asked| asked.reply().ok());
        focus.is_some_and(|focus| focus.focus == self.id)
    }

    pub fn wait(&self) {
        std::thread::sleep(Duration::from_millis(1));
    }

    pub fn close(self) -> Result<()> {
        self.conn.destroy_window(self.id)?.check()?;
        Ok(())
    }
}
