//! Virtual display, firewall check, remote input and other Windows services: keep-awake, the
//! sign-in entry, URLs, the file dialog and helper programs in a job object.
//!
//! Everything that changes the computer sits behind a seam (`seams.rs`); tests use fakes and
//! never run it.

#![deny(clippy::await_holding_refcell_ref)]

mod classify;
mod firewall;
mod input;
mod job;
mod scripts;
mod seams;
mod service;
mod vdd;
mod windows_calls;

#[cfg(test)]
mod tests;

pub use service::{Platform, PlatformDeps};

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

/// The Windows folder, for programs of the system.
fn system_root() -> String {
    std::env::var("SystemRoot")
        .or_else(|_| std::env::var("windir"))
        .unwrap_or_else(|_| r"C:\Windows".into())
}

fn real_seams() -> seams::Seams {
    seams::Seams {
        scripts: Rc::new(scripts::PowerShell::new()),
        elevator: Rc::new(windows_calls::RunAs),
        vdd: Rc::new(vdd::VddClient::new(vdd::VDD_PIPE)),
        launcher: Rc::new(windows_calls::Shell),
        power: Rc::new(windows_calls::PowerRequests),
        login: Rc::new(windows_calls::RunKey),
        picker: Rc::new(windows_calls::FileDialog),
        sink: Arc::new(input::send::SendInputSink),
        exe: std::env::current_exe().unwrap_or_default(),
        input: input::InputTiming::default(),
        switch_wait: Duration::from_secs(25),
        switch_poll: Duration::from_millis(1500),
    }
}
