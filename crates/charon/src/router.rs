//! The running router: the engine in [`crate::core`] with real links under it.
//!
//! ```no_run
//! # async fn demo() -> std::io::Result<()> {
//! let loaded = charon::Config::parse(r#"
//! routes = ["fc <-> gcs"]
//! [endpoints.fc]
//! link = "udpin:0.0.0.0:14551"
//! [endpoints.gcs]
//! link = "udpout:127.0.0.1:14550"
//! "#).map_err(|e| std::io::Error::other(e[0].to_string()))?;
//! let router = charon::Router::start(loaded.config).await?;
//! println!("{:#?}", router.snapshot());
//! # Ok(()) }
//! ```

use std::{
    io,
    net::SocketAddr,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::{sync::broadcast, task::JoinHandle};

use crate::{
    addr::Addr,
    config::Config,
    core::{self, Core, Peer},
    link::{self, Link},
    tlog::{Limits, Recorder},
};

/// How often group failover and link states are looked at when nothing arrives.
const TICK: Duration = Duration::from_millis(250);
/// A port number no link has: frames from a link that is being replaced go nowhere.
const DETACHED: usize = usize::MAX;

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Event {
    /// A failover group moved its traffic to another link.
    Active { group: String, link: String },
    /// A passthrough started or stopped returning probes in one direction (`back`: from its side b to side a).
    Pass { name: String, back: bool, state: core::PassState },
    /// A link connected, lost its far end, or gained or lost one of several.
    Link { name: String, state: link::State },
}

#[derive(Debug, Clone, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Snapshot {
    pub endpoints: Vec<core::EndpointStat>,
    pub legs: Vec<core::LegStat>,
    pub passes: Vec<core::PassStat>,
    pub links: Vec<LinkStat>,
    /// The file each recorded endpoint is being written to.
    pub tlogs: Vec<TlogStat>,
    /// Frames not recorded because the disk couldn't keep up.
    pub tlog_dropped: u64,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TlogStat {
    pub endpoint: String,
    pub path: std::path::PathBuf,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LinkStat {
    pub name: String,
    pub addr: Addr,
    /// `None` for a link of a disabled endpoint, which isn't open.
    pub state: Option<link::State>,
    /// Frames that couldn't be written: the link was down or its queue full.
    pub dropped: u64,
    /// Bytes on a serial or TCP stream that weren't MAVLink.
    pub skipped: u64,
}

struct Open {
    name: String,
    link: Arc<Link>,
    /// The engine's number for this link, which changes when the config does.
    port: Arc<AtomicUsize>,
    last_state: link::State,
}

struct State {
    core: Core,
    /// By port number; `None` where the endpoint is disabled.
    links: Vec<Option<Open>>,
    /// Running while any endpoint has `tlog = true`.
    recorder: Option<Recorder>,
}

impl State {
    /// After anything that may have routed frames: queue the writes and hand recorded frames to the recorder.
    fn flush(&mut self, out: Vec<core::Out>) {
        for o in out {
            if let Some(Some(open)) = self.links.get(o.port) {
                open.link.send(o.data, o.peer);
            }
        }
        for (name, data) in self.core.take_records() {
            if let Some(r) = &self.recorder {
                r.write(&name, data);
            }
        }
    }
}

struct Inner {
    state: Mutex<State>,
    config: Mutex<Config>,
    events: broadcast::Sender<Event>,
    /// One config change at a time.
    applying: tokio::sync::Mutex<()>,
}

impl Inner {
    /// On the receive path of every link: route, then queue what comes out. Nothing here waits.
    fn received(&self, port: &AtomicUsize, peer: Peer, data: &[u8]) {
        let mut s = self.state.lock().unwrap();
        // read under the lock: a config change renumbers links while holding it
        let out = s.core.ingest(port.load(Ordering::Relaxed), peer, data, Instant::now());
        s.flush(out);
        self.publish(&mut s.core);
    }

    fn publish(&self, core: &mut Core) {
        for e in core.take_events() {
            let event = match e {
                core::Event::Active { group, link } => {
                    tracing::info!("{group}: traffic now on {link}");
                    Event::Active { group, link }
                }
                core::Event::Pass { name, back, state } => {
                    let way = if back { "b to a" } else { "a to b" };
                    tracing::info!("{name} ({way}): {}", format!("{state:?}").to_lowercase());
                    Event::Pass { name, back, state }
                }
            };
            let _ = self.events.send(event);
        }
    }

    fn tick(&self) {
        let mut s = self.state.lock().unwrap();
        let out = s.core.tick(Instant::now());
        s.flush(out);
        self.publish(&mut s.core);
        for open in s.links.iter_mut().flatten() {
            let state = open.link.state();
            if state != open.last_state {
                open.last_state = state.clone();
                let _ = self.events.send(Event::Link { name: open.name.clone(), state });
            }
        }
    }
}

pub struct Router {
    inner: Arc<Inner>,
    ticker: JoinHandle<()>,
}

impl Router {
    /// Opens every link and starts routing. A listening port that another program holds doesn't stop the rest:
    /// that link keeps trying and shows as retrying in the snapshot. A link that can't be opened at all is an error.
    pub async fn start(config: Config) -> io::Result<Router> {
        let core = Core::new(&Config::default()).map_err(io::Error::other)?;
        let (events, _) = broadcast::channel(256);
        let inner = Arc::new(Inner {
            state: Mutex::new(State { core, links: Vec::new(), recorder: None }),
            config: Mutex::new(Config::default()),
            events,
            applying: tokio::sync::Mutex::new(()),
        });
        let router = Router { ticker: tokio::spawn(ticker(Arc::downgrade(&inner))), inner };
        router.apply(config).await?;
        Ok(router)
    }

    /// Switches to a new config. Links whose address didn't change stay open, and what the engine had learned
    /// (where systems are, who is armed, which programs pass frames) is kept. New links are opened before anything
    /// is taken away: if one can't be opened, the error is returned and the old config keeps running untouched.
    pub async fn apply(&self, config: Config) -> io::Result<()> {
        let _one_at_a_time = self.inner.applying.lock().await;
        let mut core = Core::new(&config).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let wanted: Vec<(String, Addr, bool)> = core
            .ports()
            .iter()
            .enumerate()
            .map(|(i, p)| (p.name.clone(), p.addr.clone(), core.port_enabled(i)))
            .collect();
        // which open link each wanted one takes over: the same name and address, or failing that the same address
        // (a renamed endpoint). Only this function changes the table, so it can be read now and swapped later.
        let open: Vec<(usize, String, Addr)> = {
            let s = self.inner.state.lock().unwrap();
            let open = s.links.iter().enumerate();
            open.filter_map(|(i, o)| o.as_ref().map(|o| (i, o.name.clone(), o.link.addr.clone()))).collect()
        };
        let mut takes: Vec<Option<usize>> = vec![None; wanted.len()];
        for exact in [true, false] {
            for (w, (name, addr, enabled)) in wanted.iter().enumerate() {
                if !enabled || takes[w].is_some() {
                    continue;
                }
                // two links on port 0 have the same address and nothing else in common
                let any_port = matches!(addr, Addr::UdpIn(a) | Addr::TcpServer(a) if a.port() == 0);
                let found = open.iter().find(|(i, n, a)| {
                    a == addr && (*n == *name) == exact && (exact || !any_port) && !takes.contains(&Some(*i))
                });
                takes[w] = found.map(|(i, ..)| *i);
            }
        }
        let mut opened: Vec<Option<Open>> = Vec::new();
        let mut failed = None;
        for (w, (name, addr, enabled)) in wanted.iter().enumerate() {
            if !enabled || takes[w].is_some() || failed.is_some() {
                opened.push(None);
                continue;
            }
            // until the swap its frames go nowhere
            let port = Arc::new(AtomicUsize::new(DETACHED));
            let (weak, at) = (Arc::downgrade(&self.inner), port.clone());
            let on_rx: link::OnReceive = Arc::new(move |data, peer| {
                if let Some(inner) = weak.upgrade() {
                    inner.received(&at, peer, data);
                }
            });
            match Link::open_waiting(addr.clone(), on_rx).await {
                Ok(link) => {
                    tracing::info!("{name}: {addr}");
                    let last_state = link.state();
                    opened.push(Some(Open { name: name.clone(), link, port, last_state }));
                }
                Err(e) => {
                    failed = Some(io::Error::new(e.kind(), format!("{name} ({addr}): {e}")));
                    opened.push(None);
                }
            }
        }
        if let Some(e) = failed {
            for o in opened.into_iter().flatten() {
                o.link.close().await;
            }
            return Err(e);
        }
        let close: Vec<Open> = {
            let mut s = self.inner.state.lock().unwrap();
            let mut old: Vec<Option<Open>> = std::mem::take(&mut s.links);
            let mut links: Vec<Option<Open>> = Vec::new();
            for (w, (name, ..)) in wanted.iter().enumerate() {
                let mut link = match takes[w] {
                    Some(i) => old[i].take(),
                    None => opened[w].take(),
                };
                if let Some(open) = &mut link {
                    open.name = name.clone();
                    open.port.store(w, Ordering::Relaxed);
                }
                links.push(link);
            }
            let close: Vec<Open> = old.into_iter().flatten().collect();
            close.iter().for_each(|o| o.port.store(DETACHED, Ordering::Relaxed));
            core.adopt(std::mem::replace(&mut s.core, Core::new(&Config::default()).map_err(io::Error::other)?));
            s.core = core;
            s.links = links;
            close
        };
        for o in close {
            o.link.close().await;
        }
        let mut s = self.inner.state.lock().unwrap();
        let limits = Limits {
            dir: config.tlog.dir.clone().unwrap_or_else(|| crate::platform::data_dir().join("tlogs")),
            max_files: config.tlog.max_files,
            max_total_bytes: config.tlog.max_total_mb.saturating_mul(1024 * 1024),
        };
        if !config.endpoints.iter().any(|e| e.tlog && e.enabled) {
            s.recorder = None;
        } else if s.recorder.as_ref().is_none_or(|r| r.limits != limits) {
            s.recorder = Some(Recorder::start(limits));
        }
        *self.inner.config.lock().unwrap() = config;
        Ok(())
    }

    /// The config that is running.
    pub fn config(&self) -> Config {
        self.inner.config.lock().unwrap().clone()
    }

    pub fn snapshot(&self) -> Snapshot {
        let s = self.inner.state.lock().unwrap();
        let core::Snapshot { endpoints, legs, passes, warnings } = s.core.snapshot(Instant::now());
        let links = s
            .core
            .ports()
            .iter()
            .enumerate()
            .map(|(i, port)| {
                // while a config is being applied the links are out of the table
                let open = s.links.get(i).and_then(|o| o.as_ref());
                let counters = open.map(|o| o.link.counters()).unwrap_or_default();
                LinkStat {
                    name: port.name.clone(),
                    addr: port.addr.clone(),
                    state: open.map(|o| o.link.state()),
                    dropped: counters.dropped,
                    skipped: counters.skipped,
                }
            })
            .collect();
        let tlogs =
            s.recorder.iter().flat_map(|r| r.files()).map(|(endpoint, path, bytes)| TlogStat { endpoint, path, bytes });
        Snapshot {
            endpoints,
            legs,
            passes,
            links,
            tlogs: tlogs.collect(),
            tlog_dropped: s.recorder.as_ref().map_or(0, |r| r.dropped()),
            warnings,
        }
    }

    /// Group switches and link state changes, as they happen.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.inner.events.subscribe()
    }

    /// Where a link listens or sends from: for a `udpin:...:0` or `tcpin:...:0` link, the port it was given.
    pub fn local_addr(&self, link: &str) -> Option<SocketAddr> {
        let s = self.inner.state.lock().unwrap();
        s.links.iter().flatten().find(|o| o.name == link).and_then(|o| o.link.local_addr())
    }

    /// Closes every link.
    pub async fn stop(self) {
        self.ticker.abort();
        let links: Vec<Open> = self.inner.state.lock().unwrap().links.drain(..).flatten().collect();
        for o in links {
            o.link.close().await;
        }
    }
}

impl Drop for Router {
    fn drop(&mut self) {
        self.ticker.abort();
    }
}

async fn ticker(inner: Weak<Inner>) {
    let mut every = tokio::time::interval(TICK);
    loop {
        every.tick().await;
        match inner.upgrade() {
            Some(inner) => inner.tick(),
            None => return,
        }
    }
}
