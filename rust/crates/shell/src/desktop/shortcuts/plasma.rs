//! The keys that Plasma has for a shortcut, which do not depend on the language of the desktop: its service
//! for global shortcuts tells the numbers of Qt.

use zbus::{Connection, Proxy, proxy::MethodFlags};

use crate::{
    desktop::APP_ID,
    hotkey::{accelerator, read_qt},
};

pub(super) const SERVICE: &str = "org.kde.kglobalaccel";
pub(super) const PATH: &str = "/kglobalaccel";

/// As the settings write them, or `None` for keys that they do not take. Of several the first counts.
pub(super) async fn keys(bus: &Connection, name: &str) -> Option<String> {
    let service = Proxy::new(bus, SERVICE, PATH, "org.kde.KGlobalAccel");
    let service = service.await.ok()?;
    let action = (vec![APP_ID, name, "", ""],);
    let flags = MethodFlags::NoAutoStart.into();
    let keys = service.call_with_flags("shortcut", flags, &action).await;
    let keys: Vec<i32> = keys.ok()??;
    read_qt(keys.first()?.cast_unsigned()).map(|key| accelerator(&key))
}
