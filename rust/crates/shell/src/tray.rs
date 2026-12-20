//! The notification area icon and its native menu.

use std::{
    cell::{Cell, RefCell},
    mem::size_of,
};

use windows::{
    Win32::{
        Foundation::{HWND, POINT},
        UI::{
            HiDpi::GetSystemMetricsForDpi,
            Shell::{
                NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_LARGE_ICON,
                NIIF_NOSOUND, NIIF_RESPECT_QUIET_TIME, NIIF_USER, NIM_ADD, NIM_DELETE, NIM_MODIFY,
                NIM_SETFOCUS, NIM_SETVERSION, NOTIFY_ICON_MESSAGE, NOTIFYICON_VERSION_4,
                NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect, Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, DestroyMenu, HMENU, MF_GRAYED, MF_POPUP,
                MF_SEPARATOR, MF_STRING, SM_CXICON, SM_CXSMICON, SYSTEM_METRICS_INDEX,
                SetForegroundWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_NULL,
            },
        },
    },
    core::PCWSTR,
};

use crate::{
    assets::Assets,
    error::{Result, ShellError},
    icon::Icon,
    menu::{Action, MenuItem},
    placement::Rect,
    state::cut,
    win::{display_of, from_win, post, wide},
};

const ICON_ID: u32 = 1;
const BALLOON_ICON: &str = "assets/icon.ico";

pub struct Tray {
    owner: HWND,
    /// Message the icon sends to `owner`.
    message: u32,
    /// Explorer has the icon as described in `shown`.
    added: Cell<bool>,
    shown: RefCell<Shown>,
    icon: RefCell<Option<Icon>>,
    /// Of the last balloon. Windows does not say when it has copied the picture.
    balloon_icon: RefCell<Option<Icon>>,
}

#[derive(Clone, PartialEq, Default)]
struct Shown {
    image: &'static str,
    size: i32,
    tip: String,
}

impl Tray {
    pub fn new(owner: HWND, message: u32) -> Self {
        Self {
            owner,
            message,
            added: Cell::new(false),
            shown: RefCell::default(),
            icon: RefCell::default(),
            balloon_icon: RefCell::default(),
        }
    }

    /// Adds the icon, or changes it when something is different.
    pub fn update(
        &self,
        assets: &dyn Assets,
        dark_taskbar: bool,
        sending: bool,
        tip: String,
    ) -> Result<()> {
        let image = match (sending, dark_taskbar) {
            (true, _) => "assets/tray-active.ico",
            (false, true) => "assets/tray-light.ico",
            (false, false) => "assets/tray-dark.ico",
        };
        let size = icon_size(SM_CXSMICON).max(16);
        let next = Shown { image, size, tip };
        let added = self.added.get();
        if added && *self.shown.borrow() == next {
            return Ok(());
        }
        let same_icon = {
            let shown = self.shown.borrow();
            shown.image == image && shown.size == size && self.icon.borrow().is_some()
        };
        // The old icon stays alive until Explorer has the new one.
        let mut previous = None;
        if !same_icon {
            let bytes = assets
                .read(image)
                .ok_or_else(|| ShellError::Asset(image.into()))?;
            previous = self
                .icon
                .replace(Some(Icon::from_ico(image, &bytes, size)?));
        }
        let mut data = self.data();
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = self.message;
        data.hIcon = self
            .icon
            .borrow()
            .as_ref()
            .map(Icon::handle)
            .unwrap_or_default();
        fill(&mut data.szTip, &next.tip);
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4; // only read by NIM_SETVERSION
        let done = place(added, |message| notify(message, &data));
        drop(previous);
        self.added.set(done);
        *self.shown.borrow_mut() = next;
        if done {
            Ok(())
        } else {
            Err(ShellError::TrayIcon)
        }
    }

    /// Shows a balloon, which Windows 10 and 11 turn into a notification. NIN_BALLOONUSERCLICK tells
    /// when it was clicked.
    pub fn balloon(&self, assets: &dyn Assets, title: &str, text: &str) -> Result<()> {
        if !self.added.get() {
            return Err(ShellError::TrayIcon);
        }
        let mut data = self.data();
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_NOSOUND | NIIF_RESPECT_QUIET_TIME;
        let (title, text) = balloon_texts(title, text);
        fill(&mut data.szInfoTitle, title);
        fill(&mut data.szInfo, text);
        let icon = assets
            .read(BALLOON_ICON)
            .and_then(|b| Icon::from_ico(BALLOON_ICON, &b, icon_size(SM_CXICON).max(32)).ok());
        if let Some(icon) = &icon {
            data.dwInfoFlags |= NIIF_USER | NIIF_LARGE_ICON;
            data.hBalloonIcon = icon.handle();
        }
        let shown = notify(NIM_MODIFY, &data);
        let previous = self.balloon_icon.replace(icon);
        drop(previous);
        if shown {
            Ok(())
        } else {
            Err(ShellError::TrayIcon)
        }
    }

    /// For TaskbarCreated: Explorer has restarted and forgot the icon, or the DPI has changed. The
    /// next `update` adds it again.
    pub fn forget(&self) {
        self.added.set(false);
    }

    /// Also when adding it seemed to fail, as Explorer may have it anyway.
    pub fn remove(&self) {
        self.added.set(false);
        notify(NIM_DELETE, &self.data());
    }

    pub fn rect(&self) -> Option<Rect> {
        if !self.added.get() {
            return None;
        }
        let id = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: self.owner,
            uID: ICON_ID,
            ..Default::default()
        };
        // SAFETY: cbSize is set and the pointer outlives the call.
        unsafe { Shell_NotifyIconGetRect(&id) }.ok().map(from_win)
    }

    /// Shows the menu at `at` and waits until it closes. Messages are handled meanwhile, so the
    /// caller must not hold any borrow.
    pub fn popup(&self, items: &[MenuItem], at: (i32, i32)) -> Result<Option<Action>> {
        let mut actions = Vec::new();
        let menu = Menu::build(items, &mut actions)?;
        // SAFETY: the menu and the owner window live until after the call.
        let chosen = unsafe {
            // Without the foreground a click elsewhere would not close the menu, see TrackPopupMenuEx.
            let _ = SetForegroundWindow(self.owner);
            TrackPopupMenuEx(
                menu.0,
                (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
                at.0,
                at.1,
                self.owner,
                None,
            )
            .0
        };
        post(self.owner, WM_NULL, 0, 0);
        if chosen == 0 {
            notify(NIM_SETFOCUS, &self.data());
        }
        Ok(usize::try_from(chosen)
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| actions.into_iter().nth(i)))
    }

    fn data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.owner,
            uID: ICON_ID,
            ..Default::default()
        }
    }
}

/// A balloon without a text is the request to take the last one away, so a lone title becomes the text.
fn balloon_texts<'a>(title: &'a str, text: &'a str) -> (&'a str, &'a str) {
    if text.trim().is_empty() {
        ("", title)
    } else {
        (title, text)
    }
}

/// Copies what fits, with an ellipsis when that is not all. The rest of `to` must be zero.
fn fill(to: &mut [u16], text: &str) {
    let room = to.len() - 1;
    for (to, from) in to.iter_mut().zip(cut(text, room).encode_utf16()) {
        *to = from;
    }
}

/// Of the primary display, where the notification area is.
fn icon_size(metric: SYSTEM_METRICS_INDEX) -> i32 {
    let dpi = display_of(None).map_or(96.0, |(_, scale)| scale * 96.0) as u32;
    // SAFETY: a plain query.
    unsafe { GetSystemMetricsForDpi(metric, dpi) }
}

/// Changes the icon, or adds it. A failure does not say whether Explorer has the icon: it may have
/// been too busy to answer in time, or only refused the version. NIM_ADD fails for an icon that is
/// there, now and on every later try, so whatever is there goes first.
fn place(added: bool, mut notify: impl FnMut(NOTIFY_ICON_MESSAGE) -> bool) -> bool {
    if added && notify(NIM_MODIFY) {
        return true;
    }
    notify(NIM_DELETE);
    notify(NIM_ADD) && notify(NIM_SETVERSION)
}

fn notify(message: NOTIFY_ICON_MESSAGE, data: &NOTIFYICONDATAW) -> bool {
    // SAFETY: cbSize is set and the pointer outlives the call.
    unsafe { Shell_NotifyIconW(message, data) }.as_bool()
}

struct Menu(HMENU);

impl Menu {
    /// Item ids are positions in `actions` plus one, as 0 means nothing was chosen.
    fn build(items: &[MenuItem], actions: &mut Vec<Action>) -> Result<Self> {
        // SAFETY: the strings outlive the calls; Windows copies them.
        unsafe {
            let menu = Self(CreatePopupMenu()?);
            for item in items {
                match item {
                    MenuItem::Separator => AppendMenuW(menu.0, MF_SEPARATOR, 0, PCWSTR::null())?,
                    MenuItem::Disabled { label } => AppendMenuW(
                        menu.0,
                        MF_STRING | MF_GRAYED,
                        0,
                        PCWSTR(wide(label).as_ptr()),
                    )?,
                    MenuItem::Action { label, action } => {
                        actions.push(action.clone());
                        AppendMenuW(
                            menu.0,
                            MF_STRING,
                            actions.len(),
                            PCWSTR(wide(label).as_ptr()),
                        )?;
                    }
                    MenuItem::Submenu {
                        label,
                        enabled,
                        items,
                    } => {
                        let sub = Self::build(items, actions)?;
                        let flags = if *enabled {
                            MF_POPUP
                        } else {
                            MF_POPUP | MF_GRAYED
                        };
                        AppendMenuW(
                            menu.0,
                            flags,
                            sub.0.0 as usize,
                            PCWSTR(wide(label).as_ptr()),
                        )?;
                        // The parent destroys it from here on.
                        std::mem::forget(sub);
                    }
                }
            }
            Ok(menu)
        }
    }
}

impl Drop for Menu {
    fn drop(&mut self) {
        // SAFETY: created by CreatePopupMenu and not attached to another menu.
        let _ = unsafe { DestroyMenu(self.0) };
    }
}

pub fn point_from_wparam(wparam: usize) -> (i32, i32) {
    // Signed, as displays left of or above the primary one have negative coordinates.
    let p = POINT {
        x: i32::from(wparam as u16 as i16),
        y: i32::from((wparam >> 16) as u16 as i16),
    };
    (p.x, p.y)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Explorer, refusing the calls whose numbers are in `refuse`. A refused NIM_ADD has still added
    /// the icon, as after a timeout.
    struct Explorer {
        has_icon: bool,
        calls: usize,
        refuse: &'static [usize],
    }

    impl Explorer {
        fn notify(&mut self, message: NOTIFY_ICON_MESSAGE) -> bool {
            let refused = self.refuse.contains(&self.calls);
            self.calls += 1;
            let had = self.has_icon;
            match message {
                NIM_ADD => self.has_icon = true,
                NIM_DELETE if !refused => self.has_icon = false,
                _ => {}
            }
            !refused && had != (message == NIM_ADD)
        }
    }

    #[test]
    fn the_icon_comes_back_after_any_refusal() {
        // The numbers count: delete, add, version, then modify.
        for refuse in [
            &[][..],
            &[1],
            &[2],
            &[3],
            &[3, 4],
            &[3, 5],
            &[1, 4],
            &[2, 5],
        ] {
            let mut explorer = Explorer {
                has_icon: false,
                calls: 0,
                refuse,
            };
            let mut added = false;
            for _ in 0..4 {
                added = place(added, |m| explorer.notify(m));
            }
            assert!(added && explorer.has_icon, "{refuse:?}");
        }
    }

    #[test]
    fn balloon_texts_fit_and_are_never_empty() {
        let read = |a: &[u16]| {
            let end = a.iter().position(|c| *c == 0).unwrap_or(a.len());
            (end, String::from_utf16_lossy(&a[..end]))
        };
        let mut title = [0; 64];
        fill(&mut title, "Sending to Living room");
        assert_eq!(read(&title).1, "Sending to Living room");
        let mut title = [0; 64];
        fill(&mut title, &"\u{1f3b5}".repeat(40));
        // 63 units, but a character of two units is never cut in half.
        assert_eq!(read(&title), (63, "\u{1f3b5}".repeat(31) + "…"));
        let mut text = [0; 256];
        fill(&mut text, &"a".repeat(255));
        assert_eq!(read(&text), (255, "a".repeat(255)));

        assert_eq!(balloon_texts("Title", "Text"), ("Title", "Text"));
        assert_eq!(balloon_texts("Title", " "), ("", "Title"));
    }

    #[test]
    fn a_change_is_one_call() {
        let mut calls = Vec::new();
        assert!(place(true, |m| {
            calls.push(m);
            true
        }));
        assert_eq!(calls, [NIM_MODIFY]);
    }
}
