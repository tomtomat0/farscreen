//! A message in a window of its own, for the time when no shell runs.

use gtk::prelude::*;

use crate::{display::start_gtk, error::Result, shell::MainThread};

/// Shows a message and waits until the user closes it. For the start, before there is a
/// [`Shell`](crate::Shell), and for when none could start; on the same thread as the shell, as GTK
/// stays with it. Fails when there is no display. Linux only: Windows has a call for this.
pub fn show_message(title: &str, text: &str, error: bool) -> Result<()> {
    let _main = MainThread::enter()?;
    start_gtk()?;
    let kind = if error {
        gtk::MessageType::Error
    } else {
        gtk::MessageType::Info
    };
    let dialog = gtk::MessageDialog::new(
        None::<&gtk::Window>,
        gtk::DialogFlags::empty(),
        kind,
        gtk::ButtonsType::Close,
        title,
    );
    dialog.set_title("Farscreen");
    dialog.set_secondary_text(Some(text));
    dialog.run();
    // SAFETY: nothing else has it, and it is not used again.
    unsafe { dialog.destroy() };
    // Until the display knows that it is gone.
    while gtk::events_pending() {
        gtk::main_iteration();
    }
    Ok(())
}
