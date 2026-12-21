//! Farscreen.exe: a tray program without a console window in release builds.

#![cfg_attr(farscreen_release, windows_subsystem = "windows")]

fn main() {
    std::process::exit(farscreen_app::run());
}
