//! The sign-in entry: `app.farscreen.desktop` in the user's autostart folder, by the Desktop Entry
//! and the Desktop Application Autostart specifications.

use crate::seams::LoginStore;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const FILE: &str = "app.farscreen.desktop";
/// Not a `.desktop` file, so no desktop reads it half written.
const TEMPORARY: &str = "app.farscreen.desktop.new";

/// `$XDG_CONFIG_HOME`, or `~/.config` where it is not set or not absolute.
pub fn config_home() -> Option<PathBuf> {
    config_home_of(std::env::var_os("XDG_CONFIG_HOME"), std::env::home_dir())
}

fn config_home_of(xdg: Option<OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
    let absolute = |p: &PathBuf| p.is_absolute();
    let xdg = xdg.map(PathBuf::from).filter(absolute);
    xdg.or_else(|| Some(home.filter(absolute)?.join(".config")))
}

/// Touches this one file and nothing else in the folder.
pub(crate) struct Autostart(Option<PathBuf>);

impl Autostart {
    pub fn new(config_home: Option<PathBuf>) -> Self {
        Self(config_home.map(|c| c.join("autostart")))
    }

    fn folder(&self) -> io::Result<&Path> {
        let missing = || io::Error::new(io::ErrorKind::NotFound, "this user has no home folder");
        self.0.as_deref().ok_or_else(missing)
    }
}

/// A missing file is `None`.
fn if_there<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

impl LoginStore for Autostart {
    fn read(&self) -> io::Result<Option<String>> {
        let bytes = if_there(std::fs::read(self.folder()?.join(FILE)))?;
        Ok(bytes.map(|b| String::from_utf8_lossy(&b).into_owned()))
    }

    fn write(&self, entry: Option<&str>) -> io::Result<()> {
        let folder = self.folder()?;
        let file = folder.join(FILE);
        let Some(entry) = entry else {
            return if_there(std::fs::remove_file(file)).map(drop);
        };
        std::fs::create_dir_all(folder)?;
        let temporary = folder.join(TEMPORARY);
        let written = std::fs::File::create(&temporary)
            .and_then(|mut f| f.write_all(entry.as_bytes()).and_then(|()| f.sync_all()))
            .and_then(|()| std::fs::rename(&temporary, file));
        if written.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        written
    }
}

/// What the file says about us.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Entry {
    On,
    /// The user switched it off in the desktop's settings.
    SwitchedOff,
    /// It starts another program.
    NotOurs,
}

/// The text of the file. Fails for a path that a desktop entry cannot hold.
pub(crate) fn desktop_entry(exe: &Path) -> io::Result<String> {
    let invalid = |text| io::Error::new(io::ErrorKind::InvalidInput, text);
    let path = exe
        .to_str()
        .ok_or_else(|| invalid("the path of Farscreen is not UTF-8"))?;
    if !exe.is_absolute() || path.contains('=') {
        return Err(invalid(
            "the path of Farscreen does not fit a desktop entry",
        ));
    }
    let exec = escape_value(&format!("{} --hidden", quote_argument(path)));
    // A package that is removed leaves this file behind. With TryExec the desktop then skips it.
    let program = escape_value(path);
    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Farscreen\n\
         Comment=Send your screen, files and sound to other devices\n\
         Exec={exec}\n\
         TryExec={program}\n\
         Icon=app.farscreen\n\
         Terminal=false\n\
         StartupNotify=false\n\
         X-GNOME-Autostart-enabled=true\n"
    ))
}

/// One argument of `Exec`, in double quotes. `%` begins a field code and is doubled.
fn quote_argument(argument: &str) -> String {
    let mut out = String::from("\"");
    for c in argument.chars() {
        match c {
            '"' | '`' | '$' | '\\' => out.extend(['\\', c]),
            '%' => out.push_str("%%"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The escapes that every string in a desktop entry has, on top of the quotes.
fn escape_value(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn unescape_value(value: &str) -> String {
    let mut out = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('s') => out.push(' '),
            Some('\\') | None => out.push('\\'),
            Some(other) => out.extend(['\\', other]),
        }
    }
    out
}

/// The first argument of an unescaped `Exec`: the program.
fn program_of(exec: &str) -> String {
    let mut out = String::new();
    let mut chars = exec.trim_start().chars().peekable();
    let quoted = chars.next_if_eq(&'"').is_some();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted => break,
            ' ' | '\t' if !quoted => break,
            '\\' if quoted => out.extend(chars.next()),
            '%' => out.push(chars.next_if_eq(&'%').unwrap_or('%')),
            c => out.push(c),
        }
    }
    out
}

pub(crate) fn read_entry(text: &str, exe: &Path) -> Entry {
    let mut section = "";
    let (mut program, mut off) = (None, false);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            section = line;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if section != "[Desktop Entry]" || line.starts_with('#') {
            continue;
        }
        let value = value.trim_start();
        match key.trim_end() {
            "Exec" => program = Some(program_of(&unescape_value(value))),
            "Hidden" => off |= value.eq_ignore_ascii_case("true"),
            "X-GNOME-Autostart-enabled" => off |= value.eq_ignore_ascii_case("false"),
            _ => {}
        }
    }
    match program {
        Some(program) if Path::new(&program) != exe => Entry::NotOurs,
        // Some desktops switch an entry off with a file that says nothing else.
        _ if off => Entry::SwitchedOff,
        Some(_) => Entry::On,
        None => Entry::NotOurs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use farscreen_core::testing::TempFolder;

    #[test]
    fn the_program_is_quoted_by_the_desktop_entry_specification_and_read_back() {
        let entry = desktop_entry(Path::new("/usr/bin/farscreen")).unwrap();
        assert!(entry.starts_with("[Desktop Entry]\nType=Application\n"));
        assert!(entry.contains("\nExec=\"/usr/bin/farscreen\" --hidden\n"));
        assert!(entry.contains("\nTryExec=/usr/bin/farscreen\n"));
        let odd = r#"/home/a b/100%/$HOME/`x`/q"q/back\slash/farscreen"#;
        let entry = desktop_entry(Path::new(odd)).unwrap();
        // The quotes of the argument, then every backslash once more for the file.
        let exec =
            r#"Exec="/home/a b/100%%/\\$HOME/\\`x\\`/q\\"q/back\\\\slash/farscreen" --hidden"#;
        assert!(entry.contains(&format!("\n{exec}\n")), "{entry}");
        assert_eq!(read_entry(&entry, Path::new(odd)), Entry::On);
        assert!(desktop_entry(Path::new("/opt/a=b/farscreen")).is_err());
        assert!(desktop_entry(Path::new("farscreen")).is_err());
    }

    #[test]
    fn entries_switched_off_by_the_user_and_entries_of_others_are_told_apart() {
        let ours = Path::new("/usr/bin/farscreen");
        let read = |text: &str| read_entry(text, ours);
        let on = desktop_entry(ours).unwrap();
        assert_eq!(read(&on), Entry::On);
        assert_eq!(read(&format!("{on}Hidden=true\n")), Entry::SwitchedOff);
        let gnome = on.replace("enabled=true", "enabled=false");
        assert_eq!(read(&gnome), Entry::SwitchedOff);
        assert_eq!(
            read("[Desktop Entry]\nHidden=true\n"),
            Entry::SwitchedOff,
            "as some desktops write it"
        );
        let plain = "[Desktop Entry]\nExec = /usr/bin/farscreen --hidden\nHidden = false\n";
        assert_eq!(read(plain), Entry::On);
        let other = "[Desktop Entry]\nExec=/opt/other/farscreen\nHidden=true\n";
        assert_eq!(read(other), Entry::NotOurs);
        assert_eq!(read(""), Entry::NotOurs);
        // Another group, such as an action, does not count.
        let action = format!("{on}\n[Desktop Action x]\nExec=/bin/false\nHidden=true\n");
        assert_eq!(read(&action), Entry::On);
    }

    #[test]
    fn the_file_is_written_read_and_removed_and_others_stay() {
        let home = TempFolder::new();
        let store = Autostart::new(Some(home.path().join("config")));
        assert_eq!(store.read().unwrap(), None);
        store.write(None).unwrap();
        assert!(!home.path().join("config").exists(), "nothing was made");
        store.write(Some("one")).unwrap();
        let folder = home.path().join("config/autostart");
        std::fs::write(folder.join("other.desktop"), "x").unwrap();
        store.write(Some("two")).unwrap();
        assert_eq!(store.read().unwrap().as_deref(), Some("two"));
        let names = || {
            let entries = std::fs::read_dir(&folder).unwrap();
            let mut names: Vec<_> = entries.map(|e| e.unwrap().file_name()).collect();
            names.sort();
            names
        };
        assert_eq!(names(), [FILE, "other.desktop"]);
        store.write(None).unwrap();
        assert_eq!(names(), ["other.desktop"]);
        assert!(Autostart::new(None).write(Some("x")).is_err());
    }

    #[test]
    fn the_config_folder_follows_the_variable_when_it_is_absolute() {
        let of = |xdg: Option<&str>| config_home_of(xdg.map(Into::into), Some("/home/u".into()));
        assert_eq!(of(Some("/cfg")), Some("/cfg".into()));
        assert_eq!(of(Some("cfg")), Some("/home/u/.config".into()));
        assert_eq!(of(None), Some("/home/u/.config".into()));
        assert_eq!(config_home_of(None, None), None);
    }
}
