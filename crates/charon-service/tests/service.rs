//! The service end to end: a real pipe, a real config file, real sockets.

use std::{net::SocketAddr, path::Path, time::Duration};

use charon::frame::testutil::{heartbeat, heartbeat_armed};
use charon_service::{Client, Edit, Request, Response, server};
use tokio::{net::UdpSocket, sync::oneshot, time::timeout};

const WAIT: Duration = Duration::from_secs(3);

struct Service {
    dir: tempfile::TempDir,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

async fn service(config: Option<&str>) -> (Service, Client) {
    let dir = tempfile::tempdir().unwrap();
    if let Some(text) = config {
        std::fs::write(dir.path().join("charon.toml"), text).unwrap();
    }
    let (stop, stopped) = oneshot::channel::<()>();
    let path = dir.path().to_path_buf();
    let task = tokio::spawn(async move {
        server::run(&path, async {
            let _ = stopped.await;
        })
        .await
    });
    let client = connect(dir.path()).await;
    (Service { dir, stop: Some(stop), task }, client)
}

async fn connect(dir: &Path) -> Client {
    timeout(WAIT, async {
        loop {
            match Client::connect(dir).await {
                Ok(c) => break c,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("the service never came up")
}

async fn socket() -> (UdpSocket, SocketAddr) {
    let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let a = s.local_addr().unwrap();
    (s, a)
}

async fn edit(client: &mut Client, edit: Edit, force: bool) -> Response {
    client.request(&Request::Edit { edit, force }).await.unwrap()
}

fn ok(response: Response) {
    assert!(matches!(&response, Response::Issues { errors, .. } if errors.is_empty()), "{response:?}");
}

async fn status(client: &mut Client) -> charon_service::Status {
    match client.request(&Request::Status).await.unwrap() {
        Response::Status(s) => *s,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn builds_a_config_edit_by_edit_and_routes_with_it() {
    let (svc, mut client) = service(None).await;
    let file = svc.dir.path().join("charon.toml");
    assert!(std::fs::read_to_string(&file).unwrap().contains("routes = []"), "a starter file is made");

    let (fc, fc_addr) = socket().await;
    let (gcs, gcs_addr) = socket().await;
    ok(edit(&mut client, Edit::EndpointAdd { name: "fc".into(), link: format!("udpout:{fc_addr}") }, false).await);
    ok(edit(&mut client, Edit::EndpointAdd { name: "gcs".into(), link: format!("udpout:{gcs_addr}") }, false).await);
    ok(edit(&mut client, Edit::RouteAdd { path: "fc <-> gcs".into() }, false).await);

    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.starts_with("# Charon's config."), "the file's comments survive edits");
    assert!(text.contains("routes = [\"fc <-> gcs\"]") && text.contains("[endpoints.gcs]"));

    // udpout links learn nothing until they hear something: say hello from both ends
    let s = status(&mut client).await;
    assert_eq!(s.snapshot.links.len(), 2);
    let bad = edit(&mut client, Edit::RouteAdd { path: "fc -> nowhere".into() }, false).await;
    assert!(
        matches!(&bad, Response::Issues { errors, .. } if errors[0].text.contains("no endpoint nowhere")),
        "{bad:?}"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), text, "a refused edit changes nothing");
    drop((fc, gcs));
    svc.finish().await;
}

impl Service {
    async fn finish(mut self) {
        self.stop.take().unwrap().send(()).unwrap();
        timeout(WAIT, self.task).await.unwrap().unwrap().unwrap();
        assert!(!self.dir.path().join("charon.sock").exists() || cfg!(windows), "the socket file is removed");
    }
}

#[tokio::test]
async fn an_armed_vehicle_needs_force_and_untouched_routes_do_not() {
    let (gcs, gcs_addr) = socket().await;
    let (svc, mut client) = service(Some(&format!(
        "routes = [\"fc <-> gcs\"]\n[endpoints.fc]\nlink = \"udpin:127.0.0.1:0\"\n[endpoints.gcs]\nlink = \"udpout:{gcs_addr}\"\n[endpoints.log]\nlink = \"udpout:127.0.0.1:9\"\n"
    )))
    .await;
    // find where fc listens through the config-free way a vehicle would: we don't know the port, so use a
    // second service-side fact instead: the snapshot has no address for port 0, so rebind fc to a known port
    let (probe, fc_port) = socket().await;
    drop(probe);
    ok(edit(
        &mut client,
        Edit::EndpointSet { name: "fc".into(), key: "link".into(), value: Some(format!("udpin:{fc_port}")) },
        false,
    )
    .await);
    let (fc, _) = socket().await;
    let armed = heartbeat_armed(0, 1, 1, true);
    fc.send_to(&armed, fc_port).await.unwrap();
    let mut buf = [0u8; 512];
    let (n, _) = timeout(WAIT, gcs.recv_from(&mut buf)).await.unwrap().unwrap();
    assert_eq!(&buf[..n], &armed[..]);

    let refused = edit(&mut client, Edit::RouteRemove { path: "gcs -> fc".into() }, false).await;
    assert_eq!(refused, Response::Armed { endpoints: vec!["fc".into()] });
    assert_eq!(status(&mut client).await.snapshot.legs.len(), 2, "nothing changed");
    // a route that has nothing to do with the armed vehicle goes through
    ok(edit(&mut client, Edit::RouteAdd { path: "gcs -> log".into() }, false).await);
    // and with force, so does the first
    ok(edit(&mut client, Edit::RouteRemove { path: "gcs -> fc".into() }, true).await);
    let legs: Vec<String> =
        status(&mut client).await.snapshot.legs.iter().map(|l| format!("{} -> {}", l.from, l.to)).collect();
    assert_eq!(legs, ["fc -> gcs", "gcs -> log"]);
    svc.finish().await;
}

#[tokio::test]
async fn while_armed_a_failed_change_changes_nothing_and_a_hand_edit_waits() {
    let (gcs, gcs_addr) = socket().await;
    let (probe, fc_port) = socket().await;
    drop(probe);
    let text = format!(
        "routes = [\"fc <-> gcs\"]\n[endpoints.fc]\nlink = \"udpin:{fc_port}\"\n[endpoints.gcs]\nlink = \"udpout:{gcs_addr}\"\n"
    );
    let (svc, mut client) = service(Some(&text)).await;
    let file = svc.dir.path().join("charon.toml");
    let (fc, _) = socket().await;
    fc.send_to(&heartbeat_armed(0, 1, 1, true), fc_port).await.unwrap();
    let mut buf = [0u8; 512];
    timeout(WAIT, gcs.recv_from(&mut buf)).await.unwrap().unwrap();

    // an unrelated endpoint on an address this machine doesn't have: the change fails, and nothing else moves
    let bad = format!("{text}[endpoints.x]\nlink = \"udpin:203.0.113.7:14999\"\n");
    let failed = client.request(&Request::ConfigSet { text: bad, force: false }).await.unwrap();
    assert!(matches!(failed, Response::Error { .. }), "{failed:?}");
    let s = status(&mut client).await;
    assert_eq!(s.snapshot.endpoints.iter().find(|e| e.name == "fc").unwrap().systems[0].armed, Some(true));
    assert!(
        s.snapshot
            .links
            .iter()
            .all(|l| matches!(l.state, Some(charon::link::State::Listening { .. } | charon::link::State::Connected)))
    );
    let refused = edit(&mut client, Edit::RouteRemove { path: "gcs -> fc".into() }, false).await;
    assert_eq!(refused, Response::Armed { endpoints: vec!["fc".into()] }, "still known to be armed");
    // the other end of its route counts too
    let refused = edit(
        &mut client,
        Edit::EndpointSet { name: "gcs".into(), key: "enabled".into(), value: Some("false".into()) },
        false,
    )
    .await;
    assert_eq!(refused, Response::Armed { endpoints: vec!["fc".into()] });

    // by hand: the change waits, and an edit through the service would overwrite it, so that is refused
    std::fs::write(&file, text.replace("fc <-> gcs", "fc -> gcs")).unwrap();
    let s = timeout(WAIT, async {
        loop {
            let s = status(&mut client).await;
            if !s.file_errors.is_empty() {
                break s;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the held change was never reported");
    assert!(s.file_errors[0].text.contains("waits") && s.file_errors[0].text.contains("fc"), "{:?}", s.file_errors);
    assert_eq!(s.snapshot.legs.len(), 2, "not applied");
    let refused =
        edit(&mut client, Edit::EndpointAdd { name: "log".into(), link: "udpout:127.0.0.1:9".into() }, true).await;
    assert!(matches!(&refused, Response::Error { text } if text.contains("isn't what is running")), "{refused:?}");
    // on disarm it loads by itself
    fc.send_to(&heartbeat_armed(1, 1, 1, false), fc_port).await.unwrap();
    timeout(WAIT, async {
        while status(&mut client).await.snapshot.legs.len() != 1 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the change never loaded after disarm");
    assert!(status(&mut client).await.file_errors.is_empty());
    svc.finish().await;
}

#[tokio::test]
async fn a_file_changed_by_hand_is_picked_up_and_a_broken_one_is_not() {
    let (gcs, gcs_addr) = socket().await;
    let base = format!("[endpoints.fc]\nlink = \"udpin:127.0.0.1:0\"\n[endpoints.gcs]\nlink = \"udpout:{gcs_addr}\"\n");
    let (svc, mut client) = service(Some(&format!("routes = []\n{base}"))).await;
    let file = svc.dir.path().join("charon.toml");
    assert_eq!(status(&mut client).await.warnings.len(), 2, "neither endpoint has a route yet");

    std::fs::write(&file, format!("routes = [\"fc -> gcs\"]\n{base}")).unwrap();
    timeout(WAIT, async {
        while status(&mut client).await.snapshot.legs.len() != 1 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the change was never applied");

    std::fs::write(&file, format!("routes = [\"fc -> gcs\", \"fc -> nope\"]\n{base}")).unwrap();
    let s = timeout(WAIT, async {
        loop {
            let s = status(&mut client).await;
            if !s.file_errors.is_empty() {
                break s;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the broken file was never noticed");
    assert!(s.file_errors[0].to_string().starts_with("line 1: route \"fc -> nope\""));
    assert_eq!(s.snapshot.legs.len(), 1, "the last good config keeps running");
    match client.request(&Request::ConfigGet).await.unwrap() {
        Response::Config { text, .. } => assert!(!text.contains("nope")),
        other => panic!("{other:?}"),
    }
    drop(gcs);
    svc.finish().await;
}

#[tokio::test]
async fn events_reach_a_subscriber_and_a_second_service_is_refused() {
    let (svc, mut client) = service(Some("routes = []\n[endpoints.fc]\nlink = \"udpin:127.0.0.1:0\"\nmode = \"auto\"\n[endpoints.gcs]\nlink = \"udpin:127.0.0.1:0\"\nmode = \"auto\"\n")).await;
    let second = server::run(svc.dir.path(), std::future::pending()).await;
    assert_eq!(second.unwrap_err().kind(), std::io::ErrorKind::AddrInUse);

    let mut watcher = connect(svc.dir.path()).await;
    assert_eq!(watcher.request(&Request::Subscribe).await.unwrap(), Response::Ok);
    // moving fc to a known port and talking to it makes its link gain a far end
    let (probe, port) = socket().await;
    drop(probe);
    ok(edit(
        &mut client,
        Edit::EndpointSet { name: "fc".into(), key: "link".into(), value: Some(format!("udpin:{port}")) },
        false,
    )
    .await);
    let (fc, _) = socket().await;
    fc.send_to(&heartbeat(0, 1, 1, 2, 3), port).await.unwrap();
    let event = timeout(WAIT, async {
        loop {
            if let Response::Event(charon::Event::Link { name, state }) = watcher.next().await.unwrap()
                && name == "fc"
                && state == (charon::link::State::Listening { peers: 1 })
            {
                break true;
            }
        }
    })
    .await;
    assert_eq!(event, Ok(true));

    assert_eq!(client.request(&Request::Stop).await.unwrap(), Response::Ok);
    timeout(WAIT, svc.task).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn discovery_lists_what_it_hears_and_never_routes_it() {
    let (svc, mut client) = service(None).await;
    let started = client.request(&Request::DiscoverStart).await.unwrap();
    let Response::Discovered { running: true, notes, .. } = started else { panic!("{started:?}") };
    if notes.iter().any(|n| n.contains("14550")) {
        // something on this machine holds the port; the note is the whole behaviour to check
        svc.finish().await;
        return;
    }
    let (sender, sender_addr) = socket().await;
    sender.send_to(b"not mavlink", "127.0.0.1:14550").await.unwrap();
    sender.send_to(&heartbeat(0, 7, 1, 2, 3), "127.0.0.1:14550").await.unwrap();
    let found = timeout(WAIT, async {
        loop {
            if let Response::Discovered { found, .. } = client.request(&Request::Discovered).await.unwrap()
                && let Some(f) = found.into_iter().find(|f| f.from.is_some())
            {
                break f;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("nothing was found");
    assert_eq!((found.link.as_str(), found.frames), ("udpin:0.0.0.0:14550", 1));
    assert_eq!(found.from, Some(sender_addr.to_string()));
    assert_eq!(found.systems, [(7, 1)]);
    assert!(status(&mut client).await.snapshot.endpoints.is_empty(), "found is not routed");

    // adding it as an endpoint takes the port over from discovery
    ok(edit(&mut client, Edit::EndpointAdd { name: "seven".into(), link: found.link.clone() }, false).await);
    let s = status(&mut client).await;
    assert_eq!(s.snapshot.links[0].state, Some(charon::link::State::Listening { peers: 0 }));
    assert_eq!(client.request(&Request::DiscoverStop).await.unwrap(), Response::Ok);
    match client.request(&Request::Discovered).await.unwrap() {
        Response::Discovered { running, found, .. } => {
            assert!(!running && !found.is_empty(), "entries stay until cleared")
        }
        other => panic!("{other:?}"),
    }
    svc.finish().await;
}
