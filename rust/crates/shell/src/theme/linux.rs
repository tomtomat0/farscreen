//! What the desktop uses, and how GTK follows.

use gtk::prelude::*;

use super::Theme;
use crate::state::ThemeChoice;

/// The line around the panel, `--line` of src/ui/app.css.
const LINE: [&str; 2] = ["#cbd0e6", "#35427f"];
/// Class of the panel while it has no title bar.
pub(crate) const FRAMED: &str = "farscreen-panel";

impl Theme {
    /// `dark` is what the desktop prefers.
    pub fn new(choice: ThemeChoice, dark: bool) -> Self {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        Self {
            dark: match choice {
                ThemeChoice::Dark => true,
                ThemeChoice::Light => false,
                ThemeChoice::System => dark,
            },
            dark_taskbar: dark || panel(&desktop) != Panel::LikeWindows,
            choice,
        }
    }

    /// Title bars, GTK's own widgets, and with them `prefers-color-scheme` in the pages.
    pub fn apply(&self, style: &gtk::CssProvider) {
        if let Some(settings) = gtk::Settings::default() {
            settings.set_gtk_application_prefer_dark_theme(self.dark);
        }
        let (r, g, b) = self.background();
        let line = LINE[usize::from(self.dark)];
        let css = format!(
            "window {{ background: rgb({r},{g},{b}); }} window.{FRAMED} {{ background: {line}; }}"
        );
        if let Err(e) = style.load_from_data(css.as_bytes()) {
            tracing::warn!(%e, "could not change the colours of the windows");
        }
    }
}

/// The panel with the tray.
#[derive(Debug, PartialEq)]
enum Panel {
    /// Light on a light desktop.
    LikeWindows,
    Black,
    /// The panels of XFCE and MATE have the colours of their theme or of the user, whatever the windows have,
    /// and nobody can be asked.
    Unknown,
}

fn panel(desktop: &str) -> Panel {
    let is = |names: &[&str]| desktop.split(':').any(|d| names.contains(&d));
    if is(&["KDE", "LXQt", "Budgie", "X-Cinnamon"]) {
        Panel::LikeWindows
    } else if is(&["GNOME"]) {
        Panel::Black
    } else {
        Panel::Unknown
    }
}

/// Whether the tray icon has to be seen on light and dark ground alike.
pub(crate) fn is_panel_unknown() -> bool {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    panel(&desktop) == Panel::Unknown
}

/// Without the portal, dark is what the theme of GTK says.
pub(crate) fn gtk_is_dark() -> bool {
    gtk::Settings::default().is_some_and(|settings| {
        let name = settings.gtk_theme_name().unwrap_or_default().to_lowercase();
        settings.is_gtk_application_prefer_dark_theme()
            || name.ends_with("-dark")
            || name.ends_with(":dark")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_choice_of_the_user_comes_first() {
        for (choice, system, dark) in [
            (ThemeChoice::System, true, true),
            (ThemeChoice::System, false, false),
            (ThemeChoice::Dark, false, true),
            (ThemeChoice::Light, true, false),
        ] {
            assert_eq!(Theme::new(choice, system).dark, dark, "{choice:?} {system}");
        }
        assert_eq!(panel("KDE"), Panel::LikeWindows);
        assert_eq!(panel("Budgie:GNOME"), Panel::LikeWindows);
        assert_eq!(panel("ubuntu:GNOME"), Panel::Black);
        for desktop in ["XFCE", "MATE", "sway", ""] {
            assert_eq!(panel(desktop), Panel::Unknown);
        }
    }
}
