//! The routing decisions, with no sockets and no clock of their own: frames in, frames out.
//!
//! Every frame takes one hop. It arrives on a port, belongs to that port's endpoint, and is offered to each leg
//! that starts there. Nothing the engine sends out is routed a second time, so routes cannot loop inside it.

use std::{
    collections::{HashMap, VecDeque, hash_map::RandomState},
    hash::{BuildHasher, DefaultHasher, Hash, Hasher},
    time::{Duration, Instant},
};

use crate::{
    config::{Config, Filter, Gate, GroupMode, Kind, OnFail},
    frame::{self, Crc, Frame},
};

/// Tells apart the far ends of one port: UDP senders on a listening port, clients of a TCP server.
pub type Peer = u64;

/// Where a system was heard stops counting after this much silence.
pub const LEARN_TTL: Duration = Duration::from_secs(30);
/// An autopilot's armed state is trusted this long after its last heartbeat.
pub const ARMED_TTL: Duration = Duration::from_secs(5);
/// A group member that has been silent this long is dead.
pub const MEMBER_DEAD: Duration = Duration::from_secs(2);
/// A better member takes over again only after being alive this long without a break.
pub const FAILBACK_AFTER: Duration = Duration::from_secs(3);
/// How long a frame seen on one member of a dedup group is remembered.
pub const DEDUP_WINDOW: Duration = Duration::from_secs(1);
/// A probe goes into each passthrough this often.
pub const PROBE_EVERY: Duration = Duration::from_millis(250);
/// A passthrough that hasn't returned a probe for this long has stalled.
pub const PASS_STALL: Duration = Duration::from_millis(500);
/// A passthrough is used again once it has returned probes for this long without a break.
pub const PASS_RECOVER: Duration = Duration::from_secs(1);
/// The probe is a PING from this system and component (a UDP bridge), with a random number as its time.
pub const PROBE_SYS: u8 = 254;
pub const PROBE_COMP: u8 = 240;
const PING: u32 = 4;
/// In per-route message counts, every id the dialect doesn't know.
pub const UNKNOWN_MSG: u32 = u32::MAX;

/// A frame to write: to one far end of the port, or to all of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Out {
    pub port: usize,
    pub peer: Option<Peer>,
    pub data: Vec<u8>,
}

/// A physical link: an endpoint with `link = ...`, on its own or as a member of a group.
#[derive(Debug, Clone, PartialEq)]
pub struct Port {
    pub name: String,
    pub addr: crate::addr::Addr,
    ep: usize,
    /// Position in its group's order of preference.
    rank: usize,
    /// For a side of a passthrough endpoint: which one, and 0 for side `a`, 1 for `b`.
    pass: Option<(usize, usize)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A failover group moved its traffic to another link.
    Active { group: String, link: String },
    /// A passthrough started or stopped returning probes in one direction (`back`: from side b to side a).
    Pass { name: String, back: bool, state: PassState },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum PassState {
    /// No route crosses it in this direction.
    #[default]
    Unused,
    /// Frames go through the program.
    Through,
    /// It has stalled and frames skip it.
    Bypassed,
    /// It has stalled and its route carries nothing.
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PassStat {
    pub name: String,
    pub enabled: bool,
    /// From side a to side b, and from b to a.
    pub forward: PassState,
    pub back: PassState,
    /// Frames handed to the program, and frames it gave back, both directions together.
    pub sent: u64,
    pub returned: u64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Snapshot {
    pub endpoints: Vec<EndpointStat>,
    pub legs: Vec<LegStat>,
    pub passes: Vec<PassStat>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct EndpointStat {
    pub name: String,
    pub auto: bool,
    pub enabled: bool,
    /// The physical links: one, or a group's members in order of preference.
    pub links: Vec<String>,
    /// For a failover group, the member carrying traffic.
    pub active: Option<String>,
    pub frames_in: u64,
    pub bytes_in: u64,
    pub frames_out: u64,
    pub bytes_out: u64,
    pub bad_crc: u64,
    /// Sequence numbers that never arrived.
    pub lost: u64,
    /// Stopped by this endpoint's own In filter.
    pub filtered_in: u64,
    /// Arrived on a group member that wasn't the active one, or as the second copy in a dedup group.
    pub redundant: u64,
    pub systems: Vec<SystemStat>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SystemStat {
    pub sysid: u8,
    pub compid: u8,
    pub link: String,
    pub age: Duration,
    /// For an autopilot (component 1) with a recent heartbeat.
    pub armed: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LegStat {
    pub from: String,
    pub to: String,
    /// One of the connections between `mode = "auto"` endpoints, not written in `routes`.
    pub auto: bool,
    pub enabled: bool,
    pub passed: u64,
    /// Stopped by the leg's own filter or the target endpoint's Out filter.
    pub filtered: u64,
    /// Addressed to a system that lives elsewhere.
    pub elsewhere: u64,
    /// Held by `disarmed_only` while the vehicle was armed, or its state unknown.
    pub armed: u64,
    /// Handed to the first passthrough on this route. What the programs don't give back shows as the gap between
    /// this and `passed`.
    pub via_in: u64,
    /// Skipped a stalled passthrough.
    pub bypassed: u64,
    /// Stopped at a stalled passthrough with `on_fail = "block"`.
    pub blocked: u64,
    /// (message id, passed, stopped), busiest first.
    pub msgs: Vec<(u32, u64, u64)>,
}

#[derive(Debug, Clone, Copy)]
struct Heard {
    at: Instant,
    port: usize,
    peer: Peer,
}

#[derive(Debug, Default)]
struct Member {
    port: usize,
    last_rx: Option<Instant>,
    alive_since: Option<Instant>,
}

impl Member {
    fn alive(&self, now: Instant) -> bool {
        self.last_rx.is_some_and(|t| now.saturating_duration_since(t) < MEMBER_DEAD)
    }
}

#[derive(Debug)]
struct Group {
    mode: GroupMode,
    members: Vec<Member>,
    active: Option<usize>,
    /// Frame hash -> when and on which member it was first seen.
    seen: HashMap<u64, (Instant, usize)>,
}

impl Group {
    /// Picks the member that carries traffic; returns it when it changed.
    fn elect(&mut self, now: Instant) -> Option<usize> {
        let before = self.active;
        match self.active.filter(|&a| self.members[a].alive(now)) {
            None => {
                if let Some(best) = self.members.iter().position(|m| m.alive(now)) {
                    self.active = Some(best);
                }
            }
            Some(a) => {
                let steady = |m: &Member| {
                    m.alive(now) && m.alive_since.is_some_and(|s| now.saturating_duration_since(s) >= FAILBACK_AFTER)
                };
                if let Some(better) = self.members[..a].iter().position(steady) {
                    self.active = Some(better);
                }
            }
        }
        self.active.filter(|_| self.active != before)
    }
}

#[derive(Debug)]
struct Ep {
    name: String,
    auto: bool,
    enabled: bool,
    filter_in: Filter,
    filter_out: Filter,
    /// Set when this endpoint is recorded: the name its frames are handed out under.
    tlog: Option<std::sync::Arc<str>>,
    ports: Vec<usize>,
    group: Option<Group>,
    legs_out: Vec<usize>,
    heard: HashMap<(u8, u8), Heard>,
    /// sysid -> armed, from heartbeats of component 1.
    autopilots: HashMap<u8, (bool, Instant)>,
    seq: HashMap<(usize, Peer, u8, u8), (u8, Instant)>,
    stat: EndpointStat,
}

impl Ep {
    /// Where `sys` (and `comp`, unless 0) sits behind this endpoint.
    fn places(&self, sys: u8, comp: u8, now: Instant) -> Vec<(usize, Peer)> {
        self.places_but(sys, comp, now, None)
    }

    /// The same, leaving out one far end.
    fn places_but(&self, sys: u8, comp: u8, now: Instant, not: Option<(usize, Peer)>) -> Vec<(usize, Peer)> {
        let mut out: Vec<(usize, Peer)> = self
            .heard
            .iter()
            .filter(|((s, c), h)| *s == sys && (comp == 0 || *c == comp) && fresh(h.at, now, LEARN_TTL))
            .map(|(_, h)| (h.port, h.peer))
            .filter(|place| Some(*place) != not)
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Whether the vehicle a frame is for is known to be disarmed. Anything unknown counts as armed.
    fn disarmed(&self, target_sys: u8, now: Instant) -> bool {
        let disarmed = |(armed, at): &(bool, Instant)| !armed && fresh(*at, now, ARMED_TTL);
        if target_sys != 0 {
            self.autopilots.get(&target_sys).is_some_and(disarmed)
        } else {
            // every autopilot that still counts as being here must say so itself: one gone quiet is unknown
            let mut here = self.autopilots.values().filter(|(_, at)| fresh(*at, now, LEARN_TTL)).peekable();
            here.peek().is_some() && here.all(disarmed)
        }
    }
}

fn fresh(at: Instant, now: Instant, ttl: Duration) -> bool {
    now.saturating_duration_since(at) < ttl
}

#[derive(Debug)]
struct Leg {
    from: usize,
    to: usize,
    /// Targeted frames go only where their target was heard: two-way routes and the Auto bus.
    narrows: bool,
    bus: bool,
    enabled: bool,
    filter: Filter,
    gate: Gate,
    /// Passthroughs in the order crossed, and whether from their side b to side a.
    via: Vec<usize>,
    back: bool,
    stat: LegStat,
    msgs: HashMap<u32, (u64, u64)>,
}

/// One direction through a passthrough.
#[derive(Debug, Default)]
struct Dir {
    /// The leg that crosses in this direction, and this passthrough's place in its chain.
    route: Option<(usize, usize)>,
    /// Numbers of the probes still out.
    tokens: VecDeque<u64>,
    last_sent: Option<Instant>,
    last_back: Option<Instant>,
    ok_since: Option<Instant>,
    was: PassState,
}

#[derive(Debug)]
struct Pass {
    name: String,
    enabled: bool,
    on_fail: OnFail,
    /// Sides a and b.
    ports: [usize; 2],
    /// 0: from a to b; 1: from b to a.
    dirs: [Dir; 2],
    sent: u64,
    returned: u64,
}

impl Pass {
    fn state(&self, d: usize, now: Instant) -> PassState {
        let dir = &self.dirs[d];
        if dir.route.is_none() {
            return PassState::Unused;
        }
        let alive = self.enabled
            && dir.last_back.is_some_and(|t| fresh(t, now, PASS_STALL))
            && dir.ok_since.is_some_and(|t| now.saturating_duration_since(t) >= PASS_RECOVER);
        match (alive, self.on_fail) {
            (true, _) => PassState::Through,
            (false, OnFail::Bypass) => PassState::Bypassed,
            (false, OnFail::Block) => PassState::Blocked,
        }
    }
}

/// Sends on one member of a group: to the far ends the target was heard at, if any of them are on this member.
fn send_on(port: usize, only: &[(usize, Peer)], send: &mut impl FnMut(usize, Option<Peer>)) {
    let mut here = only.iter().filter(|(p, _)| *p == port).peekable();
    if here.peek().is_none() {
        send(port, None);
    } else {
        here.for_each(|(_, peer)| send(port, Some(*peer)));
    }
}

enum Verdict {
    /// Deliver; to these far ends only, when the list isn't empty.
    Pass(Vec<(usize, Peer)>),
    Filtered,
    Elsewhere,
    Armed,
}

pub struct Core {
    ports: Vec<Port>,
    eps: Vec<Ep>,
    legs: Vec<Leg>,
    passes: Vec<Pass>,
    events: Vec<Event>,
    /// Frames of recorded endpoints since the last `take_records`.
    records: Vec<(std::sync::Arc<str>, Vec<u8>)>,
}

impl Core {
    /// Builds the engine for a checked config.
    pub fn new(config: &Config) -> Result<Core, String> {
        let mut ports: Vec<Port> = Vec::new();
        let mut eps: Vec<Ep> = Vec::new();
        let mut passes: Vec<Pass> = Vec::new();
        for e in &config.endpoints {
            if config.group_of(&e.name).is_some() {
                continue;
            }
            if let Kind::Passthrough { a, b, on_fail } = &e.kind {
                for (side, addr) in [a, b].into_iter().enumerate() {
                    ports.push(Port {
                        name: format!("{}:{}", e.name, ["a", "b"][side]),
                        addr: addr.clone(),
                        ep: usize::MAX,
                        rank: 0,
                        pass: Some((passes.len(), side)),
                    });
                }
                passes.push(Pass {
                    name: e.name.clone(),
                    enabled: e.enabled,
                    on_fail: *on_fail,
                    ports: [ports.len() - 2, ports.len() - 1],
                    dirs: Default::default(),
                    sent: 0,
                    returned: 0,
                });
                continue;
            }
            let i = eps.len();
            let mut ep = Ep {
                name: e.name.clone(),
                auto: e.auto,
                enabled: e.enabled,
                filter_in: e.filter_in.clone(),
                filter_out: e.filter_out.clone(),
                tlog: e.tlog.then(|| e.name.as_str().into()),
                ports: Vec::new(),
                group: None,
                legs_out: Vec::new(),
                heard: HashMap::new(),
                autopilots: HashMap::new(),
                seq: HashMap::new(),
                stat: EndpointStat::default(),
            };
            match &e.kind {
                Kind::Link(addr) => {
                    ep.ports.push(ports.len());
                    ports.push(Port { name: e.name.clone(), addr: addr.clone(), ep: i, rank: 0, pass: None });
                }
                Kind::Group { members, mode } => {
                    let mut group = Group { mode: *mode, members: Vec::new(), active: None, seen: HashMap::new() };
                    for m in members {
                        let member = config.endpoint(m).ok_or_else(|| format!("group {}: no endpoint {m}", e.name))?;
                        let Kind::Link(addr) = &member.kind else {
                            return Err(format!("group {}: {m} isn't a link", e.name));
                        };
                        if !member.enabled {
                            continue;
                        }
                        group.members.push(Member { port: ports.len(), ..Member::default() });
                        ep.ports.push(ports.len());
                        ports.push(Port {
                            name: m.clone(),
                            addr: addr.clone(),
                            ep: i,
                            rank: group.members.len() - 1,
                            pass: None,
                        });
                    }
                    ep.group = Some(group);
                }
                Kind::Passthrough { .. } => unreachable!("handled above"),
            }
            eps.push(ep);
        }
        let index = |name: &str| eps.iter().position(|e| e.name == name).ok_or_else(|| format!("no endpoint {name}"));
        let mut legs: Vec<Leg> = Vec::new();
        for l in &config.legs {
            let (from, to) = (index(&l.from)?, index(&l.to)?);
            legs.push(Leg {
                from,
                to,
                narrows: l.two_way,
                bus: false,
                enabled: l.enabled,
                filter: l.filter.clone(),
                gate: l.disarmed_only.clone(),
                via: l
                    .via
                    .iter()
                    .map(|v| passes.iter().position(|p| p.name == *v).ok_or_else(|| format!("no passthrough {v}")))
                    .collect::<Result<_, _>>()?,
                back: l.via_back,
                stat: LegStat::default(),
                msgs: HashMap::new(),
            });
        }
        let autos: Vec<usize> = (0..eps.len()).filter(|&i| eps[i].auto).collect();
        for &from in &autos {
            for &to in autos.iter().filter(|&&to| to != from) {
                legs.push(Leg {
                    from,
                    to,
                    narrows: true,
                    bus: true,
                    enabled: true,
                    filter: Filter::default(),
                    gate: Gate::Off,
                    via: Vec::new(),
                    back: false,
                    stat: LegStat::default(),
                    msgs: HashMap::new(),
                });
            }
        }
        for (i, l) in legs.iter().enumerate() {
            eps[l.from].legs_out.push(i);
            for (stage, &p) in l.via.iter().enumerate() {
                passes[p].dirs[l.back as usize].route = Some((i, stage));
            }
        }
        Ok(Core { ports, eps, legs, passes, events: Vec::new(), records: Vec::new() })
    }

    /// The physical links to open, in the order `ingest` and [`Out`] number them. Links of a disabled endpoint
    /// are listed too; see [`Core::port_enabled`].
    pub fn ports(&self) -> &[Port] {
        &self.ports
    }

    pub fn port_enabled(&self, port: usize) -> bool {
        match self.ports[port].pass {
            Some((p, _)) => self.passes[p].enabled,
            None => self.eps[self.ports[port].ep].enabled,
        }
    }

    /// Keeps what the engine before a config change had learned: where systems are, who is armed, which group
    /// member is active, and the counters of everything that kept its name.
    pub fn adopt(&mut self, old: Core) {
        let port_of: HashMap<&str, usize> = self.ports.iter().enumerate().map(|(i, p)| (p.name.as_str(), i)).collect();
        let new_addrs: Vec<crate::addr::Addr> = self.ports.iter().map(|p| p.addr.clone()).collect();
        let Core { ports: old_ports, eps: old_eps, legs: old_legs, passes: old_passes, .. } = old;
        // a program that was passing frames still is: without this every change would skip (or block) it for a second
        for o in old_passes {
            let Some(n) = self.passes.iter_mut().find(|n| n.name == o.name) else { continue };
            let same_links = (0..2).all(|side| new_addrs[n.ports[side]] == old_ports[o.ports[side]].addr);
            if !same_links || !n.enabled || !o.enabled {
                continue;
            }
            for (new, old) in n.dirs.iter_mut().zip(o.dirs) {
                *new = Dir { route: new.route, ..old };
            }
            n.sent = o.sent;
            n.returned = o.returned;
        }
        let names: Vec<String> = old_eps.iter().map(|e| e.name.clone()).collect();
        for l in old_legs {
            let (from, to) = (&names[l.from], &names[l.to]);
            let same = self
                .legs
                .iter_mut()
                .find(|n| n.bus == l.bus && self.eps[n.from].name == *from && self.eps[n.to].name == *to);
            if let Some(n) = same {
                n.stat = l.stat;
                n.msgs = l.msgs;
            }
        }
        for o in old_eps {
            let Some(e) = self.eps.iter_mut().find(|e| e.name == o.name) else {
                continue;
            };
            // a link whose address changed was opened anew and numbers its far ends from the start
            let remap = |port: usize| {
                let old = &old_ports[port];
                let new = port_of.get(old.name.as_str()).copied().filter(|p| e.ports.contains(p))?;
                (new_addrs[new] == old.addr && e.enabled).then_some(new)
            };
            e.heard = o.heard.into_iter().filter_map(|(k, h)| Some((k, Heard { port: remap(h.port)?, ..h }))).collect();
            e.autopilots = o.autopilots;
            e.stat = o.stat;
            if let (Some(g), Some(og)) = (&mut e.group, o.group) {
                for om in &og.members {
                    let Some(m) = remap(om.port).and_then(|p| g.members.iter_mut().find(|m| m.port == p)) else {
                        continue;
                    };
                    m.last_rx = om.last_rx;
                    m.alive_since = om.alive_since;
                }
                g.active = og
                    .active
                    .and_then(|a| remap(og.members[a].port))
                    .and_then(|p| g.members.iter().position(|m| m.port == p));
            }
        }
    }

    /// For endpoints with `tlog = true`: every frame received from them (before any filter) and every frame sent
    /// to them since the last call, under the endpoint's name. Whoever runs the engine writes them down.
    pub fn take_records(&mut self) -> Vec<(std::sync::Arc<str>, Vec<u8>)> {
        std::mem::take(&mut self.records)
    }

    /// What happened since the last call.
    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    /// Takes what a port received (one frame or several) and returns what to write where.
    pub fn ingest(&mut self, port: usize, peer: Peer, data: &[u8], now: Instant) -> Vec<Out> {
        let mut out = Vec::new();
        if port >= self.ports.len() || !self.port_enabled(port) {
            return out;
        }
        for f in frame::frames(data) {
            match self.ports[port].pass {
                Some((p, side)) => self.returned(p, side, &f, now, &mut out),
                None => self.frame(port, peer, &f, now, &mut out),
            }
        }
        out
    }

    /// A frame coming out of a passthrough program.
    fn returned(&mut self, p: usize, side: usize, f: &Frame<'_>, now: Instant, out: &mut Vec<Out>) {
        if f.crc == Crc::Invalid {
            return;
        }
        // what comes out of side b went in at side a
        let d = 1 - side;
        let pass = &mut self.passes[p];
        let h = f.header;
        if h.msgid == PING && h.sysid == PROBE_SYS && h.compid == PROBE_COMP {
            let mut token = [0u8; 8];
            let n = f.payload.len().min(8);
            token[..n].copy_from_slice(&f.payload[..n]);
            let token = u64::from_le_bytes(token);
            let dir = &mut pass.dirs[d];
            if let Some(at) = dir.tokens.iter().position(|t| *t == token) {
                dir.tokens.drain(..=at);
                if !dir.last_back.is_some_and(|t| fresh(t, now, PASS_STALL)) {
                    dir.ok_since = Some(now);
                }
                dir.last_back = Some(now);
            }
            // a probe that came back twice, late, or out of the side it went in is still a probe: it ends here
            return;
        }
        // while it is skipped, what it still gives back would arrive twice
        let (PassState::Through, Some((li, stage))) = (pass.state(d, now), pass.dirs[d].route) else { return };
        let leg = &self.legs[li];
        if !leg.enabled || !self.eps[leg.from].enabled || !self.eps[leg.to].enabled {
            return;
        }
        self.passes[p].returned += 1;
        self.advance(li, stage + 1, f, None, now, out);
    }

    /// Moves a frame along a leg from the passthrough at `stage` on: into the next program that is working, or
    /// to the leg's target. `only` is the delivery worked out when the frame entered, good as long as it hasn't
    /// left the engine.
    fn advance(
        &mut self,
        li: usize,
        mut stage: usize,
        f: &Frame<'_>,
        mut only: Option<Vec<(usize, Peer)>>,
        now: Instant,
        out: &mut Vec<Out>,
    ) {
        let d = self.legs[li].back as usize;
        while let Some(&p) = self.legs[li].via.get(stage) {
            let pass = &mut self.passes[p];
            match pass.state(d, now) {
                PassState::Through => {
                    pass.sent += 1;
                    // going forward a frame enters at side a; going back, at side b
                    out.push(Out { port: pass.ports[d], peer: None, data: f.bytes.to_vec() });
                    return;
                }
                PassState::Blocked => {
                    self.legs[li].stat.blocked += 1;
                    self.count(li, f, false);
                    return;
                }
                PassState::Bypassed | PassState::Unused => {
                    self.legs[li].stat.bypassed += 1;
                    stage += 1;
                }
            }
        }
        if only.is_none() {
            // a program had it: judge what came back, not what went in
            let target = frame::target(f.header.msgid, f.payload);
            match self.judge(li, f, target, (usize::MAX, 0), now) {
                Verdict::Pass(places) => only = Some(places),
                stopped => return self.stopped(li, f, stopped),
            }
        }
        self.deliver(li, f, &only.unwrap_or_default(), out);
    }

    fn count(&mut self, li: usize, f: &Frame<'_>, passed: bool) {
        // ids outside the dialect are counted together: anyone can make up 16 million of them
        let counted = if f.crc == Crc::Unknown { UNKNOWN_MSG } else { f.header.msgid };
        let count = self.legs[li].msgs.entry(counted).or_default();
        if passed { count.0 += 1 } else { count.1 += 1 }
    }

    fn stopped(&mut self, li: usize, f: &Frame<'_>, verdict: Verdict) {
        self.count(li, f, false);
        let stat = &mut self.legs[li].stat;
        match verdict {
            Verdict::Filtered => stat.filtered += 1,
            Verdict::Elsewhere => stat.elsewhere += 1,
            Verdict::Armed => stat.armed += 1,
            Verdict::Pass(_) => {}
        }
    }

    /// Writes a frame to its leg's target: to `only` these far ends, when the list isn't empty.
    fn deliver(&mut self, li: usize, f: &Frame<'_>, only: &[(usize, Peer)], out: &mut Vec<Out>) {
        self.count(li, f, true);
        let leg = &mut self.legs[li];
        leg.stat.passed += 1;
        let to = &mut self.eps[leg.to];
        to.stat.frames_out += 1;
        to.stat.bytes_out += f.bytes.len() as u64;
        if let Some(name) = &to.tlog {
            self.records.push((name.clone(), f.bytes.to_vec()));
        }
        let mut send = |port: usize, peer: Option<Peer>| out.push(Out { port, peer, data: f.bytes.to_vec() });
        match &to.group {
            Some(g) if g.mode == GroupMode::Failover => {
                // before anything was heard, the preferred link is the best guess
                if let Some(m) = g.members.get(g.active.unwrap_or(0)) {
                    send_on(m.port, only, &mut send);
                }
            }
            Some(g) => g.members.iter().for_each(|m| send_on(m.port, only, &mut send)),
            None if only.is_empty() => send(to.ports[0], None),
            None => only.iter().for_each(|(port, peer)| send(*port, Some(*peer))),
        }
    }

    /// Housekeeping that must happen even when nothing arrives: a failover group whose active link went quiet,
    /// and the probes that tell whether each passthrough program still passes frames on. Returns the probes to
    /// write. Call it a few times a second.
    pub fn tick(&mut self, now: Instant) -> Vec<Out> {
        let mut out = Vec::new();
        for pass in &mut self.passes {
            for d in 0..2 {
                let state = pass.state(d, now);
                let dir = &mut pass.dirs[d];
                if state != dir.was {
                    dir.was = state;
                    self.events.push(Event::Pass { name: pass.name.clone(), back: d == 1, state });
                }
                let due = !dir.last_sent.is_some_and(|t| now.saturating_duration_since(t) < PROBE_EVERY * 9 / 10);
                if dir.route.is_none() || !pass.enabled || !due {
                    continue;
                }
                // never 0 in its top byte, so the frame's zero trimming can't shorten it
                let token = RandomState::new().build_hasher().finish() | 1 << 63;
                dir.tokens.push_back(token);
                if dir.tokens.len() > 8 {
                    dir.tokens.pop_front();
                }
                dir.last_sent = Some(now);
                let mut payload = [0u8; 14];
                payload[..8].copy_from_slice(&token.to_le_bytes());
                let data = frame::build_v2(0, PROBE_SYS, PROBE_COMP, PING, &payload);
                out.push(Out { port: pass.ports[d], peer: None, data });
            }
        }
        self.housekeeping(now);
        out
    }

    fn housekeeping(&mut self, now: Instant) {
        for e in &mut self.eps {
            let Some(g) = &mut e.group else { continue };
            if g.mode == GroupMode::Failover
                && let Some(a) = g.elect(now)
            {
                let link = self.ports[g.members[a].port].name.clone();
                e.stat.active = Some(link.clone());
                self.events.push(Event::Active { group: e.name.clone(), link });
            }
            g.seen.retain(|_, (at, _)| fresh(*at, now, DEDUP_WINDOW));
        }
        for e in &mut self.eps {
            e.heard.retain(|_, h| fresh(h.at, now, LEARN_TTL));
            e.seq.retain(|_, (_, at)| fresh(*at, now, LEARN_TTL));
            e.autopilots.retain(|_, (_, at)| fresh(*at, now, LEARN_TTL));
        }
    }

    fn frame(&mut self, port: usize, peer: Peer, f: &Frame<'_>, now: Instant, out: &mut Vec<Out>) {
        let Port { ep: from, rank, .. } = self.ports[port];
        let h = f.header;
        let e = &mut self.eps[from];
        e.stat.frames_in += 1;
        e.stat.bytes_in += f.bytes.len() as u64;
        if f.crc == Crc::Invalid {
            e.stat.bad_crc += 1;
            return;
        }
        if let Some(g) = &mut e.group {
            let m = &mut g.members[rank];
            // only a frame that checks out shows the link is alive: noise looks like an id nobody can check
            if f.crc == Crc::Valid {
                if !m.alive(now) {
                    m.alive_since = Some(now);
                }
                m.last_rx = Some(now);
            }
            match g.mode {
                GroupMode::Failover => {
                    if let Some(a) = g.elect(now) {
                        let link = self.ports[g.members[a].port].name.clone();
                        e.stat.active = Some(link.clone());
                        self.events.push(Event::Active { group: e.name.clone(), link });
                    }
                    if g.active != Some(rank) {
                        e.stat.redundant += 1;
                        return;
                    }
                }
                GroupMode::Dedup => {
                    let mut hasher = DefaultHasher::new();
                    f.bytes.hash(&mut hasher);
                    let first = g.seen.entry(hasher.finish()).or_insert((now, rank));
                    if first.1 != rank && fresh(first.0, now, DEDUP_WINDOW) {
                        e.stat.redundant += 1;
                        return;
                    }
                    *first = (now, rank);
                }
            }
        }
        if let Some(name) = &e.tlog {
            self.records.push((name.clone(), f.bytes.to_vec()));
        }
        // where a system sits is learned only from a frame that checks out: a junk header would steal its route
        if f.crc == Crc::Valid {
            e.heard.insert((h.sysid, h.compid), Heard { at: now, port, peer });
        }
        // a group is one sender arriving over several links: one counter for all of them
        let counter = if e.group.is_some() { (usize::MAX, 0) } else { (port, peer) };
        // an id nobody can check may be noise with a junk sequence number: it says nothing about loss
        if f.crc == Crc::Valid
            && let Some((last, _)) = e.seq.insert((counter.0, counter.1, h.sysid, h.compid), (h.seq, now))
        {
            let gap = h.seq.wrapping_sub(last.wrapping_add(1));
            if gap < 128 {
                e.stat.lost += gap as u64;
            }
        }
        if h.msgid == 0 && h.compid == 1 {
            let armed = f.payload.get(6).is_some_and(|base_mode| base_mode & 0x80 != 0);
            e.autopilots.insert(h.sysid, (armed, now));
        }
        let (target_sys, target_comp) = frame::target(h.msgid, f.payload);
        if !e.filter_in.passes(h.msgid, h.sysid, h.compid, target_sys) {
            e.stat.filtered_in += 1;
            return;
        }
        for n in 0..self.eps[from].legs_out.len() {
            let li = self.eps[from].legs_out[n];
            if !self.legs[li].enabled || !self.eps[self.legs[li].to].enabled {
                continue;
            }
            match self.judge(li, f, (target_sys, target_comp), (port, peer), now) {
                Verdict::Pass(only) if self.legs[li].via.is_empty() => self.deliver(li, f, &only, out),
                Verdict::Pass(only) => {
                    self.legs[li].stat.via_in += 1;
                    self.advance(li, 0, f, Some(only), now, out);
                }
                stopped => self.stopped(li, f, stopped),
            }
        }
    }

    fn judge(&self, li: usize, f: &Frame<'_>, target: (u8, u8), sender: (usize, Peer), now: Instant) -> Verdict {
        let (target_sys, target_comp) = target;
        let leg = &self.legs[li];
        let to = &self.eps[leg.to];
        let h = f.header;
        if !leg.filter.passes(h.msgid, h.sysid, h.compid, target_sys) {
            return Verdict::Filtered;
        }
        let mut only = Vec::new();
        if leg.narrows && target_sys != 0 {
            // the component, if anyone has heard it; otherwise the system; a system nobody has heard goes everywhere
            // "anyone" is whoever this source can reach the same way (its other two-way routes, or the bus) and
            // the other far ends of the source itself: a frame for one of those isn't for an unknown system
            let anywhere = |comp: u8| {
                !self.eps[leg.from].places_but(target_sys, comp, now, Some(sender)).is_empty()
                    || self.eps[leg.from]
                        .legs_out
                        .iter()
                        .map(|&i| &self.legs[i])
                        .filter(|l| l.narrows && l.enabled)
                        .any(|l| !self.eps[l.to].places(target_sys, comp, now).is_empty())
            };
            let comp = if target_comp != 0 && anywhere(target_comp) { Some(target_comp) } else { None };
            if comp.is_some() || anywhere(0) {
                only = to.places(target_sys, comp.unwrap_or(0), now);
                if only.is_empty() {
                    return Verdict::Elsewhere;
                }
            }
        }
        if leg.gate.holds(h.msgid) && !to.disarmed(target_sys, now) {
            return Verdict::Armed;
        }
        if !to.filter_out.passes(h.msgid, h.sysid, h.compid, target_sys) {
            return Verdict::Filtered;
        }
        Verdict::Pass(only)
    }

    pub fn snapshot(&self, now: Instant) -> Snapshot {
        let mut snap = Snapshot::default();
        for e in &self.eps {
            let mut s = e.stat.clone();
            s.name = e.name.clone();
            s.auto = e.auto;
            s.enabled = e.enabled;
            s.links = e.ports.iter().map(|&p| self.ports[p].name.clone()).collect();
            s.systems = e
                .heard
                .iter()
                .filter(|(_, h)| fresh(h.at, now, LEARN_TTL))
                .map(|(&(sysid, compid), h)| SystemStat {
                    sysid,
                    compid,
                    link: self.ports[h.port].name.clone(),
                    age: now.saturating_duration_since(h.at),
                    armed: e
                        .autopilots
                        .get(&sysid)
                        .filter(|(_, at)| compid == 1 && fresh(*at, now, ARMED_TTL))
                        .map(|(armed, _)| *armed),
                })
                .collect();
            s.systems.sort_by_key(|s| (s.sysid, s.compid));
            snap.endpoints.push(s);
        }
        for l in &self.legs {
            let mut s = l.stat.clone();
            s.from = self.eps[l.from].name.clone();
            s.to = self.eps[l.to].name.clone();
            s.auto = l.bus;
            s.enabled = l.enabled;
            s.msgs = l.msgs.iter().map(|(&id, &(pass, stop))| (id, pass, stop)).collect();
            s.msgs.sort_by_key(|&(id, pass, stop)| (std::cmp::Reverse(pass + stop), id));
            snap.legs.push(s);
        }
        for p in &self.passes {
            snap.passes.push(PassStat {
                name: p.name.clone(),
                enabled: p.enabled,
                forward: p.state(0, now),
                back: p.state(1, now),
                sent: p.sent,
                returned: p.returned,
            });
        }
        // one target hearing the same component from two endpoints sees two sequence counters as one sender
        for (t, target) in self.eps.iter().enumerate() {
            let sources: Vec<usize> = self
                .legs
                .iter()
                .filter(|l| l.to == t && l.enabled && self.eps[l.from].enabled)
                .map(|l| l.from)
                .collect();
            for (i, &a) in sources.iter().enumerate() {
                for &b in &sources[..i] {
                    let mut both: Vec<(u8, u8)> = self.eps[a]
                        .heard
                        .iter()
                        .filter(|(k, h)| {
                            fresh(h.at, now, ARMED_TTL)
                                && self.eps[b].heard.get(k).is_some_and(|o| fresh(o.at, now, ARMED_TTL))
                        })
                        .map(|(k, _)| *k)
                        .collect();
                    both.sort_unstable();
                    if let Some((sys, comp)) = both.first() {
                        snap.warnings.push(format!(
                            "{} receives system {sys} component {comp} from both {} and {}: to it they look like one sender",
                            target.name, self.eps[b].name, self.eps[a].name
                        ));
                    }
                }
            }
        }
        snap.warnings.sort();
        snap.warnings.dedup();
        snap
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::testutil::{command_long, heartbeat, heartbeat_armed, v2};

    struct Bench {
        core: Core,
        t0: Instant,
        now: Instant,
    }

    impl Bench {
        fn new(toml: &str) -> Bench {
            let config = Config::parse(toml).unwrap_or_else(|e| panic!("{e:#?}")).config;
            let now = Instant::now();
            Bench { core: Core::new(&config).unwrap(), t0: now, now }
        }

        fn port(&self, name: &str) -> usize {
            self.core.ports().iter().position(|p| p.name == name).unwrap_or_else(|| panic!("no port {name}"))
        }

        fn wait(&mut self, ms: u64) {
            self.now += Duration::from_millis(ms);
            self.core.tick(self.now);
        }

        /// Sends on a port; returns the names of the ports it went out on, sorted.
        fn send(&mut self, port: &str, data: &[u8]) -> Vec<String> {
            self.send_from(port, 0, data).into_iter().map(|(p, _)| p).collect()
        }

        fn send_from(&mut self, port: &str, peer: Peer, data: &[u8]) -> Vec<(String, Option<Peer>)> {
            let p = self.port(port);
            let out = self.core.ingest(p, peer, data, self.now);
            assert!(out.iter().all(|o| o.data == data), "frames go out unchanged");
            let mut to: Vec<_> = out.iter().map(|o| (self.core.ports()[o.port].name.clone(), o.peer)).collect();
            to.sort();
            to
        }

        fn leg(&self, from: &str, to: &str) -> LegStat {
            let s = self.core.snapshot(self.now);
            s.legs.into_iter().find(|l| l.from == from && l.to == to).unwrap()
        }
    }

    const ATTITUDE: u32 = 30;
    const ARM: u16 = 400;

    fn attitude(sys: u8) -> Vec<u8> {
        v2(0, sys, 1, ATTITUDE, &[1; 28])
    }

    /// The case that started this: two vehicle links with the same sysid, two ground stations with the same
    /// sysid, each pair kept apart.
    const FOUR: &str = r#"
routes = ["A <-> C", "A -> D", "B <-> D"]
[endpoints.A]
link = "udpin:0.0.0.0:14551"
[endpoints.B]
link = "udpin:0.0.0.0:14552"
[endpoints.C]
link = "udpout:127.0.0.1:14553"
[endpoints.D]
link = "udpout:127.0.0.1:14554"
"#;

    #[test]
    fn four_ports_with_shared_sysids_stay_apart() {
        let mut b = Bench::new(FOUR);
        // both vehicles are system 1, both ground stations are 255
        assert_eq!(b.send("A", &heartbeat(0, 1, 1, 2, 3)), ["C", "D"]);
        assert_eq!(b.send("B", &heartbeat(0, 1, 1, 2, 3)), ["D"]);
        assert_eq!(b.send("C", &heartbeat(0, 255, 190, 6, 8)), ["A"]);
        assert_eq!(b.send("D", &heartbeat(0, 255, 190, 6, 8)), ["B"]);
        assert_eq!(b.send("A", &attitude(1)), ["C", "D"]);
        assert_eq!(b.send("B", &attitude(1)), ["D"]);
        // a command to system 1 reaches only the vehicle its sender is routed to
        assert_eq!(b.send("C", &command_long(1, 255, 190, 1, 1, ARM)), ["A"]);
        assert_eq!(b.send("D", &command_long(1, 255, 190, 1, 1, ARM)), ["B"]);
        // an answer addressed to 255 goes to both stations A is routed to, and only D from B
        let ack = |sys| v2(3, sys, 1, 77, &[0x90, 0x01, 0, 0, 0, 0, 0, 0, 255, 190]);
        assert_eq!(b.send("A", &ack(1)), ["C", "D"]);
        assert_eq!(b.send("B", &ack(1)), ["D"]);
        assert_eq!(b.leg("A", "D").passed, 3);
    }

    #[test]
    fn warns_when_one_target_hears_a_component_twice() {
        let mut b = Bench::new(FOUR);
        b.send("A", &heartbeat(0, 1, 1, 2, 3));
        assert!(b.core.snapshot(b.now).warnings.is_empty());
        b.send("B", &heartbeat(0, 1, 1, 2, 3));
        let w = b.core.snapshot(b.now).warnings;
        assert_eq!(w, ["D receives system 1 component 1 from both A and B: to it they look like one sender"]);
    }

    #[test]
    fn a_one_way_leg_is_a_tap() {
        let mut b = Bench::new(FOUR);
        b.send("A", &heartbeat(0, 1, 1, 2, 3));
        b.send("C", &heartbeat(0, 255, 190, 6, 8));
        // addressed to 255, which sits on C and was never heard on D: the tap gets it anyway
        let to_gcs = v2(0, 1, 1, 77, &[0x90, 0x01, 0, 0, 0, 0, 0, 0, 255, 190]);
        assert_eq!(b.send("A", &to_gcs), ["C", "D"]);
        // and nothing D sends reaches A
        assert_eq!(
            b.send("D", &command_long(0, 255, 190, 1, 1, ARM)),
            ["B"],
            "B is unheard so far: goes everywhere D may"
        );
        assert_eq!(b.leg("D", "B").passed, 1);
    }

    const HUB: &str = r#"
routes = ["gcs <-> v1", "gcs <-> v2"]
[endpoints.gcs]
link = "udpin:0.0.0.0:14550"
[endpoints.v1]
link = "udpin:0.0.0.0:14551"
[endpoints.v2]
link = "udpin:0.0.0.0:14552"
"#;

    #[test]
    fn an_unknown_message_id_does_not_steal_a_route() {
        let mut b = Bench::new(HUB);
        b.send("v2", &heartbeat(0, 2, 1, 2, 3));
        // noise on v1 that reads as system 2's autopilot with an id nobody can check
        assert_eq!(b.send("v1", &v2(0, 2, 1, 60_000, &[1, 2, 3])), ["gcs"], "still forwarded");
        assert_eq!(b.send("gcs", &command_long(0, 255, 190, 2, 1, ARM)), ["v2"]);
    }

    #[test]
    fn targeted_frames_go_where_the_target_was_heard() {
        let mut b = Bench::new(HUB);
        // nobody has heard system 2 yet: a frame for it goes everywhere it may
        assert_eq!(b.send("gcs", &command_long(0, 255, 190, 2, 1, ARM)), ["v1", "v2"]);
        b.send("v1", &heartbeat(0, 1, 1, 2, 3));
        b.send("v2", &heartbeat(0, 2, 1, 2, 3));
        assert_eq!(b.send("gcs", &command_long(1, 255, 190, 2, 1, ARM)), ["v2"]);
        assert_eq!(b.send("gcs", &command_long(2, 255, 190, 1, 0, ARM)), ["v1"]);
        assert_eq!(b.send("gcs", &command_long(3, 255, 190, 0, 0, ARM)), ["v1", "v2"], "broadcast");
        // a component nobody has heard falls back to its system
        assert_eq!(b.send("gcs", &command_long(4, 255, 190, 2, 154, ARM)), ["v2"]);
        // a component heard on v1 only is not on v2, even though system 2's autopilot is
        b.send("v1", &heartbeat(0, 2, 154, 26, 8));
        assert_eq!(b.send("gcs", &command_long(5, 255, 190, 2, 154, ARM)), ["v1"]);
        assert_eq!(b.leg("gcs", "v2").elsewhere, 2);
        assert_eq!(b.leg("gcs", "v2").msgs, [(76, 4, 2)]);
    }

    #[test]
    fn what_was_learned_expires() {
        let mut b = Bench::new(HUB);
        b.send("v1", &heartbeat(0, 1, 1, 2, 3));
        b.send("v2", &heartbeat(0, 2, 1, 2, 3));
        b.wait(29_000);
        b.send("v1", &heartbeat(1, 1, 1, 2, 3));
        b.wait(2_000);
        // system 2 has been silent for 31 s: unknown again, so a frame for it goes everywhere
        assert_eq!(b.send("gcs", &command_long(0, 255, 190, 2, 1, ARM)), ["v1", "v2"]);
        assert_eq!(b.send("gcs", &command_long(1, 255, 190, 1, 1, ARM)), ["v1"]);
        let snap = b.core.snapshot(b.now);
        assert!(snap.endpoints[2].systems.is_empty());
    }

    #[test]
    fn many_peers_on_one_endpoint_share_its_routes() {
        let mut b = Bench::new(HUB);
        // two ground stations talk to the same listening port, with different sysids
        b.send_from("gcs", 7, &heartbeat(0, 255, 190, 6, 8));
        b.send_from("gcs", 8, &heartbeat(0, 254, 190, 6, 8));
        b.send("v1", &heartbeat(0, 1, 1, 2, 3));
        // telemetry goes to every peer; an answer for 254 goes only to the peer where 254 sits
        assert_eq!(b.send_from("v1", 0, &attitude(1)), [("gcs".to_string(), None)]);
        let ack = v2(0, 1, 1, 77, &[0x90, 0x01, 0, 0, 0, 0, 0, 0, 254, 190]);
        assert_eq!(b.send_from("v1", 0, &ack), [("gcs".to_string(), Some(8))]);
        // peers of one endpoint don't hear each other
        assert_eq!(b.send_from("gcs", 7, &command_long(0, 255, 190, 254, 0, ARM)), []);
        // each peer has its own sequence counter
        b.send_from("gcs", 7, &heartbeat(1, 255, 190, 6, 8));
        b.send_from("gcs", 8, &heartbeat(1, 254, 190, 6, 8));
        assert_eq!(b.core.snapshot(b.now).endpoints[0].lost, 0);
    }

    #[test]
    fn filters_run_in_then_leg_then_out() {
        let mut b = Bench::new(
            r#"
routes = ["fc <-> gcs", "fc -> log"]
[endpoints.fc]
link = "udpin:0.0.0.0:1"
block_msgs_in = ["VFR_HUD"]
[endpoints.gcs]
link = "udpout:127.0.0.1:2"
block_src_comp_out = [154]
[endpoints.log]
link = "udpout:127.0.0.1:3"
[[route]]
path = "fc -> log"
allow_msgs = ["HEARTBEAT", "ATTITUDE"]
[[route]]
path = "gcs -> fc"
allow_target_sys = [1]
block_msgs = ["PARAM_*"]
"#,
        );
        assert_eq!(b.send("fc", &v2(0, 1, 1, 74, &[1; 20])), [] as [&str; 0], "VFR_HUD stops at the In filter");
        assert_eq!(b.send("fc", &attitude(1)), ["gcs", "log"]);
        assert_eq!(b.send("fc", &v2(0, 1, 1, 1, &[1; 31])), ["gcs"], "SYS_STATUS isn't on the log leg's allow list");
        assert_eq!(b.send("fc", &heartbeat(0, 1, 154, 26, 8)), ["log"], "the gimbal stops at gcs's Out filter");
        assert_eq!(b.send("gcs", &command_long(0, 255, 190, 1, 1, ARM)), ["fc"]);
        assert_eq!(
            b.send("gcs", &command_long(1, 255, 190, 2, 1, ARM)),
            [] as [&str; 0],
            "only system 1 may be addressed"
        );
        assert_eq!(b.send("gcs", &command_long(2, 255, 190, 0, 0, ARM)), ["fc"], "broadcasts pass a target list");
        assert_eq!(b.send("gcs", &v2(0, 255, 190, 23, &[1; 23])), [] as [&str; 0], "PARAM_SET");
        let snap = b.core.snapshot(b.now);
        assert_eq!(snap.endpoints[0].filtered_in, 1);
        assert_eq!(b.leg("gcs", "fc").filtered, 2);
        assert_eq!(b.leg("fc", "gcs").filtered, 1);
    }

    #[test]
    fn disarmed_only_holds_until_the_autopilot_says_disarmed() {
        let mut b = Bench::new(
            r#"
routes = ["fc <-> tuner"]
[endpoints.fc]
link = "udpin:0.0.0.0:1"
[endpoints.tuner]
link = "udpout:127.0.0.1:2"
[[route]]
path = "tuner -> fc"
disarmed_only = ["PARAM_SET", "COMMAND_LONG"]
"#,
        );
        let param_set = v2(0, 255, 190, 23, &[1; 23]); // target system 1 at offset 4
        let cmd = command_long(0, 255, 190, 1, 1, 246);
        assert_eq!(b.send("tuner", &cmd), [] as [&str; 0], "state unknown counts as armed");
        b.send("fc", &heartbeat_armed(0, 1, 154, false));
        assert_eq!(b.send("tuner", &cmd), [] as [&str; 0], "only the autopilot's heartbeat counts");
        b.send("fc", &heartbeat_armed(0, 1, 1, false));
        assert_eq!(b.send("tuner", &cmd), ["fc"]);
        assert_eq!(b.send("tuner", &param_set), ["fc"]);
        assert_eq!(
            b.send("tuner", &command_long(1, 255, 190, 0, 0, 246)),
            ["fc"],
            "broadcast, every autopilot disarmed"
        );
        b.send("fc", &heartbeat_armed(1, 1, 1, true));
        assert_eq!(b.send("tuner", &cmd), [] as [&str; 0]);
        assert_eq!(b.send("tuner", &param_set), [] as [&str; 0]);
        assert_eq!(b.send("tuner", &heartbeat(0, 255, 190, 6, 8)), ["fc"], "heartbeats and unlisted messages pass");
        assert_eq!(b.send("tuner", &v2(0, 255, 190, 21, &[1, 1])), ["fc"]);
        b.send("fc", &heartbeat_armed(2, 1, 1, false));
        assert_eq!(b.send("tuner", &cmd), ["fc"]);
        b.wait(6_000);
        assert_eq!(b.send("tuner", &cmd), [] as [&str; 0], "a heartbeat older than 5 s says nothing");
        assert_eq!(b.leg("tuner", "fc").armed, 5);
    }

    #[test]
    fn disarmed_only_true_holds_everything_but_heartbeats() {
        let mut b = Bench::new(
            "routes = [\"fc <-> x\"]\n[endpoints.fc]\nlink = \"udpin:0.0.0.0:1\"\n[endpoints.x]\nlink = \"udpout:127.0.0.1:2\"\n[[route]]\npath = \"x -> fc\"\ndisarmed_only = true\n",
        );
        b.send("fc", &heartbeat_armed(0, 1, 1, true));
        b.send("fc", &heartbeat_armed(0, 2, 1, false));
        assert_eq!(b.send("x", &heartbeat(0, 255, 190, 6, 8)), ["fc"]);
        assert_eq!(b.send("x", &v2(0, 255, 190, 21, &[1, 1])), [] as [&str; 0]);
        assert_eq!(b.send("x", &v2(0, 255, 190, 21, &[2, 1])), ["fc"], "system 2 is disarmed");
        assert_eq!(b.send("x", &v2(0, 255, 190, 21, &[0, 0])), [] as [&str; 0], "broadcast while one vehicle is armed");
    }

    const BUS: &str = r#"
routes = ["fc -> tap"]
[endpoints.fc]
link = "serial:/dev/ttyACM0:115200"
mode = "auto"
[endpoints.gcs1]
link = "udpout:127.0.0.1:14550"
mode = "auto"
[endpoints.gcs2]
link = "tcpin:0.0.0.0:5760"
mode = "auto"
[endpoints.tap]
link = "udpout:127.0.0.1:14999"
"#;

    #[test]
    fn auto_endpoints_behave_like_mavlink_router() {
        let mut b = Bench::new(BUS);
        assert_eq!(b.send("fc", &heartbeat(0, 1, 1, 2, 3)), ["gcs1", "gcs2", "tap"]);
        assert_eq!(b.send("gcs1", &heartbeat(0, 255, 190, 6, 8)), ["fc", "gcs2"], "broadcast: everyone but the sender");
        assert_eq!(b.send("gcs2", &heartbeat(0, 254, 190, 6, 8)), ["fc", "gcs1"]);
        assert_eq!(b.send("gcs1", &command_long(0, 255, 190, 1, 1, ARM)), ["fc"], "targeted: only where system 1 is");
        let ack = v2(0, 1, 1, 77, &[0x90, 0x01, 0, 0, 0, 0, 0, 0, 255, 190]);
        assert_eq!(b.send("fc", &ack), ["gcs1", "tap"], "the tap is a written route and gets everything");
        let snap = b.core.snapshot(b.now);
        assert_eq!(snap.legs.iter().filter(|l| l.auto).count(), 6);
    }

    const GROUP: &str = r#"
routes = ["vehicle <-> gcs"]
[endpoints.radio]
link = "serial:COM5:57600"
[endpoints.starlink]
link = "udpin:0.0.0.0:14551"
[endpoints.vehicle]
group = ["radio", "starlink"]
[endpoints.gcs]
link = "udpout:127.0.0.1:14550"
"#;

    #[test]
    fn failover_group_uses_one_link_and_fails_back_with_a_delay() {
        let mut b = Bench::new(GROUP);
        let cmd = command_long(0, 255, 190, 1, 1, ARM);
        assert_eq!(b.send("gcs", &cmd), ["radio"], "nothing heard yet: the preferred link");
        // only starlink is up
        assert_eq!(b.send("starlink", &heartbeat(0, 1, 1, 2, 3)), ["gcs"]);
        assert_eq!(b.core.take_events(), [Event::Active { group: "vehicle".into(), link: "starlink".into() }]);
        assert_eq!(b.send("gcs", &cmd), ["starlink"]);
        // the radio comes back: it must hold for 3 s before it takes over
        for i in 0..5u8 {
            b.wait(500);
            assert_eq!(b.send("radio", &heartbeat(i, 1, 1, 2, 3)), [] as [&str; 0], "standby link is not forwarded");
            assert_eq!(b.send("starlink", &heartbeat(i + 1, 1, 1, 2, 3)), ["gcs"]);
        }
        assert!(b.core.take_events().is_empty());
        b.wait(1_000);
        assert_eq!(b.send("radio", &heartbeat(9, 1, 1, 2, 3)), ["gcs"]);
        assert_eq!(b.core.take_events(), [Event::Active { group: "vehicle".into(), link: "radio".into() }]);
        assert_eq!(b.send("starlink", &heartbeat(9, 1, 1, 2, 3)), [] as [&str; 0]);
        assert_eq!(b.send("gcs", &cmd), ["radio"]);
        // the radio dies: starlink, still alive, takes over as soon as the radio counts as dead
        for i in 0..5u8 {
            b.wait(500);
            b.send("starlink", &heartbeat(20 + i, 1, 1, 2, 3));
        }
        assert_eq!(b.send("gcs", &cmd), ["starlink"]);
        let snap = b.core.snapshot(b.now);
        assert_eq!(snap.endpoints[0].name, "vehicle");
        assert_eq!(snap.endpoints[0].active.as_deref(), Some("starlink"));
        assert_eq!(snap.endpoints[0].links, ["radio", "starlink"]);
        assert!(snap.endpoints[0].redundant >= 6);
    }

    #[test]
    fn a_flapping_link_never_gets_its_three_seconds() {
        let mut b = Bench::new(GROUP);
        b.send("starlink", &heartbeat(0, 1, 1, 2, 3));
        for i in 0..6u8 {
            // radio: one frame, then silent for 2.5 s, again and again
            b.send("radio", &heartbeat(i, 1, 1, 2, 3));
            for k in 0..5u8 {
                b.wait(500);
                b.send("starlink", &heartbeat(i * 5 + k + 1, 1, 1, 2, 3));
            }
        }
        b.core.take_events();
        assert_eq!(b.send("gcs", &command_long(0, 255, 190, 1, 1, ARM)), ["starlink"]);
    }

    #[test]
    fn dedup_group_forwards_each_frame_once() {
        let mut b = Bench::new(&GROUP.replace("\"starlink\"]", "\"starlink\"]\ngroup_mode = \"dedup\""));
        let hb = |seq| heartbeat(seq, 1, 1, 2, 3);
        assert_eq!(b.send("radio", &hb(0)), ["gcs"]);
        assert_eq!(b.send("starlink", &hb(0)), [] as [&str; 0], "second copy");
        assert_eq!(b.send("starlink", &hb(1)), ["gcs"], "whichever link is first");
        assert_eq!(b.send("radio", &hb(1)), [] as [&str; 0]);
        assert_eq!(b.send("radio", &hb(2)), ["gcs"]);
        assert_eq!(b.send("radio", &hb(2)), ["gcs"], "the same link sending a frame twice is not a copy");
        b.wait(1_500);
        assert_eq!(b.send("starlink", &hb(2)), ["gcs"], "seq wrapped around after the window: a new frame");
        assert_eq!(b.send("gcs", &command_long(0, 255, 190, 1, 1, ARM)), ["radio", "starlink"]);
        let e = &b.core.snapshot(b.now).endpoints[0];
        assert_eq!((e.redundant, e.lost), (2, 0));
    }

    #[test]
    fn unknown_message_ids_do_not_keep_a_failover_link_alive() {
        let mut b = Bench::new(GROUP);
        let cmd = command_long(0, 255, 190, 1, 1, ARM);
        b.send("radio", &heartbeat(0, 1, 1, 2, 3));
        b.send("starlink", &heartbeat(0, 1, 1, 2, 3));
        b.core.take_events();
        assert_eq!(b.send("gcs", &cmd), ["radio"]);
        // the radio only hisses now: noise reads as ids nobody can check, starlink stays up
        for i in 0..5u8 {
            b.wait(500);
            b.send("radio", &v2(i, 9, 9, 60_000 + i as u32, &[1, 2, 3]));
            b.send("starlink", &heartbeat(i + 1, 1, 1, 2, 3));
        }
        assert_eq!(b.send("gcs", &cmd), ["starlink"], "the radio counts as dead");
    }

    #[test]
    fn counts_lost_sequence_numbers_and_bad_crcs() {
        let mut b = Bench::new(HUB);
        b.send("v1", &heartbeat(250, 1, 1, 2, 3));
        b.send("v1", &heartbeat(251, 1, 1, 2, 3));
        b.send("v1", &heartbeat(2, 1, 1, 2, 3)); // 252..=255, 0, 1 lost
        let mut bad = heartbeat(3, 1, 1, 2, 3);
        bad[12] ^= 0xFF;
        assert_eq!(b.send("v1", &bad), [] as [&str; 0]);
        let unknown = v2(4, 1, 1, 60_000, &[1, 2, 3]);
        assert_eq!(b.send("v1", &unknown), ["gcs"], "a message outside the dialect still passes");
        b.send("v1", &heartbeat(5, 1, 1, 2, 3)); // 3 and 4 lost: the unknown frame says nothing about its sequence
        let e = &b.core.snapshot(b.now).endpoints[1];
        assert_eq!((e.lost, e.bad_crc, e.frames_in), (8, 1, 6));
    }

    #[test]
    fn several_frames_in_one_datagram_are_routed_one_by_one() {
        let mut b = Bench::new(HUB);
        b.send("v1", &heartbeat(0, 1, 1, 2, 3));
        b.send("v2", &heartbeat(0, 2, 1, 2, 3));
        let data = [command_long(0, 255, 190, 1, 1, ARM), command_long(1, 255, 190, 2, 1, ARM)].concat();
        let out = b.core.ingest(b.port("gcs"), 0, &data, b.now);
        let ports: Vec<&str> = out.iter().map(|o| b.core.ports()[o.port].name.as_str()).collect();
        assert_eq!(ports, ["v1", "v2"]);
        assert_eq!(out[0].data.len() + out[1].data.len(), data.len());
    }

    #[test]
    fn disabled_legs_and_endpoints_carry_nothing() {
        let off_leg = format!("{HUB}[[route]]\npath = \"gcs -> v2\"\nenabled = false\n");
        let mut b = Bench::new(&off_leg);
        assert_eq!(b.send("gcs", &heartbeat(0, 255, 190, 6, 8)), ["v1"]);
        assert_eq!(b.send("v2", &heartbeat(0, 2, 1, 2, 3)), ["gcs"]);
        let mut b = Bench::new(
            &HUB.replace("link = \"udpin:0.0.0.0:14552\"", "link = \"udpin:0.0.0.0:14552\"\nenabled = false"),
        );
        assert_eq!(b.send("gcs", &heartbeat(0, 255, 190, 6, 8)), ["v1"]);
        assert_eq!(b.send("v2", &heartbeat(0, 2, 1, 2, 3)), [] as [&str; 0]);
    }

    #[test]
    fn a_new_config_keeps_what_was_learned() {
        let mut b = Bench::new(HUB);
        b.send("v1", &heartbeat(0, 1, 1, 2, 3));
        b.send("v2", &heartbeat(0, 2, 1, 2, 3));
        b.send("gcs", &heartbeat(0, 255, 190, 6, 8));
        let config = Config::parse(&format!("{HUB}[endpoints.extra]\nlink = \"udpout:127.0.0.1:9\"\n")).unwrap().config;
        let mut next = Core::new(&config).unwrap();
        next.adopt(std::mem::replace(&mut b.core, Core::new(&Config::default()).unwrap()));
        b.core = next;
        assert_eq!(b.send("gcs", &command_long(0, 255, 190, 2, 1, ARM)), ["v2"]);
        assert_eq!(b.leg("gcs", "v1").passed, 1);
        assert!(b.now >= b.t0);
    }

    #[test]
    fn a_broadcast_is_held_while_any_autopilot_has_gone_quiet() {
        let mut b = Bench::new(
            "routes = [\"fc <-> x\"]\n[endpoints.fc]\nlink = \"udpin:0.0.0.0:1\"\n[endpoints.x]\nlink = \"udpout:127.0.0.1:2\"\n[[route]]\npath = \"x -> fc\"\ndisarmed_only = true\n",
        );
        b.send("fc", &heartbeat_armed(0, 2, 1, true));
        b.wait(6_000);
        b.send("fc", &heartbeat_armed(0, 1, 1, false));
        let broadcast = v2(0, 255, 190, 21, &[0, 0]);
        assert_eq!(b.send("x", &broadcast), [] as [&str; 0], "system 2 was armed when last heard");
        assert_eq!(b.send("x", &v2(0, 255, 190, 21, &[1, 1])), ["fc"], "system 1 alone is known to be disarmed");
        b.wait(25_000);
        b.send("fc", &heartbeat_armed(1, 1, 1, false));
        assert_eq!(b.send("x", &broadcast), ["fc"], "system 2 is gone for good");
    }

    #[test]
    fn a_companion_can_reach_its_own_autopilot_before_it_is_heard() {
        let mut b = Bench::new(HUB);
        // the sender is system 1 itself (component 191); nobody else of system 1 has spoken
        let cmd = v2(0, 1, 191, 76, &{
            let mut p = [0u8; 33];
            p[30] = 1;
            p[31] = 1;
            p[32] = 1;
            p
        });
        assert_eq!(b.send("gcs", &cmd), ["v1", "v2"]);
    }

    #[test]
    fn an_addressed_frame_into_a_group_goes_to_one_far_end() {
        let mut b = Bench::new(&GROUP.replace("\"starlink\"]", "\"starlink\"]\ngroup_mode = \"dedup\""));
        b.send_from("starlink", 4, &heartbeat(0, 1, 1, 2, 3));
        b.send_from("starlink", 5, &heartbeat(0, 2, 1, 2, 3));
        let to = b.send_from("gcs", 0, &command_long(0, 255, 190, 2, 1, ARM));
        assert_eq!(to, [("radio".to_string(), None), ("starlink".to_string(), Some(5))]);
    }

    #[test]
    fn made_up_message_ids_are_counted_together_and_old_counters_go() {
        let mut b = Bench::new(HUB);
        for id in 60_000..60_050 {
            b.send_from("v1", id as Peer, &v2(0, 1, 1, id, &[1]));
        }
        assert_eq!(b.leg("v1", "gcs").msgs, [(UNKNOWN_MSG, 50, 0)]);
        assert!(b.core.eps[1].seq.is_empty(), "ids nobody can check keep no sequence counters");
        assert!(b.core.eps[1].heard.is_empty(), "nor teach a route");
        b.wait(31_000);
        assert!(b.core.eps[1].seq.is_empty() && b.core.eps[1].heard.is_empty());
    }

    #[test]
    fn a_reopened_link_forgets_its_far_ends() {
        let mut b = Bench::new(HUB);
        b.send_from("gcs", 1, &heartbeat(0, 255, 190, 6, 8));
        b.send("v1", &heartbeat(0, 1, 1, 2, 3));
        let moved = Config::parse(&HUB.replace("14550", "14560")).unwrap().config;
        let mut next = Core::new(&moved).unwrap();
        next.adopt(std::mem::replace(&mut b.core, Core::new(&Config::default()).unwrap()));
        b.core = next;
        // 255 was far end 1 of the old socket; on the new one nobody is known yet
        let ack = v2(0, 1, 1, 77, &[0x90, 0x01, 0, 0, 0, 0, 0, 0, 255, 190]);
        assert_eq!(b.send_from("v1", 0, &ack), [("gcs".to_string(), None)]);
        assert_eq!(
            b.send("gcs", &command_long(0, 255, 190, 1, 1, ARM)),
            ["v1"],
            "v1 did not change and is still known"
        );
    }

    const VIA: &str = r#"
routes = ["A <-> C"]
[endpoints.A]
link = "udpin:0.0.0.0:1"
[endpoints.C]
link = "udpout:127.0.0.1:2"
[endpoints.f]
passthrough = { a = "udpout:127.0.0.1:7", b = "udpin:127.0.0.1:8" }
[endpoints.g]
passthrough = { a = "udpout:127.0.0.1:17", b = "udpin:127.0.0.1:18" }
[[route]]
path = "A <-> C"
via = ["f"]
"#;

    impl Bench {
        /// Lets time pass in probe-sized steps; the named passthrough programs hand every probe back.
        fn pump(&mut self, ms: u64, working: &[&str]) {
            for _ in 0..ms / 250 {
                self.now += Duration::from_millis(250);
                for probe in self.core.tick(self.now) {
                    let (name, side) = self.core.ports()[probe.port].name.split_once(':').unwrap();
                    if working.contains(&name) {
                        let exit = self.port(&format!("{name}:{}", if side == "a" { "b" } else { "a" }));
                        let out = self.core.ingest(exit, 0, &probe.data, self.now);
                        assert!(out.is_empty(), "a probe never leaves the passthrough");
                    }
                }
            }
        }
    }

    #[test]
    fn frames_cross_a_working_passthrough_both_ways() {
        let mut b = Bench::new(VIA);
        b.pump(1_500, &["f"]);
        let hb = heartbeat(0, 1, 1, 2, 3);
        assert_eq!(b.send("A", &hb), ["f:a"], "in at side a");
        assert_eq!(b.send("f:b", &hb), ["C"], "out at side b, on to the target");
        let cmd = command_long(0, 255, 190, 1, 1, ARM);
        assert_eq!(b.send("C", &cmd), ["f:b"]);
        assert_eq!(b.send("f:a", &cmd), ["A"]);
        let leg = b.leg("A", "C");
        assert_eq!((leg.via_in, leg.passed, leg.bypassed), (1, 1, 0));
        let snap = b.core.snapshot(b.now);
        assert_eq!((snap.passes[0].forward, snap.passes[0].back), (PassState::Through, PassState::Through));
        assert_eq!((snap.passes[0].sent, snap.passes[0].returned), (2, 2));
        assert_eq!(snap.passes[1].forward, PassState::Unused);
        assert!(snap.endpoints.iter().all(|e| e.systems.len() == 1), "nothing is learned from a passthrough's sides");
        // a PING with the probe's identity never leaves, whatever its number: one that came back twice or late
        let ping = v2(0, PROBE_SYS, PROBE_COMP, 4, &[9, 9, 9, 9, 9, 9, 9, 9, 0, 0, 0, 0, 0, 0]);
        assert_eq!(b.send("f:b", &ping), [] as [&str; 0]);
        assert_eq!(b.send("f:a", &ping), [] as [&str; 0]);
    }

    #[test]
    fn a_stalled_passthrough_is_skipped_until_it_has_worked_for_a_second() {
        let mut b = Bench::new(VIA);
        let hb = heartbeat(0, 1, 1, 2, 3);
        assert_eq!(b.send("A", &hb), ["C"], "not yet known to work: skipped");
        b.pump(750, &["f"]);
        assert_eq!(b.send("A", &hb), ["C"], "probes came back, but not for a second yet");
        b.pump(500, &["f"]);
        assert_eq!(b.send("A", &hb), ["f:a"]);
        b.pump(500, &[]);
        assert_eq!(b.send("A", &hb), ["C"], "no probe for 500 ms");
        assert_eq!(b.send("f:b", &hb), [] as [&str; 0], "what it still gives back is dropped, not sent twice");
        b.pump(500, &["f"]);
        assert_eq!(b.send("A", &hb), ["C"]);
        b.pump(750, &["f"]);
        assert_eq!(b.send("A", &hb), ["f:a"]);
        assert_eq!(b.leg("A", "C").bypassed, 4);
        let events: Vec<Event> =
            b.core.take_events().into_iter().filter(|e| matches!(e, Event::Pass { back: false, .. })).collect();
        let states: Vec<PassState> = events
            .iter()
            .map(|e| match e {
                Event::Pass { state, .. } => *state,
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(states, [PassState::Bypassed, PassState::Through, PassState::Bypassed, PassState::Through]);
    }

    #[test]
    fn on_fail_block_carries_nothing_while_the_program_is_down() {
        let mut b = Bench::new(&VIA.replace("\"udpin:127.0.0.1:8\" }", "\"udpin:127.0.0.1:8\" }\non_fail = \"block\""));
        let hb = heartbeat(0, 1, 1, 2, 3);
        assert_eq!(b.send("A", &hb), [] as [&str; 0]);
        b.pump(1_500, &["f"]);
        assert_eq!(b.send("A", &hb), ["f:a"]);
        b.pump(750, &[]);
        assert_eq!(b.send("A", &hb), [] as [&str; 0]);
        assert_eq!(b.send("C", &heartbeat(0, 255, 190, 6, 8)), [] as [&str; 0]);
        assert_eq!((b.leg("A", "C").blocked, b.leg("C", "A").blocked), (2, 1));
        assert_eq!(b.core.snapshot(b.now).passes[0].forward, PassState::Blocked);
    }

    #[test]
    fn a_chain_is_crossed_in_order_and_backwards_on_the_way_back() {
        let mut b = Bench::new(&VIA.replace("via = [\"f\"]", "via = [\"f\", \"g\"]"));
        b.pump(1_500, &["f", "g"]);
        let hb = heartbeat(0, 1, 1, 2, 3);
        assert_eq!(b.send("A", &hb), ["f:a"]);
        assert_eq!(b.send("f:b", &hb), ["g:a"]);
        assert_eq!(b.send("g:b", &hb), ["C"]);
        let cmd = command_long(0, 255, 190, 1, 1, ARM);
        assert_eq!(b.send("C", &cmd), ["g:b"]);
        assert_eq!(b.send("g:a", &cmd), ["f:b"]);
        assert_eq!(b.send("f:a", &cmd), ["A"]);
        // g stops: frames leave f and go straight to the target
        b.pump(750, &["f"]);
        assert_eq!(b.send("A", &hb), ["f:a"]);
        assert_eq!(b.send("f:b", &hb), ["C"]);
        assert_eq!(b.send("C", &cmd), ["f:b"]);
    }

    #[test]
    fn what_a_program_gives_back_is_judged_again() {
        let mut b = Bench::new(&format!("{VIA}[[route]]\npath = \"C -> A\"\ndisarmed_only = [\"COMMAND_LONG\"]\n"));
        b.pump(1_500, &["f"]);
        b.send("A", &heartbeat_armed(0, 1, 1, false));
        let cmd = command_long(0, 255, 190, 1, 1, ARM);
        assert_eq!(b.send("C", &cmd), ["f:b"], "disarmed when it went in");
        b.send("A", &heartbeat_armed(1, 1, 1, true));
        assert_eq!(b.send("f:a", &cmd), [] as [&str; 0], "armed by the time it came out");
        assert_eq!(b.leg("C", "A").armed, 1);
        assert_eq!(b.send("C", &cmd), [] as [&str; 0], "and now it doesn't go in at all");
    }

    #[test]
    fn a_config_change_keeps_a_working_passthrough_working() {
        let blocking = VIA.replace("\"udpin:127.0.0.1:8\" }", "\"udpin:127.0.0.1:8\" }\non_fail = \"block\"");
        let mut b = Bench::new(&blocking);
        b.pump(1_500, &["f"]);
        let hb = heartbeat(0, 1, 1, 2, 3);
        assert_eq!(b.send("A", &hb), ["f:a"]);
        let mut next = Core::new(
            &Config::parse(&format!("{blocking}[endpoints.x]\nlink = \"udpout:127.0.0.1:99\"\n")).unwrap().config,
        )
        .unwrap();
        next.adopt(std::mem::replace(&mut b.core, Core::new(&Config::default()).unwrap()));
        b.core = next;
        assert_eq!(b.send("A", &hb), ["f:a"], "still through the program right after the change");
        assert_eq!(b.core.snapshot(b.now).passes[0].sent, 2);
        // moved to another address, it is a program not yet known to work
        let mut moved =
            Core::new(&Config::parse(&blocking.replace("127.0.0.1:7", "127.0.0.1:77")).unwrap().config).unwrap();
        moved.adopt(std::mem::replace(&mut b.core, Core::new(&Config::default()).unwrap()));
        b.core = moved;
        assert_eq!(b.send("A", &hb), [] as [&str; 0]);
    }

    #[test]
    fn nothing_comes_out_of_a_program_onto_a_disabled_route() {
        let hb = heartbeat(0, 1, 1, 2, 3);
        for off in ["[[route]]\npath = \"A -> C\"\nenabled = false\n", "[endpoints.C]\nenabled = false\n"] {
            let mut b = Bench::new(VIA);
            b.pump(1_500, &["f"]);
            let text =
                if off.starts_with("[endpoints") { VIA.replace("[endpoints.C]\n", off) } else { format!("{VIA}{off}") };
            let mut next = Core::new(&Config::parse(&text).unwrap().config).unwrap();
            next.adopt(std::mem::replace(&mut b.core, Core::new(&Config::default()).unwrap()));
            b.core = next;
            assert_eq!(b.send("f:b", &hb), [] as [&str; 0], "{off}");
        }
    }
}
