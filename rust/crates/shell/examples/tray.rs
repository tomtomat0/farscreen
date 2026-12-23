//! The shell with an invented app behind it.
//!
//! ```text
//! cargo run --release -p farscreen-shell --features testing --example tray -- [options]
//!   --dist <folder>    icons and pages (default: ../dist, the output of npm run build)
//!   --data <folder>    data folder of the shell (default: one in the temporary directory)
//!   --port <n>         serves thumbnails like the real app (default: 4810)
//!   --linger <ms>      how long a hidden panel keeps its page (default: 60000)
//!   --switches <text>  switches for the browser processes, on Windows
//!   --dev              DevTools and context menu
//!   --script           opens and closes the panel, prints timings and quits
//!   --stdin            reads the same kind of steps from standard input, see `Script::step`
//!   --focus            lets windows take the focus also with these two
//! ```

use std::{
    error::Error,
    io::{BufRead, BufReader, Read, Write, stdin},
    net::TcpListener,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, PoisonError, mpsc},
    thread,
    time::{Duration, Instant},
};

use farscreen_shell::{
    CommandResult, FolderAssets, Hotkey, Instance, Origin, Reply, Shell, ShellEvent, ShellHandle,
    ShellHandler, ShellOptions, WindowKind, acquire_instance,
};
use serde_json::{Value, json};

const NAME: &str = "Farscreen-dev";
const SCRIPT: &str = "sleep 1500\nshow\nwait painted\nsleep 2000\nhide\nsleep 300\nshow\nwait painted\nsleep 500\nhide\nwait gone\nsleep 500\nquit";

struct App {
    state: Arc<Mutex<Value>>,
    shell: Arc<OnceLock<ShellHandle>>,
    events: mpsc::Sender<String>,
}

impl ShellHandler for App {
    fn snapshot(&self) -> Arc<str> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state["panelPinned"] = self.shell.get().is_some_and(ShellHandle::pinned).into();
        state.to_string().into()
    }

    fn command(&self, origin: Origin, command: Value, reply: Reply) {
        println!("command {origin:?} {command}");
        let Some(shell) = self.shell.get() else {
            return;
        };
        if let Some(result) = shell.run_window_command(&command) {
            return reply.send(result);
        }
        match command["type"].as_str() {
            Some("app.quit") => shell.quit(),
            Some("settings.update") => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                for (key, value) in command["patch"].as_object().into_iter().flatten() {
                    state["settings"][key] = value.clone();
                }
                shell.state_changed();
            }
            Some("receiver.addByAddress") => {
                return reply.send(CommandResult::failed(
                    "unreachable",
                    "This is only an example.",
                ));
            }
            _ => {}
        }
        reply.send(CommandResult::ok());
    }

    fn event(&self, event: ShellEvent) {
        println!("event {event:?}");
        let name = match event {
            ShellEvent::Painted { .. } => "painted",
            ShellEvent::BrowserGone { .. } => "gone",
            ShellEvent::PanelVisible(true) => "visible",
            ShellEvent::PanelVisible(false) => "hidden",
            _ => return,
        };
        let _ = self.events.send(name.into());
    }

    fn end_session(&self) {
        println!("event EndSession");
    }
}

struct Script {
    shell: ShellHandle,
    state: Arc<Mutex<Value>>,
    events: mpsc::Receiver<String>,
}

impl Script {
    fn step(&self, line: &str) {
        let (name, rest) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
        if !matches!(name, "wait" | "sleep") {
            // `wait` is about what this step causes.
            self.events.try_iter().for_each(drop);
        }
        match name {
            "show" => self.shell.show_panel(),
            "hide" => self.shell.hide_panel(),
            "toggle" => self.shell.toggle_panel(),
            "settings" => self
                .shell
                .open_settings(Some(rest.to_owned()).filter(|s| !s.is_empty())),
            "pin" => self.shell.set_pinned(true, false),
            "unpin" => self.shell.set_pinned(false, false),
            // `hotkeys Ctrl+Alt+Shift+F24 Ctrl+Alt+Shift+F23`, numbered from 0 and all chosen by the user
            "hotkeys" => {
                let keys: Result<Vec<Hotkey>, _> =
                    rest.split_whitespace().map(str::parse).collect();
                match keys {
                    Ok(keys) => {
                        let keys: Vec<(u16, Hotkey)> = (0..).zip(keys).collect();
                        let chosen = keys.iter().map(|(id, _)| *id).collect();
                        self.shell.choose_hotkeys(keys, chosen);
                    }
                    Err(e) => println!("{e}"),
                }
            }
            // `notify Title | Text`: a real notification on this desktop
            "notify" => {
                let (title, text) = rest.split_once('|').unwrap_or((rest, ""));
                self.shell.notify(title.trim(), text.trim());
            }
            // `dialog 2000`: a dialog of the app over the panel is open for that long
            "dialog" => {
                let open = self.shell.dialog(Some(WindowKind::Panel));
                let time = Duration::from_millis(rest.parse().unwrap_or(0));
                println!("dialog over window {:?}", open.parent());
                thread::spawn(move || {
                    thread::sleep(time);
                    drop(open);
                });
            }
            "visible" => println!("visible {}", self.shell.panel_visible()),
            "quit" => self.shell.quit(),
            "sleep" => thread::sleep(Duration::from_millis(rest.parse().unwrap_or(0))),
            // `wait painted`, `wait gone`, `wait visible` or `wait hidden`
            "wait" => {
                let deadline = Instant::now() + Duration::from_secs(90);
                while self
                    .events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .map_or_else(
                        |_| {
                            println!("timeout {rest}");
                            false
                        },
                        |event| event != rest,
                    )
                {}
            }
            // `set /settings/theme "dark"`: changes the state at a JSON pointer
            "set" => {
                if let Some((pointer, value)) = rest.split_once(' ')
                    && let Ok(value) = serde_json::from_str(value)
                    && let Some(place) = self
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .pointer_mut(pointer)
                {
                    *place = value;
                }
                self.shell.state_changed();
            }
            // `devtools panel Runtime.evaluate {"expression":"1+1"}`, the only method on Linux
            "devtools" => {
                let mut parts = rest.splitn(3, ' ');
                let window = if parts.next() == Some("settings") {
                    WindowKind::Settings
                } else {
                    WindowKind::Panel
                };
                let (tell, told) = mpsc::channel();
                self.shell.devtools(
                    window,
                    parts.next().unwrap_or(""),
                    parts.next().unwrap_or("{}"),
                    move |r| {
                        let _ = tell.send(r);
                    },
                );
                match told.recv_timeout(Duration::from_secs(10)) {
                    Ok(Ok(json)) => println!("result {json}"),
                    other => println!("result failed {other:?}"),
                }
            }
            "window" => println!(
                "window {:?} {:?}",
                self.shell.window(WindowKind::Panel),
                self.shell.window(WindowKind::Settings)
            ),
            _ => println!("unknown step {line}"),
        }
        println!("done {line}");
        let _ = std::io::stdout().flush();
    }
}

/// Answers `/api/thumb/<source>` with an invented picture, as the server of the real app does.
fn serve_thumbnails(port: u16) -> std::io::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    thread::Builder::new().stack_size(64 * 1024).spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(&stream);
            let mut first = String::new();
            let _ = reader.by_ref().take(8192).read_line(&mut first);
            let mut line = String::new();
            while reader.by_ref().take(8192).read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            println!("http {}", first.trim());
            let hue = first.bytes().map(u32::from).sum::<u32>() % 360;
            let svg = format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="720" height="450"><rect width="720" height="450" fill="hsl({hue} 45% 55%)"/><rect x="60" y="50" width="380" height="300" rx="8" fill="#fff"/><rect x="380" y="130" width="290" height="240" rx="8" fill="#dfe3ee"/></svg>"##
            );
            let _ = write!(
                &stream,
                "HTTP/1.1 200 OK\r\nContent-Type: image/svg+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{svg}",
                svg.len()
            );
        }
    })?;
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| args.iter().any(|a| a == name);
    let value = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };

    let _only = match acquire_instance(NAME)? {
        Instance::First(guard) => guard,
        Instance::Second { asked } => {
            println!("another copy runs; asked to show its panel: {asked}");
            return Ok(());
        }
    };

    let port = value("--port").map_or(Ok(4810), |p| p.parse())?;
    serve_thumbnails(port)?;
    let mut state: Value = serde_json::from_str(include_str!("state.json"))?;
    state["server"]["port"] = json!(port);
    let state = Arc::new(Mutex::new(state));

    let dist = value("--dist").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../dist"),
        PathBuf::from,
    );
    let data = value("--data").map_or_else(
        || std::env::temp_dir().join("farscreen-tray-example"),
        PathBuf::from,
    );
    let mut options = ShellOptions::new(NAME, FolderAssets(dist), data);
    options.dev = flag("--dev");
    if let Some(ms) = value("--linger") {
        options.linger = Duration::from_millis(ms.parse()?);
    }
    if let Some(switches) = value("--switches") {
        options.browser_switches = switches;
    }
    let unattended = flag("--script") || flag("--stdin");
    options.take_focus = !unattended || flag("--focus");
    if flag("--script") && value("--linger").is_none() {
        options.linger = Duration::from_secs(3);
    }

    let (events, received) = mpsc::channel();
    let handle = Arc::new(OnceLock::new());
    let shell = Shell::new(
        options,
        App {
            state: state.clone(),
            shell: handle.clone(),
            events,
        },
    )?;
    let _ = handle.set(shell.handle());
    if unattended {
        let script = Script {
            shell: shell.handle(),
            state,
            events: received,
        };
        let from_stdin = flag("--stdin");
        thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                if from_stdin {
                    stdin()
                        .lines()
                        .map_while(Result::ok)
                        .for_each(|line| script.step(&line));
                    script.shell.quit();
                } else {
                    SCRIPT.lines().for_each(|line| script.step(line));
                }
            })?;
    }
    println!("ready {}", std::process::id());
    shell.run()?;
    println!("ended");
    Ok(())
}
