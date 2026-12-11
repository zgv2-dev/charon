//! The router over real sockets on loopback.

use std::{net::SocketAddr, time::Duration};

use charon::{
    Config, Event, Router,
    frame::testutil::{command_long, heartbeat},
    link::State,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(2);
const QUIET: Duration = Duration::from_millis(150);

async fn socket() -> (UdpSocket, SocketAddr) {
    let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let a = s.local_addr().unwrap();
    (s, a)
}

async fn recv(s: &UdpSocket) -> Vec<u8> {
    let mut buf = [0u8; 2048];
    let (n, _) = timeout(WAIT, s.recv_from(&mut buf)).await.expect("nothing arrived").unwrap();
    buf[..n].to_vec()
}

async fn silent(s: &UdpSocket) {
    let mut buf = [0u8; 2048];
    assert!(timeout(QUIET, s.recv_from(&mut buf)).await.is_err(), "something arrived that shouldn't have");
}

async fn start(toml: &str) -> Router {
    let loaded = Config::parse(toml).unwrap_or_else(|e| panic!("{e:#?}"));
    Router::start(loaded.config).await.unwrap()
}

#[tokio::test]
async fn four_ports_with_shared_sysids() {
    // two ground stations listening, two vehicles sending: all vehicles are system 1, all stations 255
    let ((c, c_addr), (d, d_addr)) = (socket().await, socket().await);
    let router = start(&format!(
        r#"
routes = ["A <-> C", "A -> D", "B <-> D"]
[endpoints.A]
link = "udpin:127.0.0.1:0"
[endpoints.B]
link = "udpin:127.0.0.1:0"
[endpoints.C]
link = "udpout:{c_addr}"
[endpoints.D]
link = "udpout:{d_addr}"
"#
    ))
    .await;
    let (a, _) = socket().await;
    let (b, _) = socket().await;
    let (to_a, to_b) = (router.local_addr("A").unwrap(), router.local_addr("B").unwrap());
    let (from_c, from_d) = (router.local_addr("C").unwrap(), router.local_addr("D").unwrap());

    let hb_a = heartbeat(1, 1, 1, 2, 3);
    a.send_to(&hb_a, to_a).await.unwrap();
    assert_eq!(recv(&c).await, hb_a);
    assert_eq!(recv(&d).await, hb_a);
    let hb_b = heartbeat(9, 1, 1, 2, 3);
    b.send_to(&hb_b, to_b).await.unwrap();
    assert_eq!(recv(&d).await, hb_b);
    silent(&c).await;

    // C's command reaches vehicle A only; D's reaches vehicle B only, though D also hears A
    let cmd_c = command_long(1, 255, 190, 1, 1, 400);
    c.send_to(&cmd_c, from_c).await.unwrap();
    assert_eq!(recv(&a).await, cmd_c);
    let cmd_d = command_long(2, 255, 190, 1, 1, 400);
    d.send_to(&cmd_d, from_d).await.unwrap();
    assert_eq!(recv(&b).await, cmd_d);
    silent(&a).await;
    silent(&b).await;

    let snap = router.snapshot();
    let leg = |from: &str, to: &str| snap.legs.iter().find(|l| l.from == from && l.to == to).unwrap().passed;
    assert_eq!((leg("A", "C"), leg("A", "D"), leg("B", "D"), leg("C", "A"), leg("D", "B")), (1, 1, 1, 1, 1));
    assert_eq!(snap.links.len(), 4);
    assert!(snap.warnings[0].starts_with("D receives system 1 component 1 from both"));
    router.stop().await;
}

#[tokio::test]
async fn several_senders_on_one_port_and_a_tcp_client() {
    let router = start(
        r#"
routes = ["fc <-> gcs", "fc <-> tcp"]
[endpoints.fc]
link = "udpin:127.0.0.1:0"
[endpoints.gcs]
link = "udpin:127.0.0.1:0"
[endpoints.tcp]
link = "tcpin:127.0.0.1:0"
"#,
    )
    .await;
    let mut events = router.subscribe();
    let (fc, _) = socket().await;
    let (g1, _) = socket().await;
    let (g2, _) = socket().await;
    let gcs = router.local_addr("gcs").unwrap();
    let mut tcp = TcpStream::connect(router.local_addr("tcp").unwrap()).await.unwrap();

    g1.send_to(&heartbeat(0, 255, 190, 6, 8), gcs).await.unwrap();
    g2.send_to(&heartbeat(0, 254, 190, 6, 8), gcs).await.unwrap();
    tcp.write_all(&heartbeat(0, 253, 190, 6, 8)).await.unwrap();
    // nothing is listening on fc yet, so wait until the router has seen all three
    timeout(WAIT, async {
        while router.snapshot().endpoints.iter().map(|e| e.systems.len()).sum::<usize>() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let hb = heartbeat(0, 1, 1, 2, 3);
    fc.send_to(&hb, router.local_addr("fc").unwrap()).await.unwrap();
    assert_eq!(recv(&g1).await, hb);
    assert_eq!(recv(&g2).await, hb);
    let mut buf = vec![0u8; hb.len()];
    timeout(WAIT, tcp.read_exact(&mut buf)).await.unwrap().unwrap();
    assert_eq!(buf, hb);

    // an answer for 254 goes to that sender alone
    let ack = charon::frame::testutil::v2(1, 1, 1, 77, &[0x90, 0x01, 0, 0, 0, 0, 0, 0, 254, 190]);
    fc.send_to(&ack, router.local_addr("fc").unwrap()).await.unwrap();
    assert_eq!(recv(&g2).await, ack);
    silent(&g1).await;

    // a stream is cut into frames wherever the reads fall
    let cmd = command_long(1, 253, 190, 1, 1, 400);
    tcp.write_all(&cmd[..7]).await.unwrap();
    tcp.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    tcp.write_all(&cmd[7..]).await.unwrap();
    assert_eq!(recv(&fc).await, cmd);

    let mut seen = Vec::new();
    while let Ok(Ok(e)) = timeout(Duration::from_millis(600), events.recv()).await {
        seen.push(e);
    }
    assert!(seen.contains(&Event::Link { name: "gcs".into(), state: State::Listening { peers: 2 } }), "{seen:?}");
    assert!(seen.contains(&Event::Link { name: "tcp".into(), state: State::Listening { peers: 1 } }), "{seen:?}");
    router.stop().await;
}

#[tokio::test]
async fn a_new_config_keeps_links_open_and_what_was_learned() {
    let ((gcs, gcs_addr), (extra, extra_addr)) = (socket().await, socket().await);
    let base = format!(
        "[endpoints.fc]\nlink = \"udpin:127.0.0.1:0\"\n[endpoints.gcs]\nlink = \"udpout:{gcs_addr}\"\n[endpoints.extra]\nlink = \"udpout:{extra_addr}\"\n"
    );
    let router = start(&format!("routes = [\"fc <-> gcs\"]\n{base}")).await;
    let (fc, _) = socket().await;
    let to_fc = router.local_addr("fc").unwrap();
    let hb = heartbeat(0, 1, 1, 2, 3);
    fc.send_to(&hb, to_fc).await.unwrap();
    assert_eq!(recv(&gcs).await, hb);
    silent(&extra).await;

    let next = Config::parse(&format!("routes = [\"fc <-> gcs\", \"fc -> extra\"]\n{base}")).unwrap().config;
    router.apply(next.clone()).await.unwrap();
    assert_eq!(router.local_addr("fc"), Some(to_fc), "the listening port was not reopened");
    assert_eq!(router.config(), next);
    let hb = heartbeat(1, 1, 1, 2, 3);
    fc.send_to(&hb, to_fc).await.unwrap();
    assert_eq!(recv(&gcs).await, hb);
    assert_eq!(recv(&extra).await, hb);
    let snap = router.snapshot();
    assert_eq!(snap.legs.iter().find(|l| l.to == "gcs").unwrap().passed, 2, "counters carried over");
    assert_eq!(snap.endpoints[0].lost, 0);
    router.stop().await;
}

#[tokio::test]
async fn a_config_that_cannot_open_leaves_the_old_one_running() {
    let (gcs, gcs_addr) = socket().await;
    let base = format!(
        "routes = [\"fc <-> gcs\"]\n[endpoints.fc]\nlink = \"udpin:127.0.0.1:0\"\n[endpoints.gcs]\nlink = \"udpout:{gcs_addr}\"\n"
    );
    let router = start(&base).await;
    let before = router.config();
    let (fc, _) = socket().await;
    let to_fc = router.local_addr("fc").unwrap();
    fc.send_to(&heartbeat(0, 1, 1, 2, 3), to_fc).await.unwrap();
    recv(&gcs).await;
    // an address this machine doesn't have: the bind fails outright, not "in use"
    let bad = Config::parse(&format!("{base}[endpoints.x]\nlink = \"udpin:203.0.113.7:14999\"\n")).unwrap().config;
    assert!(router.apply(bad).await.is_err());
    assert_eq!(router.config(), before);
    assert_eq!(router.local_addr("fc"), Some(to_fc), "the listening port was not reopened");
    let snap = router.snapshot();
    assert_eq!(snap.endpoints.iter().find(|e| e.name == "fc").unwrap().systems.len(), 1, "what was learned is kept");
    let hb = heartbeat(1, 1, 1, 2, 3);
    fc.send_to(&hb, to_fc).await.unwrap();
    assert_eq!(recv(&gcs).await, hb);
    router.stop().await;
}

#[tokio::test]
async fn a_renamed_endpoint_keeps_its_open_link() {
    let (gcs, gcs_addr) = socket().await;
    let text = format!(
        "routes = [\"fc <-> gcs\"]\n[endpoints.fc]\nlink = \"udpin:127.0.0.1:0\"\n[endpoints.gcs]\nlink = \"udpout:{gcs_addr}\"\n"
    );
    let router = start(&text).await;
    let was = router.local_addr("gcs").unwrap();
    router.apply(Config::parse(&text.replace("gcs", "ground")).unwrap().config).await.unwrap();
    assert_eq!(router.local_addr("ground"), Some(was));
    let (fc, _) = socket().await;
    let hb = heartbeat(0, 1, 1, 2, 3);
    fc.send_to(&hb, router.local_addr("fc").unwrap()).await.unwrap();
    assert_eq!(recv(&gcs).await, hb);
    router.stop().await;
}

#[tokio::test]
async fn a_taken_port_does_not_stop_the_other_links() {
    let (_holder, taken) = socket().await;
    let (gcs, gcs_addr) = socket().await;
    let router = start(&format!(
        "routes = [\"fc <-> gcs\", \"busy -> gcs\"]\n[endpoints.fc]\nlink = \"udpin:127.0.0.1:0\"\n[endpoints.busy]\nlink = \"udpin:{taken}\"\n[endpoints.gcs]\nlink = \"udpout:{gcs_addr}\"\n"
    ))
    .await;
    let snap = router.snapshot();
    let busy = snap.links.iter().find(|l| l.name == "busy").unwrap();
    assert!(matches!(busy.state, Some(State::Retrying(_))), "{:?}", busy.state);
    let (fc, _) = socket().await;
    let hb = heartbeat(0, 1, 1, 2, 3);
    fc.send_to(&hb, router.local_addr("fc").unwrap()).await.unwrap();
    assert_eq!(recv(&gcs).await, hb);
    router.stop().await;
}

#[tokio::test]
async fn noise_does_not_make_a_far_end_and_closing_drops_tcp_clients() {
    let router = start(
        "routes = [\"fc <-> gcs\", \"fc <-> tcp\"]\n[endpoints.fc]\nlink = \"udpin:127.0.0.1:0\"\n[endpoints.gcs]\nlink = \"udpin:127.0.0.1:0\"\n[endpoints.tcp]\nlink = \"tcpin:127.0.0.1:0\"\n",
    )
    .await;
    let (stranger, _) = socket().await;
    let (fc, _) = socket().await;
    stranger.send_to(b"hello, anyone there?", router.local_addr("gcs").unwrap()).await.unwrap();
    let mut tcp = TcpStream::connect(router.local_addr("tcp").unwrap()).await.unwrap();
    tcp.write_all(&heartbeat(0, 253, 190, 6, 8)).await.unwrap();
    let hb = heartbeat(0, 1, 1, 2, 3);
    fc.send_to(&hb, router.local_addr("fc").unwrap()).await.unwrap();
    silent(&stranger).await;
    let gcs = router.snapshot().links.into_iter().find(|l| l.name == "gcs").unwrap();
    assert_eq!(gcs.state, Some(State::Listening { peers: 0 }));

    router.stop().await;
    let mut buf = [0u8; 64];
    let mut end = None;
    // whatever was already on its way, then the end of the stream
    while end.is_none() {
        match timeout(WAIT, tcp.read(&mut buf)).await.expect("the client was left connected") {
            Ok(0) | Err(_) => end = Some(()),
            Ok(_) => {}
        }
    }
}

#[tokio::test]
async fn a_passthrough_program_sits_on_a_route_and_is_skipped_when_it_dies() {
    use charon::core::PassState;
    // the program: what it reads on x it writes from y, and the other way round
    let ((x, x_addr), (y, _)) = (socket().await, socket().await);
    let (c, c_addr) = socket().await;
    let router = start(&format!(
        r#"
routes = ["A <-> C"]
[endpoints.A]
link = "udpin:127.0.0.1:0"
[endpoints.C]
link = "udpout:{c_addr}"
[endpoints.f]
passthrough = {{ a = "udpout:{x_addr}", b = "udpin:127.0.0.1:0" }}
[[route]]
path = "A <-> C"
via = ["f"]
"#
    ))
    .await;
    let (side_a, side_b) = (router.local_addr("f:a").unwrap(), router.local_addr("f:b").unwrap());
    let program = tokio::spawn(async move {
        let (mut from_x, mut from_y) = ([0u8; 2048], [0u8; 2048]);
        loop {
            tokio::select! {
                Ok((n, _)) = x.recv_from(&mut from_x) => { y.send_to(&from_x[..n], side_b).await.unwrap(); }
                Ok((n, _)) = y.recv_from(&mut from_y) => { x.send_to(&from_y[..n], side_a).await.unwrap(); }
            }
        }
    });
    timeout(Duration::from_secs(4), async {
        loop {
            let p = &router.snapshot().passes[0];
            if (p.forward, p.back) == (PassState::Through, PassState::Through) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the passthrough never came up");

    let (a, _) = socket().await;
    let hb = heartbeat(0, 1, 1, 2, 3);
    a.send_to(&hb, router.local_addr("A").unwrap()).await.unwrap();
    assert_eq!(recv(&c).await, hb);
    let cmd = command_long(0, 255, 190, 1, 1, 400);
    c.send_to(&cmd, router.local_addr("C").unwrap()).await.unwrap();
    assert_eq!(recv(&a).await, cmd);
    let p = &router.snapshot().passes[0];
    assert_eq!((p.sent, p.returned), (2, 2));
    silent(&c).await; // no probe ever reaches an endpoint

    program.abort();
    tokio::time::sleep(Duration::from_millis(900)).await;
    let hb = heartbeat(1, 1, 1, 2, 3);
    a.send_to(&hb, router.local_addr("A").unwrap()).await.unwrap();
    assert_eq!(recv(&c).await, hb);
    let snap = router.snapshot();
    assert_eq!(snap.passes[0].forward, PassState::Bypassed);
    assert_eq!(snap.legs[0].bypassed, 1);
    router.stop().await;
}

#[tokio::test]
async fn a_recorded_endpoint_gets_a_tlog_of_both_directions() {
    let dir = tempfile::tempdir().unwrap();
    let (gcs, gcs_addr) = socket().await;
    let router = start(&format!(
        "routes = [\"fc <-> gcs\"]\n[tlog]\ndir = '{}'\n[endpoints.fc]\nlink = \"udpin:127.0.0.1:0\"\ntlog = true\n[endpoints.gcs]\nlink = \"udpout:{gcs_addr}\"\n",
        dir.path().display()
    ))
    .await;
    let (fc, _) = socket().await;
    let hb = heartbeat(0, 1, 1, 2, 3);
    fc.send_to(&hb, router.local_addr("fc").unwrap()).await.unwrap();
    assert_eq!(recv(&gcs).await, hb);
    let cmd = command_long(0, 255, 190, 1, 1, 400);
    gcs.send_to(&cmd, router.local_addr("gcs").unwrap()).await.unwrap();
    assert_eq!(recv(&fc).await, cmd);
    let tlog = timeout(WAIT, async {
        loop {
            match router.snapshot().tlogs.into_iter().find(|t| t.bytes >= (hb.len() + cmd.len() + 16) as u64) {
                Some(t) => break t,
                None => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("nothing was recorded");
    assert_eq!(tlog.endpoint, "fc");
    let bytes = std::fs::read(&tlog.path).unwrap();
    let frames: Vec<&[u8]> = charon::tlog::read(&bytes).into_iter().map(|(_, f)| f).collect();
    assert_eq!(frames, [&hb[..], &cmd[..]]);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "gcs is not recorded");
    router.stop().await;
}
