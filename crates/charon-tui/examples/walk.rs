//! Sets a station up from nothing, the way a person would: starts a real service on an empty folder, presses the
//! TUI's own keys, and writes the screen after each step. A stand-in vehicle, ground station and gate program
//! talk real MAVLink over UDP so the counters are real. `cargo run -p charon-tui --example walk -- <dir>`.

use std::{fmt::Write, net::SocketAddr, path::Path, time::Duration};

use charon::frame::testutil::{heartbeat, v2};
use charon_service::{Client, server};
use charon_tui::{
    model::{App, DETAIL_KEYS, Outcome},
    refresh, shot, view,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};
use tokio::{net::UdpSocket, sync::oneshot};

const W: u16 = 100;
const H: u16 = 20;

struct Walk {
    app: App,
    client: Client,
    steps: Vec<(String, String, String)>,
}

impl Walk {
    async fn key(&mut self, code: KeyCode) {
        if let Outcome::Send(requests) = self.app.on_key(KeyEvent::new(code, KeyModifiers::NONE)) {
            for request in requests {
                let response = self.client.request(&request).await.unwrap();
                self.app.on_response(&request, response);
            }
        }
    }

    async fn type_in(&mut self, text: &str) {
        for c in text.chars() {
            self.key(KeyCode::Char(c)).await;
        }
    }

    /// Lets traffic flow for a moment, reading the counters the way the real screen does.
    async fn settle(&mut self, halves: u32) {
        for _ in 0..halves {
            tokio::time::sleep(Duration::from_millis(500)).await;
            refresh(&mut self.client, &mut self.app).await.unwrap();
        }
    }

    fn shot(&mut self, caption: &str) {
        let mut terminal = Terminal::new(TestBackend::new(W, H)).unwrap();
        terminal.draw(|f| view::draw(f, &self.app)).unwrap();
        let buf = terminal.backend().buffer();
        self.steps.push((caption.to_string(), shot::html(buf), shot::text(buf)));
    }
}

/// A vehicle: heartbeats and attitude to `to`.
async fn vehicle(to: SocketAddr) {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut seq = 0u8;
    loop {
        for n in 0..10 {
            if n == 0 {
                let _ = socket.send_to(&heartbeat(seq, 1, 1, 2, 3), to).await;
                seq = seq.wrapping_add(1);
            }
            let _ = socket.send_to(&v2(seq, 1, 1, 30, &[0; 28]), to).await;
            seq = seq.wrapping_add(1);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// A ground station on `port`: answers whoever it hears with its own heartbeat, once a second.
async fn station(port: u16) {
    let socket = UdpSocket::bind(("127.0.0.1", port)).await.unwrap();
    let mut from = None;
    let mut buf = [0u8; 2048];
    let mut every = tokio::time::interval(Duration::from_secs(1));
    let mut seq = 0u8;
    loop {
        tokio::select! {
            Ok((_, a)) = socket.recv_from(&mut buf) => from = Some(a),
            _ = every.tick() => if let Some(a) = from {
                let _ = socket.send_to(&heartbeat(seq, 255, 190, 6, 8), a).await;
                seq = seq.wrapping_add(1);
            }
        }
    }
}

/// The smallest gate there is: what arrives on one side leaves on the other, untouched.
async fn gate(a_port: u16, b: SocketAddr, stop: oneshot::Receiver<()>) {
    let side_a = UdpSocket::bind(("127.0.0.1", a_port)).await.unwrap();
    let side_b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut charon_a = None;
    let (mut x, mut y) = ([0u8; 2048], [0u8; 2048]);
    tokio::pin!(stop);
    loop {
        tokio::select! {
            _ = &mut stop => return,
            Ok((n, from)) = side_a.recv_from(&mut x) => {
                charon_a = Some(from);
                let _ = side_b.send_to(&x[..n], b).await;
            }
            Ok((n, _)) = side_b.recv_from(&mut y) => if let Some(to) = charon_a {
                let _ = side_a.send_to(&y[..n], to).await;
            }
        }
    }
}

#[tokio::main]
async fn main() {
    let out = std::env::args().nth(1).expect("a folder to write to");
    std::fs::create_dir_all(&out).unwrap();
    let dir = std::env::temp_dir().join(format!("charon-walk-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    let (stop, stopped) = oneshot::channel::<()>();
    let home = dir.clone();
    let service = tokio::spawn(async move {
        server::run(&home, async {
            let _ = stopped.await;
        })
        .await
    });
    let client = loop {
        match Client::connect(&dir).await {
            Ok(c) => break c,
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    };
    tokio::spawn(vehicle("127.0.0.1:14551".parse().unwrap()));
    tokio::spawn(station(14550));
    let (gate_stop, gate_stopped) = oneshot::channel();
    tokio::spawn(gate(14601, "127.0.0.1:14602".parse().unwrap(), gate_stopped));

    let mut w = Walk { app: App::default(), client, steps: Vec::new() };
    w.settle(1).await;
    w.shot("A new install: `charon run` has made an empty charon.toml and `charon tui` is open.");

    w.key(KeyCode::Char('a')).await;
    w.type_in("fc udpin:0.0.0.0:14551").await;
    w.shot("a asks for a name and an address. The vehicle sends to UDP port 14551.");
    w.key(KeyCode::Enter).await;
    w.settle(3).await;
    w.shot("fc is listed and Charon already hears the vehicle on it. Nothing is routed yet.");

    w.key(KeyCode::Char('a')).await;
    w.type_in("gcs udpout:127.0.0.1:14550").await;
    w.key(KeyCode::Enter).await;
    w.settle(1).await;
    w.key(KeyCode::Char('p')).await;
    w.type_in("gate udpout:127.0.0.1:14601 udpin:127.0.0.1:14602").await;
    w.shot("gcs is added the same way. p adds a program: a name and the address of each of its two sides.");
    w.key(KeyCode::Enter).await;
    w.settle(3).await;
    w.key(KeyCode::Down).await;
    w.key(KeyCode::Down).await;
    w.shot("All three exist. The gate program is running, but no route uses it yet.");

    w.key(KeyCode::Char('2')).await;
    w.shot("Page 2, Routes, is empty.");
    w.key(KeyCode::Char('a')).await;
    w.type_in("fc <> gcs").await;
    w.shot("a asks for the two ends. <> is both ways, -> is one way.");
    w.key(KeyCode::Enter).await;
    w.settle(4).await;
    w.shot("The route is live: telemetry reaches the ground station and its heartbeat reaches the vehicle.");

    w.key(KeyCode::Enter).await;
    let via = DETAIL_KEYS.iter().position(|k| *k == "via").unwrap();
    for _ in 0..via {
        w.key(KeyCode::Down).await;
    }
    w.key(KeyCode::Enter).await;
    w.type_in("gate").await;
    w.shot("Enter opens the route's settings. On the via line, the gate is named.");
    w.key(KeyCode::Enter).await;
    w.key(KeyCode::Esc).await;
    w.settle(4).await;
    w.shot("Done. Everything between fc and gcs now crosses the gate, in both directions.");

    w.key(KeyCode::Char('1')).await;
    w.settle(1).await;
    w.shot("Back on page 1, the gate shows what it carries.");

    let _ = gate_stop.send(());
    w.settle(5).await;
    w.shot("The gate program is closed. Charon notices and goes around it, so the vehicle stays connected.");

    let mut page = format!(
        "<!doctype html><meta charset=utf-8><style>{}body{{padding:20px;width:max-content}}\
         section{{margin:0 0 26px}}h2{{font:15px/1.4 'JetBrains Mono',monospace;color:#dfe2e8;font-weight:400;\
         margin:0 0 8px;max-width:840px}}h2 b{{color:#8b93a1;font-weight:400}}pre{{border:1px solid #2a2f38}}</style>",
        shot::STYLE
    );
    let mut text = String::new();
    for (n, (caption, html, plain)) in w.steps.iter().enumerate() {
        write!(page, "<section><h2><b>{}.</b> {}</h2>{html}</section>", n + 1, caption.replace('<', "&lt;")).unwrap();
        writeln!(text, "== {}. {caption}\n{plain}", n + 1).unwrap();
    }
    std::fs::write(Path::new(&out).join("walk.html"), page).unwrap();
    std::fs::write(Path::new(&out).join("walk.txt"), text).unwrap();
    std::fs::write(Path::new(&out).join("walk-charon.toml"), std::fs::read_to_string(dir.join("charon.toml")).unwrap())
        .unwrap();

    let _ = stop.send(());
    let _ = service.await;
    let _ = std::fs::remove_dir_all(&dir);
}
