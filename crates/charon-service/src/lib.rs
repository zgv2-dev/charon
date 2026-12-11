//! Charon as a background service. It owns `charon.toml` in Charon's data folder, runs the router from it, and
//! answers clients (the ctl commands, the TUI, the GUI) over a pipe only the same user can open. There is no
//! network API.

pub mod client;
pub mod discover;
pub mod edit;
pub mod pipe;
pub mod proto;
pub mod server;

pub use client::Client;
pub use proto::{Edit, Request, Response, Status};
