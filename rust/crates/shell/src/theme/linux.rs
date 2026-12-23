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
            dark_taskbar: dark || !follows_scheme(&desktop),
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

/// Whether the panel with the tray is light on a light desktop. That of GNOME is always black, and
/// most others are dark unless the user changes them; nobody can be asked.
fn follows_scheme(desktop: &str) -> bool {
    desktop
        .split(':')
        .any(|d| matches!(d, "KDE" | "LXQt" | "Budgie" | "X-Cinnamon"))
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
        assert!(follows_scheme("KDE"));
        assert!(!follows_scheme("ubuntu:GNOME") && !follows_scheme(""));
    }
}
