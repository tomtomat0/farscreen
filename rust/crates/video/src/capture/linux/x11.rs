//! Reads monitors and windows from an X server.
//!
//! Every capture has a thread and a connection of its own. The server tells through the DAMAGE
//! extension when something was drawn, so a still screen is not read at all. Only the place of the
//! pointer has to be asked for, as no event tells it.
//!
//! A window is read from the pixmap that a compositor keeps of it. Where none runs, it is read
//! directly as long as nothing covers it; after that the server is asked to keep such a pixmap,
//! which makes the window paint itself again once.

use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use bytes::Bytes;
use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::Event;
use x11rb::protocol::composite::ConnectionExt as _;
use x11rb::protocol::damage::{self, ConnectionExt as _};
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt as _, EventMask, ImageFormat, MapState, Visibility,
    Window, WindowClass,
};

use super::{Board, Grabber, Picture};
use crate::capture::CaptureTarget;
use crate::clock::Timestamp;
use crate::device::{Lease, Pool};
use crate::error::{Context, Result, VideoError, catch};
use crate::geometry::Size;
use crate::x11::{Area, Server, gone};

/// One buffer holds the newest picture, one is filled, and pipelines may still read others.
const BUFFERS: usize = 6;
/// How soon to look again when every buffer is in use.
const RETRY_BUFFER: Duration = Duration::from_millis(4);
/// The rate until the first pipeline has told its own.
const FIRST_STEP: Duration = Duration::from_millis(16);
/// How often to look at everything of which no event tells: a compositor that starts or ends, a
/// window that changes its shadow, and drawing that the server does not report.
const CHECK: Duration = Duration::from_secs(1);
/// How long a window gets to paint itself after its picture was asked for.
const REPAINT: Duration = Duration::from_millis(100);
/// After so many changes without a report the source is read all the time.
const SILENT_CHANGES: u32 = 2;
/// A source on the screen that cannot be read for this long is given up. A window that opens or
/// changes its size often cannot for a tenth of a second.
const UNREADABLE: Duration = Duration::from_secs(3);

pub(super) fn start(target: CaptureTarget, board: Arc<Board>) -> Result<X11> {
    let control = Arc::new(Control::new()?);
    let mut task = Task::new(target, Arc::clone(&board), Arc::clone(&control))?;
    let thread = std::thread::Builder::new()
        .name("farscreen-capture".into())
        .spawn(move || {
            let result = catch("the capture thread", || task.run()).and_then(|result| result);
            if let Err(err) = result {
                tracing::info!(%err, "the capture ended");
                board.close(Some(err));
            }
        })
        .map_err(|err| VideoError::Thread(err.to_string()))?;
    Ok(X11 {
        control,
        thread: Some(thread),
    })
}

/// A running capture. Dropping it ends the thread.
pub(super) struct X11 {
    control: Arc<Control>,
    thread: Option<JoinHandle<()>>,
}

impl Grabber for X11 {
    fn set_step(&self, step: Duration) {
        let step = u64::try_from(step.as_nanos()).unwrap_or(u64::MAX);
        self.control.step.store(step, Ordering::Release);
        self.control.wake();
    }
}

impl Drop for X11 {
    fn drop(&mut self) {
        self.control.stop.store(true, Ordering::Release);
        self.control.wake();
        // Only an X server that has stopped answering can hold it up. It lets go of everything by
        // itself then, once the server goes away.
        let Some(thread) = self.thread.take() else {
            return;
        };
        for _ in 0..400 {
            if thread.is_finished() {
                let _ = thread.join();
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        tracing::warn!("the X server does not answer, leaving a capture behind");
    }
}

/// What the owner of a capture tells its thread.
struct Control {
    event: OwnedFd,
    /// In nanoseconds.
    step: AtomicU64,
    stop: AtomicBool,
}

impl Control {
    fn new() -> Result<Self> {
        // SAFETY: plain call; a valid result is a descriptor that nobody else owns.
        let event = unsafe {
            let raw = libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK);
            if raw < 0 {
                return Err(std::io::Error::last_os_error()).context("create an event");
            }
            OwnedFd::from_raw_fd(raw)
        };
        Ok(Self {
            event,
            step: AtomicU64::new(FIRST_STEP.as_nanos() as u64),
            stop: AtomicBool::new(false),
        })
    }

    fn wake(&self) {
        let one = 1u64;
        // SAFETY: writes the eight bytes of `one`. Fails only when the counter is full, and then
        // the thread wakes anyway.
        unsafe { libc::write(self.event.as_raw_fd(), (&raw const one).cast(), 8) };
    }

    fn step(&self) -> Duration {
        Duration::from_nanos(self.step.load(Ordering::Acquire))
    }

    /// Returns at `until`, when woken, or when `other` has something to read.
    fn wait(&self, other: &impl AsFd, until: Timestamp) {
        let left = until.since(Timestamp::now());
        let poll = |descriptor| libc::pollfd {
            fd: descriptor,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut both = [
            poll(self.event.as_raw_fd()),
            poll(other.as_fd().as_raw_fd()),
        ];
        let timeout = libc::timespec {
            tv_sec: left.as_secs() as libc::time_t,
            tv_nsec: left.subsec_nanos().into(),
        };
        let mut count = 0u64;
        // SAFETY: the array and the timeout live as long as the call, and at most eight bytes are
        // read into `count`. The descriptor does not block.
        unsafe {
            libc::ppoll(both.as_mut_ptr(), 2, &timeout, std::ptr::null());
            libc::read(self.event.as_raw_fd(), (&raw mut count).cast(), 8);
        }
    }
}

/// What is captured.
enum Subject {
    /// The atom of the name.
    Monitor(u32),
    Window(View),
}

struct View {
    client: Window,
    /// The window of the window manager around it.
    frame: Window,
    /// The pixmap with the picture of the frame, unless the window is read directly.
    pixmap: Option<u32>,
    /// The server keeps the picture of this frame because we asked it to.
    redirected: Option<Window>,
    viewable: bool,
}

/// Where the source is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Place {
    drawable: u32,
    /// In the drawable.
    area: Area,
    /// The top left of `area` as seen from the window whose coordinates the pointer has.
    origin: (i32, i32),
}

struct Task {
    server: Arc<Server>,
    board: Arc<Board>,
    control: Arc<Control>,
    subject: Subject,
    /// None while a window is not on the screen.
    place: Option<Place>,
    damage: damage::Damage,
    /// Holds what has been drawn, to see whether it was on this monitor.
    region: xfixes::Region,
    buffers: Buffers,
    pointer: Pointer,

    /// Something was drawn since the last picture.
    dirty: bool,
    /// The next picture is needed even if nothing was drawn.
    forced: bool,
    /// Something happened to the window or the monitors.
    moved: bool,
    /// The next picture is not made before this.
    due: Timestamp,
    look: Timestamp,
    check: Timestamp,
    /// The source is looked for again then. A monitor that xrandr made goes away without an event.
    find: Timestamp,
    /// Of the source without the pointer, once it has been still for a while.
    sum: Option<u32>,
    silent_changes: u32,
    /// Since when reading has failed.
    failing: Option<Timestamp>,
}

impl Task {
    fn new(target: CaptureTarget, board: Arc<Board>, control: Arc<Control>) -> Result<Self> {
        const WHAT: &str = "watch the screen";
        let server = Arc::new(Server::connect()?);
        let conn = &server.conn;
        // The server ignores the other requests of these extensions before this.
        let fixes = conn.xfixes_query_version(5, 0).context(WHAT)?;
        fixes.reply().context(WHAT)?;
        let version = conn.damage_query_version(1, 1).context(WHAT)?;
        version.reply().context(WHAT)?;

        let root = server.root();
        let (subject, watched) = match target {
            CaptureTarget::Monitor(name) => {
                let name = u32::try_from(name).map_err(|_| VideoError::SourceGone)?;
                (Subject::Monitor(name), root)
            }
            CaptureTarget::Window(id) => {
                let id = u32::try_from(id).ok().filter(|id| *id != 0);
                let client = id.ok_or(VideoError::SourceGone)?;
                (Subject::Window(View::new(&server, client)?), client)
            }
            CaptureTarget::Portal(_) | CaptureTarget::Shared(_) => {
                return Err(VideoError::CaptureUnsupported);
            }
        };
        let events = randr::NotifyMask::SCREEN_CHANGE | randr::NotifyMask::CRTC_CHANGE;
        let _ = conn.randr_select_input(root, events);
        let shapes = xfixes::CursorNotifyMask::DISPLAY_CURSOR;
        let _ = conn.xfixes_select_cursor_input(root, shapes);
        let damage = conn.generate_id().context(WHAT)?;
        conn.damage_create(damage, watched, damage::ReportLevel::NON_EMPTY)
            .context(WHAT)?
            .check()
            .context(WHAT)?;
        let region = conn.generate_id().context(WHAT)?;
        conn.xfixes_create_region(region, &[]).context(WHAT)?;

        let now = Timestamp::now();
        let mut task = Self {
            buffers: Buffers::new(&server),
            server,
            board,
            control,
            subject,
            place: None,
            damage,
            region,
            pointer: Pointer::default(),
            dirty: true,
            forced: true,
            moved: false,
            due: now,
            look: now,
            check: now + CHECK,
            find: now + CHECK,
            sum: None,
            silent_changes: 0,
            failing: None,
        };
        task.locate()?;
        Ok(task)
    }

    fn run(&mut self) -> Result<()> {
        loop {
            self.read_events()?;
            if self.control.stop.load(Ordering::Acquire) {
                return Ok(());
            }
            let now = Timestamp::now();
            if std::mem::take(&mut self.moved) || now >= self.find {
                self.find = now + CHECK;
                self.locate()?;
                continue;
            }
            if self.dirty && self.place.is_some() && now >= self.due {
                self.picture(now, false)?;
                continue;
            }
            if now >= self.check {
                self.check = now + CHECK;
                if !self.dirty && self.place.is_some() {
                    self.picture(now, true)?;
                }
                continue;
            }
            if now >= self.look {
                self.look = now + self.control.step();
                if let Some(place) = self.place
                    && self.pointer.look(&self.server, &self.subject, place)?
                {
                    self.dirty = true;
                }
                // Events may have come together with the answers, and nothing wakes us for those.
                continue;
            }
            let next = match self.dirty && self.place.is_some() {
                true => self.due,
                false => self.look,
            };
            let conn = &self.server.conn;
            conn.flush().context("talk to the X server")?;
            let next = next.min(self.check).min(self.find);
            self.control.wait(conn.stream(), next);
        }
    }

    fn read_events(&mut self) -> Result<()> {
        const WHAT: &str = "listen to the X server";
        while let Some(event) = self.server.conn.poll_for_event().context(WHAT)? {
            match event {
                Event::DamageNotify(_) => self.dirty = true,
                Event::XfixesCursorNotify(_) => {
                    self.pointer.shape = None;
                    self.dirty |= self.pointer.drawn.is_some();
                }
                Event::DestroyNotify(event) => {
                    if let Subject::Window(view) = &self.subject
                        && view.client == event.window
                    {
                        return Err(VideoError::SourceGone);
                    }
                    self.moved = true;
                }
                Event::VisibilityNotify(event) => {
                    // Matters only while the window is read directly.
                    self.moved |= event.state != Visibility::UNOBSCURED;
                }
                Event::ConfigureNotify(_)
                | Event::MapNotify(_)
                | Event::UnmapNotify(_)
                | Event::ReparentNotify(_)
                | Event::RandrNotify(_)
                | Event::RandrScreenChangeNotify(_) => self.moved = true,
                Event::Error(err) => tracing::debug!(?err, "the X server refused something"),
                _ => {}
            }
        }
        Ok(())
    }

    /// Finds out where the source is now.
    fn locate(&mut self) -> Result<()> {
        let place = match &mut self.subject {
            Subject::Monitor(name) => {
                let monitors = self.server.monitors()?;
                let found = monitors.iter().find(|monitor| monitor.name == *name);
                let area = found.ok_or(VideoError::SourceGone)?.area;
                let screen = self.server.screen();
                if !(self.server).is_plain(screen.root_depth, screen.root_visual) {
                    return Err(VideoError::CaptureUnsupported);
                }
                Some(Place {
                    drawable: self.server.root(),
                    area,
                    origin: (area.x, area.y),
                })
            }
            Subject::Window(view) => {
                let had = view.redirected;
                let place = view.locate(&self.server)?;
                if view.redirected != had {
                    self.due = Timestamp::now() + REPAINT;
                }
                place
            }
        };
        let same = |old: Place, new: Place| (old.area, old.origin) == (new.area, new.origin);
        let unchanged = match (self.place, place) {
            (Some(old), Some(new)) => same(old, new),
            (None, None) => true,
            _ => false,
        };
        if !unchanged {
            tracing::debug!(?place, "the source has moved or changed");
            if place.is_none() {
                self.failing = None;
            }
            self.want_picture();
        }
        self.place = place;
        Ok(())
    }

    fn want_picture(&mut self) {
        self.dirty = true;
        self.forced = true;
    }

    /// Makes a picture. With `checking` nothing was reported, and only a picture that differs
    /// counts.
    fn picture(&mut self, now: Timestamp, checking: bool) -> Result<()> {
        let Some(place) = self.place else {
            return Ok(());
        };
        if !checking {
            self.dirty = false;
            self.pointer.look(&self.server, &self.subject, place)?;
            if !self.touched(place)? && !self.forced && self.pointer.is_drawn() {
                return Ok(());
            }
        }
        let time = Timestamp::now();
        let mut buffer = match self.buffers.fill(&self.server, place) {
            Ok(Some(buffer)) => buffer,
            Ok(None) => {
                if !checking {
                    self.want_picture();
                }
                self.due = now + RETRY_BUFFER;
                return Ok(());
            }
            Err(err) => return self.after_failure(err, now),
        };
        self.failing = None;
        let blind = self.silent_changes >= SILENT_CHANGES;
        if checking || blind {
            let sum = checksum(buffer.pixels());
            let old = self.sum.replace(sum);
            // What has been drawn meanwhile was reported by now.
            self.read_events()?;
            if checking && !self.dirty && old.is_some_and(|old| old != sum) && !blind {
                self.silent_changes += 1;
                if self.silent_changes >= SILENT_CHANGES {
                    tracing::warn!("the X server does not report changes, reading all the time");
                }
            }
            let still = old.is_none() && checking || old == Some(sum) && self.pointer.is_drawn();
            if still {
                self.dirty |= self.silent_changes >= SILENT_CHANGES;
                self.due = now + self.control.step();
                return Ok(());
            }
        } else {
            self.sum = None;
        }
        let size = place.area.size;
        self.pointer.draw(&self.server, buffer.pixels(), size)?;
        self.forced = false;
        let stride = size.width as usize * 4;
        self.board
            .show(Picture::captured(buffer.freeze(), size, stride, time));
        let step = self.control.step();
        // A picture may come a little late without delaying all that follow.
        self.due = self.due.max(now - step / 4) + step;
        self.check = now + CHECK;
        self.dirty |= self.silent_changes >= SILENT_CHANGES;
        Ok(())
    }

    /// Takes note of what was drawn. False when all of it was on other monitors.
    fn touched(&mut self, place: Place) -> Result<bool> {
        const WHAT: &str = "ask what has changed";
        let conn = &self.server.conn;
        let whole = matches!(self.subject, Subject::Window(_)) || {
            let screen = self.server.screen();
            let root = (screen.width_in_pixels, screen.height_in_pixels);
            place.area.size == Size::new(root.0.into(), root.1.into())
        };
        if whole || self.forced || self.silent_changes >= SILENT_CHANGES {
            conn.damage_subtract(self.damage, x11rb::NONE, x11rb::NONE)
                .context(WHAT)?;
            return Ok(true);
        }
        conn.damage_subtract(self.damage, x11rb::NONE, self.region)
            .context(WHAT)?;
        let region = conn.xfixes_fetch_region(self.region).context(WHAT)?;
        let region = region.reply().context(WHAT)?;
        Ok(region.rectangles.iter().any(|part| {
            place.area.overlaps(Area {
                x: part.x.into(),
                y: part.y.into(),
                size: Size::new(part.width.into(), part.height.into()),
            })
        }))
    }

    /// The source may have changed its size or closed a moment ago; only the end of the connection
    /// is an end.
    fn after_failure(&mut self, err: ReplyError, now: Timestamp) -> Result<()> {
        if let ReplyError::ConnectionError(_) = err {
            return Err(err).context("read the screen");
        }
        if now.since(*self.failing.get_or_insert(now)) > UNREADABLE {
            tracing::warn!(%err, "the source cannot be read");
            return Err(VideoError::CaptureUnsupported);
        }
        tracing::debug!(%err, "cannot read the source, looking for it again");
        self.moved = true;
        self.want_picture();
        self.due = now + self.control.step().max(Duration::from_millis(20));
        Ok(())
    }
}

impl View {
    fn new(server: &Server, client: Window) -> Result<Self> {
        let attributes = server.conn.get_window_attributes(client).map_err(gone)?;
        let attributes = attributes.reply().map_err(gone)?;
        if attributes.class == WindowClass::INPUT_ONLY || client == server.root() {
            return Err(VideoError::CaptureUnsupported);
        }
        let view = Self {
            client,
            frame: client,
            pixmap: None,
            redirected: None,
            viewable: false,
        };
        let events = EventMask::STRUCTURE_NOTIFY | EventMask::VISIBILITY_CHANGE;
        view.watch(server, client, events);
        server.use_composite();
        Ok(view)
    }

    fn watch(&self, server: &Server, window: Window, events: EventMask) {
        let events = ChangeWindowAttributesAux::new().event_mask(events);
        let _ = server.conn.change_window_attributes(window, &events);
    }

    /// Where to read the window; None while it is not on the screen.
    fn locate(&mut self, server: &Server) -> Result<Option<Place>> {
        let conn = &server.conn;
        let attributes = conn.get_window_attributes(self.client).map_err(gone)?;
        self.viewable = attributes.reply().map_err(gone)?.map_state == MapState::VIEWABLE;
        if !self.viewable {
            return Ok(None);
        }
        let frame = server.frame_of(self.client)?;
        if frame != self.frame {
            self.frame = frame;
            if frame != self.client {
                self.watch(server, frame, EventMask::STRUCTURE_NOTIFY);
            }
        }
        let own = conn.get_geometry(self.client).map_err(gone)?;
        let outer = conn.get_geometry(frame).map_err(gone)?;
        let inside = conn.translate_coordinates(self.client, frame, 0, 0);
        let own = own.reply().map_err(gone)?;
        let outer = outer.reply().map_err(gone)?;
        let inside = inside.map_err(gone)?.reply().map_err(gone)?;
        // Programs that draw their own title bar add an invisible border for the shadow.
        let shadow = server.numbers(self.client, server.atoms._GTK_FRAME_EXTENTS);
        let shadow = <[u32; 4]>::try_from(shadow).unwrap_or_default();
        let whole = Area {
            x: 0,
            y: 0,
            size: Size::new(own.width.into(), own.height.into()),
        };
        let area = whole.cut(shadow);
        let origin = (area.x, area.y);

        self.name_pixmap(server);
        if self.pixmap.is_none() && server.is_covered(frame)? {
            if self.redirected != Some(frame) {
                server.redirect(frame)?;
                tracing::debug!("the window is covered, asking for its own picture");
                self.redirected = Some(frame);
            }
            self.name_pixmap(server);
            if self.pixmap.is_none() {
                return Err(VideoError::CaptureUnsupported);
            }
        }
        let (drawable, depth, visual, area) = match self.pixmap {
            // The pixmap begins with the border of the frame.
            Some(pixmap) => {
                let border = i32::from(outer.border_width);
                let area = Area {
                    x: area.x + i32::from(inside.dst_x) + border,
                    y: area.y + i32::from(inside.dst_y) + border,
                    ..area
                };
                (pixmap, outer.depth, frame, area)
            }
            None => (self.client, own.depth, self.client, area),
        };
        let visual = conn.get_window_attributes(visual).map_err(gone)?;
        if !server.is_plain(depth, visual.reply().map_err(gone)?.visual) {
            return Err(VideoError::CaptureUnsupported);
        }
        Ok(Some(Place {
            drawable,
            area,
            origin,
        }))
    }

    /// Every size of a window has a pixmap of its own, so the name has to be asked for again.
    fn name_pixmap(&mut self, server: &Server) {
        let conn = &server.conn;
        if let Some(old) = self.pixmap.take() {
            let _ = conn.free_pixmap(old);
        }
        let Ok(id) = conn.generate_id() else { return };
        let named = conn.composite_name_window_pixmap(self.frame, id);
        // Refused when nobody asked the server to keep one.
        if named.is_ok_and(|cookie| cookie.check().is_ok()) {
            self.pixmap = Some(id);
        }
    }
}

/// Memory that the X server writes pictures into.
struct Segment {
    start: std::ptr::NonNull<u8>,
    length: usize,
    id: shm::Seg,
    /// Weak: pictures may outlive the capture, and the server forgets the memory by itself when
    /// the connection ends.
    server: Weak<Server>,
}

// The memory belongs to the segment alone while it is lent, and to nobody else after that.
unsafe impl Send for Segment {}
unsafe impl Sync for Segment {}

impl Segment {
    fn new(server: &Arc<Server>, length: usize) -> Result<Self> {
        const WHAT: &str = "share memory with the X server";
        let failed = || std::io::Error::last_os_error();
        // SAFETY: the name is a C string, and a valid result is a descriptor of our own.
        let file = unsafe {
            let raw = libc::memfd_create(c"farscreen-capture".as_ptr(), libc::MFD_CLOEXEC);
            if raw < 0 {
                return Err(failed()).context(WHAT);
            }
            OwnedFd::from_raw_fd(raw)
        };
        // SAFETY: a new mapping of a file of this length, checked below.
        let start = unsafe {
            if libc::ftruncate(file.as_raw_fd(), length as libc::off_t) != 0 {
                return Err(failed()).context(WHAT);
            }
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        let start = match std::ptr::NonNull::new(start.cast::<u8>()) {
            Some(start) if start.as_ptr().cast() != libc::MAP_FAILED => start,
            _ => return Err(failed()).context(WHAT),
        };
        // From here on dropping it gives the memory back.
        let mut segment = Self {
            start,
            length,
            id: 0,
            server: Arc::downgrade(server),
        };
        let id = server.conn.generate_id().context(WHAT)?;
        let attached = server.conn.shm_attach_fd(id, file, false).context(WHAT)?;
        attached.check().context(WHAT)?;
        segment.id = id;
        Ok(segment)
    }
}

impl AsRef<[u8]> for Segment {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: mapped in `new` with this length, and written only through a unique reference
        // or by the server between two leases.
        unsafe { std::slice::from_raw_parts(self.start.as_ptr(), self.length) }
    }
}

impl AsMut<[u8]> for Segment {
    fn as_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above.
        unsafe { std::slice::from_raw_parts_mut(self.start.as_ptr(), self.length) }
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        if self.id != 0
            && let Some(server) = self.server.upgrade()
        {
            let _ = server.conn.shm_detach(self.id);
        }
        // SAFETY: the mapping of `new`, which nobody uses any more.
        unsafe { libc::munmap(self.start.as_ptr().cast(), self.length) };
    }
}

/// One picture of the source, still without the pointer.
enum Buffer {
    Shared(Lease<Segment>, usize),
    Received(Vec<u8>),
}

impl Buffer {
    fn pixels(&mut self) -> &mut [u8] {
        match self {
            Self::Shared(segment, length) => &mut (**segment).as_mut()[..*length],
            Self::Received(pixels) => pixels,
        }
    }

    fn freeze(self) -> Bytes {
        match self {
            Self::Shared(segment, length) => Bytes::from_owner(segment).slice(..length),
            Self::Received(pixels) => pixels.into(),
        }
    }
}

struct Buffers {
    /// None where the server cannot share memory, as with one on another computer.
    segments: Option<Pool<Segment>>,
    /// Bytes in every segment.
    length: usize,
}

impl Buffers {
    fn new(server: &Server) -> Self {
        let version = server.conn.shm_query_version();
        let version = version.ok().and_then(|cookie| cookie.reply().ok());
        // Handing over a file came with 1.2.
        let able = version.is_some_and(|v| (v.major_version, v.minor_version) >= (1, 2));
        Self {
            segments: able.then(|| Pool::new(BUFFERS)),
            length: 0,
        }
    }

    /// None when all buffers are in use.
    fn fill(
        &mut self,
        server: &Arc<Server>,
        Place { drawable, area, .. }: Place,
    ) -> std::result::Result<Option<Buffer>, ReplyError> {
        let length = area.size.width as usize * area.size.height as usize * 4;
        let (x, y) = (area.x as i16, area.y as i16);
        let (width, height) = (area.size.width as u16, area.size.height as u16);
        if self.segments.is_some() && self.length < length {
            // Those in use go away with their pictures.
            self.segments = Some(Pool::new(BUFFERS));
            // With some room, as windows are often made larger bit by bit.
            self.length = (length + length / 8).next_multiple_of(4096);
        }
        if let Some(segments) = &self.segments {
            match segments.take(|| Segment::new(server, self.length)) {
                Ok(Some(segment)) => {
                    let format = ImageFormat::Z_PIXMAP.into();
                    let cookie = server
                        .conn
                        .shm_get_image(drawable, x, y, width, height, !0, format, segment.id, 0)?;
                    cookie.reply()?;
                    return Ok(Some(Buffer::Shared(segment, length)));
                }
                Ok(None) => return Ok(None),
                Err(err) => {
                    tracing::info!(%err, "the X server sends pictures through its connection");
                    self.segments = None;
                }
            }
        }
        let image =
            server
                .conn
                .get_image(ImageFormat::Z_PIXMAP, drawable, x, y, width, height, !0)?;
        let mut pixels = image.reply()?.data;
        pixels.resize(length, 0);
        Ok(Some(Buffer::Received(pixels)))
    }
}

struct Shape {
    width: i32,
    height: i32,
    hot: (i32, i32),
    /// Premultiplied, blue in the lowest byte.
    pixels: Vec<u32>,
}

#[derive(Default)]
struct Pointer {
    /// None when it has changed or was not needed yet.
    shape: Option<Shape>,
    /// Where it belongs in the picture, None when it is somewhere else.
    at: Option<(i32, i32)>,
    /// What the last picture shows.
    drawn: Option<(i32, i32)>,
}

impl Pointer {
    /// Whether the last picture shows it where it is.
    fn is_drawn(&self) -> bool {
        self.at == self.drawn && (self.at.is_none() || self.shape.is_some())
    }

    /// Asks where it is. True when the picture has to be drawn again for it.
    fn look(&mut self, server: &Server, subject: &Subject, place: Place) -> Result<bool> {
        const WHAT: &str = "ask for the pointer";
        let conn = &server.conn;
        let root = server.root();
        let (at, over) = match subject {
            Subject::Monitor(_) => {
                let reply = conn.query_pointer(root).context(WHAT)?;
                let reply = reply.reply().context(WHAT)?;
                ((reply.root_x, reply.root_y), reply.same_screen)
            }
            Subject::Window(view) => {
                let own = conn.query_pointer(view.client).context(WHAT)?;
                let whole = conn.query_pointer(root).context(WHAT)?;
                match (own.reply(), whole.reply()) {
                    // Not over another window that covers this one.
                    (Ok(own), Ok(whole)) => ((own.win_x, own.win_y), whole.child == view.frame),
                    (Err(ReplyError::ConnectionError(err)), _) => return Err(err).context(WHAT),
                    // Closed just now; an event tells.
                    _ => ((0, 0), false),
                }
            }
        };
        let (x, y) = (
            i32::from(at.0) - place.origin.0,
            i32::from(at.1) - place.origin.1,
        );
        let size = place.area.size;
        let inside = (0..size.width as i32).contains(&x) && (0..size.height as i32).contains(&y);
        self.at = (over && inside).then_some((x, y));
        Ok(!self.is_drawn())
    }

    fn draw(&mut self, server: &Server, pixels: &mut [u8], size: Size) -> Result<()> {
        const WHAT: &str = "ask for the shape of the pointer";
        self.drawn = self.at;
        let Some(at) = self.at else { return Ok(()) };
        if self.shape.is_none() {
            let image = server.conn.xfixes_get_cursor_image().context(WHAT)?;
            self.shape = match image.reply() {
                Ok(image) => Some(Shape {
                    width: image.width.into(),
                    height: image.height.into(),
                    hot: (image.xhot.into(), image.yhot.into()),
                    pixels: image.cursor_image,
                }),
                Err(ReplyError::ConnectionError(err)) => return Err(err).context(WHAT),
                // A server without a pointer.
                Err(ReplyError::X11Error(err)) => {
                    tracing::debug!(?err, "no shape of the pointer");
                    Some(Shape {
                        width: 0,
                        height: 0,
                        hot: (0, 0),
                        pixels: Vec::new(),
                    })
                }
            };
        }
        if let Some(shape) = &self.shape {
            shape.draw(at, pixels, size);
        }
        Ok(())
    }
}

impl Shape {
    fn draw(&self, at: (i32, i32), pixels: &mut [u8], size: Size) {
        let (left, top) = (at.0 - self.hot.0, at.1 - self.hot.1);
        let row = size.width as usize * 4;
        for (n, source) in self.pixels.iter().enumerate() {
            let n = n as i32;
            if n >= self.width * self.height {
                return;
            }
            let (x, y) = (left + n % self.width, top + n / self.width);
            if !(0..size.width as i32).contains(&x) || !(0..size.height as i32).contains(&y) {
                continue;
            }
            let [blue, green, red, alpha] = source.to_le_bytes();
            let pixel = &mut pixels[y as usize * row + x as usize * 4..][..3];
            for (value, over) in pixel.iter_mut().zip([blue, green, red]) {
                let below = (u32::from(*value) * u32::from(255 - alpha) + 127) / 255;
                *value = (u32::from(over) + below).min(255) as u8;
            }
        }
    }
}

/// Tells pictures apart that differ by a single pixel, in about a millisecond for a large screen.
fn checksum(pixels: &[u8]) -> u32 {
    const PRIME: u32 = 0x0100_0193;
    let mut lanes = [0x811c_9dc5u32; 8];
    let (blocks, rest) = pixels.as_chunks::<32>();
    for block in blocks {
        for (lane, value) in lanes.iter_mut().zip(block.as_chunks::<4>().0) {
            // Without the unused fourth byte.
            let value = u32::from_le_bytes([value[0], value[1], value[2], 0]);
            *lane = (*lane ^ value).wrapping_mul(PRIME);
        }
    }
    let rest = rest.iter().fold(PRIME, |sum, value| {
        (sum ^ u32::from(*value)).wrapping_mul(PRIME)
    });
    lanes
        .iter()
        .fold(rest, |sum, lane| (sum ^ lane).wrapping_mul(PRIME))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pointer_is_blended_and_cut_off_at_the_edge() {
        let shape = Shape {
            width: 2,
            height: 2,
            hot: (1, 1),
            // Opaque red, half white, nothing, opaque blue
            pixels: vec![0xffff_0000, 0x8080_8080, 0, 0xff00_00ff],
        };
        let size = Size::new(3, 3);
        let mut pixels = vec![100u8; 3 * 3 * 4];
        shape.draw((1, 1), &mut pixels, size);
        assert_eq!(pixels[..3], [0, 0, 255]);
        assert_eq!(pixels[4..7], [178, 178, 178]);
        assert_eq!(pixels[12..15], [100, 100, 100]);
        assert_eq!(pixels[16..19], [255, 0, 0]);
        // Partly and fully outside.
        shape.draw((0, 0), &mut pixels, size);
        assert_eq!(pixels[..3], [255, 0, 0]);
        shape.draw((-5, 90), &mut pixels, size);
    }

    #[test]
    fn a_single_pixel_changes_the_sum() {
        let mut pixels = vec![40u8; 1000 * 4 + 12];
        let first = checksum(&pixels);
        assert_eq!(first, checksum(&pixels));
        pixels[2001] += 1;
        assert_ne!(first, checksum(&pixels));
        pixels[2001] -= 1;
        pixels[4005] += 1;
        assert_ne!(first, checksum(&pixels));
    }

    /// Prints how long both ways take.
    #[test]
    #[ignore = "needs an X server"]
    fn pictures_come_with_and_without_shared_memory() {
        let server = Arc::new(Server::connect().unwrap());
        let screen = server.screen();
        let size = Size::new(
            screen.width_in_pixels.into(),
            screen.height_in_pixels.into(),
        );
        let place = Place {
            drawable: server.root(),
            area: Area { x: 0, y: 0, size },
            origin: (0, 0),
        };
        let mut shared = Buffers::new(&server);
        let mut received = Buffers {
            segments: None,
            length: 0,
        };
        let mut pictures = Vec::new();
        for buffers in [&mut shared, &mut received] {
            let since = std::time::Instant::now();
            for _ in 0..50 {
                buffers.fill(&server, place).unwrap().unwrap();
            }
            println!("{size:?}: {:?} for one", since.elapsed() / 50);
            pictures.push(buffers.fill(&server, place).unwrap().unwrap());
        }
        assert!(matches!(pictures[0], Buffer::Shared(..)));
        assert!(matches!(pictures[1], Buffer::Received(..)));
        // Without the unused byte, which nobody promises to be the same.
        let sums: Vec<u32> = (pictures.iter_mut())
            .map(|picture| checksum(picture.pixels()))
            .collect();
        assert_eq!(sums[0], sums[1]);
        // Buffers outlive the capture and its connection.
        let picture = pictures.remove(0);
        let picture = picture.freeze();
        drop((shared, received, server));
        assert_eq!(
            picture.len(),
            size.width as usize * size.height as usize * 4
        );
        assert!(picture.iter().map(|byte| u64::from(*byte)).sum::<u64>() < u64::MAX);
    }
}
