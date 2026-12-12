// The screen's arithmetic: colours and animations are computed in floats
// and land on 8-bit channels and 16-bit cell coordinates, each clamped to
// its range where it is computed; counts become floats only to scale them.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]

//! uh-tui: the terminal UI. A live session over a running agent, as its
//! ACP client (`live`).

// The crate's surface is `live` (the terminal UI's entry points) and `agent`
// (the process it drives), read by `crates/uh-cli`. Every other module is
// private, and its `pub(crate)` items are the crate's own.
pub mod agent;
mod canvas;
mod cell;
mod chat;
mod clipboard;
mod connect;
mod desk;
mod draft;
mod files;
mod float;
mod fold;
mod history;
mod json;
mod kernel;
mod line;
pub mod live;
mod markdown;
mod r#match;
mod mention;
mod message;
mod models;
mod motion;
mod past;
mod pick;
mod providers;
// The agent's effective settings are still read here: the chat and the
// renderer consult them for images. Only the settings *screen* was removed.
mod settings;
mod slash;
mod text;
mod theme;
mod todo;
mod view;
