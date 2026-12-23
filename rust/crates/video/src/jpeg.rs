//! Small JPEG pictures.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub(crate) use self::linux::encode;
#[cfg(windows)]
pub(crate) use self::windows::encode;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::Size;

    #[test]
    fn makes_a_jpeg() {
        #[cfg(windows)]
        crate::mf::start_com().unwrap();
        let from = Size::new(640, 400);
        let pixels: Vec<u8> = (0..from.width * from.height)
            .flat_map(|n| [n as u8, (n >> 8) as u8, 90, 0])
            .collect();
        let to = Size::new(320, 200);
        let picture = encode(&pixels, from, to, 0.75).unwrap();
        assert_eq!(picture[..3], [0xff, 0xd8, 0xff]);
        assert_eq!(picture[picture.len() - 2..], [0xff, 0xd9]);
        assert!(encode(&pixels, from, to, 0.75).unwrap() == picture);
        assert!(encode(&pixels, from, to, 0.2).unwrap().len() < picture.len());
    }
}
