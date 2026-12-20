//! Compares the reading of foreign JSON with the TypeScript code on many random messages. The cases
//! come from `scripts/differential.mjs`, which says how to run this.

use farscreen_model::validate::{self, Hello, MessageError};
use farscreen_model::{
    ReceiverToServer, RemoteToServer, Settings, SettingsPatch, json as javascript,
};
use serde::Serialize;
use serde_json::{Value, json};

fn answer<T: Serialize>(result: Result<T, MessageError>) -> Value {
    match result {
        Ok(message) => json!({ "ok": true, "message": message }),
        Err(MessageError {
            reason,
            command_id: None,
            ..
        }) => json!({ "ok": false, "reason": reason }),
        Err(error) => {
            json!({ "ok": false, "reason": error.reason, "commandId": error.command_id })
        }
    }
}

fn ours(function: &str, input: &str) -> Value {
    match function {
        "hello" => answer(validate::parse_hello(input).map(|hello| match hello {
            Hello::Receiver(hello) => json!(ReceiverToServer::Hello(hello)),
            Hello::Remote(hello) => json!(RemoteToServer::Hello(hello)),
        })),
        "receiver" => answer(validate::parse_receiver_message(input)),
        "remote" => answer(validate::parse_remote_message(input)),
        _ => match javascript::parse(input) {
            Err(_) => json!("not JSON"),
            Ok(value) if function == "source" => json!(validate::saved_source(&value)),
            Ok(value) => json!({
                "merged": Settings::normalise(&value),
                "rejected": SettingsPatch(value).rejected_keys(),
            }),
        },
    }
}

/// The differences that `json.rs` describes: limits of serde_json, and halves of characters.
fn is_known(input: &str, ours: &Value, theirs: &Value) -> bool {
    let refused = *ours == json!("not JSON") || ours["reason"] == "not JSON";
    let beyond_us = javascript::parse(input).is_err_and(|error| {
        let text = error.to_string();
        text.contains("number out of range") || text.contains("recursion limit")
    });
    // A length limit cut an emoji in half. TypeScript keeps the half, we leave it out.
    let without_halves = |value: &Value| value.to_string().replace('\u{fffd}', "");
    (refused && beyond_us) || without_halves(ours) == without_halves(theirs)
}

#[test]
#[ignore = "needs CASES, see scripts/differential.mjs"]
fn answers_are_those_of_the_typescript() {
    let path = std::env::var("CASES").expect("CASES is the file with the cases");
    let text = std::fs::read_to_string(path).unwrap();
    let (mut all, mut known, mut wrong) = (0, 0, Vec::new());
    for line in text.lines() {
        let case = javascript::parse(line).unwrap();
        let (function, input) = (case[0].as_str().unwrap(), case[1].as_str().unwrap());
        let (ours, theirs) = (ours(function, input), &case[2]);
        all += 1;
        if ours == *theirs {
            continue;
        }
        if is_known(input, &ours, theirs) {
            known += 1;
        } else {
            wrong.push(format!("{function} {input:?}\n  {theirs}\n  {ours}"));
        }
    }
    println!("{all} cases, {known} with a known difference");
    let first = &wrong[..wrong.len().min(10)];
    assert!(
        wrong.is_empty(),
        "{} differ:\n{}",
        wrong.len(),
        first.join("\n")
    );
}
