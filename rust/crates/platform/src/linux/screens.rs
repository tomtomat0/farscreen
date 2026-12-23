//! Whether the desktop can add a screen that exists only for us.

use super::bus::{Bus, portal_property};
use crate::seams::{ExtraScreen, Screens};
use farscreen_core::Task;

const SCREEN_CAST: &str = "org.freedesktop.portal.ScreenCast";
/// `VIRTUAL` in `AvailableSourceTypes`.
const VIRTUAL: u32 = 4;

/// Asks the ScreenCast portal of a Wayland desktop. Opens no dialog.
pub(crate) struct ScreenPortal {
    pub wayland: bool,
    pub bus: Bus,
}

impl Screens for ScreenPortal {
    fn extra_screen(&self) -> Task<ExtraScreen> {
        let (wayland, bus) = (self.wayland, self.bus.clone());
        Box::pin(async move {
            if !wayland {
                return ExtraScreen::X11;
            }
            let types = async {
                let bus = bus.connect().await?;
                portal_property(&bus, SCREEN_CAST, "AvailableSourceTypes").await
            };
            match types.await {
                Ok(types) if types & VIRTUAL != 0 => ExtraScreen::Portal,
                Ok(_) => ExtraScreen::NotOffered,
                Err(e) => {
                    tracing::info!("the desktop does not say which screens it can share: {e}");
                    ExtraScreen::Unknown
                }
            }
        })
    }
}
