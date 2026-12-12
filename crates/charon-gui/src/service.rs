//! The window's line to the service, on a thread of its own so drawing never waits for it. It joins the service
//! that owns Charon's folder; when none is running it runs one here, which then lasts as long as the app.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    time::Duration,
};

use charon_service::{
    Client,
    proto::{Found, Request, Response, Status},
};
use tokio::sync::{mpsc, oneshot};

/// How often the counters are read again.
const REFRESH: Duration = Duration::from_millis(500);

pub enum FromService {
    State {
        status: Box<Status>,
        text: String,
        found: Vec<Found>,
        notes: Vec<String>,
    },
    /// Why there is no service to talk to.
    Offline(String),
    /// The answer to a request the window sent.
    Answer(Request, Response),
}

enum ToService {
    Request(Request),
    /// Stop the service if this app runs it (or, with `all`, whoever runs it), then say so.
    End {
        all: bool,
        done: std_mpsc::Sender<()>,
    },
}

pub struct Link {
    pub from: std_mpsc::Receiver<FromService>,
    to: mpsc::UnboundedSender<ToService>,
    hosting: Arc<AtomicBool>,
}

impl Link {
    /// Starts the thread. `wake` is called whenever there is something new in [`Link::from`].
    pub fn start(dir: PathBuf, wake: impl Fn() + Send + 'static) -> io::Result<Link> {
        let (to, requests) = mpsc::unbounded_channel();
        let (answers, from) = std_mpsc::channel();
        let hosting = Arc::new(AtomicBool::new(false));
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let flag = hosting.clone();
        std::thread::Builder::new().name("charon-service".into()).spawn(move || {
            runtime.block_on(run(&dir, requests, answers, flag, wake));
        })?;
        Ok(Link { from, to, hosting })
    }

    pub fn send(&self, request: Request) {
        let _ = self.to.send(ToService::Request(request));
    }

    /// This app runs the service itself: the routing ends when the app does.
    pub fn hosting(&self) -> bool {
        self.hosting.load(Ordering::Relaxed)
    }

    /// Ends the line, and the service with it if this app runs it (`all`: also one it only joined). Waits, but
    /// not for long: the app is closing.
    pub fn end(&self, all: bool) {
        let (done, wait) = std_mpsc::channel();
        if self.to.send(ToService::End { all, done }).is_ok() {
            let _ = wait.recv_timeout(Duration::from_secs(4));
        }
    }
}

type Host = (oneshot::Sender<()>, tokio::task::JoinHandle<io::Result<()>>);

async fn run(
    dir: &Path,
    mut requests: mpsc::UnboundedReceiver<ToService>,
    answers: std_mpsc::Sender<FromService>,
    hosting: Arc<AtomicBool>,
    wake: impl Fn(),
) {
    let mut client: Option<Client> = None;
    let mut host: Option<Host> = None;
    let mut every = tokio::time::interval(REFRESH);
    loop {
        tokio::select! {
            _ = every.tick() => {}
            message = requests.recv() => match message {
                Some(ToService::Request(request)) => {
                    if let Some(c) = &mut client {
                        match c.request(&request).await {
                            Ok(response) => {
                                let _ = answers.send(FromService::Answer(request, response));
                            }
                            Err(_) => client = None,
                        }
                    }
                }
                Some(ToService::End { all, done }) => {
                    if all && host.is_none()
                        && let Some(c) = &mut client
                    {
                        let _ = c.request(&Request::Stop).await;
                    }
                    end(host.take()).await;
                    let _ = done.send(());
                    return;
                }
                None => {
                    end(host.take()).await;
                    return;
                }
            },
        }
        let mut why = None;
        if client.is_none() {
            client = Client::connect(dir).await.ok();
            if client.is_none() && host.as_ref().is_none_or(|h| h.1.is_finished()) {
                // nobody runs it: run it here
                if let Some((_, task)) = host.take()
                    && let Ok(Err(e)) = task.await
                {
                    why = Some(format!("Charon's service stopped: {e}"));
                }
                let (stop, stopped) = oneshot::channel::<()>();
                let folder = dir.to_path_buf();
                let task = tokio::spawn(async move {
                    charon_service::server::run(&folder, async {
                        let _ = stopped.await;
                    })
                    .await
                });
                host = Some((stop, task));
                for _ in 0..20 {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    client = Client::connect(dir).await.ok();
                    if client.is_some() || host.as_ref().is_some_and(|h| h.1.is_finished()) {
                        break;
                    }
                }
            }
            hosting.store(client.is_some() && host.as_ref().is_some_and(|h| !h.1.is_finished()), Ordering::Relaxed);
        }
        let state = match &mut client {
            Some(c) => read(c).await,
            None => Err(io::ErrorKind::NotConnected.into()),
        };
        let message = match state {
            Ok(state) => state,
            Err(_) => {
                client = None;
                FromService::Offline(
                    why.unwrap_or_else(|| format!("No Charon service is running for {}.", dir.display())),
                )
            }
        };
        if answers.send(message).is_err() {
            end(host.take()).await;
            return;
        }
        wake();
    }
}

async fn end(host: Option<Host>) {
    if let Some((stop, task)) = host {
        let _ = stop.send(());
        let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
    }
}

async fn read(client: &mut Client) -> io::Result<FromService> {
    let unexpected = || io::Error::new(io::ErrorKind::InvalidData, "unexpected answer");
    let Response::Status(status) = client.request(&Request::Status).await? else { return Err(unexpected()) };
    let Response::Config { text, .. } = client.request(&Request::ConfigGet).await? else { return Err(unexpected()) };
    let Response::Discovered { found, notes, .. } = client.request(&Request::Discovered).await? else {
        return Err(unexpected());
    };
    Ok(FromService::State { status, text, found, notes })
}
