//! The few Windows calls of app itself: the app id, message boxes and the installed folder.

use std::path::{Path, PathBuf};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use windows::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_ICONERROR, MB_ICONQUESTION, MB_SETFOREGROUND, MB_YESNO, MessageBoxW,
};
use windows::core::{HSTRING, PCWSTR};

/// The app id of the installer (7.1). Windows groups our notifications and taskbar entries by it.
pub const APP_USER_MODEL_ID: &str = "app.farscreen.desktop";
/// The uninstall entry that electron-builder makes for that app id.
const UNINSTALL_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\597c7842-3f17-5941-8eee-2649de727d08";
/// Beside the exe of an installed copy.
const UNINSTALLER: &str = "Uninstall Farscreen.exe";

/// What sessions say when the session of Windows ends.
pub const SESSION_ENDS: &str = "Windows is shutting down.";
/// The sign-in entry could not be written.
pub const LOGIN_ITEM_FAILED: &str =
    "Windows did not let Farscreen change whether it starts at sign-in.";

/// Where the data folder of every profile is: `%APPDATA%`.
pub fn data_home() -> PathBuf {
    std::env::var_os("APPDATA").map_or_else(std::env::temp_dir, PathBuf::from)
}

/// The name of this computer.
pub fn computer_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

/// Why the data folder cannot be used.
pub fn lock_failed(_data_dir: &Path, _error: &std::io::Error) -> String {
    "An older version of Farscreen is still running. Quit it from its icon next to the clock, then \
     open Farscreen again."
        .into()
}

/// Ends the process.
pub fn end_process(code: i32) -> ! {
    std::process::exit(code)
}

/// Sets the app id of this process, before any window exists.
pub fn set_app_id() {
    // SAFETY: the string outlives the call.
    if let Err(error) =
        unsafe { SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(APP_USER_MODEL_ID)) }
    {
        tracing::warn!("could not set the app id: {error}");
    }
}

/// A plain error message that waits for the user.
pub fn show_error(title: &str, text: &str) {
    // SAFETY: both strings outlive the call.
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            &HSTRING::from(title),
            MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

/// A yes or no question; true for yes.
pub fn ask(text: &str) -> bool {
    // SAFETY: both strings outlive the call.
    let answer = unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            &HSTRING::from("Farscreen"),
            MB_YESNO | MB_ICONQUESTION | MB_SETFOREGROUND,
        )
    };
    answer == IDYES
}

/// The folder of this copy when it was installed with the installer: `Uninstall Farscreen.exe`
/// lies beside the exe and the uninstall entry names it (7.2). Otherwise this copy cannot update
/// itself.
pub fn install_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let folder = exe.parent()?.to_owned();
    if !folder.join(UNINSTALLER).is_file() {
        return None;
    }
    let entry = read_string(UNINSTALL_KEY, "UninstallString")?;
    names_folder(&entry, &folder).then_some(folder)
}

/// Whether the uninstall command of the entry starts the uninstaller in `folder`.
pub fn names_folder(command: &str, folder: &Path) -> bool {
    let program = command.trim().trim_start_matches('"');
    let program = program.split('"').next().unwrap_or(program);
    let expected = folder.join(UNINSTALLER);
    program.eq_ignore_ascii_case(&expected.to_string_lossy())
}

fn read_string(key: &str, value: &str) -> Option<String> {
    let (key, value) = (HSTRING::from(key), HSTRING::from(value));
    let mut buffer = vec![0u16; 1024];
    let mut bytes = (buffer.len() * 2) as u32;
    // SAFETY: the buffer and its size in bytes are passed together and outlive the call.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if status.is_err() {
        return None;
    }
    let length = (bytes as usize / 2).min(buffer.len());
    let text = String::from_utf16_lossy(&buffer[..length]);
    Some(text.trim_end_matches('\0').to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_uninstall_entry_must_name_this_folder() {
        let folder = Path::new(r"C:\Users\u\AppData\Local\Programs\farscreen");
        let entry =
            r#""C:\Users\u\AppData\Local\Programs\farscreen\Uninstall Farscreen.exe" /currentuser"#;
        assert!(names_folder(entry, folder));
        let upper = entry
            .to_uppercase()
            .replace("UNINSTALL FARSCREEN.EXE", "Uninstall Farscreen.exe");
        assert!(names_folder(&upper, folder));
        assert!(!names_folder(entry, Path::new(r"D:\copy\farscreen")));
        assert!(!names_folder("", folder));
    }
}
