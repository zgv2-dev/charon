//! Charon, a MAVLink router. Any number of named endpoints, joined by explicit one-way or two-way routes, with
//! filters per endpoint and per route. This crate is the whole router and has no UI: load a [`Config`], hand it
//! to [`Router::start`], read [`Router::snapshot`].

pub mod addr;
pub mod config;
pub mod core;
pub mod frame;
pub mod link;
pub mod platform;
pub mod router;
pub mod stream;
pub mod targets;
pub mod tlog;

pub use addr::Addr;
pub use config::Config;
pub use router::{Event, Router, Snapshot};
