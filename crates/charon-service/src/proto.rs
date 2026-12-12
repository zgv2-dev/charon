//! What clients and the service say to each other: one JSON object per line, a request and its response.
//! After `subscribe` the service keeps the connection and sends an `event` line whenever something happens.

use std::path::PathBuf;

use charon::{Event, Snapshot, config::Issue};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Status,
    /// The text of `charon.toml` as it is running.
    ConfigGet,
    /// Checks a whole config without changing anything.
    ConfigCheck {
        text: String,
    },
    /// Replaces the config. `force` is needed when the change touches a route carrying an armed vehicle.
    ConfigSet {
        text: String,
        #[serde(default)]
        force: bool,
    },
    /// One change to the config; comments and layout of the file are kept.
    Edit {
        edit: Edit,
        #[serde(default)]
        force: bool,
    },
    /// Keep the connection and send events.
    Subscribe,
    /// Listen on the default ports (14550, 14551) where they are free and list serial ports. Nothing found is
    /// ever routed until someone adds it as an endpoint.
    DiscoverStart,
    DiscoverStop,
    /// What discovery has found so far; entries stay until cleared.
    Discovered,
    DiscoverClear,
    /// Close every link and exit.
    Stop,
}

/// `value` fields hold TOML: `true`, `["ATTITUDE", "PARAM_*"]`, `"udpin:0.0.0.0:14551"`. Text that isn't valid
/// TOML is taken as a string. `None` removes the key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Edit {
    EndpointAdd {
        name: String,
        link: String,
    },
    /// A passthrough endpoint: the program's two sides.
    ProgramAdd {
        name: String,
        a: String,
        b: String,
    },
    /// Also removes the endpoint from routes, route detail, `via` chains and groups.
    EndpointRemove {
        name: String,
    },
    EndpointSet {
        name: String,
        key: String,
        value: Option<String>,
    },
    /// A new name for an endpoint or program, in routes, route detail, `via` chains and groups as well.
    EndpointRename {
        name: String,
        to: String,
    },
    /// A key of `[tlog]` (`dir`, `max_files`, `max_total_mb`); no value takes it back to its default.
    TlogSet {
        key: String,
        value: Option<String>,
    },
    /// `A -> C` adds one leg, `A <-> C` both; legs that exist stay as they are.
    RouteAdd {
        path: String,
    },
    RouteRemove {
        path: String,
    },
    /// A key of the `[[route]]` entry with exactly this path, made if there is none.
    DetailSet {
        path: String,
        key: String,
        value: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "re", rename_all = "snake_case")]
pub enum Response {
    Ok,
    Status(Box<Status>),
    Config {
        text: String,
        path: PathBuf,
    },
    /// The config has problems (nothing was changed), or loaded with warnings.
    Issues {
        errors: Vec<Issue>,
        warnings: Vec<Issue>,
    },
    /// Nothing was changed: these endpoints carry an armed vehicle and the change touches them. Send again with
    /// `force` to go ahead.
    Armed {
        endpoints: Vec<String>,
    },
    Event(Event),
    Discovered {
        running: bool,
        found: Vec<Found>,
        /// Why a default port isn't being listened on.
        notes: Vec<String>,
    },
    Error {
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub version: String,
    pub config_path: PathBuf,
    /// Set when the file on disk was changed by hand and no longer loads; the last good config keeps running.
    pub file_errors: Vec<Issue>,
    pub warnings: Vec<Issue>,
    pub snapshot: Snapshot,
    pub discovering: bool,
}

/// Something discovery heard or saw. It is a suggestion for an endpoint, nothing more.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Found {
    /// What to put in `link = ...` to use it.
    pub link: String,
    /// Who was heard, for a UDP sender: `192.168.1.20:51234`.
    pub from: Option<String>,
    /// (system, component) pairs heard.
    pub systems: Vec<(u8, u8)>,
    pub frames: u64,
    /// Seconds since it was last heard; `None` for a serial port, which is only listed.
    pub last_heard_secs: Option<u64>,
}
