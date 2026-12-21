//! Ported from `test/media/tools.test.ts` (running, finding, encoder list), plus the job object.
//! Real processes are cmd.exe and ping to 127.0.0.1 in place of node.

use super::fake::{FakeChild, FakeFfmpeg};
use super::*;
use farscreen_core::testing::TempFolder;
use std::collections::HashMap;
use std::io::BufRead;
use std::time::Instant;

fn system32(name: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    PathBuf::from(root).join("System32").join(name)
}

fn cmd(line: &str) -> (PathBuf, Vec<String>) {
    (system32("cmd.exe"), strings(["/d", "/c", line]))
}

/// Whether a process with this id runs, asked of tasklist.
fn alive(pid: u32) -> bool {
    let filter = format!("PID eq {pid}");
    let out = std::process::Command::new(system32("tasklist.exe"))
        .args(["/FI", &filter, "/NH", "/FO", "CSV"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
}

fn gone_within(pid: u32, limit: Duration) -> bool {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[tokio::test(flavor = "local")]
async fn run_with_real_processes_output_exit_codes_timeouts_and_limits_kill_the_child() {
    let spawner: Spawner = Rc::new(spawn_system);
    let limit = Duration::from_secs(10);
    let (file, args) = cmd("echo hi& (echo warn)1>&2");
    let ok = run(&spawner, &file, &args, limit, 1 << 20).await;
    let out = String::from_utf8_lossy(&ok.stdout).trim().to_owned();
    assert_eq!(
        (ok.code, out.as_str(), ok.stderr.trim()),
        (Some(0), "hi", "warn")
    );
    assert!(!ok.timed_out && !ok.failed);

    let (file, args) = cmd("exit 3");
    assert_eq!(run(&spawner, &file, &args, limit, 1024).await.code, Some(3));

    let started = Instant::now();
    let ping = system32("PING.EXE");
    let slow_args = strings(["-n", "60", "127.0.0.1"]);
    let slow = run(
        &spawner,
        &ping,
        &slow_args,
        Duration::from_millis(300),
        1 << 20,
    )
    .await;
    assert!(slow.timed_out);
    assert!(started.elapsed() < Duration::from_secs(5));

    let line = format!("for /l %i in (1,1,1000000) do @echo {}", "x".repeat(100));
    let (file, args) = cmd(&line);
    let flood = run(&spawner, &file, &args, limit, 100_000).await;
    assert!(flood.failed && flood.code.is_none());

    let missing = std::env::temp_dir().join("no-such-ffmpeg.exe");
    assert!(run(&spawner, &missing, &[], limit, 1024).await.failed);
    assert!(
        run(&spawner, Path::new("ffmpeg.exe"), &[], limit, 1024)
            .await
            .failed
    );

    // Giving up on a run (the TypeScript aborts a signal) ends the child.
    let mut proc = spawn_system(&ping, &slow_args).unwrap();
    let pid = proc.id().unwrap();
    assert!(alive(pid));
    tokio::select! {
        _ = proc.wait() => panic!("ping ended early"),
        () = tokio::time::sleep(Duration::from_millis(100)) => {}
    }
    drop(proc);
    assert!(gone_within(pid, Duration::from_secs(5)));
}

const JOB_CHILD: &str = "FARSCREEN_MEDIA_JOB_CHILD";

/// Acceptance of package 15: a parent that is killed (no destructor runs) leaves no child. The
/// test runs itself again as the parent, which starts a child through each of the two ways
/// media starts ffmpeg (the async tools and the engine's decoder) and waits to be killed. The
/// child is ping to 127.0.0.1, so the test needs no ffmpeg and never skips.
#[test]
fn a_killed_parent_leaves_no_child() {
    let ping = system32("PING.EXE");
    let ping_args = strings(["-n", "60", "127.0.0.1"]);
    if std::env::var_os(JOB_CHILD).is_some() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let proc = spawn_system(&ping, &ping_args).unwrap();
            let (decoding, _out) = decode::start(&ping, &ping_args).unwrap();
            // The harness may have written the test name on this line already.
            println!("\nCHILD_PIDS {} {}", proc.id().unwrap(), decoding.id());
            tokio::time::sleep(Duration::from_secs(60)).await;
            drop((proc, decoding));
        });
        return;
    }
    let mut parent = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tools::tests::a_killed_parent_leaves_no_child"])
        .args(["--nocapture", "--test-threads=1"])
        .env(JOB_CHILD, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = std::io::BufReader::new(parent.stdout.take().unwrap()).lines();
    let pids: Vec<u32> = lines
        .find_map(|l| {
            let line = l.ok()?;
            let (_, pids) = line.split_once("CHILD_PIDS ")?;
            pids.split_whitespace().map(|p| p.parse().ok()).collect()
        })
        .expect("the parent printed the ids of its children");
    assert_eq!(pids.len(), 2);
    for pid in &pids {
        assert!(alive(*pid), "the child runs while its parent does");
    }
    parent.kill().unwrap();
    parent.wait().unwrap();
    let survivors: Vec<u32> = pids
        .into_iter()
        .filter(|pid| !gone_within(*pid, Duration::from_secs(5)))
        .collect();
    for pid in &survivors {
        let _ = std::process::Command::new(system32("taskkill.exe"))
            .args(["/F", "/PID", &pid.to_string()])
            .output();
    }
    assert!(
        survivors.is_empty(),
        "{survivors:?} outlived their killed parent"
    );
}

#[tokio::test(flavor = "local")]
async fn finding_ffmpeg_custom_path_winget_and_validation_by_version() {
    let dir = TempFolder::new();
    let custom = dir.path().join("custom");
    let local = dir.path().join("local");
    let winget = local
        .join(r"Microsoft\WinGet\Packages\Gyan.FFmpeg_Microsoft.Winget.Source_8wekyb3d8bbwe")
        .join(r"ffmpeg-8.0.1-full_build\bin");
    let on_path = dir.path().join("path");
    for d in [&custom, &winget, &on_path] {
        std::fs::create_dir_all(d).unwrap();
    }
    for f in [custom.join("ffmpeg.exe"), winget.join("ffmpeg.exe")] {
        std::fs::write(f, "").unwrap();
    }
    for f in [winget.join("ffprobe.exe"), on_path.join("ffprobe.exe")] {
        std::fs::write(f, "").unwrap();
    }
    let vars: HashMap<&str, OsString> = HashMap::from([
        ("FARSCREEN_FFMPEG", custom.join("ffmpeg.exe").into()),
        ("PATH", format!("\"{}\";;", on_path.display()).into()),
        ("LOCALAPPDATA", local.clone().into()),
    ]);
    let env = |key: &str| vars.get(key).cloned();
    let found = find_candidates(&env, true);
    assert_eq!(
        found.ffmpeg,
        [custom.join("ffmpeg.exe"), winget.join("ffmpeg.exe")]
    );
    assert_eq!(
        found.ffprobe,
        [on_path.join("ffprobe.exe"), winget.join("ffprobe.exe")]
    );

    // The custom one is not a working ffmpeg; the WinGet one is, and its own ffprobe wins.
    let broken = custom.join("ffmpeg.exe");
    let fake = FakeFfmpeg::new();
    let answer = broken.clone();
    *fake.first.borrow_mut() = Some(Rc::new(move |c: Rc<FakeChild>| {
        if c.file == answer {
            c.out("something else\n");
        } else if c.has("-version") {
            let name = if c.file.ends_with("ffprobe.exe") {
                "ffprobe"
            } else {
                "ffmpeg"
            };
            c.out(format!(
                "{name} version 8.0.1-full_build-www.gyan.dev Copyright\n"
            ));
        } else if c.has("-encoders") {
            c.out(" ------\n V....D h264_nvenc   NVENC\n A....D libmp3lame   mp3\n");
        }
        c.exit(Some(0));
    }));
    let spawner = fake.spawner();
    let detected = detect(&spawner, found).await;
    assert_eq!(detected.ffmpeg, Some(winget.join("ffmpeg.exe")));
    assert_eq!(
        detected.version.as_deref(),
        Some("8.0.1-full_build-www.gyan.dev")
    );
    assert_eq!(detected.ffprobe, Some(winget.join("ffprobe.exe")));
    assert!(detected.encoders.contains("h264_nvenc") && detected.encoders.contains("libmp3lame"));
    let only_broken = Candidates {
        ffmpeg: vec![broken],
        ffprobe: vec![],
    };
    let nothing = detect(&spawner, only_broken).await;
    assert_eq!((nothing.ffmpeg, nothing.ffprobe), (None, None));
}

#[test]
fn encoder_list_parsing() {
    let text =
        "Encoders:\n V..... = Video\n ------\n V....D libx264    x\n A....D aac   y\n garbage\n";
    let set = parse_encoders(text);
    assert_eq!(set, HashSet::from(["libx264".to_owned(), "aac".to_owned()]));
}

#[test]
fn file_names_reach_ffmpeg_only_as_local_files() {
    let args = input_args(Path::new(r"C:\m\-i concat:a|b.mkv")).unwrap();
    assert_eq!(
        args,
        [
            "-protocol_whitelist",
            "file",
            "-i",
            r"file:C:\m\-i concat:a|b.mkv"
        ]
    );
    assert!(file_input(Path::new("relative.mkv")).is_err());
    assert!(file_input(Path::new("C:\\m\\a\0b.mkv")).is_err());
}

/// The input options must not refuse real files: every fixture that ffprobe of this computer can
/// read without them it also reads with them.
#[tokio::test(flavor = "local")]
async fn the_whitelist_keeps_every_real_fixture_readable() {
    let env = |key: &str| std::env::var_os(key);
    let Some(ffprobe_path) = find_candidates(&env, true).ffprobe.into_iter().next() else {
        eprintln!("skipped: no ffprobe on this computer");
        return;
    };
    let spawner: Spawner = Rc::new(spawn_system);
    let data = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data");
    let mut read = 0;
    for entry in std::fs::read_dir(data).unwrap() {
        let path = entry.unwrap().path();
        let mut plain = strings([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_streams",
            "-i",
        ]);
        plain.push(path.to_string_lossy().into_owned());
        let without = run(&spawner, &ffprobe_path, &plain, FFPROBE_LIMIT, 8 << 20).await;
        if without.code != Some(0) {
            continue;
        }
        let with = ffprobe(&spawner, &ffprobe_path, &path).await;
        assert!(with.is_some(), "{} became unreadable", path.display());
        read += 1;
    }
    assert!(read > 10, "only {read} fixtures were read");
}
