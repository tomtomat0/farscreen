//! Connections to the message buses. Every call on them has a time limit.

use std::io;
use std::sync::Arc;
use std::time::Duration;
use zbus::connection::Builder;
use zbus::fdo::DBusProxy;
use zbus::names::BusName;
use zbus::{Connection, Proxy};

const CONNECT_LIMIT: Duration = Duration::from_secs(5);
/// For one method call. The portal is started by the first call and may need a while.
const CALL_LIMIT: Duration = Duration::from_secs(15);

pub(crate) const PORTAL: &str = "org.freedesktop.portal.Desktop";
pub(crate) const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";

/// Which bus to talk to. Tests name their own.
#[derive(Debug, Clone)]
pub(crate) enum Bus {
    Session,
    System,
    #[cfg(test)]
    At(String),
}

impl Bus {
    /// A connection of its own: what a service holds for it ends when it is dropped.
    pub async fn connect(&self) -> zbus::Result<Connection> {
        let builder = match self {
            Self::Session => Builder::session()?,
            Self::System => Builder::system()?,
            #[cfg(test)]
            Self::At(address) => Builder::address(address.as_str())?,
        };
        let connecting = builder.method_timeout(CALL_LIMIT).build();
        match tokio::time::timeout(CONNECT_LIMIT, connecting).await {
            Ok(result) => result,
            Err(_) => Err(zbus::Error::InputOutput(Arc::new(
                io::ErrorKind::TimedOut.into(),
            ))),
        }
    }
}

/// The `version` property of a portal interface. Fails where nothing provides the interface.
pub(crate) async fn portal_version(bus: &Connection, interface: &str) -> zbus::Result<u32> {
    portal_property(bus, interface, "version").await
}

/// A number among the properties of a portal interface.
pub(crate) async fn portal_property(
    bus: &Connection,
    interface: &str,
    name: &str,
) -> zbus::Result<u32> {
    // Asked directly: a `Proxy` would first load and then watch all properties.
    let proxy = Proxy::new(bus, PORTAL, PORTAL_PATH, "org.freedesktop.DBus.Properties").await?;
    let value: zbus::zvariant::OwnedValue = proxy.call("Get", &(interface, name)).await?;
    Ok(u32::try_from(value)?)
}

/// Waits until the program that owns `name` now has gone. Create it before the call whose answer
/// would then never come.
pub(crate) async fn watch_owner(
    bus: &Connection,
    name: &'static str,
) -> zbus::Result<impl Future<Output = ()> + use<>> {
    use futures_util::StreamExt;
    let proxy = DBusProxy::new(bus).await?;
    let mut changes = proxy
        .receive_name_owner_changed_with_args(&[(0, name)])
        .await?;
    Ok(async move {
        while let Some(change) = changes.next().await {
            if change
                .args()
                .is_ok_and(|a| a.name == name && a.old_owner.is_some())
            {
                return;
            }
        }
    })
}

/// Whether some program provides `name` now. Starts nothing.
pub(crate) async fn has_owner(bus: &Connection, name: &str) -> zbus::Result<bool> {
    let name = BusName::try_from(name)?;
    Ok(DBusProxy::new(bus).await?.name_has_owner(name).await?)
}
