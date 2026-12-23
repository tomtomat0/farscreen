//! Ports of `test/platform/*` and of the hold case of `test/shell/helpers`. Nothing here changes
//! the computer: every seam is a fake, and no input reaches the system. What only one system does
//! is tested in `system`.

#[cfg(target_os = "linux")]
#[path = "tests/linux.rs"]
mod system;
#[cfg(windows)]
#[path = "tests/windows.rs"]
mod system;

use crate::input::map::*;
use crate::input::worker::{Sink, ThreadTiming};
use crate::input::{Input, InputTiming};
use crate::seams::*;
use crate::service::allowed_url;
use farscreen_core::testing::fake_deps;
use farscreen_core::{PlatformService, Task};
use farscreen_model::{
    Command, ErrorCode, FarscreenError, KeyModifier, PointerAction, PointerButton, RemoteKey,
};
use std::any::Any;
use std::cell::RefCell;
use std::future::ready;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use system::{plain, plain_with};

// ---- fakes that both systems use ----------------------------------------------------------------

/// What happened, in order.
type Log = Rc<RefCell<Vec<String>>>;

#[derive(Default)]
struct FakeLauncher {
    #[cfg(windows)]
    registered: bool,
    failing: Vec<String>,
    opened: RefCell<Vec<String>>,
}

impl Launcher for FakeLauncher {
    #[cfg(windows)]
    fn scheme_registered(&self, scheme: &str) -> bool {
        self.opened.borrow_mut().push(format!("query {scheme}"));
        self.registered
    }

    fn open(&self, target: String) -> Task<io::Result<()>> {
        let fails = self.failing.contains(&target);
        self.opened.borrow_mut().push(target);
        Box::pin(ready(if fails {
            Err(io::ErrorKind::NotFound.into())
        } else {
            Ok(())
        }))
    }
}

/// Each request is `(display, still held)`.
#[derive(Default)]
struct FakePower(Rc<RefCell<Vec<(bool, bool)>>>);

struct Held(Rc<RefCell<Vec<(bool, bool)>>>, usize);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.borrow_mut()[self.1].1 = false;
    }
}

impl Power for FakePower {
    fn request(&self, display: bool) -> io::Result<Box<dyn Any>> {
        let index = self.0.borrow().len();
        self.0.borrow_mut().push((display, true));
        Ok(Box::new(Held(self.0.clone(), index)))
    }
}

struct FakePicker(Log, Vec<PathBuf>);

impl Picker for FakePicker {
    fn pick(&self, owner: Option<isize>) -> Task<Result<Vec<PathBuf>, FarscreenError>> {
        self.0.borrow_mut().push(format!("dialog {owner:?}"));
        Box::pin(ready(Ok(self.1.clone())))
    }
}

/// Records steps instead of sending them; delivers `limit` of each batch.
#[derive(Default)]
struct FakeSink {
    steps: Mutex<Vec<Step>>,
    limit: Mutex<Option<usize>>,
    /// The next batch with a key in it panics instead of being sent.
    panic_on_key: Mutex<bool>,
}

impl FakeSink {
    fn steps(&self) -> Vec<Step> {
        self.steps.lock().unwrap().clone()
    }
}

impl Sink for FakeSink {
    fn send(&self, steps: &[Step]) -> usize {
        let key = steps.iter().any(|s| matches!(s, Step::Key { .. }));
        if key && std::mem::take(&mut *self.panic_on_key.lock().unwrap()) {
            panic!("the fake sink breaks, as a test asked");
        }
        self.steps.lock().unwrap().extend_from_slice(steps);
        self.limit
            .lock()
            .unwrap()
            .unwrap_or(steps.len())
            .min(steps.len())
    }
}

// ---- the service --------------------------------------------------------------------------------

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_file_dialog_holds_the_panel_and_returns_the_picks() {
    let e = plain();
    let picked = e.platform.pick_media(Some(42)).await.unwrap();
    assert_eq!(picked, [PathBuf::from(system::VIDEO)]);
    assert_eq!(*e.log.borrow(), ["hold", "dialog Some(42)", "release"]);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn keep_awake_holds_a_power_request_per_lease_and_close_ends_them_all() {
    let e = plain();
    let screen = e.platform.keep_awake(true);
    let computer = e.platform.keep_awake(false);
    assert_eq!(*e.power.0.borrow(), [(true, true), (false, true)]);
    drop(screen);
    assert_eq!(*e.power.0.borrow(), [(true, false), (false, true)]);
    let _late = e.platform.keep_awake(true);
    drop(e.platform.close());
    assert!(e.power.0.borrow().iter().all(|(_, held)| !held));
    drop(computer);
    let _after = e.platform.keep_awake(true);
    assert_eq!(e.power.0.borrow().len(), 3, "no request after close");
}

#[test]
fn only_https_and_our_own_pages_on_loopback_are_opened() {
    assert_eq!(
        allowed_url("https://ffmpeg.org/download.html").as_deref(),
        Some("https://ffmpeg.org/download.html")
    );
    assert!(allowed_url("http://127.0.0.1:4810/").is_some());
    assert!(allowed_url("http://localhost:4810/x").is_some());
    assert!(allowed_url("http://[::1]:4810/").is_some());
    for refused in [
        "http://example.com/",
        "http://192.0.2.1/",
        "file:///C:/Windows/System32/calc.exe",
        "ms-settings:display",
        "https://user:pw@example.com/",
        "javascript:alert(1)",
        "not a url",
    ] {
        assert_eq!(allowed_url(refused), None, "{refused}");
    }
    assert_eq!(
        allowed_url(&format!("https://a.com/{}", "x".repeat(2100))),
        None
    );
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn open_url_refuses_other_links_and_opens_allowed_ones() {
    let e = plain();
    let err = e.platform.open_url("file:///C:/x").await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Invalid);
    e.platform.open_url("https://ffmpeg.org/").await.unwrap();
    assert_eq!(*e.launcher.opened.borrow(), ["https://ffmpeg.org/"]);
}

// ---- input: mapping ---------------------------------------------------------------------------------

#[test]
fn every_remote_key_has_a_virtual_key_code_navigation_and_media_keys_are_extended() {
    for &key in RemoteKey::ALL {
        assert_ne!(key_code(key).0, 0, "{key}");
    }
    use RemoteKey::*;
    for key in [ArrowUp, Home, PageDown, Delete, MediaPlayPause, VolumeMute] {
        assert!(key_code(key).1, "{key}");
    }
    for key in [Enter, Escape, Backspace, Tab, Space, F5, F11] {
        assert!(!key_code(key).1, "{key}");
    }
    assert_eq!(key_code(MediaNextTrack), (0xb0, true));
    assert_eq!(key_code(VolumeUp), (0xaf, true));
}

#[test]
fn keys_with_modifiers_become_one_chord_modifiers_in_fixed_order_the_key_last() {
    use KeyModifier::*;
    let chord = discrete_action(&Command::InputKey {
        key: RemoteKey::Tab,
        modifiers: Some(vec![Shift, Meta, Ctrl, Shift]),
    });
    let expected = vec![(0xa2, false), (0xa0, false), (0x5b, true), (0x09, false)];
    assert_eq!(chord, Some(Action::Keys(expected)));
    let plain = discrete_action(&Command::InputKey {
        key: RemoteKey::F5,
        modifiers: None,
    });
    assert_eq!(plain, Some(Action::Keys(vec![(0x74, false)])));
}

#[test]
fn buttons_text_and_motion_map_as_expected() {
    let double = Command::InputPointerButton {
        button: PointerButton::Right,
        action: PointerAction::Double,
    };
    let expected = Action::Button(PointerButton::Right, PointerAction::Double);
    assert_eq!(discrete_action(&double), Some(expected));
    assert_eq!(
        discrete_action(&Command::InputPointerMove { dx: 1.0, dy: 1.0 }),
        None
    );
    assert_eq!(
        discrete_action(&Command::InputScroll { dx: 1.0, dy: 1.0 }),
        None
    );
    assert_eq!(
        discrete_action(&Command::InputText {
            text: String::new()
        }),
        None
    );
    // Long text is cut without splitting a surrogate pair.
    let long = "a".repeat(MAX_TEXT_UNITS - 1) + "😀";
    let cut = discrete_action(&Command::InputText { text: long });
    assert_eq!(cut, Some(Action::Text("a".repeat(MAX_TEXT_UNITS - 1))));
}

#[test]
fn steps_press_chords_in_order_release_in_reverse_and_type_text_as_characters() {
    let up = flags::KEY_UP;
    let chord = steps(&Action::Keys(vec![
        (0xa2, false),
        (0x5b, true),
        (0x41, false),
    ]));
    let keys: Vec<(u16, u32)> = chord
        .iter()
        .map(|s| match *s {
            Step::Key { vk, flags } => (vk, flags),
            _ => (0, 0),
        })
        .collect();
    let ext = flags::EXTENDED;
    assert_eq!(
        keys,
        [
            (0xa2, 0),
            (0x5b, ext),
            (0x41, 0),
            (0x41, up),
            (0x5b, ext | up),
            (0xa2, up)
        ]
    );
    // Too long or with a bad code: nothing at all.
    assert!(steps(&Action::Keys(vec![(0x41, false); 7])).is_empty());
    assert!(steps(&Action::Keys(vec![(0, false)])).is_empty());

    let typed = steps(&Action::Text("a\r\nb\t\u{1}😀".into()));
    let unit = |unit, up| Step::Unit { unit, up };
    let key = |vk, flags| Step::Key { vk, flags };
    assert_eq!(
        typed,
        [
            unit(0x61, false),
            unit(0x61, true),
            key(0x0d, 0),
            key(0x0d, up),
            unit(0x62, false),
            unit(0x62, true),
            key(0x09, 0),
            key(0x09, up),
            unit(0xd83d, false),
            unit(0xd83d, true),
            unit(0xde00, false),
            unit(0xde00, true),
        ]
    );
    let mouse = |flags| Step::Mouse {
        dx: 0,
        dy: 0,
        data: 0,
        flags,
    };
    let double = steps(&Action::Button(PointerButton::Left, PointerAction::Double));
    let (d, u) = (flags::LEFT_DOWN, flags::LEFT_UP);
    assert_eq!(double, [mouse(d), mouse(u), mouse(d), mouse(u)]);
    let wheel = steps(&Action::Wheel { v: -120, h: 0 });
    let expected = Step::Mouse {
        dx: 0,
        dy: 0,
        data: -120,
        flags: flags::WHEEL,
    };
    assert_eq!(wheel, [expected]);
}

#[test]
fn pointer_acceleration_faster_strokes_go_further_fractions_are_carried_steps_are_bounded() {
    assert!(PointerAccel::gain(30.0, 0.0) > PointerAccel::gain(2.0, 0.0));
    assert_eq!(
        PointerAccel::gain(1000.0, 0.0),
        PointerAccel::gain(PointerAccel::MAX_SPEED, 0.0)
    );
    let mut a = PointerAccel::default();
    let total: i32 = (0..10).map(|_| a.apply(0.5, 0.0).0).sum();
    // 10 x 0.5 x gain(0.5) is about 6.15: slow motion is not lost to rounding.
    assert_eq!(
        total,
        (10.0 * 0.5 * PointerAccel::gain(0.5, 0.0) + 1e-9).trunc() as i32
    );
    let (x, y) = PointerAccel::default().apply(-3.0, 4.0);
    assert!(x < 0 && y > 0);
    assert_eq!(PointerAccel::default().apply(1e9, 0.0).0, 4000);
    assert_eq!(PointerAccel::default().apply(f64::NAN, 1.0), (0, 0));
}

#[test]
fn scrolling_content_down_is_a_negative_wheel_delta_right_is_positive_40_px_make_one_notch() {
    let mut w = WheelAccumulator::default();
    assert_eq!(w.apply(0.0, 40.0), (-120, 0));
    assert_eq!(w.apply(40.0, 0.0), (0, 120));
    let mut slow = WheelAccumulator::default();
    let v: i32 = (0..4).map(|_| slow.apply(0.0, -0.25).0).sum();
    assert_eq!(v, 3);
}

// ---- input: the thread (real time, short limits, a fake sink) ---------------------------------------

fn quick(idle_ms: u64, hold_ms: u64, per_second: f64) -> InputTiming {
    InputTiming {
        thread: ThreadTiming {
            flush: Duration::from_millis(20),
            hold_release: Duration::from_millis(hold_ms),
        },
        idle: Duration::from_millis(idle_ms),
        per_second,
    }
}

async fn until(what: &str, check: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !check() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn input(timing: InputTiming) -> (Rc<Input>, Arc<FakeSink>, farscreen_core::BaseDeps) {
    let (deps, _store, _clock) = fake_deps();
    let sink = Arc::new(FakeSink::default());
    (
        Input::new(sink.clone(), timing, deps.notices.clone()),
        sink,
        deps,
    )
}

fn key(key: RemoteKey) -> Command {
    Command::InputKey {
        key,
        modifiers: None,
    }
}

fn button(action: PointerAction) -> Command {
    Command::InputPointerButton {
        button: PointerButton::Left,
        action,
    }
}

#[tokio::test(flavor = "local")]
async fn the_input_thread_starts_with_the_first_input_and_ends_when_idle_releasing_buttons() {
    let (input, sink, _deps) = input(quick(150, 10_000, 40.0));
    assert!(!input.is_running(), "nothing starts before the first input");
    input.handle(&button(PointerAction::Down));
    assert!(input.is_running());
    until("the press", || sink.steps().len() == 1).await;
    until("the idle end", || !input.is_running()).await;
    until("the release", || sink.steps().len() == 2).await;
    let release = Step::Mouse {
        dx: 0,
        dy: 0,
        data: 0,
        flags: flags::LEFT_UP,
    };
    assert_eq!(sink.steps()[1], release);
    // The next input starts a fresh thread.
    input.handle(&key(RemoteKey::Enter));
    assert!(input.is_running());
    until("the key", || sink.steps().len() == 4).await;
    drop(input.close());
    input.handle(&key(RemoteKey::Enter));
    assert!(!input.is_running());
}

#[tokio::test(flavor = "local")]
async fn motion_is_coalesced_into_one_move_per_flush_and_flushed_before_a_click() {
    let (input, sink, _deps) = input(quick(10_000, 10_000, 40.0));
    for _ in 0..10 {
        input.handle(&Command::InputPointerMove { dx: 2.0, dy: -1.0 });
    }
    until("the move", || !sink.steps().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let steps = sink.steps();
    assert_eq!(steps.len(), 1, "{steps:?}");
    let Step::Mouse {
        dx, dy, flags: f, ..
    } = steps[0]
    else {
        panic!("{steps:?}")
    };
    assert_eq!(f, flags::MOVE);
    let g = PointerAccel::gain(2.0, -1.0);
    assert!((f64::from(dx) - 20.0 * g).abs() <= 1.0, "dx {dx}");
    assert!((f64::from(dy) + 10.0 * g).abs() <= 1.0, "dy {dy}");

    input.handle(&Command::InputScroll { dx: 0.0, dy: 80.0 });
    input.handle(&Command::InputPointerMove { dx: 5.0, dy: 0.0 });
    input.handle(&button(PointerAction::Down));
    until("three more", || sink.steps().len() == 4).await;
    let kinds: Vec<u32> = sink.steps()[1..]
        .iter()
        .map(|s| match s {
            Step::Mouse { flags, .. } => *flags,
            _ => 0,
        })
        .collect();
    // Pending motion goes out before the button, so the click lands where the pointer is.
    assert_eq!(kinds, [flags::MOVE, flags::WHEEL, flags::LEFT_DOWN]);
    let Step::Mouse { data, .. } = sink.steps()[2] else {
        panic!()
    };
    assert_eq!(data, -240);
    drop(input.close());
}

#[tokio::test(flavor = "local")]
async fn discrete_events_are_rate_limited() {
    let (input, sink, _deps) = input(quick(10_000, 10_000, 5.0));
    for _ in 0..20 {
        input.handle(&key(RemoteKey::Space));
    }
    until("five keys", || sink.steps().len() == 10).await;
    tokio::time::sleep(Duration::from_millis(1050)).await;
    assert_eq!(sink.steps().len(), 10, "burst capped at the bucket size");
    for _ in 0..20 {
        input.handle(&key(RemoteKey::Space));
    }
    until("five more", || sink.steps().len() == 20).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sink.steps().len(), 20);
    drop(input.close());
}

#[tokio::test(flavor = "local")]
async fn a_button_left_pressed_by_a_vanished_remote_is_released() {
    let (input, sink, _deps) = input(quick(10_000, 100, 40.0));
    input.handle(&button(PointerAction::Down));
    until("the release", || sink.steps().len() == 2).await;
    assert!(input.is_running(), "the thread itself goes on");
    drop(input.close());
}

#[tokio::test(flavor = "local")]
async fn a_button_held_when_the_input_thread_panics_is_released() {
    let (input, sink, _deps) = input(quick(10_000, 10_000, 40.0));
    input.handle(&button(PointerAction::Down));
    until("the press", || sink.steps().len() == 1).await;
    *sink.panic_on_key.lock().unwrap() = true;
    input.handle(&key(RemoteKey::Enter));
    until("the release", || sink.steps().len() == 2).await;
    let release = Step::Mouse {
        dx: 0,
        dy: 0,
        data: 0,
        flags: flags::LEFT_UP,
    };
    assert_eq!(sink.steps()[1], release);
    // Input starts a new thread once the broken one has ended; one sent while it ends is lost.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while sink.steps().len() < 4 {
        assert!(std::time::Instant::now() < deadline, "no new input thread");
        input.handle(&key(RemoteKey::Enter));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(input.close());
}

#[tokio::test(flavor = "local")]
async fn switching_remote_input_off_stops_the_input_thread_on_again_restarts_it() {
    let e = plain_with(quick(10_000, 10_000, 40.0));
    e.store.change(|s| s.remote_input_enabled = true);
    e.platform.input(&button(PointerAction::Down));
    until("the press", || e.sink.steps().len() == 1).await;
    e.store.change(|s| s.remote_input_enabled = false);
    until("the release", || e.sink.steps().len() == 2).await;
    e.store.change(|s| s.remote_input_enabled = true);
    e.platform.input(&key(RemoteKey::Enter));
    until("the key", || e.sink.steps().len() == 4).await;
    drop(e.platform.close());
}
