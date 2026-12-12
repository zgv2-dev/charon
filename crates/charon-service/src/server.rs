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
    /// The last file text that was dealt with: applied, found wrong, or held back.
    on_disk: String,
    /// The file as it was at the last look: a change is acted on once two looks in a row agree, so a save caught
    /// halfway (an editor that empties the file and then writes it) is never loaded.
    last_read: String,
    /// The file has a change that waits for a vehicle to disarm.
    held: bool,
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
    let mut texts = Texts { on_disk: on_disk.clone(), last_read: on_disk.clone(), ..Texts::default() };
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
                let event = tokio::select! {
                    event = events.recv() => event,
                    // a subscriber has nothing more to say: anything read here means it hung up
                    _ = stream.read_u8() => return Ok(()),
                };
                match event {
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
            Request::ConfigSet { text, force } => {
                let mut texts = self.text.lock().await;
                self.set(&mut texts, text, force).await
            }
            Request::Edit { edit, force } => {
                // one lock from reading the text to saving it: two edits at once can't lose one
                let mut texts = self.text.lock().await;
                let on_disk = std::fs::read_to_string(&self.file).unwrap_or_default();
                if on_disk != texts.running {
                    let why = match texts.file_errors.first() {
                        Some(e) => format!("it has a problem ({e})"),
                        None => "it was just changed by hand".to_string(),
                    };
                    return Response::Error {
                        text: format!(
                            "{} isn't what is running: {why}. An edit would overwrite it; fix the file or wait for it to load",
                            self.file.display()
                        ),
                    };
                }
                match edit::apply(&texts.running, &edit) {
                    Ok(text) => self.set(&mut texts, text, force).await,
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
    async fn set(&self, texts: &mut Texts, text: String, force: bool) -> Response {
        let loaded = match Config::parse(&text) {
            Ok(l) => l,
            Err(errors) => return Response::Issues { errors, warnings: Vec::new() },
        };
        let old = self.router.config();
        if !force {
            let armed = affected(&old, &loaded.config, &self.armed());
            if !armed.is_empty() {
                return Response::Armed { endpoints: armed };
            }
        }
        if let Err(e) = self.apply(&old, loaded.config).await {
            return Response::Error { text: e.to_string() };
        }
        if let Err(e) = write_atomic(&self.file, &text) {
            tracing::error!("{}: {e}", self.file.display());
            // what runs and what the file says must not drift apart: the next edit would build on the wrong one
            let back = match self.apply(&old, old.clone()).await {
                Ok(()) => "nothing was changed".to_string(),
                Err(again) => format!("and the previous config could not be put back ({again})"),
            };
            return Response::Error { text: format!("could not save to {}: {e}; {back}", self.file.display()) };
        }
        texts.running = text.clone();
        texts.on_disk = text.clone();
        texts.last_read = text;
        texts.held = false;
        texts.file_errors.clear();
        texts.warnings = loaded.warnings.clone();
        Response::Issues { errors: Vec::new(), warnings: loaded.warnings }
    }

    /// Hands the router a config. Discovery lets go of the ports it wants first, and takes them back if the
    /// router couldn't use them.
    async fn apply(&self, old: &Config, new: Config) -> io::Result<()> {
        let mut d = self.discovery.lock().await;
        if d.running() {
            d.start(&addrs(&new)).await;
        }
        let saved = addrs(&new);
        let result = self.router.apply(new).await;
        match &result {
            Ok(()) => d.forget(&saved),
            Err(_) if d.running() => d.start(&addrs(old)).await,
            Err(_) => {}
        }
        result
    }

    /// Endpoints that hear an armed vehicle right now.
    fn armed(&self) -> Vec<String> {
        let endpoints = self.router.snapshot().endpoints.into_iter();
        endpoints.filter(|e| e.systems.iter().any(|s| s.armed == Some(true))).map(|e| e.name).collect()
    }

    /// Picks up a change someone made to the file by hand.
    async fn look_at_file(&self) {
        // the lock first: a save by the service that is under way is not a change by hand
        let mut texts = self.text.lock().await;
        let Ok(now) = std::fs::read_to_string(&self.file) else { return };
        let settled = now == texts.last_read;
        texts.last_read = now.clone();
        if !settled || (now == texts.on_disk && !texts.held) {
            return;
        }
        texts.on_disk = now.clone();
        if now == texts.running {
            // changed back to what runs
            texts.held = false;
            texts.file_errors.clear();
            return;
        }
        let loaded = match Config::parse(&now) {
            Ok(loaded) => loaded,
            Err(errors) => {
                if !texts.held {
                    errors.iter().for_each(|e| tracing::warn!("{}: {e}", self.file.display()));
                    tracing::warn!("the last good config keeps running");
                }
                texts.held = false;
                texts.file_errors = errors;
                return;
            }
        };
        let old = self.router.config();
        let armed = affected(&old, &loaded.config, &self.armed());
        if !armed.is_empty() {
            // the same rule as for a change made through the service; `charon ctl apply --force` overrides it
            let text = format!(
                "the change in this file waits: it touches {} while a vehicle there is armed. It loads on disarm, \
                 or now with `charon ctl apply {} --force`",
                armed.join(", "),
                self.file.display()
            );
            if !texts.held {
                tracing::warn!("{}: {text}", self.file.display());
            }
            texts.held = true;
            texts.file_errors = vec![Issue { line: 0, text }];
            return;
        }
        texts.held = false;
        match self.apply(&old, loaded.config).await {
            Ok(()) => {
                tracing::info!("{} changed, applied", self.file.display());
                texts.running = now;
                texts.file_errors.clear();
                texts.warnings = loaded.warnings;
            }
            Err(e) => {
                tracing::error!("{}: {e}; the last good config keeps running", self.file.display());
                texts.file_errors = vec![Issue { line: 0, text: e.to_string() }];
            }
        }
    }
}

/// Of the endpoints that hear an armed vehicle (`armed`), those a change from `old` to `new` reaches: their own
/// settings, any route they are an end of, the endpoint at its other end, or a program on it.
fn affected(old: &Config, new: &Config, armed: &[String]) -> Vec<String> {
    let unlined = |c: &Config| {
        let mut c = c.clone();
        c.endpoints.iter_mut().for_each(|e| e.line = 0);
        c.legs.iter_mut().for_each(|l| l.line = 0);
        c
    };
    let (a, b) = (unlined(old), unlined(new));
    let mut touched: Vec<&str> = Vec::new();
    for (x, y) in [(&a, &b), (&b, &a)] {
        for e in &x.endpoints {
            if y.endpoint(&e.name) != Some(e) {
                // a change to a group member is a change to its group
                touched.push(x.group_of(&e.name).map_or(e.name.as_str(), |g| g.name.as_str()));
            }
        }
    }
    let mut reached: Vec<&str> = touched.clone();
    for (x, y) in [(&a, &b), (&b, &a)] {
        for l in &x.legs {
            let names = || [&l.from, &l.to].into_iter().chain(&l.via);
            if !y.legs.contains(l) || names().any(|n| touched.contains(&n.as_str())) {
                reached.extend([l.from.as_str(), l.to.as_str()]);
            }
        }
    }
    let mut out: Vec<String> = armed.iter().filter(|n| reached.contains(&n.as_str())).cloned().collect();
    out.sort();
    out.dedup();
    out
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

/// Writes beside the file and renames over it, so a crash never leaves half a config. A config that is a link
/// to a file elsewhere stays one.
fn write_atomic(file: &Path, text: &str) -> io::Result<()> {
    use std::io::Write;
    let file = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let tmp = file.with_extension(format!("toml.{}.tmp", std::process::id()));
    let written = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, &file)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = r#"
routes = ["fc <-> gcs", "fc -> log", "other <-> pad"]
[endpoints.fc]
link = "udpin:0.0.0.0:1"
[endpoints.gcs]
link = "udpout:127.0.0.1:2"
[endpoints.log]
link = "udpout:127.0.0.1:3"
[endpoints.other]
link = "udpin:0.0.0.0:4"
[endpoints.pad]
link = "udpout:127.0.0.1:5"
[endpoints.guard]
passthrough = { a = "udpout:127.0.0.1:7", b = "udpin:127.0.0.1:8" }
[[route]]
path = "fc <-> gcs"
via = ["guard"]
"#;

    fn hit(change: impl Fn(&str) -> String, armed: &[&str]) -> Vec<String> {
        let (old, new) = (Config::parse(TEXT).unwrap().config, Config::parse(&change(TEXT)).unwrap().config);
        affected(&old, &new, &armed.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn a_change_anywhere_on_an_armed_vehicles_routes_needs_force() {
        let fc = ["fc"];
        assert_eq!(hit(|t| t.to_string(), &fc), [] as [&str; 0], "no change");
        assert_eq!(
            hit(|t| t.replace("# x", "").replace("\n[endpoints.gcs]", "\n# a comment\n[endpoints.gcs]"), &fc),
            [] as [&str; 0]
        );
        // the program on its route, and the endpoint at the other end
        assert_eq!(
            hit(|t| t.replace("\"udpin:127.0.0.1:8\" }", "\"udpin:127.0.0.1:8\" }\non_fail = \"block\""), &fc),
            fc
        );
        assert_eq!(hit(|t| t.replace("\"udpin:127.0.0.1:8\" }", "\"udpin:127.0.0.1:8\" }\nenabled = false"), &fc), fc);
        assert_eq!(
            hit(|t| t.replace("link = \"udpout:127.0.0.1:2\"", "link = \"udpout:127.0.0.1:2\"\nenabled = false"), &fc),
            fc
        );
        assert_eq!(
            hit(|t| t.replace("link = \"udpout:127.0.0.1:3\"", "link = \"udpout:127.0.0.1:3\"\ntlog = true"), &fc),
            fc
        );
        assert_eq!(hit(|t| t.replace(", \"fc -> log\"", ""), &fc), fc);
        assert_eq!(hit(|t| t.replace("\"other <-> pad\"", "\"other <-> pad\", \"other -> fc\""), &fc), fc);
        // routes it has no part in are free to change
        assert_eq!(hit(|t| t.replace(", \"other <-> pad\"", ""), &fc), [] as [&str; 0]);
        assert_eq!(
            hit(|t| t.replace("link = \"udpout:127.0.0.1:5\"", "link = \"udpout:127.0.0.1:55\""), &fc),
            [] as [&str; 0]
        );
        assert_eq!(
            hit(|t| t.replace("link = \"udpout:127.0.0.1:5\"", "link = \"udpout:127.0.0.1:55\""), &["fc", "other"]),
            ["other"]
        );
        assert_eq!(hit(|t| format!("{t}[endpoints.new]\nlink = \"udpout:127.0.0.1:9\"\n"), &fc), [] as [&str; 0]);
    }

    #[test]
    fn saving_keeps_a_linked_config_a_link_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("real.toml"), dir.path().join("charon.toml"));
        std::fs::write(&real, "old").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        #[cfg(not(unix))]
        std::fs::write(&link, "old").unwrap();
        write_atomic(&link, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "new");
        #[cfg(unix)]
        {
            assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
            assert_eq!(std::fs::read_to_string(&real).unwrap(), "new");
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), if cfg!(unix) { 2 } else { 1 });
        assert!(write_atomic(&dir.path().join("no/such/charon.toml"), "x").is_err());
    }
}
