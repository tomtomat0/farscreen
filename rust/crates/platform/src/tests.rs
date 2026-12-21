//! Ports of `test/platform/*` and of the hold case of `test/shell/helpers`. Nothing here changes
//! the computer: every seam is a fake, the pipe is our own, and no input reaches Windows.

use crate::classify::*;
use crate::firewall::{Verdict, parse_facts, verdict};
use crate::input::map::*;
use crate::input::worker::{Sink, ThreadTiming};
use crate::input::{Input, InputTiming};
use crate::scripts::{ScriptResult, ScriptRunner, encode_command, last_json_line, ps_quote};
use crate::seams::*;
use crate::service::{CAST_FALLBACK_URI, CAST_URI, allowed_url};
use crate::vdd::{VddClient, VddLink};
use crate::{Platform, PlatformDeps};
use farscreen_core::testing::{FakeStore, fake_deps, settle};
use farscreen_core::{Lease, PlatformService, Task};
use farscreen_model::{
    Command, CommandOrigin, ErrorCode, FarscreenError, KeyModifier, PointerAction, PointerButton,
    RemoteKey,
};
use serde_json::{Value, json};
use std::any::Any;
use std::cell::RefCell;
use std::future::ready;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ---- classification -----------------------------------------------------------------------------

fn monitor() -> Monitor {
    Monitor {
        instance: r"DISPLAY\DEL4321\5&1&0&UID1_0".into(),
        name: "DELL U2720Q".into(),
        output_technology: Some(10.0),
        active: true,
        parent: Some(r"PCI\VEN_10DE&DEV_25A0\4&1".into()),
    }
}

fn with(change: impl FnOnce(&mut Monitor)) -> Monitor {
    let mut m = monitor();
    change(&mut m);
    m
}

#[test]
fn virtual_monitor_names_of_known_drivers_are_recognised_ordinary_monitors_are_not() {
    for name in ["VDD by MTT", "ParsecVDA", "SudoMakerVDD", "vdd by mtt "] {
        assert!(is_virtual_label(name), "{name}");
    }
    for name in ["DELL U2720Q", "LQ144P1JX01", "", "LG TV", "Virtualis 27"] {
        assert!(!is_virtual_label(name), "{name}");
    }
}

#[test]
fn monitors_are_classified_by_pnp_id_output_technology_and_parent_device() {
    use DisplayKind::*;
    let c = |m: Monitor| classify_monitor(&m, &[]);
    assert_eq!(c(monitor()), Physical);
    assert_eq!(
        c(with(|m| m.output_technology = Some(2_147_483_648.0))),
        Internal
    );
    let vdd = with(|m| {
        m.instance = r"DISPLAY\MTT1337\5&2&0&UID0_0".into();
        m.name = String::new();
    });
    assert_eq!(c(vdd), Virtual);
    let sudo = with(|m| {
        m.instance = r"DISPLAY\SMKD1CE\1&2_0".into();
        m.name = "Pixel 9".into();
    });
    assert_eq!(c(sudo), Virtual);
    assert_eq!(
        c(with(|m| m.instance = r"DISPLAY\PSCCDD0\1&2_0".into())),
        Virtual
    );
    assert_eq!(c(with(|m| m.output_technology = Some(17.0))), Virtual);
    assert_eq!(c(with(|m| m.output_technology = Some(15.0))), Wireless);
    assert_eq!(
        c(with(|m| m.parent = Some(r"ROOT\DISPLAY\0000".into()))),
        Virtual
    );
    assert_eq!(
        c(with(|m| m.parent = Some(r"USB\VID_17E9\1".into()))),
        Physical
    );
    // Root-enumerated but not virtual: the basic display driver and RDP drive real screens.
    let basic = Adapter {
        name: "Microsoft Basic Display Adapter".into(),
        instance_id: r"ROOT\BasicDisplay\0000".into(),
        status: "OK".into(),
        problem: 0.0,
        hardware_ids: vec![],
    };
    let parent = |p: &str| with(|m| m.parent = Some(p.into()));
    let adapters = [basic];
    assert_eq!(
        classify_monitor(&parent(r"ROOT\BASICDISPLAY\0000"), &adapters),
        Physical
    );
    assert_eq!(
        classify_monitor(&parent(r"ROOT\DISPLAY\0003"), &adapters),
        Virtual
    );
}

#[test]
fn virtual_display_adapters_are_recognised_by_hardware_id_or_name() {
    let kind = |name: &str, ids: &[&str]| {
        let ids: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
        adapter_kind(name, &ids)
    };
    use DriverKind::*;
    assert_eq!(
        kind("Virtual Display Driver", &[r"Root\MttVDD", "MttVDD"]),
        Some(Vdd)
    );
    assert_eq!(kind("IddSampleDriver Device HDR", &[]), Some(Vdd));
    let sudo = kind(
        "SudoMaker Virtual Display Adapter",
        &[r"root\sudomaker\sudovda"],
    );
    assert_eq!(sudo, Some(SudoVda));
    assert_eq!(
        kind("Parsec Virtual Display Adapter", &[r"Root\Parsec\VDA"]),
        Some(Parsec)
    );
    assert_eq!(
        kind("USB Mobile Monitor Virtual Display", &[]),
        Some(Usbmmidd)
    );
    let gpu = kind(
        "NVIDIA GeForce RTX 3050 Ti Laptop GPU",
        &[r"PCI\VEN_10DE&DEV_25A0"],
    );
    assert_eq!(gpu, None);
}

#[test]
fn the_inventory_parser_accepts_powershell_single_object_quirks_and_rejects_junk() {
    // ConvertTo-Json turns one-element arrays into plain objects (and escapes & as \u0026).
    let raw: Value = serde_json::from_str(concat!(
        r#"{"monitors":{"instance":"DISPLAY\\MTT1337\\1\u00262_0","manufacturer":"MTT","product":"1337","name":"VDD by MTT","outputTechnology":5,"active":true,"parent":null},"#,
        r#""adapters":{"name":"Virtual Display Driver","instanceId":"ROOT\\DISPLAY\\0000","status":"OK","problem":0,"hardwareIds":"Root\\MttVDD"}}"#
    ))
    .unwrap();
    let inv = parse_inventory(&raw).unwrap();
    assert_eq!(inv.monitors.len(), 1);
    assert_eq!(inv.monitors[0].instance, r"DISPLAY\MTT1337\1&2_0");
    assert_eq!(inv.adapters[0].hardware_ids, [r"Root\MttVDD"]);
    assert_eq!(parse_inventory(&Value::Null), None);
    assert_eq!(parse_inventory(&json!("x")), None);
    let junk = json!({ "monitors": [1, null, { "instance": 5 }], "adapters": "nope" });
    assert_eq!(parse_inventory(&junk), Some(Inventory::default()));
    let many: Vec<Value> = (0..500)
        .map(|n| json!({ "instance": format!(r"DISPLAY\X\{n}") }))
        .collect();
    let many = parse_inventory(&json!({ "monitors": many })).unwrap();
    assert_eq!(many.monitors.len(), 64);
}

fn vdd_adapter(enabled: bool) -> Adapter {
    Adapter {
        name: "Virtual Display Driver".into(),
        instance_id: r"ROOT\DISPLAY\0001".into(),
        status: if enabled { "OK" } else { "Error" }.into(),
        problem: if enabled { 0.0 } else { 22.0 },
        hardware_ids: vec![r"Root\MttVDD".into()],
    }
}

fn vdd_monitor() -> Monitor {
    with(|m| {
        m.instance = r"DISPLAY\MTT1337\5&1&0&UID0_0".into();
        m.name = "VDD by MTT".into();
        m.output_technology = Some(5.0);
        m.parent = None;
    })
}

#[test]
fn virtual_display_state_none_vdd_off_vdd_on_other_drivers() {
    let none = derive_info(Some(&Inventory::default()), false);
    let flags =
        |i: &farscreen_model::VirtualDisplayInfo| (i.driver_installed, i.controllable, i.active);
    assert_eq!(flags(&none), (false, false, false));
    let hint = none.hint.unwrap();
    assert!(hint.contains(VDD_WINGET));
    assert!(hint.contains("VirtualDrivers.Virtual-Display-Driver"));

    let off = Inventory {
        monitors: vec![],
        adapters: vec![vdd_adapter(false)],
    };
    let off = derive_info(Some(&off), false);
    assert_eq!(flags(&off), (true, true, false));
    assert!(off.hint.unwrap().contains("switched off"));

    let on = Inventory {
        monitors: vec![vdd_monitor()],
        adapters: vec![vdd_adapter(true)],
    };
    let on = derive_info(Some(&on), true);
    assert_eq!(flags(&on), (true, true, true));
    assert_eq!(on.driver_name.as_deref(), Some("Virtual Display Driver"));

    let mut sudo = vdd_adapter(true);
    sudo.name = "SudoMaker Virtual Display Adapter".into();
    sudo.hardware_ids = vec![r"root\sudomaker\sudovda".into()];
    let sudo = Inventory {
        monitors: vec![],
        adapters: vec![sudo],
    };
    let sudo = derive_info(Some(&sudo), false);
    assert_eq!(flags(&sudo), (true, false, false));
    assert!(sudo.hint.unwrap().contains("Apollo"));
}

// ---- firewall ------------------------------------------------------------------------------------

#[test]
fn firewall_verdict_block_rules_for_the_network_in_use_win_unknown_is_undecided() {
    let facts = |extra: Value| {
        let mut base = json!({
            "networks": [{ "category": "Public", "ipv4": "Internet" }, { "category": "Private", "ipv4": "NoTraffic" }],
            "profiles": [{ "name": "Domain", "enabled": true }, { "name": "Private", "enabled": true }, { "name": "Public", "enabled": true }],
            "rules": [],
        });
        for (k, v) in extra.as_object().unwrap() {
            base[k] = v.clone();
        }
        verdict(&parse_facts(&base).unwrap())
    };
    let rules = |r: Value| json!({ "rules": r });
    assert_eq!(facts(json!({})), Verdict::Undecided);
    let both = json!([{ "action": "Block", "profile": "Public" }, { "action": "Allow", "profile": "Public" }]);
    assert_eq!(facts(rules(both)), Verdict::Blocked);
    let allow = json!([{ "action": "Allow", "profile": "Private, Public" }]);
    assert_eq!(facts(rules(allow)), Verdict::Allowed);
    assert_eq!(
        facts(rules(json!([{ "action": "Allow", "profile": "Any" }]))),
        Verdict::Allowed
    );
    // A block for a network without connectivity (a VMware adapter) does not count.
    let private = json!([{ "action": "Block", "profile": "Private" }]);
    assert_eq!(facts(rules(private)), Verdict::Undecided);
    // Firewall switched off for the profile in use.
    let off = json!({
        "profiles": [{ "name": "Public", "enabled": false }],
        "rules": [{ "action": "Block", "profile": "Public" }],
    });
    assert_eq!(facts(off), Verdict::Allowed);
    let domain = json!({
        "networks": [{ "category": "DomainAuthenticated", "ipv4": "Internet" }],
        "rules": [{ "action": "Block", "profile": "Domain" }],
    });
    assert_eq!(facts(domain), Verdict::Blocked);
    let empty = json!({ "networks": [], "profiles": [], "rules": [] });
    assert_eq!(verdict(&parse_facts(&empty).unwrap()), Verdict::Undecided);
    // Single objects instead of arrays (ConvertTo-Json) parse too.
    let single = json!({
        "networks": { "category": "Private", "ipv4": "Internet" },
        "profiles": [],
        "rules": { "action": "Block", "profile": "Private" },
    });
    assert_eq!(verdict(&parse_facts(&single).unwrap()), Verdict::Blocked);
    assert_eq!(parse_facts(&json!(42)), None);
    let script = crate::firewall::firewall_script(r"C:\Apps\Far'screen.exe");
    assert!(script.contains(r"$exe = 'C:\Apps\Far''screen.exe'"));
}

// ---- PowerShell helpers -----------------------------------------------------------------------------

#[test]
fn powershell_helpers_quoting_encoding_json_extraction_elevation_outcomes() {
    assert_eq!(ps_quote(r"C:\it's\x.exe"), r"'C:\it''s\x.exe'");
    // "ä" in UTF-16LE is E4 00.
    assert_eq!(encode_command("ä"), "5AA=");
    assert_eq!(encode_command("ab"), "YQBiAA==");
    assert_eq!(encode_command("abc"), "YQBiAGMA");
    let noisy = "noise\r\n{\"a\":1}\r\n{\"b\":2}\r\n#< CLIXML\r\n";
    assert_eq!(last_json_line(noisy), Some(json!({ "b": 2 })));
    assert_eq!(last_json_line("{broken"), None);
    assert_eq!(elevated_outcome(Some(0)), Elevated::Ok);
    assert_eq!(elevated_outcome(Some(3010)), Elevated::Ok);
    assert_eq!(elevated_outcome(Some(1223)), Elevated::Cancelled);
    assert_eq!(elevated_outcome(Some(5)), Elevated::Failed);
    assert_eq!(elevated_outcome(None), Elevated::Failed);
}

#[tokio::test(flavor = "local")]
async fn the_real_runner_runs_a_hidden_script_and_ends_it_at_its_limit() {
    // Prints only; changes nothing on the computer.
    let runner = crate::scripts::PowerShell::new();
    let done = runner
        .run(
            "Write-Output 'noise'; Write-Output '{\"ok\":\"ä\"}'".into(),
            Duration::from_secs(60),
        )
        .await;
    assert_eq!(done.code, Some(0), "{done:?}");
    assert_eq!(last_json_line(&done.stdout), Some(json!({ "ok": "ä" })));
    let started = std::time::Instant::now();
    let slow = runner
        .run("Start-Sleep -Seconds 30".into(), Duration::from_secs(3))
        .await;
    assert!(slow.timed_out);
    assert!(started.elapsed() < Duration::from_secs(10));
    runner.end_all();
}

#[test]
fn quoting_doubles_the_curly_single_quotes_that_powershell_also_ends_a_literal_with() {
    // A user folder such as "O’Neil" (Windows takes it from the account name).
    assert_eq!(
        ps_quote("C:\\Users\\O\u{2019}Neil\\a\u{2018}b\u{201a}c\u{201b}d'e.exe"),
        "'C:\\Users\\O\u{2019}\u{2019}Neil\\a\u{2018}\u{2018}b\u{201a}\u{201a}c\u{201b}\u{201b}d''e.exe'"
    );
}

#[tokio::test(flavor = "local")]
async fn a_quoted_path_with_curly_quotes_reaches_powershell_unchanged() {
    // Prints only; changes nothing on the computer.
    let path = "C:\\Users\\O\u{2019}Neil\u{2018}\u{201a}\u{201b}'x\\Farscreen.exe";
    let runner = crate::scripts::PowerShell::new();
    let script = format!(
        "$p = {}; [pscustomobject]@{{ p = $p }} | ConvertTo-Json -Compress",
        ps_quote(path)
    );
    let done = runner.run(script, Duration::from_secs(60)).await;
    assert_eq!(
        last_json_line(&done.stdout),
        Some(json!({ "p": path })),
        "{done:?}"
    );
    runner.end_all();
}

#[test]
fn a_child_in_the_job_ends_when_the_job_is_closed() {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    // `set /p` waits for a line on stdin that never comes.
    let mut child = std::process::Command::new("cmd.exe")
        .args(["/d", "/c", "set /p x="])
        .stdin(std::process::Stdio::piped())
        .creation_flags(0x0800_0000)
        .spawn()
        .unwrap();
    let job = crate::job::Job::new().unwrap();
    job.assign(child.as_raw_handle()).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(child.try_wait().unwrap().is_none(), "still waiting");
    drop(job);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "the job did not end it"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ---- VDD control pipe (our own pipe, real time) -----------------------------------------------------

struct MockPipe {
    path: String,
    commands: Rc<RefCell<Vec<String>>>,
    _server: Lease,
}

fn mock_vdd_pipe(answer: fn(&str) -> Option<&'static str>) -> MockPipe {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::ServerOptions;
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = format!(r"\\.\pipe\farscreen-test-{}-{n}", std::process::id());
    let commands = Rc::new(RefCell::new(Vec::new()));
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .create(&path)
        .unwrap();
    let (name, seen) = (path.clone(), commands.clone());
    let task = farscreen_core::spawn_scoped("mock pipe", async move {
        loop {
            server.connect().await.unwrap();
            let mut pipe = server;
            server = ServerOptions::new()
                .reject_remote_clients(true)
                .create(&name)
                .unwrap();
            let mut buf = [0u8; 254];
            let Ok(n) = pipe.read(&mut buf).await else {
                continue;
            };
            let units: Vec<u16> = buf[..n]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&b| u16::from_le_bytes(b))
                .collect();
            let command = String::from_utf16_lossy(&units)
                .trim_end_matches('\0')
                .to_owned();
            let reply = answer(&command);
            seen.borrow_mut().push(command);
            if let Some(reply) = reply {
                // Log lines are mixed in by the real driver: send one first.
                let _ = pipe
                    .write_all(format!("[log] handling\n{reply}").as_bytes())
                    .await;
            }
            // Wait for the client to hang up, briefly: then close our end.
            let _ = tokio::time::timeout(Duration::from_millis(200), pipe.read(&mut buf)).await;
        }
    });
    MockPipe {
        path,
        commands,
        _server: task,
    }
}

#[tokio::test(flavor = "local")]
async fn vdd_client_speaks_utf16le_commands_one_per_connection_serialised() {
    let pipe = mock_vdd_pipe(|c| (c == "PING").then_some("PONG"));
    let vdd = VddClient::new(&pipe.path);
    assert!(vdd.ping().await);
    let short = Duration::from_millis(500);
    let (a, b, c) = tokio::join!(
        vdd.command("SETDISPLAYCOUNT 1", None, short),
        vdd.command("SETDISPLAYCOUNT 3", None, short),
        vdd.reload()
    );
    assert!(a.is_ok() && b.is_ok() && c.is_ok());
    assert_eq!(
        *pipe.commands.borrow(),
        [
            "PING",
            "SETDISPLAYCOUNT 1",
            "SETDISPLAYCOUNT 3",
            "RELOAD_DRIVER"
        ]
    );
    let invalid = vdd.command("SETGPU \"x\"", None, short).await.unwrap_err();
    assert_eq!(invalid.kind(), io::ErrorKind::InvalidInput);
    let missing = VddClient::new(&format!("{}-missing", pipe.path));
    assert!(!missing.ping().await);
}

// ---- the service against a fake Windows -------------------------------------------------------------

struct Machine {
    adapter_enabled: bool,
    monitors: usize,
    uac_answer: Elevated,
    elevated: Vec<String>,
    firewall: Option<Value>,
    scripts: usize,
    reloads: usize,
    /// What happened, in order, for the hold case.
    log: Rc<RefCell<Vec<String>>>,
}

type Shared = Rc<RefCell<Machine>>;

struct FakeScripts(Shared);

impl ScriptRunner for FakeScripts {
    fn run(&self, script: String, _limit: Duration) -> Task<ScriptResult> {
        let mut m = self.0.borrow_mut();
        m.scripts += 1;
        let ok = |stdout: String| ScriptResult {
            code: Some(0),
            stdout,
            ..ScriptResult::default()
        };
        let result = if script.contains("WmiMonitorID") {
            let mut monitors = vec![json!({
                "instance": r"DISPLAY\SHP1\1_0", "name": "LQ144P1JX01", "outputTechnology": 2_147_483_648u64,
            })];
            let count = if m.adapter_enabled { m.monitors } else { 0 };
            for n in 0..count {
                let name = if n == 0 { "VDD by MTT" } else { "Studio" };
                let instance = format!(r"DISPLAY\MTT1337\5&1&0&UID{n}_0");
                monitors.push(json!({ "instance": instance, "name": name, "outputTechnology": 5 }));
            }
            let (status, problem) = if m.adapter_enabled {
                ("OK", 0)
            } else {
                ("Error", 22)
            };
            let adapters = json!([{
                "name": "Virtual Display Driver", "instanceId": r"ROOT\DISPLAY\0001", "status": status,
                "problem": problem, "hardwareIds": [r"Root\MttVDD"],
            }]);
            ok(format!(
                "progress noise\n{}\n",
                json!({ "monitors": monitors, "adapters": adapters })
            ))
        } else if script.contains("Get-NetFirewallProfile") {
            ok(m.firewall
                .as_ref()
                .map(Value::to_string)
                .unwrap_or_default())
        } else {
            ScriptResult {
                code: Some(1),
                stderr: "unexpected script".into(),
                ..ScriptResult::default()
            }
        };
        Box::pin(ready(result))
    }

    fn end_all(&self) {}
}

struct FakeVdd(Shared);

impl VddLink for FakeVdd {
    fn ping(&self) -> Task<bool> {
        Box::pin(ready(self.0.borrow().adapter_enabled))
    }

    fn reload(&self) -> Task<io::Result<()>> {
        let mut m = self.0.borrow_mut();
        if !m.adapter_enabled {
            return Box::pin(ready(Err(io::ErrorKind::NotFound.into())));
        }
        m.reloads += 1;
        m.monitors = m.monitors.max(1);
        Box::pin(ready(Ok(())))
    }
}

struct FakeElevator(Shared);

impl Elevator for FakeElevator {
    fn run(&self, program: String, arguments: String) -> Task<Elevated> {
        let mut m = self.0.borrow_mut();
        let verb = arguments.split(' ').next().unwrap_or_default().to_owned();
        m.log.borrow_mut().push(format!("elevate {verb}"));
        m.elevated.push(format!("{program} {arguments}"));
        if m.uac_answer == Elevated::Ok {
            m.adapter_enabled = arguments.contains("/enable-device");
            m.monitors = usize::from(m.adapter_enabled);
        }
        Box::pin(ready(m.uac_answer))
    }
}

#[derive(Default)]
struct FakeLauncher {
    registered: bool,
    failing: Vec<String>,
    opened: RefCell<Vec<String>>,
}

impl Launcher for FakeLauncher {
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

#[derive(Default)]
struct FakeLogin {
    command: RefCell<Option<String>>,
    approval: RefCell<Option<Vec<u8>>>,
}

impl LoginStore for FakeLogin {
    fn command_line(&self) -> io::Result<Option<String>> {
        Ok(self.command.borrow().clone())
    }
    fn approval(&self) -> io::Result<Option<Vec<u8>>> {
        Ok(self.approval.borrow().clone())
    }
    fn set_command_line(&self, command: Option<&str>) -> io::Result<()> {
        *self.command.borrow_mut() = command.map(str::to_owned);
        Ok(())
    }
    fn clear_approval(&self) -> io::Result<()> {
        *self.approval.borrow_mut() = None;
        Ok(())
    }
}

struct FakePicker(Shared, Vec<PathBuf>);

impl Picker for FakePicker {
    fn pick(&self, owner: Option<isize>) -> Task<Result<Vec<PathBuf>, FarscreenError>> {
        let m = self.0.borrow();
        m.log.borrow_mut().push(format!("dialog {owner:?}"));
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

struct Env {
    platform: Rc<Platform>,
    machine: Shared,
    store: Rc<FakeStore>,
    launcher: Rc<FakeLauncher>,
    power: Rc<FakePower>,
    login: Rc<FakeLogin>,
    sink: Arc<FakeSink>,
    log: Rc<RefCell<Vec<String>>>,
    deps: farscreen_core::BaseDeps,
}

const EXE: &str = r"C:\Program Files\Farscreen\Farscreen.exe";

fn machine(adapter_enabled: bool, monitors: usize) -> Shared {
    Rc::new(RefCell::new(Machine {
        adapter_enabled,
        monitors,
        uac_answer: Elevated::Ok,
        elevated: vec![],
        firewall: None,
        scripts: 0,
        reloads: 0,
        log: Rc::default(),
    }))
}

#[derive(Default)]
struct Build {
    scripts: Option<Rc<dyn ScriptRunner>>,
    launcher: FakeLauncher,
    input: InputTiming,
    /// A development copy: no sign-in entry.
    dev: bool,
}

fn build(machine: Shared, b: Build) -> Env {
    let (deps, store, _clock) = fake_deps();
    let log = machine.borrow().log.clone();
    let hold = {
        let log = log.clone();
        Rc::new(move || {
            log.borrow_mut().push("hold".into());
            let log = log.clone();
            Lease::new(move || log.borrow_mut().push("release".into()))
        })
    };
    let launcher = Rc::new(b.launcher);
    let (power, login) = (Rc::new(FakePower::default()), Rc::new(FakeLogin::default()));
    let sink = Arc::new(FakeSink::default());
    let scripts = b
        .scripts
        .unwrap_or_else(|| Rc::new(FakeScripts(machine.clone())));
    let seams = Seams {
        scripts,
        elevator: Rc::new(FakeElevator(machine.clone())),
        vdd: Rc::new(FakeVdd(machine.clone())),
        launcher: launcher.clone(),
        power: power.clone(),
        login: login.clone(),
        picker: Rc::new(FakePicker(
            machine.clone(),
            vec![PathBuf::from(r"C:\Videos\a.mp4")],
        )),
        sink: sink.clone(),
        exe: PathBuf::from(EXE),
        input: b.input,
        switch_wait: Duration::from_secs(25),
        switch_poll: Duration::from_millis(1500),
    };
    let deps_for = PlatformDeps {
        base: deps.clone(),
        hold,
    };
    // fake_deps describes a development copy; `dev` decides here instead.
    let platform = Platform::with_seams(deps_for, seams, !b.dev);
    Env {
        platform,
        machine,
        store,
        launcher,
        power,
        login,
        sink,
        log,
        deps,
    }
}

fn env_with(machine: Shared, launcher: FakeLauncher, input: InputTiming) -> Env {
    build(
        machine,
        Build {
            launcher,
            input,
            ..Build::default()
        },
    )
}

fn env(machine: Shared) -> Env {
    env_with(machine, FakeLauncher::default(), InputTiming::default())
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn refresh_reports_the_vdd_state_and_learns_virtual_monitor_names() {
    let e = env(machine(true, 2));
    let p = &e.platform;
    let sources = Rc::new(std::cell::Cell::new(0));
    e.deps
        .bus
        .register(&[farscreen_model::CommandType::SourcesRefresh], {
            let sources = sources.clone();
            move |_, _| {
                sources.set(sources.get() + 1);
                Box::pin(ready(Ok(())))
            }
        });
    let mut events = p.events().subscribe();
    let mut refreshes = 0;
    assert!(!p.is_virtual_monitor_name("Studio"));
    let (a, b) = tokio::join!(p.refresh_virtual_display(), p.refresh_virtual_display());
    assert_eq!(a, b);
    assert_eq!(
        e.machine.borrow().scripts,
        1,
        "concurrent refreshes share one inventory run"
    );
    assert_eq!(
        (a.driver_installed, a.controllable, a.active),
        (true, true, true)
    );
    while events.try_recv().is_some() {
        refreshes += 1;
    }
    assert_eq!(refreshes, 1);
    assert!(p.is_virtual_monitor_name("Studio"));
    assert!(p.is_virtual_monitor_name("VDD by MTT"));
    assert!(!p.is_virtual_monitor_name("LQ144P1JX01"));
    p.refresh_virtual_display().await;
    assert!(events.try_recv().is_none(), "no event when nothing changed");
    settle().await;
    assert_eq!(
        sources.get(),
        1,
        "sources re-classify once, when the names changed"
    );
    settle().await;
    assert!(e.deps.state.snapshot().virtual_display.active);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_refresh_goes_on_for_others_when_its_first_caller_gives_up() {
    let e = env(machine(true, 1));
    let first = e.platform.refresh_virtual_display();
    let second = e.platform.refresh_virtual_display();
    let mut first = first;
    // Polled once, then dropped.
    assert!(futures_poll_once(&mut first).await.is_none());
    drop(first);
    assert!(second.await.active);
    assert_eq!(e.machine.borrow().scripts, 1);
}

async fn futures_poll_once<T>(task: &mut Task<T>) -> Option<T> {
    use std::task::Poll;
    std::future::poll_fn(|cx| match task.as_mut().poll(cx) {
        Poll::Ready(v) => Poll::Ready(Some(v)),
        Poll::Pending => Poll::Ready(None),
    })
    .await
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn turning_the_virtual_display_on_and_off_pipe_reload_when_running_elevated_adapter_switch_otherwise()
 {
    let e = env(machine(true, 0));
    let p = &e.platform;
    let info = p.set_virtual_display(true).await.unwrap();
    assert!(info.active);
    assert_eq!(
        e.machine.borrow().reloads,
        1,
        "the running driver is re-initialised through its pipe"
    );
    assert!(e.machine.borrow().elevated.is_empty());

    let info = p.set_virtual_display(false).await.unwrap();
    assert!(!info.active);
    let elevated = e.machine.borrow().elevated.clone();
    assert_eq!(elevated.len(), 1);
    assert!(
        elevated[0].ends_with(r#"\System32\pnputil.exe /disable-device "ROOT\DISPLAY\0001""#),
        "{}",
        elevated[0]
    );
    assert!(!e.machine.borrow().adapter_enabled);

    let info = p.set_virtual_display(true).await.unwrap();
    assert!(info.active);
    assert!(e.machine.borrow().elevated[1].contains("/enable-device"));
    // Already in the wanted state: nothing happens.
    p.set_virtual_display(true).await.unwrap();
    assert_eq!(e.machine.borrow().elevated.len(), 2);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_declined_uac_prompt_a_busy_switch_and_a_missing_driver_give_plain_errors() {
    let m = machine(false, 0);
    m.borrow_mut().uac_answer = Elevated::Cancelled;
    let e = env(m);
    let err = e.platform.set_virtual_display(true).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Cancelled);
    assert!(
        err.message.contains("administrator permission"),
        "{}",
        err.message
    );

    // A switch that waits for the display to appear keeps others out.
    let e = env(machine(true, 0));
    let first = tokio::task::spawn_local(e.platform.set_virtual_display(true));
    settle().await;
    let busy = e.platform.set_virtual_display(false).await.unwrap_err();
    assert_eq!(busy.code, ErrorCode::Busy);
    assert!(first.await.unwrap().unwrap().active);

    // No driver at all.
    struct Empty;
    impl ScriptRunner for Empty {
        fn run(&self, _script: String, _limit: Duration) -> Task<ScriptResult> {
            let stdout = r#"{"monitors":[],"adapters":[]}"#.into();
            Box::pin(ready(ScriptResult {
                code: Some(0),
                stdout,
                ..ScriptResult::default()
            }))
        }
        fn end_all(&self) {}
    }
    let scripts: Option<Rc<dyn ScriptRunner>> = Some(Rc::new(Empty));
    let e = build(
        machine(false, 0),
        Build {
            scripts,
            ..Build::default()
        },
    );
    let platform = &e.platform;
    let err = platform.set_virtual_display(true).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Unsupported);
    assert!(err.message.contains("winget"), "{}", err.message);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn open_system_cast_starts_the_windows_cast_flyout_when_its_uri_is_registered() {
    let registered = FakeLauncher {
        registered: true,
        ..FakeLauncher::default()
    };
    let e = env_with(machine(true, 0), registered, InputTiming::default());
    e.platform.open_system_cast().await.unwrap();
    let opened = e.launcher.opened.borrow().clone();
    assert_eq!(opened, ["query ms-settings-connectabledevices", CAST_URI]);

    // Scheme missing (Windows would ask for an app): straight to Settings, Display.
    let e = env(machine(true, 0));
    e.platform.open_system_cast().await.unwrap();
    assert_eq!(e.launcher.opened.borrow()[1..], [CAST_FALLBACK_URI]);

    // Nothing opens at all: a plain error with the keyboard hint.
    let broken = FakeLauncher {
        registered: true,
        failing: vec![CAST_URI.into(), CAST_FALLBACK_URI.into()],
        ..FakeLauncher::default()
    };
    let e = env_with(machine(true, 0), broken, InputTiming::default());
    let err = e.platform.open_system_cast().await.unwrap_err();
    assert!(err.message.contains("Windows+K"));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn check_inbound_reachable_is_false_only_for_a_block_rule_cached_and_true_when_unknown() {
    let m = machine(true, 0);
    m.borrow_mut().firewall = Some(json!({
        "networks": [{ "category": "Public", "ipv4": "Internet" }],
        "profiles": [{ "name": "Public", "enabled": true }],
        "rules": [{ "action": "Block", "profile": "Public" }],
    }));
    let e = env(m);
    assert!(!e.platform.check_inbound_reachable(4806).await);
    let before = e.machine.borrow().scripts;
    assert!(!e.platform.check_inbound_reachable(4806).await);
    assert_eq!(e.machine.borrow().scripts, before, "cached");
    assert!(e.platform.check_inbound_reachable(0).await);
    tokio::time::advance(Duration::from_secs(61)).await;
    assert!(!e.platform.check_inbound_reachable(4806).await);
    assert_eq!(
        e.machine.borrow().scripts,
        before + 1,
        "read again after a minute"
    );

    // No answer from the script (timed out): do not alarm the user.
    let e = env(machine(true, 0));
    assert!(e.platform.check_inbound_reachable(4806).await);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_service_registers_its_commands_provides_its_state_slice_and_routes_remote_input() {
    let e = env(machine(true, 0));
    e.store.change(|s| s.remote_input_enabled = true);
    let bus = &e.deps.bus;
    assert!(
        bus.execute(Command::VirtualDisplayRefresh, CommandOrigin::Panel)
            .await
            .ok
    );
    settle().await;
    let state = e.deps.state.snapshot();
    assert!(state.virtual_display.driver_installed);
    let on = bus
        .execute(Command::VirtualDisplayEnable, CommandOrigin::Panel)
        .await;
    assert!(on.ok, "{on:?}");
    assert!(
        bus.execute(Command::AppOpenSystemCast, CommandOrigin::Panel)
            .await
            .ok
    );
    let inputs = [
        Command::InputPointerMove { dx: 1.0, dy: 1.0 },
        Command::InputText { text: "hi".into() },
        Command::InputKey {
            key: RemoteKey::VolumeUp,
            modifiers: Some(vec![KeyModifier::Ctrl]),
        },
        Command::InputScroll { dx: 0.0, dy: 5.0 },
        Command::InputPointerButton {
            button: PointerButton::Left,
            action: PointerAction::Click,
        },
    ];
    for command in inputs {
        let result = bus.execute(command, CommandOrigin::Remote).await;
        assert!(result.ok, "{result:?}");
    }
    let types = [
        farscreen_model::CommandType::VirtualDisplayDisable,
        farscreen_model::CommandType::InputKey,
    ];
    assert!(bus.unhandled().iter().all(|t| !types.contains(t)));
    e.platform.close();
    e.platform.close();
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn switching_the_virtual_display_runs_inside_the_hold_that_keeps_the_panel_open() {
    let e = env(machine(true, 1));
    let info = e.platform.set_virtual_display(false).await.unwrap();
    assert!(!info.active);
    assert_eq!(
        *e.log.borrow(),
        ["hold", "elevate /disable-device", "release"]
    );

    let m = machine(true, 1);
    m.borrow_mut().uac_answer = Elevated::Cancelled;
    let e = env(m);
    assert!(e.platform.set_virtual_display(false).await.is_err());
    assert_eq!(
        *e.log.borrow(),
        ["hold", "elevate /disable-device", "release"]
    );
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_file_dialog_holds_the_panel_and_returns_the_picks() {
    let e = env(machine(true, 0));
    let picked = e.platform.pick_media(Some(42)).await.unwrap();
    assert_eq!(picked, [PathBuf::from(r"C:\Videos\a.mp4")]);
    assert_eq!(*e.log.borrow(), ["hold", "dialog Some(42)", "release"]);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn keep_awake_holds_a_power_request_per_lease_and_close_ends_them_all() {
    let e = env(machine(true, 0));
    let screen = e.platform.keep_awake(true);
    let computer = e.platform.keep_awake(false);
    assert_eq!(*e.power.0.borrow(), [(true, true), (false, true)]);
    drop(screen);
    assert_eq!(*e.power.0.borrow(), [(true, false), (false, true)]);
    let _late = e.platform.keep_awake(true);
    e.platform.close();
    assert!(e.power.0.borrow().iter().all(|(_, held)| !held));
    drop(computer);
    let _after = e.platform.keep_awake(true);
    assert_eq!(e.power.0.borrow().len(), 3, "no request after close");
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_sign_in_entry_is_written_read_and_removed() {
    let e = env(machine(true, 0));
    let p = &e.platform;
    assert_eq!(p.login_item(), Some(false));
    p.set_login_item(true).unwrap();
    let written = e.login.command.borrow().clone().unwrap();
    assert_eq!(written, format!("\"{EXE}\" --hidden"));
    assert_eq!(p.login_item(), Some(true));
    // Switched off in the Task Manager.
    *e.login.approval.borrow_mut() = Some(vec![3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(p.login_item(), None);
    *e.login.approval.borrow_mut() = Some(vec![2, 0, 0, 0]);
    assert_eq!(p.login_item(), Some(true));
    // Turning it on again clears the Task Manager's choice, as Electron did.
    *e.login.approval.borrow_mut() = Some(vec![3]);
    p.set_login_item(true).unwrap();
    assert_eq!(p.login_item(), Some(true));
    // Electron wrote the program without quotes.
    *e.login.command.borrow_mut() = Some(format!("{EXE} --hidden"));
    assert_eq!(p.login_item(), Some(true));
    // Another program under our name is not us.
    *e.login.command.borrow_mut() = Some(r#""C:\Other\Farscreen.exe" --hidden"#.into());
    assert_eq!(p.login_item(), Some(false));
    p.set_login_item(false).unwrap();
    assert_eq!(*e.login.command.borrow(), None);
    assert_eq!(program_of(r#""C:\a b\x.exe" --hidden"#), r"C:\a b\x.exe");
    assert_eq!(program_of(r"C:\a b\X.EXE --hidden"), r"C:\a b\X.EXE");
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_development_copy_neither_reads_nor_writes_the_sign_in_entry() {
    let e = build(
        machine(true, 0),
        Build {
            dev: true,
            ..Build::default()
        },
    );
    assert!(e.deps.app.dev);
    *e.login.command.borrow_mut() = Some(format!("\"{EXE}\" --hidden"));
    assert_eq!(e.platform.login_item(), Some(false));
    let refused = e.platform.set_login_item(false).unwrap_err();
    assert_eq!(refused.code, ErrorCode::Unsupported);
    assert!(e.login.command.borrow().is_some(), "untouched");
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
    let e = env(machine(true, 0));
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
    input.close();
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
    input.close();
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
    input.close();
}

#[tokio::test(flavor = "local")]
async fn input_windows_refuses_is_reported_once() {
    let (input, sink, deps) = input(quick(10_000, 10_000, 40.0));
    *sink.limit.lock().unwrap() = Some(0);
    input.handle(&key(RemoteKey::Enter));
    input.handle(&key(RemoteKey::Escape));
    until("both keys", || sink.steps().len() == 4).await;
    until("the notice", || !deps.notices.list().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let notices = deps.notices.list();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].text.contains("administrator"));
    input.close();
}

#[tokio::test(flavor = "local")]
async fn a_button_left_pressed_by_a_vanished_remote_is_released() {
    let (input, sink, _deps) = input(quick(10_000, 100, 40.0));
    input.handle(&button(PointerAction::Down));
    until("the release", || sink.steps().len() == 2).await;
    assert!(input.is_running(), "the thread itself goes on");
    input.close();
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
    input.close();
}

#[tokio::test(flavor = "local")]
async fn switching_remote_input_off_stops_the_input_thread_on_again_restarts_it() {
    let e = env_with(
        machine(true, 0),
        FakeLauncher::default(),
        quick(10_000, 10_000, 40.0),
    );
    e.store.change(|s| s.remote_input_enabled = true);
    e.platform.input(&button(PointerAction::Down));
    until("the press", || e.sink.steps().len() == 1).await;
    e.store.change(|s| s.remote_input_enabled = false);
    until("the release", || e.sink.steps().len() == 2).await;
    e.store.change(|s| s.remote_input_enabled = true);
    e.platform.input(&key(RemoteKey::Enter));
    until("the key", || e.sink.steps().len() == 4).await;
    e.platform.close();
}
