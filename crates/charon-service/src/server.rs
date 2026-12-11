//! The service: one router, one config file, any number of clients.

use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use charon::{
    Config, Router,
    config::{Issue, Kind},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{Mutex, Notify},
};

use crate::{
    discover::Discovery,
    edit, pipe,
    proto::{Request, Response, Status},
};

/// A fresh `charon.toml`.
const STARTER: &str = "\
# Charon's config. The service rewrites this file when you change something in the app or with `charon ctl`,
# and picks up what you change here by hand. Comments are kept.
#
# routes must stay above the first [endpoints...] header.
routes = []
";
/// How often the file is looked at for changes made by hand.
const WATCH: Duration = Duration::from_secs(1);
/// One request line may be this long: a whole config file fits many times over.
const MAX_LINE: usize = 4 * 1024 * 1024;

struct Shared {
    router: Router,
    file: PathBuf,
    /// The text that is running, and the last text seen on disk (they differ while the file doesn't load).
    text: Mutex<Texts>,
    discovery: Mutex<Discovery>,
    stop: Notify,
}

#[derive(Default)]
struct Texts {
    running: String,
    on_disk: String,
    file_errors: Vec<Issue>,
    warnings: Vec<Issue>,
}

/// Runs the service for the data folder `dir` until a client asks it to stop or `shutdown` completes. Fails at
/// once if another service already owns the folder.
pub async fn run(dir: &Path, shutdown: impl Future<Output = ()>) -> io::Result<()> {
    make_private_dir(dir)?;
    let mut listener = pipe::bind(&pipe::name(dir))?;
    let file = dir.join("charon.toml");
    if !file.exists() {
        std::fs::write(&file, STARTER)?;
        tracing::info!("made {}", file.display());
    }
    let on_disk = std::fs::read_to_string(&file)?;
    let mut texts = Texts { on_disk: on_disk.clone(), ..Texts::default() };
    let router = Router::start(Config::default()).await?;
    match Config::parse(&on_disk) {
        Ok(loaded) => match router.apply(loaded.config).await {
            Ok(()) => {
                texts.running = on_disk;
                texts.warnings = loaded.warnings;
            }
            Err(e) => {
                tracing::error!("{}: {e}", file.display());
                texts.file_errors = vec![Issue { line: 0, text: e.to_string() }];
            }
        },
        Err(errors) => {
            for e in &errors {
                tracing::error!("{}: {e}", file.display());
            }
            tracing::error!("nothing is routed until the file is fixed");
            texts.file_errors = errors;
        }
    }
    let shared = Arc::new(Shared {
        router,
        file,
        text: Mutex::new(texts),
        discovery: Mutex::new(Discovery::default()),
        stop: Notify::new(),
    });
    tracing::info!("serving {}", shared.file.display());
    let mut watch = tokio::time::interval(WATCH);
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(stream) => {
                    let shared = shared.clone();
                    tokio::spawn(async move {
                        if let Err(e) = serve(stream, &shared).await {
                            tracing::debug!("client: {e}");
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!("accept: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            _ = watch.tick() => shared.look_at_file().await,
            _ = shared.stop.notified() => break,
            _ = &mut shutdown => break,
        }
    }
    drop(listener);
    shared.discovery.lock().await.stop().await;
    tracing::info!("stopping");
    Ok(())
}

/// The folder holds the config and the pipe: nobody else needs to get in.
fn make_private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = std::fs::metadata(dir)?;
        if meta.uid() != unsafe { libc::geteuid() } {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} belongs to another user", dir.display()),
            ));
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

async fn serve(stream: pipe::Stream, shared: &Arc<Shared>) -> io::Result<()> {
    let mut stream = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut limited = (&mut stream).take(MAX_LINE as u64 + 1);
        if limited.read_until(b'\n', &mut line).await? == 0 {
            return Ok(());
        }
        if line.len() > MAX_LINE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "request too long"));
        }
        let request: Request = match serde_json::from_slice(&line) {
            Ok(r) => r,
            Err(e) => {
                send(&mut stream, &Response::Error { text: format!("not a request: {e}") }).await?;
                continue;
            }
        };
        if request == Request::Subscribe {
            let mut events = shared.router.subscribe();
            send(&mut stream, &Response::Ok).await?;
            loop {
                match events.recv().await {
                    Ok(event) => send(&mut stream, &Response::Event(event)).await?,
                    // a client too slow to keep up misses events; the next status tells it where things stand
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return Ok(()),
                }
            }
        }
        let stop = request == Request::Stop;
        let response = shared.answer(request).await;
        send(&mut stream, &response).await?;
        if stop {
            shared.stop.notify_one();
            return Ok(());
        }
    }
}

async fn send(stream: &mut BufReader<pipe::Stream>, response: &Response) -> io::Result<()> {
    let mut line = serde_json::to_vec(response).map_err(io::Error::other)?;
    line.push(b'\n');
    stream.get_mut().write_all(&line).await
}

use tokio::io::AsyncReadExt as _;

impl Shared {
    async fn answer(&self, request: Request) -> Response {
        match request {
            Request::Status => {
                let texts = self.text.lock().await;
                Response::Status(Box::new(Status {
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    config_path: self.file.clone(),
                    file_errors: texts.file_errors.clone(),
                    warnings: texts.warnings.clone(),
                    snapshot: self.router.snapshot(),
                    discovering: self.discovery.lock().await.running(),
                }))
            }
            Request::ConfigGet => {
                Response::Config { text: self.text.lock().await.running.clone(), path: self.file.clone() }
            }
            Request::ConfigCheck { text } => match Config::parse(&text) {
                Ok(loaded) => Response::Issues { errors: Vec::new(), warnings: loaded.warnings },
                Err(errors) => Response::Issues { errors, warnings: Vec::new() },
            },
            Request::ConfigSet { text, force } => self.set(text, force).await,
            Request::Edit { edit, force } => {
                let current = self.text.lock().await.running.clone();
                match edit::apply(&current, &edit) {
                    Ok(text) => self.set(text, force).await,
                    Err(text) => Response::Error { text },
                }
            }
            Request::DiscoverStart => {
                let in_use = addrs(&self.router.config());
                let mut d = self.discovery.lock().await;
                d.start(&in_use).await;
                Response::Discovered { running: true, found: d.found(), notes: d.notes() }
            }
            Request::DiscoverStop => {
                self.discovery.lock().await.stop().await;
                Response::Ok
            }
            Request::DiscoverClear => {
                self.discovery.lock().await.clear();
                Response::Ok
            }
            Request::Discovered => {
                let d = self.discovery.lock().await;
                Response::Discovered { running: d.running(), found: d.found(), notes: d.notes() }
            }
            Request::Stop => Response::Ok,
            Request::Subscribe => Response::Error { text: "subscribe is handled by the connection".into() },
        }
    }

    /// Checks, applies and saves a whole new config text.
    async fn set(&self, text: String, force: bool) -> Response {
        let mut texts = self.text.lock().await;
        let loaded = match Config::parse(&text) {
            Ok(l) => l,
            Err(errors) => return Response::Issues { errors, warnings: Vec::new() },
        };
        let old = self.router.config();
        if !force {
            let armed = self.armed_and_touched(&old, &loaded.config);
            if !armed.is_empty() {
                return Response::Armed { endpoints: armed };
            }
        }
        // discovery must let go of a port the new config wants
        let wanted = addrs(&loaded.config);
        {
            let mut d = self.discovery.lock().await;
            if d.running() {
                d.start(&wanted).await;
            }
        }
        if let Err(e) = self.router.apply(loaded.config).await {
            // a link couldn't be opened at all: go back to what was running
            if let Err(again) = self.router.apply(old).await {
                tracing::error!("could not go back to the previous config: {again}");
            }
            return Response::Error { text: e.to_string() };
        }
        if let Err(e) = write_atomic(&self.file, &text) {
            tracing::error!("{}: {e}", self.file.display());
            return Response::Error {
                text: format!("the change is running but could not be saved to {}: {e}", self.file.display()),
            };
        }
        texts.running = text.clone();
        texts.on_disk = text;
        texts.file_errors.clear();
        texts.warnings = loaded.warnings.clone();
        Response::Issues { errors: Vec::new(), warnings: loaded.warnings }
    }

    /// Endpoints that carry an armed vehicle and whose own settings or routes the new config changes.
    fn armed_and_touched(&self, old: &Config, new: &Config) -> Vec<String> {
        let mut touched: Vec<&str> = Vec::new();
        let unlined = |c: &Config| {
            let mut c = c.clone();
            c.endpoints.iter_mut().for_each(|e| e.line = 0);
            c.legs.iter_mut().for_each(|l| l.line = 0);
            c
        };
        let (a, b) = (unlined(old), unlined(new));
        for e in &a.endpoints {
            if b.endpoint(&e.name) != Some(e) {
                touched.push(&old.endpoint(&e.name).expect("same list").name);
            }
        }
        for (i, l) in a.legs.iter().enumerate() {
            if !b.legs.contains(l) {
                touched.extend([old.legs[i].from.as_str(), old.legs[i].to.as_str()]);
            }
        }
        for (i, l) in b.legs.iter().enumerate() {
            if !a.legs.contains(l) {
                touched.extend([new.legs[i].from.as_str(), new.legs[i].to.as_str()]);
            }
        }
        // a change to a group member is a change to its group
        let touched: Vec<&str> = touched.into_iter().map(|t| old.group_of(t).map_or(t, |g| g.name.as_str())).collect();
        let mut armed: Vec<String> = self
            .router
            .snapshot()
            .endpoints
            .into_iter()
            .filter(|e| touched.contains(&e.name.as_str()) && e.systems.iter().any(|s| s.armed == Some(true)))
            .map(|e| e.name)
            .collect();
        armed.sort();
        armed
    }

    /// Picks up a change someone made to the file by hand.
    async fn look_at_file(&self) {
        let Ok(now) = std::fs::read_to_string(&self.file) else { return };
        let mut texts = self.text.lock().await;
        if now == texts.on_disk {
            return;
        }
        texts.on_disk = now.clone();
        match Config::parse(&now) {
            Ok(loaded) => match self.router.apply(loaded.config).await {
                Ok(()) => {
                    tracing::info!("{} changed, applied", self.file.display());
                    texts.running = now;
                    texts.file_errors.clear();
                    texts.warnings = loaded.warnings;
                }
                Err(e) => {
                    tracing::error!("{}: {e}", self.file.display());
                    texts.file_errors = vec![Issue { line: 0, text: e.to_string() }];
                    if let Ok(back) = Config::parse(&texts.running) {
                        let _ = self.router.apply(back.config).await;
                    }
                }
            },
            Err(errors) => {
                for e in &errors {
                    tracing::warn!("{}: {e}", self.file.display());
                }
                tracing::warn!("the last good config keeps running");
                texts.file_errors = errors;
            }
        }
    }
}

/// Every address a config opens.
fn addrs(config: &Config) -> Vec<charon::Addr> {
    let mut out = Vec::new();
    for e in config.endpoints.iter().filter(|e| e.enabled) {
        match &e.kind {
            Kind::Link(a) => out.push(a.clone()),
            Kind::Passthrough { a, b, .. } => out.extend([a.clone(), b.clone()]),
            Kind::Group { .. } => {}
        }
    }
    out
}

/// Writes beside the file and renames over it, so a crash never leaves half a config.
fn write_atomic(file: &Path, text: &str) -> io::Result<()> {
    let tmp = file.with_extension("toml.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, file)
}
