//! State, commands, settings and messages, as JSON interchangeable with `src/shared`.
//!
//! The windows and the web pages stay TypeScript, so every type here writes and reads exactly the
//! JSON of its counterpart there. `tests/golden.rs` holds the two together with fixtures made by
//! the TypeScript code (`node scripts/golden.mjs`).
//!
//! - `field?: T` is an `Option` that is left out when `None`; `field: T | null` is an `Option`
//!   that is written as `null`.
//! - Unknown fields are ignored, as in TypeScript.
//! - Whatever a phone or a web page sends goes through [`validate`], never through `Deserialize`.

#[macro_use]
mod macros;

mod commands;
mod error;
mod ipc;
pub mod json;
mod model;
mod settings;
pub mod validate;
mod web;

pub use commands::*;
pub use error::*;
pub use ipc::*;
pub use macros::UnknownValue;
pub use model::*;
pub use settings::*;
pub use web::*;
