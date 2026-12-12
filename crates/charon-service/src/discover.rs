//! Discovery without the privileged helper: while it is switched on, listen on the ports ground stations use by
//! default and list the serial ports. It only looks. Nothing found is routed until a person adds it as an
//! endpoint, and entries stay listed until cleared.

use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Instant,
};

use charon::{
    Addr,
    frame::{Crc, frames},
};
use tokio::{net::UdpSocket, task::JoinHandle};

use crate::proto::Found;

/// Where Mission Planner and QGroundControl expect telemetry.
pub const DEFAULT_PORTS: [u16; 2] = [14550, 14551];

#[derive(Default)]
struct Heard {
    systems: Vec<(u8, u8)>,
    frames: u64,
    last: Option<Instant>,
}

#[derive(Default)]
pub struct Discovery {
    /// (port listened on, sender) -> what it sent.
    udp: Arc<Mutex<BTreeMap<(u16, SocketAddr), Heard>>>,
    serial: Vec<String>,
    tasks: Vec<JoinHandle<()>>,
    notes: Vec<String>,
}

impl Discovery {
    pub fn running(&self) -> bool {
        !self.tasks.is_empty()
    }

    /// Starts listening. Ports that an endpoint of the running config already uses or sends to on this machine
    /// are left alone, and so are ports another program holds; the notes say which.
    pub async fn start(&mut self, in_use: &[Addr]) {
        self.stop().await;
        self.notes.clear();
        for port in DEFAULT_PORTS {
            let ours = in_use.iter().any(|a| matches!(a, Addr::UdpIn(l) if l.port() == port));
            if ours {
                self.notes.push(format!("UDP {port} is one of your endpoints already"));
                continue;
            }
            // an endpoint sends there: the port belongs to the program that is to receive it (a ground station
            // can't open a port Charon holds), and listening would only hear Charon itself
            let here = Addr::UdpIn((Ipv4Addr::UNSPECIFIED, port).into());
            if in_use.iter().any(|a| a.reaches(&here)) {
                self.notes.push(format!("UDP {port} is where one of your endpoints sends: left free for that program"));
                continue;
            }
            let sock = match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).await {
                Ok(s) => s,
                Err(e) => {
                    let why = if e.kind() == std::io::ErrorKind::AddrInUse {
                        "another program is listening there".to_string()
                    } else {
                        e.to_string()
                    };
                    self.notes.push(format!("UDP {port} can't be watched: {why}"));
                    continue;
                }
            };
            let udp = self.udp.clone();
            self.tasks.push(tokio::spawn(async move {
                let mut buf = vec![0u8; 65_536];
                loop {
                    let Ok((n, from)) = sock.recv_from(&mut buf).await else { continue };
                    let valid: Vec<(u8, u8)> = frames(&buf[..n])
                        .iter()
                        .filter(|f| f.crc != Crc::Invalid)
                        .map(|f| (f.header.sysid, f.header.compid))
                        .collect();
                    if valid.is_empty() {
                        continue;
                    }
                    let mut udp = udp.lock().unwrap();
                    // a flood of made-up senders must not grow this without end
                    if udp.len() >= 256 && !udp.contains_key(&(port, from)) {
                        continue;
                    }
                    let heard = udp.entry((port, from)).or_default();
                    heard.frames += valid.len() as u64;
                    heard.last = Some(Instant::now());
                    for id in valid {
                        if !heard.systems.contains(&id) && heard.systems.len() < 32 {
                            heard.systems.push(id);
                        }
                    }
                }
            }));
        }
        self.serial = match tokio_serial::available_ports() {
            Ok(ports) => ports.into_iter().map(|p| p.port_name).collect(),
            Err(e) => {
                self.notes.push(format!("serial ports can't be listed: {e}"));
                Vec::new()
            }
        };
        self.forget(in_use);
        if self.tasks.is_empty() {
            // still "on" as far as the person is concerned: the notes say why nothing is being watched
            self.tasks.push(tokio::spawn(std::future::pending()));
        }
    }

    /// Drops what was heard at addresses that are endpoints of the running config now, or that one of them
    /// sends to: those are saved, not waiting to be added.
    pub fn forget(&mut self, in_use: &[Addr]) {
        self.udp.lock().unwrap().retain(|(port, _), _| {
            let here = Addr::UdpIn((Ipv4Addr::UNSPECIFIED, *port).into());
            !in_use.iter().any(|a| matches!(a, Addr::UdpIn(l) if l.port() == *port) || a.reaches(&here))
        });
        self.serial
            .retain(|p| !in_use.iter().any(|a| matches!(a, Addr::Serial { port, .. } if port.eq_ignore_ascii_case(p))));
    }

    /// Returns once the ports are free again.
    pub async fn stop(&mut self) {
        for t in self.tasks.drain(..) {
            t.abort();
            let _ = t.await;
        }
    }

    pub fn clear(&mut self) {
        self.udp.lock().unwrap().clear();
        self.serial.clear();
    }

    pub fn notes(&self) -> Vec<String> {
        self.notes.clone()
    }

    pub fn found(&self) -> Vec<Found> {
        let mut out: Vec<Found> = self
            .udp
            .lock()
            .unwrap()
            .iter()
            .map(|((port, from), h)| {
                let mut systems = h.systems.clone();
                systems.sort_unstable();
                Found {
                    link: format!("udpin:0.0.0.0:{port}"),
                    from: Some(from.to_string()),
                    systems,
                    frames: h.frames,
                    last_heard_secs: h.last.map(|t| t.elapsed().as_secs()),
                }
            })
            .collect();
        out.extend(self.serial.iter().map(|port| Found {
            link: format!("serial:{port}:57600"),
            from: None,
            systems: Vec::new(),
            frames: 0,
            last_heard_secs: None,
        }));
        out
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.tasks.iter().for_each(|t| t.abort());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_port_an_endpoint_sends_to_is_left_for_the_program_that_listens_there() {
        let mut d = Discovery::default();
        let gcs: Addr = "udpout:127.0.0.1:14550".parse().unwrap();
        d.start(&[gcs]).await;
        assert!(d.running());
        // the ground station can still open it, and Charon doesn't hear its own output there
        let free = charon::platform::bind_udp_exclusive("0.0.0.0:14550".parse().unwrap());
        assert!(free.is_ok(), "{:?}", d.notes());
        assert!(d.notes().iter().any(|n| n.contains("14550")), "{:?}", d.notes());
        d.stop().await;
    }

    #[test]
    fn what_was_heard_goes_once_it_is_an_endpoint() {
        let mut d = Discovery::default();
        for port in [14550, 14551, 14552] {
            d.udp.lock().unwrap().insert((port, "127.0.0.1:5000".parse().unwrap()), Heard::default());
        }
        d.serial = vec!["COM4".into(), "COM3".into()];
        let addrs: Vec<Addr> = ["udpin:0.0.0.0:14551", "udpout:127.0.0.1:14550", "serial:com4:57600"]
            .iter()
            .map(|a| a.parse().unwrap())
            .collect();
        d.forget(&addrs);
        let left: Vec<String> = d.found().into_iter().map(|f| f.link).collect();
        assert_eq!(left, ["udpin:0.0.0.0:14552", "serial:COM3:57600"]);
    }
}
