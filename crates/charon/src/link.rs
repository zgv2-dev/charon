//! One open link: a task that reads it, hands what arrives to the router, and writes what the router sends.
//! A listening link can have several far ends (UDP senders, TCP clients); each gets a [`Peer`] number.
//! Writes go through a queue, so a slow TCP client or serial port never holds up the routing path.

use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
    task::JoinHandle,
};

use crate::{
    addr::Addr,
    core::Peer,
    frame, platform,
    stream::{Deframer, UNKNOWN_WAIT},
};

/// A UDP sender is forgotten after this much silence.
pub const PEER_TTL: Duration = Duration::from_secs(30);
/// Datagrams waiting to be written; past this they are dropped and counted.
const QUEUE: usize = 256;
/// Far ends of one listening UDP port.
const MAX_PEERS: usize = 64;
/// Between attempts to reach a TCP server or reopen a serial port.
const RETRY_MIN: Duration = Duration::from_millis(500);
const RETRY_MAX: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Called with every datagram (or batch of whole frames, from a stream) the link receives, and who sent it.
pub type OnReceive = Arc<dyn Fn(&[u8], Peer) + Send + Sync>;

/// What to write, and to which far end; `None` is all of them.
type Queued = (Vec<u8>, Option<Peer>);

#[derive(Debug, Default, Clone)]
pub struct Counters {
    pub packets_out: u64,
    pub bytes_out: u64,
    pub packets_in: u64,
    pub bytes_in: u64,
    pub last_tx: Option<Instant>,
    /// The last frame with a good CRC: noise, and ids nobody can check, don't count as life.
    pub last_rx: Option<Instant>,
    /// Sent while the link was down or its queue full.
    pub dropped: u64,
    /// Stream bytes that weren't MAVLink, or frames with a bad CRC.
    pub skipped: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum State {
    /// A UDP port or TCP server, with this many far ends heard from recently or connected.
    Listening { peers: usize },
    /// A TCP client, serial port or UDP target, open.
    Connected,
    /// Trying again after this error.
    Retrying(String),
}

pub struct Link {
    pub addr: Addr,
    tx: mpsc::Sender<Queued>,
    counters: Arc<Mutex<Counters>>,
    state: Arc<Mutex<State>>,
    task: Mutex<Option<JoinHandle<()>>>,
    /// Where a UDP link listens, for a port 0 bind.
    local: Arc<Mutex<Option<SocketAddr>>>,
}

impl Link {
    /// Binds now, so a taken port fails here; a TCP client and a serial port connect in the background and keep
    /// trying.
    pub async fn open(addr: Addr, on_rx: OnReceive) -> io::Result<Arc<Link>> {
        Self::open_with(addr, on_rx, false).await
    }

    /// Like [`Link::open`], but a listener whose port is taken keeps trying in the background (state
    /// `Retrying`) instead of failing: for starting up, when there is nothing older to stay on.
    pub async fn open_waiting(addr: Addr, on_rx: OnReceive) -> io::Result<Arc<Link>> {
        Self::open_with(addr, on_rx, true).await
    }

    async fn open_with(addr: Addr, on_rx: OnReceive, wait: bool) -> io::Result<Arc<Link>> {
        let (tx, rx) = mpsc::channel(QUEUE);
        let counters = Arc::<Mutex<Counters>>::default();
        let ctx =
            Ctx { counters: counters.clone(), state: Arc::new(Mutex::new(State::Retrying("starting".into()))), on_rx };
        let state = ctx.state.clone();
        let local = Arc::new(Mutex::new(None));
        let task = match &addr {
            Addr::UdpIn(_) | Addr::TcpServer(_) => match Listener::bind(&addr).await {
                Ok(l) => {
                    *local.lock().unwrap() = Some(l.local_addr()?);
                    tokio::spawn(l.serve(rx, ctx))
                }
                Err(e) if wait && taken(&e) => {
                    tracing::warn!("{addr}: {e}; trying again in the background");
                    *state.lock().unwrap() = State::Retrying(why(&e));
                    tokio::spawn(bind_later(addr.clone(), e, rx, ctx, local.clone()))
                }
                Err(e) => return Err(e),
            },
            Addr::UdpOut(target) => {
                let sock = UdpSocket::bind(SocketAddr::new(ephemeral_ip(target), 0)).await?;
                *local.lock().unwrap() = Some(sock.local_addr()?);
                *state.lock().unwrap() = State::Connected;
                tokio::spawn(udp_out(sock, *target, rx, ctx))
            }
            Addr::TcpClient(addr) => tokio::spawn(tcp_client(addr.clone(), rx, ctx)),
            Addr::Serial { port, baud } => tokio::spawn(serial(port.clone(), *baud, rx, ctx)),
        };
        Ok(Arc::new(Link { addr, tx, counters, state, task: Mutex::new(Some(task)), local }))
    }

    /// Queues `data` to be written to one far end, or to all of them; never waits.
    pub fn send(&self, data: Vec<u8>, peer: Option<Peer>) {
        if self.tx.try_send((data, peer)).is_err() {
            self.counters.lock().unwrap().dropped += 1;
        }
    }

    pub fn counters(&self) -> Counters {
        self.counters.lock().unwrap().clone()
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    /// Where it listens or sends from; None while a listener waits for its port.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        *self.local.lock().unwrap()
    }

    pub async fn close(&self) {
        let task = self.task.lock().unwrap().take();
        if let Some(t) = task {
            t.abort();
            let _ = t.await;
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        if let Some(t) = self.task.lock().unwrap().take() {
            t.abort();
        }
    }
}

#[derive(Clone)]
struct Ctx {
    counters: Arc<Mutex<Counters>>,
    state: Arc<Mutex<State>>,
    on_rx: OnReceive,
}

impl Ctx {
    fn received(&self, data: &[u8], peer: Peer) {
        {
            let mut c = self.counters.lock().unwrap();
            c.packets_in += 1;
            c.bytes_in += data.len() as u64;
            if frame::has_valid(data) {
                c.last_rx = Some(Instant::now());
            }
        }
        (self.on_rx)(data, peer);
    }

    fn sent(&self, n: usize) {
        let mut c = self.counters.lock().unwrap();
        c.packets_out += 1;
        c.bytes_out += n as u64;
        c.last_tx = Some(Instant::now());
    }

    fn dropped(&self) {
        self.counters.lock().unwrap().dropped += 1;
    }

    fn set(&self, s: State) {
        *self.state.lock().unwrap() = s;
    }
}

/// An unspecified address of the target's family, or loopback for a loopback target.
fn ephemeral_ip(target: &SocketAddr) -> IpAddr {
    match target.ip() {
        ip if ip.is_loopback() => ip,
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    }
}

/// recv_from that never gives up: Windows reports an ICMP "port unreachable" from an earlier send
/// as WSAECONNRESET on the next receive.
async fn recv(sock: &UdpSocket, buf: &mut [u8]) -> (usize, SocketAddr) {
    loop {
        match sock.recv_from(buf).await {
            Ok(r) => return r,
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => continue,
            Err(e) => {
                tracing::warn!("udp recv: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// A bound `udpin:` or `tcpin:` socket.
enum Listener {
    Udp(UdpSocket),
    Tcp(TcpListener),
}

impl Listener {
    async fn bind(e: &Addr) -> io::Result<Listener> {
        Ok(match e {
            Addr::UdpIn(addr) => Listener::Udp(UdpSocket::from_std(platform::bind_udp_exclusive(*addr)?)?),
            Addr::TcpServer(addr) => Listener::Tcp(TcpListener::bind(addr).await?),
            _ => unreachable!("only listeners bind"),
        })
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        match self {
            Listener::Udp(s) => s.local_addr(),
            Listener::Tcp(l) => l.local_addr(),
        }
    }

    async fn serve(self, rx: mpsc::Receiver<Queued>, ctx: Ctx) {
        match self {
            Listener::Udp(s) => {
                ctx.set(State::Listening { peers: 0 });
                udp_in(s, rx, ctx).await
            }
            Listener::Tcp(l) => {
                ctx.set(State::Listening { peers: 0 });
                tcp_server(l, rx, ctx).await
            }
        }
    }
}

/// Another program has the port (Windows says "access denied" for an exclusive bind).
fn taken(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied)
}

fn why(e: &io::Error) -> String {
    if taken(e) { "port in use by another program".into() } else { e.to_string() }
}

/// Keep trying to bind a taken port; serve once it's free.
async fn bind_later(
    addr: Addr,
    mut err: io::Error,
    mut rx: mpsc::Receiver<Queued>,
    ctx: Ctx,
    local: Arc<Mutex<Option<SocketAddr>>>,
) {
    let mut delay = RETRY_MIN;
    loop {
        ctx.set(State::Retrying(why(&err)));
        wait_retry(&mut rx, &ctx, &mut delay).await;
        match Listener::bind(&addr).await {
            Ok(l) => {
                *local.lock().unwrap() = l.local_addr().ok();
                tracing::info!("{addr}: port free now, listening");
                return l.serve(rx, ctx).await;
            }
            Err(e) => err = e,
        }
    }
}

async fn udp_in(sock: UdpSocket, mut rx: mpsc::Receiver<Queued>, ctx: Ctx) {
    let mut buf = vec![0u8; 65_536];
    // every recent sender is a far end of its own; a sender that comes back after going quiet keeps its number
    let mut peers: HashMap<SocketAddr, (Peer, Instant)> = HashMap::new();
    let mut next: Peer = 1;
    let mut sweep = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            (n, from) = recv(&sock, &mut buf) => {
                // a far end is someone who has sent MAVLink that checks out: anything else (noise, an id nobody
                // can check) would get this endpoint's traffic for the price of one datagram
                if !peers.contains_key(&from) && (peers.len() >= MAX_PEERS || !frame::has_valid(&buf[..n]))
                {
                    ctx.counters.lock().unwrap().skipped += n as u64;
                    continue;
                }
                let known = peers.len();
                let (peer, seen) = peers.entry(from).or_insert_with(|| {
                    next += 1;
                    (next - 1, Instant::now())
                });
                *seen = Instant::now();
                let peer = *peer;
                if peers.len() != known {
                    ctx.set(State::Listening { peers: peers.len() });
                }
                ctx.received(&buf[..n], peer);
            }
            Some((data, to)) = rx.recv() => {
                let mut sent = false;
                for (addr, (peer, seen)) in &peers {
                    if to.is_none_or(|p| p == *peer) && seen.elapsed() < PEER_TTL {
                        sent |= sock.send_to(&data, addr).await.is_ok();
                    }
                }
                if sent { ctx.sent(data.len()) } else { ctx.dropped() }
            }
            _ = sweep.tick() => {
                let known = peers.len();
                peers.retain(|_, (_, seen)| seen.elapsed() < PEER_TTL);
                if peers.len() != known {
                    ctx.set(State::Listening { peers: peers.len() });
                }
            }
        }
    }
}

async fn udp_out(sock: UdpSocket, target: SocketAddr, mut rx: mpsc::Receiver<Queued>, ctx: Ctx) {
    let mut buf = vec![0u8; 65_536];
    loop {
        tokio::select! {
            (n, _) = recv(&sock, &mut buf) => ctx.received(&buf[..n], 0),
            Some((data, _)) = rx.recv() => {
                if sock.send_to(&data, target).await.is_ok() {
                    ctx.sent(data.len());
                }
            }
        }
    }
}

/// Reads frames from `stream` and writes what is queued, until either side fails.
async fn duplex<S: AsyncRead + AsyncWrite>(
    stream: S,
    rx: &mut mpsc::Receiver<Queued>,
    ctx: &Ctx,
    peer: Peer,
) -> io::Error {
    let (mut read, mut write) = tokio::io::split(stream);
    let mut deframer = Deframer::default();
    let mut buf = vec![0u8; 4096];
    // a frame with an unknown id ends what was read: it goes on if nothing follows it by then
    let mut flush_at: Option<tokio::time::Instant> = None;
    loop {
        tokio::select! {
            r = read.read(&mut buf) => match r {
                Ok(0) => return io::Error::new(io::ErrorKind::UnexpectedEof, "closed by the other end"),
                Ok(n) => {
                    let before = deframer.skipped;
                    for d in deframer.push(&buf[..n]) {
                        ctx.received(&d, peer);
                    }
                    ctx.counters.lock().unwrap().skipped += deframer.skipped - before;
                    flush_at = deframer.waiting().then(|| tokio::time::Instant::now() + UNKNOWN_WAIT);
                }
                Err(e) => return e,
            },
            _ = tokio::time::sleep_until(flush_at.unwrap_or_else(tokio::time::Instant::now)), if flush_at.is_some() => {
                flush_at = None;
                for d in deframer.flush() {
                    ctx.received(&d, peer);
                }
            }
            Some((data, _)) = rx.recv() => match write.write_all(&data).await {
                Ok(()) => ctx.sent(data.len()),
                Err(e) => return e,
            },
        }
    }
}

/// Waits before the next attempt, dropping what is sent meanwhile: stale telemetry is worse than none.
async fn wait_retry(rx: &mut mpsc::Receiver<Queued>, ctx: &Ctx, delay: &mut Duration) {
    let until = tokio::time::Instant::now() + *delay;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(until) => break,
            Some(_) = rx.recv() => ctx.dropped(),
        }
    }
    *delay = (*delay * 2).min(RETRY_MAX);
}

async fn tcp_client(addr: String, mut rx: mpsc::Receiver<Queued>, ctx: Ctx) {
    let mut delay = RETRY_MIN;
    loop {
        let err = match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&addr)).await {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                tracing::info!("connected to tcp:{addr}");
                ctx.set(State::Connected);
                delay = RETRY_MIN;
                duplex(stream, &mut rx, &ctx, 0).await
            }
            Ok(Err(e)) => e,
            Err(_) => io::Error::new(io::ErrorKind::TimedOut, "no answer"),
        };
        tracing::info!("tcp:{addr}: {err}");
        ctx.set(State::Retrying(err.to_string()));
        wait_retry(&mut rx, &ctx, &mut delay).await;
    }
}

async fn tcp_server(listener: TcpListener, mut rx: mpsc::Receiver<Queued>, ctx: Ctx) {
    let mut clients: Vec<(Peer, mpsc::Sender<Queued>)> = Vec::new();
    // owned here, so closing the link disconnects its clients
    let mut tasks = tokio::task::JoinSet::new();
    let next = AtomicU64::new(1);
    // counted by the clients' own tasks too, so a client leaving shows without waiting for the next datagram
    let connected = Arc::new(AtomicUsize::new(0));
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, from)) => {
                    let _ = stream.set_nodelay(true);
                    tracing::info!("tcp client {from} connected");
                    let (tx, mut client_rx) = mpsc::channel(QUEUE);
                    let peer = next.fetch_add(1, Ordering::Relaxed);
                    clients.push((peer, tx));
                    let n = connected.fetch_add(1, Ordering::Relaxed) + 1;
                    ctx.set(State::Listening { peers: n });
                    let (ctx, connected) = (ctx.clone(), connected.clone());
                    tasks.spawn(async move {
                        let e = duplex(stream, &mut client_rx, &ctx, peer).await;
                        tracing::info!("tcp client {from}: {e}");
                        let n = connected.fetch_sub(1, Ordering::Relaxed) - 1;
                        ctx.set(State::Listening { peers: n });
                    });
                }
                Err(e) => {
                    tracing::warn!("tcp accept: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some((data, to)) = rx.recv() => {
                // a client whose task ended has a closed queue; one that is only slow loses this datagram
                clients.retain(|(_, c)| !c.is_closed());
                let mut any = false;
                for (_, c) in clients.iter().filter(|(peer, _)| to.is_none_or(|p| p == *peer)) {
                    any = true;
                    if c.try_send((data.clone(), None)).is_err() {
                        ctx.dropped();
                    }
                }
                if !any {
                    ctx.dropped();
                }
            }
        }
    }
}

async fn serial(port: String, baud: u32, mut rx: mpsc::Receiver<Queued>, ctx: Ctx) {
    use tokio_serial::SerialPortBuilderExt;
    let mut delay = RETRY_MIN;
    loop {
        let err = match tokio_serial::new(&port, baud).open_native_async() {
            Ok(stream) => {
                tracing::info!("opened {port} at {baud}");
                ctx.set(State::Connected);
                delay = RETRY_MIN;
                duplex(stream, &mut rx, &ctx, 0).await
            }
            Err(e) => io::Error::other(e),
        };
        tracing::info!("serial {port}: {err}");
        ctx.set(State::Retrying(err.to_string()));
        wait_retry(&mut rx, &ctx, &mut delay).await;
    }
}
