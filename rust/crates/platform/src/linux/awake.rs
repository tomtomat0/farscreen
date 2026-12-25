//! Keeping the computer and the screen awake: logind, the desktop's screen saver service and the
//! X server's own screen saver.
//!
//! Each request has connections of its own that live as long as it does. Every service here also
//! lets go of what a program held when its connection ends, so nothing outlives a crash.

use super::bus::Bus;
use crate::on_thread;
use crate::seams::Power;
use farscreen_core::{Notices, spawn_logged};
use farscreen_model::NoticeLevel;
use std::any::Any;
use std::cell::RefCell;
use std::io;
use std::rc::Rc;
use tokio::sync::oneshot;
use x11rb::connection::Connection as _;
use x11rb::protocol::screensaver::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;
use zbus::proxy::MethodFlags;
use zbus::zvariant::OwnedFd;
use zbus::{Connection, Proxy};

const WHO: &str = "Farscreen";
const REASON: &str = "Farscreen is sending to another screen";
/// GNOME's flag for "do not become idle".
const GNOME_IDLE: u32 = 8;

pub(crate) struct Inhibitors {
    pub session: Bus,
    pub system: Bus,
    /// The X server whose screen saver and power saving stop as well: `Some(None)` is the one of
    /// `DISPLAY`, `None` is no X server.
    pub x11: Option<Option<String>>,
    /// Until the user was told that the screen may go off.
    pub notices: Rc<RefCell<Option<Rc<Notices>>>>,
}

const NO_SCREEN_SERVICE: &str = "This desktop gives programs no way to keep the screen on. If it goes off \
                                 while you send, change that in the settings of the desktop.";

impl Power for Inhibitors {
    /// Takes effect a moment later; what a service refuses goes to the log.
    fn request(&self, display: bool) -> io::Result<Box<dyn Any>> {
        let (held, mut dropped) = oneshot::channel::<()>();
        let (session, system) = (self.session.clone(), self.system.clone());
        let x11 = self.x11.clone().filter(|_| display);
        let notices = self.notices.clone();
        spawn_logged("keeping the computer awake", async move {
            let screen = async {
                match display {
                    true => Saver::hold(&session).await,
                    false => None,
                }
            };
            let work = async { tokio::join!(hold_computer(&system), screen, hold_x11(x11)) };
            // Given up in the middle, the connections end and with them what they held.
            let (computer, screen, x11) = tokio::select! {
                biased;
                _ = &mut dropped => return Ok(()),
                all = work => all,
            };
            if display && screen.is_none() && x11.is_none() {
                tracing::warn!("no service of this desktop keeps the screen on");
                if let Some(notices) = notices.take() {
                    notices.add(NoticeLevel::Info, NO_SCREEN_SERVICE, None);
                }
            }
            let _ = dropped.await;
            drop((computer, x11));
            if let Some(screen) = screen {
                screen.release().await;
            }
            Ok(())
        });
        Ok(Box::new(held))
    }

    fn report_to(&self, notices: Rc<Notices>) {
        self.notices.replace(Some(notices));
    }
}

/// The lock of logind: held as long as the descriptor is open.
async fn hold_computer(bus: &Bus) -> Option<OwnedFd> {
    let lock = async {
        let bus = bus.connect().await?;
        let manager = Proxy::new(
            &bus,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        )
        .await?;
        let inhibit = async |what: &str| {
            manager
                .call::<_, _, OwnedFd>("Inhibit", &(what, WHO, REASON, "block"))
                .await
        };
        match inhibit("idle:sleep").await {
            Ok(lock) => Ok(lock),
            // A session that is not at the computer may block less.
            Err(e) => {
                tracing::debug!("logind did not block sleep: {e}");
                inhibit("idle").await
            }
        }
    };
    lock.await
        .inspect_err(|e: &zbus::Error| {
            tracing::warn!("logind did not take the request to stay awake: {e}")
        })
        .ok()
}

/// A service that keeps the screen on until its cookie is given back.
struct Service {
    name: &'static str,
    path: &'static str,
    release: &'static str,
}

const SCREEN_SAVER: &str = "org.freedesktop.ScreenSaver";
const GNOME_SESSION: &str = "org.gnome.SessionManager";
const SERVICES: [Service; 3] = [
    Service {
        name: SCREEN_SAVER,
        path: "/org/freedesktop/ScreenSaver",
        release: "UnInhibit",
    },
    // Where older desktops have it.
    Service {
        name: SCREEN_SAVER,
        path: "/ScreenSaver",
        release: "UnInhibit",
    },
    Service {
        name: GNOME_SESSION,
        path: "/org/gnome/SessionManager",
        release: "Uninhibit",
    },
];

struct Saver {
    bus: Connection,
    service: &'static Service,
    cookie: u32,
}

impl Saver {
    async fn hold(bus: &Bus) -> Option<Self> {
        let bus = bus
            .connect()
            .await
            .inspect_err(|e| tracing::debug!("no session bus: {e}"))
            .ok()?;
        for service in &SERVICES {
            match service.inhibit(&bus).await {
                Ok(cookie) => {
                    return Some(Self {
                        bus,
                        service,
                        cookie,
                    });
                }
                Err(e) => tracing::debug!("{} at {}: {e}", service.name, service.path),
            }
        }
        None
    }

    async fn release(self) {
        let released = async {
            let proxy = self.service.proxy(&self.bus).await?;
            // A service that has gone holds nothing any more.
            let flags = MethodFlags::NoAutoStart.into();
            proxy
                .call_with_flags::<_, _, ()>(self.service.release, flags, &self.cookie)
                .await
        };
        if let Err(e) = released.await {
            tracing::debug!("{} did not take the cookie back: {e}", self.service.name);
        }
    }
}

impl Service {
    async fn proxy(&self, bus: &Connection) -> zbus::Result<Proxy<'static>> {
        Proxy::new(bus, self.name, self.path, self.name).await
    }

    async fn inhibit(&self, bus: &Connection) -> zbus::Result<u32> {
        let proxy = self.proxy(bus).await?;
        // Only a service that runs: starting a screen saver to stop it helps nobody.
        let flags = MethodFlags::NoAutoStart.into();
        let cookie = if self.name == GNOME_SESSION {
            let body = (WHO, 0u32, REASON, GNOME_IDLE);
            proxy.call_with_flags("Inhibit", flags, &body).await?
        } else {
            let body = (WHO, REASON);
            proxy.call_with_flags("Inhibit", flags, &body).await?
        };
        cookie.ok_or(zbus::Error::InvalidReply)
    }
}

/// Stops the X server's screen saver and its power saving, for desktops without a service for it.
/// Ends with the connection.
async fn hold_x11(display: Option<Option<String>>) -> Option<RustConnection> {
    let display = display?;
    let work = move || -> Result<RustConnection, Box<dyn std::error::Error + Send + Sync>> {
        let (x11, _) = x11rb::connect(display.as_deref())?;
        // Asking for the version comes first, or the server refuses the rest.
        screensaver::query_version(&x11, 1, 1)?.reply()?;
        x11.screensaver_suspend(1)?.check()?;
        x11.flush()?;
        Ok(x11)
    };
    match on_thread("x11-awake", work).await {
        Ok(Ok(x11)) => Some(x11),
        Ok(Err(e)) => {
            tracing::debug!("the X server's screen saver goes on: {e}");
            None
        }
        Err(e) => {
            tracing::debug!("the X server's screen saver goes on: {e}");
            None
        }
    }
}
