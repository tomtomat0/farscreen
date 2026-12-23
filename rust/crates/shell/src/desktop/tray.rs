//! The tray icon, a StatusNotifierItem. ksni registers it again whenever the tray host comes back.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::Duration,
};

use ksni::{
    Category, OfflineReason, ToolTip, Tray, TrayMethods,
    menu::{MenuItem as Item, StandardItem, SubMenu},
};
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};

use super::{Event, LIMIT, Look, tell};
use crate::{
    handle::ShellHandle,
    menu::{Action, MenuItem},
};

/// After a tray host that is there refused the icon.
const RETRY: Duration = Duration::from_secs(30);

struct Icon {
    shell: ShellHandle,
    look: Look,
    /// Nobody shows it at the moment.
    offline: Arc<AtomicBool>,
}

impl Tray for Icon {
    fn id(&self) -> String {
        "farscreen".into()
    }

    fn title(&self) -> String {
        "Farscreen".into()
    }

    fn category(&self) -> Category {
        Category::ApplicationStatus
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.look
            .pictures
            .iter()
            .map(|p| ksni::Icon {
                width: p.width,
                height: p.height,
                data: p.argb(),
            })
            .collect()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: self.look.tip.clone(),
            ..Default::default()
        }
    }

    fn activate(&mut self, x: i32, y: i32) {
        let token = ksni::current_xdg_activation_token();
        tell(&self.shell, Event::TrayClicked { at: (x, y), token });
    }

    fn menu(&self) -> Vec<Item<Self>> {
        self.look.menu.iter().map(item).collect()
    }

    fn watcher_online(&self) {
        self.offline.store(false, SeqCst);
        tell(&self.shell, Event::TrayShown(true));
    }

    fn watcher_offline(&self, reason: OfflineReason) -> bool {
        tracing::info!(?reason, "nothing shows the tray icon");
        self.offline.store(true, SeqCst);
        tell(&self.shell, Event::TrayShown(false));
        true // it may come later, or come back
    }
}

fn item(from: &MenuItem) -> Item<Icon> {
    match from {
        MenuItem::Separator => Item::Separator,
        MenuItem::Disabled { label } => StandardItem {
            label: label.clone(),
            enabled: false,
            ..Default::default()
        }
        .into(),
        MenuItem::Action { label, action } => StandardItem {
            label: label.clone(),
            activate: chosen(action.clone()),
            ..Default::default()
        }
        .into(),
        MenuItem::Submenu {
            label,
            enabled,
            items,
        } => SubMenu {
            label: label.clone(),
            enabled: *enabled,
            submenu: items.iter().map(item).collect(),
            ..Default::default()
        }
        .into(),
    }
}

fn chosen(action: Action) -> Box<dyn Fn(&mut Icon) + Send> {
    Box::new(move |icon| {
        let (action, token) = (action.clone(), ksni::current_xdg_activation_token());
        tell(&icon.shell, Event::TrayChosen { action, token });
    })
}

pub(super) async fn run(shell: ShellHandle, mut looks: watch::Receiver<Option<Look>>) {
    loop {
        // The sender goes when the shell ends.
        let Ok(look) = looks.wait_for(Option::is_some).await.map(|l| l.clone()) else {
            return;
        };
        let Some(look) = look else { continue };
        let offline = Arc::new(AtomicBool::new(false));
        let icon = Icon {
            shell: shell.clone(),
            look,
            offline: offline.clone(),
        };
        // Without a host now it stays registered for one that comes later, as at sign-in.
        let shown = match timeout(LIMIT, icon.assume_sni_available(true).spawn()).await {
            Ok(Ok(shown)) => shown,
            Ok(Err(ksni::Error::Dbus(e))) => {
                tracing::warn!(%e, "no tray icon");
                return tell(&shell, Event::TrayShown(false));
            }
            failed => {
                match failed {
                    Ok(Err(error)) => tracing::warn!(%error, "the tray refused the icon"),
                    _ => tracing::warn!("the tray does not answer"),
                }
                tell(&shell, Event::TrayShown(false));
                sleep(RETRY).await;
                continue;
            }
        };
        if !offline.load(SeqCst) {
            tell(&shell, Event::TrayShown(true));
        }
        loop {
            if looks.changed().await.is_err() {
                return;
            }
            let next = looks.borrow_and_update().clone();
            if let Some(look) = next {
                // A tray that hangs gets the newest look once it answers again.
                let _ = timeout(LIMIT, shown.update(|icon| icon.look = look)).await;
            }
        }
    }
}
