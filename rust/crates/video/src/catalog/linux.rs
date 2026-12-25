//! The encoders that GStreamer knows and that work here.

use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

use super::{EncoderInfo, forget};
use crate::device::AdapterId;
use crate::encoder;
use crate::error::{Result, VideoError, catch};
use crate::media::hanging;

/// How long an encoder may take for its test picture. The first use of a sleeping graphics card
/// takes about a second.
const PATIENCE: Duration = Duration::from_secs(3);

/// Encoders that did not come back from their test. Trying again would only hang one more thread. Those in
/// software are taken out again when they do come back: then it was the computer that stood still.
static STUCK: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Encoders in software whose last test took too long. They are there all the same.
static LATE: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// How many of one encoder in software may hang at the same time. Each keeps threads and pictures, and one more
/// would only hang as well on a computer that stands still.
const MAX_HANGING: usize = 3;

/// Encoders of one kind have the same settings. In the order in which they are tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Kind {
    /// Intel and AMD, by the plugin that comes with GStreamer 1.22 and later.
    Va,
    /// The same with a mode that uses less power, on some Intel cards the only one.
    VaLowPower,
    Nvidia,
    /// Intel and AMD with older versions of GStreamer.
    Vaapi,
    X264,
    OpenH264,
}

/// None for elements that are not made for this: other formats, or versions of the encoders above
/// that want their pictures on the graphics card.
pub(crate) fn kind_of(factory: &str) -> Option<Kind> {
    // Of more than one graphics card, all but the first have the device in the name.
    let further = |start: &str, end: &str| {
        let device = factory.strip_prefix(start)?.strip_suffix(end)?;
        device.parse::<u32>().ok()
    };
    match factory {
        "vah264enc" => Some(Kind::Va),
        "vah264lpenc" => Some(Kind::VaLowPower),
        "nvh264enc" => Some(Kind::Nvidia),
        "vaapih264enc" => Some(Kind::Vaapi),
        "x264enc" => Some(Kind::X264),
        "openh264enc" => Some(Kind::OpenH264),
        _ if further("varenderD", "h264enc").is_some() => Some(Kind::Va),
        _ if further("varenderD", "h264lpenc").is_some() => Some(Kind::VaLowPower),
        _ if further("nvh264device", "enc").is_some() => Some(Kind::Nvidia),
        _ => None,
    }
}

pub(super) struct Entry {
    pub info: EncoderInfo,
}

/// `factory` is the element. It is part of the name, so that the name alone is enough to open it.
fn info(kind: Kind, factory: &str) -> EncoderInfo {
    let label = match kind {
        Kind::Va | Kind::VaLowPower | Kind::Vaapi => "VA-API",
        Kind::Nvidia => "NVIDIA NVENC",
        Kind::X264 => "x264",
        Kind::OpenH264 => "OpenH264",
    };
    let digits = factory.replace("h264", " ");
    let digits = digits.split(|c: char| !c.is_ascii_digit());
    let device = digits.filter_map(|part| part.parse().ok()).next();
    let software = matches!(kind, Kind::X264 | Kind::OpenH264);
    EncoderInfo {
        name: format!("{label} ({factory})"),
        adapter: (!software).then(|| AdapterId {
            low: device.unwrap_or(0),
            high: kind as i32 + 1,
        }),
    }
}

/// The element that an encoder was named after.
pub(crate) fn factory_of(info: &EncoderInfo) -> &str {
    let name = info.name.strip_suffix(')').unwrap_or(&info.name);
    name.rsplit_once('(').map_or(name, |(_, factory)| factory)
}

/// The error for a list without encoders, where only the computer is too busy for them.
pub(crate) fn busy() -> Option<VideoError> {
    LATE.lock().first().cloned().map(VideoError::Busy)
}

fn note_late(name: &str, is_late: bool) {
    let mut late = LATE.lock();
    late.retain(|late| late != name);
    if is_late {
        late.push(name.to_owned());
    }
}

/// The error for an encoder that is not in the list any more, or for a list without any.
pub(crate) fn gone(name: &str) -> VideoError {
    if let Some(busy) = busy() {
        return busy;
    }
    let known = |factory| gst::ElementFactory::find(factory).is_some();
    VideoError::NoEncoder(if known("x264enc") || known("openh264enc") {
        format!("{name} is gone")
    } else {
        // Fedora's own "ugly" plugins come without x264.
        "GStreamer has no H.264 encoder that works here. Install one: gstreamer1-plugin-openh264 on \
         Fedora, gstreamer1.0-plugins-ugly on Debian and Ubuntu"
            .into()
    })
}

/// Graphics cards are not listed on Linux, so all encoders are found with None.
pub(super) fn entries_of(adapter: Option<AdapterId>) -> Vec<Entry> {
    if adapter.is_some() {
        return Vec::new();
    }
    let registry = gst::Registry::get();
    let mut found: Vec<(Kind, String)> = registry
        .features(gst::ElementFactory::static_type())
        .into_iter()
        .filter_map(|feature| {
            let factory = feature.name().to_string();
            Some((kind_of(&factory)?, factory))
        })
        .collect();
    found.sort();
    #[allow(unused_mut)]
    let mut entries: Vec<Entry> = found
        .iter()
        .map(|(kind, factory)| Entry {
            info: info(*kind, factory),
        })
        .filter(|entry| works(&entry.info))
        .collect();
    #[cfg(test)]
    tests::add_pretended(&mut entries);
    entries
}

/// Has it encode a picture.
fn works(info: &EncoderInfo) -> bool {
    let tested = info.clone();
    // Somewhat longer than the test waits by itself.
    let limit = PATIENCE + Duration::from_secs(1);
    passes(info, limit, move || encoder::try_out(&tested, PATIENCE))
}

/// Runs a test on a thread of its own: a broken driver may never return.
fn passes(
    info: &EncoderInfo,
    limit: Duration,
    test: impl FnOnce() -> Result<()> + Send + 'static,
) -> bool {
    let name = &info.name;
    if STUCK.lock().iter().any(|stuck| stuck == name) {
        return false;
    }
    if !info.is_hardware() && hanging(name) >= MAX_HANGING {
        note_late(name, true);
        return false;
    }
    let (sender, result) = std::sync::mpsc::sync_channel::<Result<()>>(1);
    let software = (!info.is_hardware()).then(|| name.clone());
    let thread = std::thread::Builder::new()
        .name("farscreen-probe".into())
        .spawn(move || {
            let _ = sender.send(catch("the test of an encoder", test).and_then(|result| result));
            if let Some(name) = software {
                let mut stuck = STUCK.lock();
                let before = stuck.len();
                stuck.retain(|stuck| *stuck != name);
                if stuck.len() < before {
                    tracing::info!(
                        encoder = name,
                        "this encoder came back and may be used again"
                    );
                    forget();
                }
            }
        });
    if let Err(err) = thread {
        tracing::warn!(%err, "cannot test an encoder");
        return false;
    }
    let result = result.recv_timeout(limit).ok().or_else(|| {
        let mut stuck = STUCK.lock();
        // It may have come back just now.
        let result = result.try_recv().ok();
        if result.is_none() {
            stuck.push(name.clone());
        }
        result
    });
    if !info.is_hardware() {
        let stalled = matches!(result, None | Some(Err(VideoError::EncoderStalled(_))));
        note_late(name, stalled);
    }
    match result {
        Some(Ok(())) => true,
        Some(Err(err)) => {
            tracing::info!(encoder = name, %err, "this encoder does not work here");
            // The next start tests it again, as software only gets slow with the whole computer.
            if !info.is_hardware() && matches!(err, VideoError::EncoderStalled(_)) {
                forget();
            }
            false
        }
        None => {
            tracing::error!(encoder = name, "this encoder hangs and is not used");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::KNOWN;
    use super::*;
    use crate::clock::Timestamp;
    use crate::media::Runtime;

    /// What the tests take for an encoder of a graphics card, so that what the pipeline does with
    /// one is tested on computers without. It is x264.
    const PRETENDED: &str = "pretended card (x264enc)";

    pub(super) fn add_pretended(entries: &mut Vec<Entry>) {
        let info = EncoderInfo {
            name: PRETENDED.into(),
            adapter: Some(AdapterId { low: 0, high: 99 }),
        };
        entries.insert(0, Entry { info });
    }

    #[test]
    fn encoders_are_recognised_by_their_elements() {
        assert_eq!(kind_of("vah264enc"), Some(Kind::Va));
        assert_eq!(kind_of("varenderD129h264lpenc"), Some(Kind::VaLowPower));
        assert_eq!(kind_of("nvh264device1enc"), Some(Kind::Nvidia));
        for other in ["vah265enc", "varenderDh264enc", "nvh265enc", "h264parse"] {
            assert_eq!(kind_of(other), None, "{other}");
        }
        assert!(Kind::Va < Kind::Nvidia && Kind::Vaapi < Kind::X264);
        let first = info(Kind::Va, "vah264enc");
        let second = info(Kind::Va, "varenderD129h264enc");
        assert!(first.is_hardware() && first.adapter != second.adapter);
        assert_eq!(factory_of(&second), "varenderD129h264enc");
        assert!(!info(Kind::X264, "x264enc").is_hardware());
    }

    #[test]
    fn working_encoders_are_listed_and_others_not() {
        let _runtime = Runtime::enter().unwrap();
        let entries = entries_of(None);
        assert!(entries.iter().any(|entry| !entry.info.is_hardware()));
        assert!(entries_of(Some(AdapterId { low: 0, high: 1 })).is_empty());
        assert!(!works(&EncoderInfo {
            name: "nothing (no-such-element)".into(),
            adapter: None,
        }));
    }

    fn named(name: &str, is_hardware: bool) -> EncoderInfo {
        EncoderInfo {
            name: name.into(),
            adapter: is_hardware.then_some(AdapterId { low: 0, high: 1 }),
        }
    }

    #[test]
    fn an_encoder_that_hangs_is_tried_once() {
        let limit = Duration::from_millis(50);
        assert!(passes(&named("good", true), limit, || Ok(())));
        assert!(!passes(&named("crashing", true), limit, || panic!(
            "injected panic"
        )));
        let hanging = named("hanging", true);
        let since = std::time::Instant::now();
        let (back, came_back) = std::sync::mpsc::channel();
        let hang = move || {
            std::thread::sleep(Duration::from_secs(2));
            back.send(()).unwrap();
            Ok(())
        };
        assert!(!passes(&hanging, limit, hang));
        assert!(!LATE.lock().contains(&hanging.name));
        assert!(since.elapsed() < Duration::from_secs(1));
        // Not even asked, also later.
        assert!(!passes(&hanging, limit, || unreachable!()));
        came_back.recv().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(!passes(&hanging, limit, || unreachable!()));
    }

    #[test]
    fn one_in_software_is_tried_again_when_the_computer_works_again() {
        let limit = Duration::from_millis(50);
        let soon = named("slow", false);
        let (go_on, wait) = std::sync::mpsc::channel::<()>();
        let hang = move || {
            let _ = wait.recv();
            Err(VideoError::EncoderStalled("slow".into()))
        };
        let is_late = || LATE.lock().contains(&soon.name);
        assert!(!passes(&soon, limit, hang));
        assert!(!passes(&soon, limit, || unreachable!()));
        assert!(is_late() && matches!(gone("slow"), VideoError::Busy(_)));
        let since = Timestamp::now();
        drop(go_on);
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while STUCK.lock().contains(&soon.name) {
            assert!(std::time::Instant::now() < end);
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(50));
        let relisted = |since| KNOWN.lock().wanted.is_some_and(|wanted| wanted >= since);
        assert!(relisted(since));
        assert!(is_late(), "until the next test");
        assert!(passes(&soon, limit, || Ok(())));
        assert!(!is_late());
        // One that gives up by itself.
        let since = Timestamp::now();
        let stalled = || Err(VideoError::EncoderStalled("slow".into()));
        assert!(!passes(&soon, limit, stalled));
        assert!(relisted(since) && is_late());
        assert!(passes(&soon, limit, || Ok(())));
        // One that is broken.
        let broken = || Err(VideoError::BadPicture("test"));
        assert!(!passes(&soon, limit, broken) && !is_late());
    }
}
