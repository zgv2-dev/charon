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
    /// that link keeps trying and shows as retrying in the snapshot.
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

    /// Switches to a new config. Links whose name and address didn't change stay open, and what the engine had
    /// learned (where systems are, who is armed) is kept. If a link can't be opened at all, the error is returned
    /// and nothing is routed until a config that opens is applied.
    pub async fn apply(&self, config: Config) -> io::Result<()> {
        let _one_at_a_time = self.inner.applying.lock().await;
        let mut core = Core::new(&config).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        // take the old links out; from here until the swap their frames go nowhere
        let mut old: Vec<Open> = {
            let mut s = self.inner.state.lock().unwrap();
            let old: Vec<Open> = s.links.drain(..).flatten().collect();
            old.iter().for_each(|o| o.port.store(DETACHED, Ordering::Relaxed));
            old
        };
        let mut links: Vec<Option<Open>> = Vec::new();
        let mut failed = None;
        let wanted: Vec<(usize, String, Addr)> =
            core.ports().iter().enumerate().map(|(i, p)| (i, p.name.clone(), p.addr.clone())).collect();
        // close what is going away first: a new link may want the same port
        let (keep, close): (Vec<Open>, Vec<Open>) = old.drain(..).partition(|o| {
            wanted.iter().any(|(i, name, addr)| core.port_enabled(*i) && *name == o.name && *addr == o.link.addr)
        });
        for o in close {
            o.link.close().await;
        }
        let mut keep: Vec<Option<Open>> = keep.into_iter().map(Some).collect();
        for (i, name, addr) in wanted {
            if !core.port_enabled(i) || failed.is_some() {
                links.push(None);
                continue;
            }
            if let Some(o) = keep.iter_mut().find(|o| o.as_ref().is_some_and(|o| o.name == name)) {
                links.push(o.take());
                continue;
            }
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
                    links.push(Some(Open { name, link, port, last_state }));
                }
                Err(e) => {
                    failed = Some(io::Error::new(e.kind(), format!("{name} ({addr}): {e}")));
                    links.push(None);
                }
            }
        }
        let mut s = self.inner.state.lock().unwrap();
        if let Some(e) = failed {
            // nothing is routed until a config that opens is applied; say so rather than run half of one
            s.core = Core::new(&Config::default()).map_err(io::Error::other)?;
            *self.inner.config.lock().unwrap() = Config::default();
            return Err(e);
        }
        core.adopt(std::mem::replace(&mut s.core, Core::new(&Config::default()).map_err(io::Error::other)?));
        s.core = core;
        for (i, open) in links.iter().enumerate() {
            if let Some(open) = open {
                open.port.store(i, Ordering::Relaxed);
            }
        }
        s.links = links;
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
