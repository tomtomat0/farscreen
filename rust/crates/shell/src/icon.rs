//! Icons from the bytes of an .ico file, so they need no file or resource of their own.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub(crate) use self::linux::Picture;
#[cfg(windows)]
pub(crate) use self::windows::Icon;

/// The icon for the tray. An active one looks the same on every taskbar.
#[cfg(windows)]
pub(crate) fn tray_image(sending: bool, dark_taskbar: bool) -> &'static str {
    match (sending, dark_taskbar) {
        (true, _) => "assets/tray-active.ico",
        (false, true) => "assets/tray-light.ico",
        (false, false) => "assets/tray-dark.ico",
    }
}

/// The icon for the tray. On Linux the panel can be light while sending, too.
#[cfg(target_os = "linux")]
pub(crate) fn tray_image(sending: bool, dark_taskbar: bool) -> &'static str {
    match (sending, dark_taskbar) {
        (true, true) => "assets/tray-linux-active-light.ico",
        (true, false) => "assets/tray-linux-active-dark.ico",
        (false, true) => "assets/tray-linux-light.ico",
        (false, false) => "assets/tray-linux-dark.ico",
    }
}

/// ICONDIR: reserved, type, count (u16 each), then entries of 16 bytes ending in size and offset.
fn pick(ico: &[u8], size: i32) -> Option<&[u8]> {
    let count = usize::from(u16::from_le_bytes(ico.get(4..6)?.try_into().ok()?));
    let entry = ico
        .get(6..6 + count * 16)?
        .as_chunks::<16>()
        .0
        .iter()
        .min_by_key(|e| {
            let width = if e[0] == 0 { 256 } else { i32::from(e[0]) };
            (width < size, (width - size).abs())
        })?;
    let number =
        |at: usize| Some(u32::from_le_bytes(entry.get(at..at + 4)?.try_into().ok()?) as usize);
    let (length, offset) = (number(8)?, number(12)?);
    ico.get(offset..offset.checked_add(length)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_next_bigger_image() {
        let mut ico = vec![0, 0, 1, 0, 3, 0];
        for (i, width) in [16u8, 32, 48].iter().enumerate() {
            ico.extend([
                *width,
                *width,
                0,
                0,
                1,
                0,
                32,
                0,
                1,
                0,
                0,
                0,
                54 + i as u8,
                0,
                0,
                0,
            ]);
        }
        ico.extend([16, 32, 48]);
        for (size, expected) in [(16, 16), (20, 32), (40, 48), (64, 48)] {
            assert_eq!(pick(&ico, size), Some(&[expected][..]));
        }
        assert_eq!(pick(&ico[..20], 16), None);
        assert_eq!(pick(&[], 16), None);
    }
}
