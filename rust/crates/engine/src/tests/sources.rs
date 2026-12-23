//! The source list: `test/engine/display-map.test.ts` and the source list of `client.test.ts`,
//! as far as they still apply, and the thumbnails of windows that hang.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use farscreen_core::SourcesService;
use farscreen_model::CaptureSourceKind;
use farscreen_video::CaptureTarget;
use farscreen_video::sources::{DisplayInfo, SourceInfo};

use crate::sources::{Sources, build};

fn screen(
    n: u8,
    name: &str,
    width: u32,
    height: u32,
    primary: bool,
    is_virtual: bool,
) -> SourceInfo {
    SourceInfo {
        id: format!("screen:{n}{n}"),
        name: name.into(),
        target: CaptureTarget::Monitor(isize::from(n)),
        display: Some(DisplayInfo {
            id: format!("{n}{n}"),
            width,
            height,
            primary,
            is_virtual,
        }),
    }
}

fn window(n: isize, name: &str) -> SourceInfo {
    SourceInfo {
        id: format!("window:{n}"),
        name: name.into(),
        target: CaptureTarget::Window(n),
        display: None,
    }
}

fn found() -> Vec<SourceInfo> {
    vec![
        screen(2, "Built-in display", 2400, 1601, true, false),
        screen(1, "DELL U2412M", 1920, 1200, false, false),
        screen(3, "IddSampleDriver", 1920, 1080, false, true),
        window(100, "Notes"),
    ]
}

fn jpegs(list: &[(&str, Option<&'static str>)]) -> HashMap<String, Option<Bytes>> {
    (list.iter())
        .map(|(id, jpeg)| {
            (
                (*id).to_owned(),
                jpeg.map(|j| Bytes::from_static(j.as_bytes())),
            )
        })
        .collect()
}

/// display-map: names, primary, physical size and virtual displays. Video names the screens and
/// puts the primary one first; this checks that nothing is lost on the way to the model.
#[test]
fn screens_keep_their_display_facts() {
    let mut kept = HashMap::new();
    let list = build(&found(), &HashMap::new(), &mut kept);
    let names: Vec<_> = list.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "Built-in display",
            "DELL U2412M",
            "IddSampleDriver",
            "Notes"
        ]
    );
    let ids: Vec<_> = list.iter().map(|s| s.display_id.as_deref()).collect();
    assert_eq!(ids, [Some("22"), Some("11"), Some("33"), None]);
    assert_eq!(list[0].primary, Some(true));
    assert_eq!(list[1].primary, Some(false));
    assert_eq!((list[0].width, list[0].height), (Some(2400), Some(1601)));
    assert_eq!(list[2].r#virtual, Some(true));
    assert_eq!(list[1].r#virtual, None);
    assert_eq!(list[3].kind, CaptureSourceKind::Window);
    assert_eq!(
        (list[3].width, list[3].primary, list[3].r#virtual),
        (None, None, None)
    );
    assert!(list.iter().all(|s| s.thumb_version == 0));
}

/// client.test.ts, source list: a version moves only with a new picture, a missing one keeps
/// the last, and gone sources lose theirs.
#[test]
fn thumbnail_versions_move_only_with_new_pictures() {
    let mut kept = HashMap::new();
    let first = jpegs(&[
        ("screen:22", Some("a")),
        ("screen:11", Some("b")),
        ("screen:33", None),
        ("window:100", Some("c")),
    ]);
    let list = build(&found(), &first, &mut kept);
    let versions: Vec<_> = list.iter().map(|s| s.thumb_version).collect();
    assert_eq!(versions, [1, 1, 0, 1]);

    let second = jpegs(&[
        ("screen:22", None),
        ("screen:11", Some("b")),
        ("screen:33", Some("")),
        ("window:100", Some("changed")),
    ]);
    let list = build(&found(), &second, &mut kept);
    let versions: Vec<_> = list.iter().map(|s| s.thumb_version).collect();
    assert_eq!(versions, [1, 1, 0, 2]);
    assert_eq!(kept["screen:22"].jpeg, Bytes::from_static(b"a"));

    build(&found()[..1], &second, &mut kept);
    assert!(!kept.contains_key("window:100"));
    assert!(kept.contains_key("screen:22"));
}

#[test]
fn a_source_listed_twice_is_shown_once() {
    let mut twice = found();
    twice.push(window(100, "Notes"));
    let list = build(&twice, &HashMap::new(), &mut HashMap::new());
    assert_eq!(list.len(), 4);
}

/// Acceptance of WP19: a hung window costs one thumbnail and nothing else. Window 666 never
/// answers; the others do.
#[tokio::test(flavor = "local")]
async fn a_hung_window_costs_one_thumbnail_and_nothing_else() {
    let mut listed = found();
    listed.insert(3, window(666, "Hangs"));
    let asked = Arc::new(AtomicUsize::new(0));
    let counted = asked.clone();
    let list = Arc::new(move || listed.clone());
    let grab = Arc::new(move |source: &SourceInfo| {
        // As PrintWindow does with a program that does not answer, the first time only.
        if source.id == "window:666" && counted.fetch_add(1, Ordering::Relaxed) == 0 {
            std::thread::sleep(Duration::from_secs(5));
        }
        Some(Bytes::from(source.id.clone()))
    });
    let sources = Sources::with(None, list, grab);
    let mut changed = sources.events().subscribe();

    let began = Instant::now();
    let list = sources.refresh().await;
    let first = began.elapsed();
    println!("first pass with a hung window: {first:?}");
    assert!(first < Duration::from_millis(2600), "{first:?}");
    assert_eq!(list.len(), 5);
    let missing: Vec<_> = (list.iter())
        .filter(|s| s.thumb_version == 0)
        .map(|s| s.source_id.as_str())
        .collect();
    assert_eq!(missing, ["window:666"]);
    assert_eq!(
        sources.thumbnail("window:100"),
        Some(Bytes::from("window:100"))
    );
    assert_eq!(sources.lost_threads(), 1);
    assert_eq!(farscreen_core::testing::drain(&mut changed).len(), 1);

    // The next pass leaves it out and takes no time for it.
    let began = Instant::now();
    sources.refresh().await;
    let second = began.elapsed();
    println!("second pass: {second:?}");
    assert!(second < Duration::from_millis(500), "{second:?}");
    assert_eq!(asked.load(Ordering::Relaxed), 1);
    assert_eq!(sources.lost_threads(), 1);
    // Nothing changed, nothing is announced.
    assert!(farscreen_core::testing::drain(&mut changed).is_empty());

    // When the window answers at last, its thread counts as back.
    for _ in 0..80 {
        if sources.lost_threads() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(sources.lost_threads(), 0);

    // It answered, so it is not hung any more: the next pass asks it again.
    let list = sources.refresh().await;
    assert_eq!(asked.load(Ordering::Relaxed), 2);
    let hung = list.iter().find(|s| s.source_id == "window:666").unwrap();
    assert_eq!(hung.thumb_version, 1);
}

#[tokio::test(flavor = "local")]
async fn refreshes_at_the_same_time_share_one_pass() {
    let passes = Arc::new(AtomicUsize::new(0));
    let counted = passes.clone();
    let list = Arc::new(move || {
        counted.fetch_add(1, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(30));
        found()
    });
    let grab = Arc::new(|_: &SourceInfo| None);
    let sources = Sources::with(None, list, grab);
    let (a, b) = tokio::join!(sources.refresh(), sources.refresh());
    assert_eq!(a, b);
    assert_eq!(passes.load(Ordering::Relaxed), 1);
    assert_eq!(sources.list(), a);
}

#[tokio::test(flavor = "local")]
async fn an_abandoned_refresh_does_not_keep_the_source_service_alive() {
    let keep = Arc::new(());
    let alive = Arc::downgrade(&keep);
    let list = Arc::new(move || {
        let _keep = &keep;
        found()
    });
    let (entered, grabbing) = tokio::sync::oneshot::channel();
    let entered = parking_lot::Mutex::new(Some(entered));
    let (release, gate) = crossbeam_channel::bounded(1);
    let grab = Arc::new(move |_: &SourceInfo| {
        if let Some(entered) = entered.lock().take() {
            let _ = entered.send(());
            gate.recv_timeout(Duration::from_secs(3)).unwrap();
        }
        None
    });
    let sources = Sources::with(None, list, grab);
    let pending = tokio::task::spawn_local(sources.refresh());
    tokio::time::timeout(Duration::from_secs(2), grabbing)
        .await
        .unwrap()
        .unwrap();
    pending.abort();
    let _ = pending.await;
    drop(sources);
    release.send(()).unwrap();
    assert!(alive.upgrade().is_none());
}

#[tokio::test(flavor = "local")]
async fn stuck_screen_grabs_are_counted_against_the_thumbnail_worker_limit() {
    let (release, gate) = crossbeam_channel::bounded::<()>(0);
    let list = Arc::new(|| {
        let mut list = found();
        list.insert(3, screen(4, "Extra display", 1280, 720, false, false));
        list
    });
    let sources = Sources::with(
        None,
        list,
        Arc::new(move |_| {
            let _ = gate.recv_timeout(Duration::from_secs(10));
            None
        }),
    );
    let listed = sources.refresh().await;
    let lost = sources.lost_threads();
    drop(release);
    assert_eq!(listed.len(), 5);
    assert_eq!(lost, crate::thumbs::MAX_LOST);
}

/// The real list on this computer: screens come first with a size, and no window of this
/// process is listed. Prints counts only, never titles.
#[test]
#[ignore = "needs a desktop"]
fn the_real_list_leaves_out_own_windows() {
    let own = own_window::Window::show();
    let list = farscreen_video::sources::sources();
    let screens = list.iter().filter(|s| s.display.is_some()).count();
    println!("{screens} screens, {} windows", list.len() - screens);
    assert!(screens >= 1);
    assert!(list.iter().take(screens).all(|s| s.display.is_some()));
    assert!(own.visible());
    let id = format!("window:{}", own.handle());
    // The list knows it, only not as something of ours.
    #[cfg(target_os = "linux")]
    assert!(farscreen_video::sources::resolve(&id).is_some());
    assert!(
        list.iter().all(|s| s.id != id),
        "a window of Farscreen is listed"
    );
    // On Windows PrintWindow of a window that answers: our own, on this thread.
    let jpeg = crate::thumbs::grab(&window(own.handle(), "own")).unwrap();
    assert!(jpeg.starts_with(&[0xff, 0xd8]));
}

/// A real thumbnail of the primary screen fits the box and keeps its shape.
#[test]
#[ignore = "needs a desktop"]
fn a_real_screen_thumbnail_fits_the_box() {
    let list = farscreen_video::sources::sources();
    let primary = list.first().unwrap();
    let display = primary.display.as_ref().unwrap();
    let began = Instant::now();
    let jpeg = crate::thumbs::grab(primary).unwrap();
    println!(
        "thumbnail of a {}x{} screen: {} bytes in {:?}",
        display.width,
        display.height,
        jpeg.len(),
        began.elapsed()
    );
    assert!(jpeg.starts_with(&[0xff, 0xd8]));
    let (width, height) = crate::thumbs::fit(display.width, display.height);
    assert!(width <= 320 && height <= 200);
    // The size is in the JPEG's frame header.
    let at = jpeg.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
    let rows = u32::from(u16::from_be_bytes([jpeg[at + 5], jpeg[at + 6]]));
    let columns = u32::from(u16::from_be_bytes([jpeg[at + 7], jpeg[at + 8]]));
    assert_eq!((columns, rows), (width, height));
}

/// The desktop's portal gives a picture only after its dialog, which nobody asked for here.
#[cfg(target_os = "linux")]
#[test]
fn what_only_the_desktop_can_share_has_no_thumbnail() {
    use farscreen_video::portal::Choice;
    for choice in [Choice::Last, Choice::New, Choice::Virtual] {
        let source = SourceInfo {
            id: "screen:portal".into(),
            name: "Shared screen or window".into(),
            target: CaptureTarget::Portal(choice),
            display: None,
        };
        assert!(crate::thumbs::grab(&source).is_none());
    }
}

#[cfg(target_os = "linux")]
use super::linux::window as own_window;

/// A window of this process that does not take the focus and sits outside every screen.
#[cfg(windows)]
mod own_window {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, IsWindowVisible, SW_SHOWNOACTIVATE, ShowWindow,
        WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_POPUP,
    };
    use windows::core::w;

    pub struct Window(HWND);

    impl Window {
        pub fn show() -> Self {
            // SAFETY: a plain window of a system class, destroyed in Drop on this thread.
            unsafe {
                let window = CreateWindowExW(
                    WS_EX_APPWINDOW | WS_EX_NOACTIVATE,
                    w!("STATIC"),
                    w!("Farscreen test"),
                    WS_POPUP,
                    -30_000,
                    -30_000,
                    40,
                    40,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
                Self(window)
            }
        }

        pub fn handle(&self) -> isize {
            self.0.0 as isize
        }

        pub fn visible(&self) -> bool {
            // SAFETY: our own window.
            unsafe { IsWindowVisible(self.0).as_bool() }
        }
    }

    impl Drop for Window {
        fn drop(&mut self) {
            // SAFETY: made by this thread.
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }
}
