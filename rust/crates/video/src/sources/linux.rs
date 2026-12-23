//! The monitors and windows that an X server knows. Where Wayland shows the windows, programs do
//! not get to know them, and the list has the ways to ask for them.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use parking_lot::Mutex;
use x11rb::connection::Connection as _;
use x11rb::protocol::composite::ConnectionExt as _;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, MapState, Window, WindowClass};

use super::{DisplayInfo, SourceInfo, find, number_duplicates, stable_id};
use crate::capture::{Backend, CaptureTarget};
use crate::error::Result;
use crate::portal::{self, Choice, Offer};
use crate::x11::{Monitor, Server};

/// `_NET_WM_DESKTOP` of a window that is on all of them.
const ALL_DESKTOPS: u32 = 0xffff_ffff;
/// `WM_STATE` of a minimised window.
const ICONIC: u32 = 3;

/// How long [`resolve`] waits. The server usually needs a few milliseconds. While a program has it for
/// itself, as some do as long as a menu is open or a window is moved, it answers nobody else.
const ANSWER: Duration = Duration::from_millis(300);

/// What the screens of the last list stand for.
static SCREENS: LazyLock<Mutex<HashMap<String, CaptureTarget>>> = LazyLock::new(Mutex::default);
/// Questions that nobody waits for any more.
static UNANSWERED: AtomicUsize = AtomicUsize::new(0);

/// One question. Of the two who let go of it, the one who asked and the thread that asks, the first may
/// be the one who asked. Then it counts as unanswered until the thread is done, however that ends.
#[derive(Clone, Default)]
struct Question(Arc<AtomicBool>);

impl Question {
    /// Whether the other one was first.
    fn let_go(&self) -> bool {
        self.0.swap(true, Ordering::AcqRel)
    }
}

/// The side of the thread.
struct Asking(Question);

impl Drop for Asking {
    fn drop(&mut self) {
        if self.0.let_go() {
            UNANSWERED.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// See [`super::resolve`].
pub(super) fn resolve(id: &str) -> Option<CaptureTarget> {
    if Backend::choose() != Backend::X11 {
        return find(id);
    }
    // One question that hangs is enough to know that the next one would.
    if UNANSWERED.load(Ordering::Acquire) > 0 {
        return remembered(id);
    }
    let (tell, told) = crossbeam_channel::bounded(1);
    let question = Question::default();
    let (wanted, asking) = (id.to_owned(), Asking(question.clone()));
    let thread = std::thread::Builder::new()
        .name("farscreen-resolve".into())
        .spawn(move || {
            let _asking = asking;
            let _ = tell.send(find(&wanted));
        });
    if let Err(err) = thread {
        tracing::warn!(%err, "no thread to ask the X server");
        return remembered(id);
    }
    if let Ok(found) = told.recv_timeout(ANSWER) {
        return found;
    }
    UNANSWERED.fetch_add(1, Ordering::AcqRel);
    if question.let_go() {
        // It came just now, or never will.
        UNANSWERED.fetch_sub(1, Ordering::AcqRel);
        return told.try_recv().unwrap_or_default();
    }
    tracing::warn!("the X server does not answer");
    remembered(id)
}

/// The best answer without the server. The id of a window is its number.
fn remembered(id: &str) -> Option<CaptureTarget> {
    match id.strip_prefix("window:") {
        Some(window) => window.parse().ok().map(CaptureTarget::Window),
        None => SCREENS.lock().get(id).copied(),
    }
}

pub(super) fn sources() -> Vec<SourceInfo> {
    if Backend::choose() == Backend::Portal {
        let offer = portal::offer().flatten();
        return listed(offer, portal::has_last())
            .map(|choice| describe_choice(choice, offer))
            .collect();
    }
    let Some(server) = server() else {
        return Vec::new();
    };
    let mut found = displays_of(&server);
    found.extend(open_windows(&server));
    found
}

/// The first one is there in any case, and opens the dialog as long as nothing was chosen. Without a
/// portal, starting it tells what to install, while an empty list would only look as if this
/// computer had no screen.
fn listed(offer: Option<Offer>, chosen: bool) -> impl Iterator<Item = Choice> {
    let offered = move |choice| offer.is_some_and(|offer| offer.has(choice));
    Choice::ALL.into_iter().filter(move |choice| match choice {
        Choice::Last => true,
        Choice::New => chosen && offered(Choice::New),
        Choice::Virtual => offered(Choice::Virtual),
    })
}

/// With the portal also what [`sources`] does not list now: the portal may not have answered yet,
/// and what was dismissed can be asked for again.
pub(super) fn displays() -> Vec<SourceInfo> {
    if Backend::choose() == Backend::Portal {
        let offer = portal::offer();
        return (Choice::ALL.into_iter())
            .filter(|choice| is_possible(*choice, offer))
            .map(|choice| describe_choice(choice, offer.flatten()))
            .collect();
    }
    server().map_or_else(Vec::new, |server| displays_of(&server))
}

/// A portal whose part for this desktop has ended offers nothing, for ever if nobody uses it. Starting
/// a capture wakes that part up.
fn is_possible(choice: Choice, offer: Option<Option<Offer>>) -> bool {
    match offer {
        Some(Some(offer)) => offer.has(choice) || offer.is_empty() && choice != Choice::Virtual,
        Some(None) => false,
        None => true,
    }
}

pub(super) fn is_open(handle: isize) -> bool {
    let Some((server, window)) = server().zip(u32::try_from(handle).ok()) else {
        return false;
    };
    let attributes = server.conn.get_window_attributes(window);
    let attributes = attributes.ok().and_then(|cookie| cookie.reply().ok());
    attributes.is_some_and(|attributes| {
        attributes.class == WindowClass::INPUT_OUTPUT && window != server.root()
    })
}

pub(super) fn is_minimised(handle: isize) -> bool {
    let found = server().zip(u32::try_from(handle).ok());
    found.is_some_and(|(server, window)| is_hidden(&server, window))
}

pub(super) fn needs_repaint(handle: isize) -> bool {
    let Some((server, window)) = server().zip(u32::try_from(handle).ok()) else {
        return false;
    };
    let Ok(frame) = server.frame_of(window) else {
        return false;
    };
    server.use_composite();
    let named = server.conn.generate_id().is_ok_and(|id| {
        let named = server.conn.composite_name_window_pixmap(frame, id);
        named.is_ok_and(|cookie| cookie.check().is_ok())
    });
    // The name goes away with this connection.
    !named && server.is_covered(frame).unwrap_or(false)
}

/// None without an X server that may be asked.
fn server() -> Option<Server> {
    if Backend::choose() != Backend::X11 {
        return None;
    }
    let server = Server::connect();
    if let Err(err) = &server {
        tracing::debug!(%err, "no screens and windows to capture");
    }
    server.ok()
}

fn describe_choice(choice: Choice, offer: Option<Offer>) -> SourceInfo {
    // Desktops with wlroots share no single windows.
    let only_screens = offer.is_some_and(|offer| offer.has_monitors() && !offer.has_windows());
    // The first name is ONLY_SCREENS of src/shared/sources.ts.
    let (id, name) = match choice {
        Choice::Last if only_screens => ("portal", "Shared screen"),
        Choice::Last => ("portal", "Shared screen or window"),
        Choice::New if only_screens => ("portal-new", "Choose another screen"),
        Choice::New => ("portal-new", "Choose another screen or window"),
        Choice::Virtual => ("portal-virtual", "Extra screen"),
    };
    SourceInfo {
        id: format!("screen:{id}"),
        name: name.to_owned(),
        target: CaptureTarget::Portal(choice),
        display: Some(DisplayInfo {
            id: id.to_owned(),
            width: 0,
            height: 0,
            primary: choice == Choice::Last,
            is_virtual: choice == Choice::Virtual,
        }),
    }
}

fn displays_of(server: &Server) -> Vec<SourceInfo> {
    let monitors = server.monitors().unwrap_or_else(|err| {
        tracing::warn!(%err, "no screens to capture");
        Vec::new()
    });
    let mut found = Vec::new();
    for (index, monitor) in monitors.iter().enumerate() {
        let (output, edid) = describe(server, monitor);
        let mut path = output.clone();
        path.extend(edid.iter().map(|byte| format!("{byte:02x}")));
        let id = stable_id(&path);
        found.push(SourceInfo {
            id: format!("screen:{id}"),
            name: match model(&edid) {
                // Laptop panels only report a part number.
                _ if is_internal(&output) => "Built-in display".to_owned(),
                Some(model) => model,
                None => format!("Screen {}", index + 1),
            },
            target: CaptureTarget::Monitor(monitor.name as isize),
            display: Some(DisplayInfo {
                id,
                width: monitor.area.size.width,
                height: monitor.area.size.height,
                primary: monitor.primary,
                is_virtual: false,
            }),
        });
    }
    // An X server need not have a primary monitor. Then the first one counts as it.
    if !monitors.iter().any(|monitor| monitor.primary)
        && let Some(display) = found.first_mut().and_then(|first| first.display.as_mut())
    {
        display.primary = true;
    }
    found.sort_by_key(|source| !source.display.as_ref().is_some_and(|d| d.primary));
    number_duplicates(&mut found);
    let screens = found
        .iter()
        .map(|source| (source.id.clone(), source.target));
    *SCREENS.lock() = screens.collect();
    found
}

/// The name of the first output of a monitor and what its display says about itself. Of a monitor
/// without an output, like one that `xrandr --setmonitor` made, its own name.
fn describe(server: &Server, monitor: &Monitor) -> (String, Vec<u8>) {
    let conn = &server.conn;
    let ask = |output: u32| -> Result<(String, Vec<u8>), x11rb::errors::ReplyError> {
        let info = conn.randr_get_output_info(output, 0)?;
        let edid = conn.randr_get_output_property(
            output,
            server.atoms.EDID,
            AtomEnum::ANY,
            0,
            256,
            false,
            false,
        )?;
        let name = String::from_utf8_lossy(&info.reply()?.name).into_owned();
        // A server refuses to tell a property that is not there.
        let edid = edid.reply().map(|edid| edid.data).unwrap_or_default();
        Ok((name, edid))
    };
    let found = monitor.outputs.first().and_then(|output| ask(*output).ok());
    found.unwrap_or_else(|| {
        let name = conn.get_atom_name(monitor.name).ok();
        let name = name.and_then(|cookie| cookie.reply().ok());
        let name = name.map(|reply| String::from_utf8_lossy(&reply.name).into_owned());
        (name.unwrap_or_default(), Vec::new())
    })
}

/// The kind of plug that laptops use for their own display.
fn is_internal(output: &str) -> bool {
    ["edp", "lvds", "dsi"]
        .iter()
        .any(|plug| output.to_ascii_lowercase().starts_with(plug))
}

/// The name in an EDID, from the descriptor made for it.
fn model(edid: &[u8]) -> Option<String> {
    let descriptors = edid.get(54..126)?.as_chunks::<18>().0.iter();
    let name = descriptors
        .filter(|part| part[..4] == [0, 0, 0, 0xfc])
        .map(|part| part[5..].split(|byte| *byte == b'\n').next())
        .next()??;
    let name = String::from_utf8_lossy(name).trim().to_owned();
    (!name.is_empty()).then_some(name)
}

/// Front to back.
fn open_windows(server: &Server) -> Vec<SourceInfo> {
    let atoms = &server.atoms;
    let mut windows = server.numbers(server.root(), atoms._NET_CLIENT_LIST_STACKING);
    if windows.is_empty() {
        windows = server.numbers(server.root(), atoms._NET_CLIENT_LIST);
    }
    if windows.is_empty() {
        // Without a window manager every window is directly on the screen.
        let tree = server.conn.query_tree(server.root());
        let tree = tree.ok().and_then(|cookie| cookie.reply().ok());
        windows = tree.map(|tree| tree.children).unwrap_or_default();
    }
    let desktop = server.numbers(server.root(), atoms._NET_CURRENT_DESKTOP);
    let desktop = desktop.first().copied();
    let windows = windows.into_iter().rev();
    windows
        .filter_map(|window| describe_window(server, window, desktop))
        .collect()
}

/// None if people would not call it a window.
fn describe_window(server: &Server, window: Window, desktop: Option<u32>) -> Option<SourceInfo> {
    let atoms = &server.atoms;
    if server.numbers(window, atoms._NET_WM_PID).first() == Some(&std::process::id()) {
        return None;
    }
    let attributes = server
        .conn
        .get_window_attributes(window)
        .ok()?
        .reply()
        .ok()?;
    if attributes.class != WindowClass::INPUT_OUTPUT || attributes.override_redirect {
        return None;
    }
    // Some window managers unmap what is on another desktop, others only say where it is.
    let place = server.numbers(window, atoms._NET_WM_DESKTOP);
    let elsewhere = |desktop| {
        let place = place.first();
        place.is_some_and(|place| *place != ALL_DESKTOPS && *place != desktop)
    };
    if attributes.map_state != MapState::VIEWABLE
        || desktop.is_some_and(elsewhere)
        || is_hidden(server, window)
    {
        return None;
    }
    let states = server.numbers(window, atoms._NET_WM_STATE);
    let kinds = server.numbers(window, atoms._NET_WM_WINDOW_TYPE);
    let shell = [
        atoms._NET_WM_WINDOW_TYPE_DESKTOP,
        atoms._NET_WM_WINDOW_TYPE_DOCK,
    ];
    if states.contains(&atoms._NET_WM_STATE_SKIP_TASKBAR)
        || kinds.iter().any(|kind| shell.contains(kind))
    {
        return None;
    }
    let mut title = server.text(window, atoms._NET_WM_NAME);
    if title.trim().is_empty() {
        title = server.text(window, AtomEnum::WM_NAME.into());
    }
    let title = title.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    (!title.is_empty()).then(|| SourceInfo {
        id: format!("window:{window}"),
        name: title.to_owned(),
        target: CaptureTarget::Window(window as isize),
        display: None,
    })
}

fn is_hidden(server: &Server, window: Window) -> bool {
    let atoms = &server.atoms;
    let states = server.numbers(window, atoms._NET_WM_STATE);
    states.contains(&atoms._NET_WM_STATE_HIDDEN)
        || server.numbers(window, atoms.WM_STATE).first() == Some(&ICONIC)
}

/// Whether the name still belongs to a monitor. For tests of [`super::resolve`].
#[cfg(test)]
pub(super) fn is_monitor(target: CaptureTarget) -> bool {
    let monitors = server().and_then(|server| server.monitors().ok());
    monitors.is_some_and(|monitors| {
        let mut names = monitors.iter().map(|monitor| monitor.name as isize);
        names.any(|name| target == CaptureTarget::Monitor(name))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portal::tests::offer_of;

    #[test]
    fn there_is_always_a_way_to_send_the_screen() {
        let ids = |offer, chosen| -> Vec<String> {
            let sources = listed(offer, chosen).map(|choice| describe_choice(choice, offer));
            sources.map(|source| source.id).collect()
        };
        let (last, new, extra) = (
            "screen:portal",
            "screen:portal-new",
            "screen:portal-virtual",
        );
        // No portal, one that has not answered yet, and one that only opens files.
        assert_eq!(ids(None, false), [last]);
        assert_eq!(ids(None, true), [last]);
        assert_eq!(ids(Some(offer_of(0)), true), [last]);
        assert_eq!(ids(Some(offer_of(3)), false), [last]);
        assert_eq!(ids(Some(offer_of(3)), true), [last, new]);
        assert_eq!(ids(Some(offer_of(7)), true), [last, new, extra]);
    }

    #[test]
    fn a_portal_that_offers_nothing_now_can_still_be_asked() {
        let possible = |offer| Choice::ALL.map(|choice| is_possible(choice, offer));
        assert_eq!(possible(None), [true; 3]);
        assert_eq!(possible(Some(None)), [false; 3]);
        assert_eq!(possible(Some(Some(offer_of(0)))), [true, true, false]);
        assert_eq!(possible(Some(Some(offer_of(3)))), [true, true, false]);
        assert_eq!(possible(Some(Some(offer_of(7)))), [true; 3]);
    }

    #[test]
    fn a_desktop_that_shares_only_screens_offers_no_windows() {
        let name = |choice, sources| describe_choice(choice, Some(offer_of(sources))).name;
        assert_eq!(name(Choice::Last, 1), "Shared screen");
        assert_eq!(name(Choice::New, 1), "Choose another screen");
        assert_eq!(name(Choice::Last, 3), "Shared screen or window");
    }

    #[test]
    fn displays_tell_their_model() {
        let mut edid = vec![0u8; 128];
        assert_eq!(model(&edid), None);
        edid[72..77].copy_from_slice(&[0, 0, 0, 0xfc, 0]);
        edid[77..90].copy_from_slice(b"DELL U2720Q\n ");
        assert_eq!(model(&edid).as_deref(), Some("DELL U2720Q"));
        assert_eq!(model(&edid[..100]), None);
        assert_eq!(model(&[]), None);
    }

    #[test]
    fn laptop_panels_are_recognised() {
        assert!(is_internal("eDP-1") && is_internal("LVDS1") && is_internal("DSI-1"));
        assert!(!is_internal("DP-1") && !is_internal("HDMI-A-1") && !is_internal("screen"));
    }
}
