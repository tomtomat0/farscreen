//! Farscreen.exe: a tray program without a console window in release builds. On Linux the packages
//! install it as `farscreen`.

#![cfg_attr(farscreen_release, windows_subsystem = "windows")]

fn main() {
    farscreen_app::end_process(farscreen_app::run());
}
