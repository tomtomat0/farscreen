//! `--stdio` of development builds (section 8): one JSON command per line on stdin, one
//! `AppState` per change on stdout. Black-box tests drive the program with it.
//!
//! Lines on stdout are either an `AppState` (it has `appVersion`) or a report with the key
//! `farscreen`: `ready`, `result`, `suspended`, `sessionEnded` and `ended`. Lines on stdin are a
//! `Command`, optionally with `"origin"`, or `{"control": ...}` for what the shell would do:
//! `suspend`, `resume`, `endSession`, `quit`, `showPanel`, `hidePanel`, `block` (with `ms`) and
//! `crash` (a panic on the core thread).
//! The end of stdin quits.

use crate::app::{END_SESSION_LIMIT, SUSPEND_LIMIT, ToCore};
use crate::desktop::wait_for_core;
use farscreen_model::{AppState, CommandOrigin};
use farscreen_shell::ShellHandle;
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::mpsc;

/// Writes one line to stdout. A closed stdout is no reason to stop.
pub fn print(line: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// One `AppState`, as the pages get it.
pub fn print_state(state: &AppState) {
    match serde_json::to_value(state) {
        Ok(state) => print(&state),
        Err(error) => tracing::error!("the state cannot be written: {error}"),
    }
}

/// Reads stdin on a thread of its own, which ends with the process.
pub fn read_commands(to_core: mpsc::Sender<ToCore>, shell: Arc<OnceLock<ShellHandle>>) {
    let reader = std::thread::Builder::new()
        .name("stdin".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                // .NET writes a byte order mark before the first line when the console's input
                // encoding is UTF-8; serde would refuse that line.
                let line = line.trim_start_matches('\u{feff}');
                if !line.trim().is_empty() {
                    handle(&to_core, &shell, line);
                }
            }
            let _ = to_core.blocking_send(ToCore::Quit);
        });
    if let Err(error) = reader {
        tracing::error!("cannot read stdin: {error}");
    }
}

fn handle(to_core: &mpsc::Sender<ToCore>, shell: &OnceLock<ShellHandle>, line: &str) {
    let mut message: Value = match serde_json::from_str(line) {
        Ok(message) => message,
        Err(error) => {
            print(&json!({ "farscreen": "error", "error": error.to_string() }));
            return;
        }
    };
    if let Some(control) = message.get("control").and_then(Value::as_str) {
        match control {
            "suspend" => {
                let waited = wait_for_core(to_core, ToCore::Suspend, SUSPEND_LIMIT);
                print(&json!({ "farscreen": "suspended", "ms": waited.as_millis() as u64 }));
            }
            "resume" => send(to_core, ToCore::Resume),
            "endSession" => {
                let waited = wait_for_core(to_core, ToCore::EndSession, END_SESSION_LIMIT);
                print(&json!({ "farscreen": "sessionEnded", "ms": waited.as_millis() as u64 }));
            }
            "quit" => send(to_core, ToCore::Quit),
            "crash" => send(to_core, ToCore::Crash),
            "block" => {
                let ms = message.get("ms").and_then(Value::as_u64).unwrap_or(0);
                send(to_core, ToCore::Block(Duration::from_millis(ms)));
            }
            "showPanel" | "hidePanel" => match shell.get() {
                Some(shell) if control == "showPanel" => shell.show_panel(),
                Some(shell) => shell.hide_panel(),
                None => print(&json!({ "farscreen": "error", "error": "no shell" })),
            },
            other => print(&json!({ "farscreen": "error", "error": format!("unknown {other}") })),
        }
        return;
    }
    let origin = message
        .as_object_mut()
        .and_then(|m| m.remove("origin"))
        .and_then(|o| serde_json::from_value(o).ok())
        .unwrap_or(CommandOrigin::Panel);
    let kind = message.get("type").cloned().unwrap_or(Value::Null);
    let answer = Box::new(move |result: farscreen_model::CommandResult| {
        print(&json!({ "farscreen": "result", "type": kind, "result": result }));
    });
    send(
        to_core,
        ToCore::Command {
            origin,
            command: message,
            answer,
        },
    );
}

fn send(to_core: &mpsc::Sender<ToCore>, message: ToCore) {
    if to_core.blocking_send(message).is_err() {
        print(&json!({ "farscreen": "error", "error": "the core thread has ended" }));
    }
}
