//! A made-up station for renders and tests: a vehicle on two radios, two ground stations, a logger and a
//! program on the main route. No service is involved.

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use charon::{
    Snapshot,
    core::{EndpointStat, LegStat, PassStat, PassState, SystemStat},
    link,
    router::{LinkStat, TlogStat},
};
use charon_service::{Status, proto::Found};

use crate::model::App;

pub const CONFIG: &str = r#"routes = ["fc <-> gcs", "fc <-> planner", "fc -> logger"]

[endpoints.radio]
link = "serial:COM5:57600"
[endpoints.lte]
link = "udpin:0.0.0.0:14560"
[endpoints.fc]
group = ["radio", "lte"]
[endpoints.gcs]
link = "udpout:127.0.0.1:14550"
[endpoints.planner]
link = "tcpin:0.0.0.0:5760"
[endpoints.logger]
link = "udpout:127.0.0.1:14570"
tlog = true
[endpoints.spare]
link = "udpin:0.0.0.0:14580"
enabled = false
[endpoints.guard]
passthrough = { a = "udpout:127.0.0.1:14601", b = "udpin:127.0.0.1:14602" }

[[route]]
path = "fc <-> gcs"
via = ["guard"]
[[route]]
path = "planner -> fc"
disarmed_only = ["PARAM_SET", "MISSION_ITEM_INT"]
block_src_sys = [42]
[[route]]
path = "fc -> logger"
block_msgs = ["RC_CHANNELS_RAW", "SERVO_OUTPUT_RAW"]
"#;

pub fn status() -> Status {
    let endpoint = |name: &str, links: &[&str], frames_in: u64, frames_out: u64| EndpointStat {
        name: name.into(),
        enabled: name != "spare",
        links: links.iter().map(|l| l.to_string()).collect(),
        frames_in,
        frames_out,
        bytes_in: frames_in * 38,
        bytes_out: frames_out * 38,
        ..EndpointStat::default()
    };
    let system = |sysid, compid, link: &str, ms, armed| SystemStat {
        sysid,
        compid,
        link: link.into(),
        age: Duration::from_millis(ms),
        armed,
    };
    let mut fc = endpoint("fc", &["radio", "lte"], 184_220, 2_931);
    fc.active = Some("radio".into());
    fc.lost = 37;
    fc.redundant = 61_502;
    fc.systems = vec![
        system(1, 1, "radio", 180, Some(true)),
        system(1, 154, "radio", 420, None),
        system(1, 191, "lte", 900, None),
    ];
    let mut gcs = endpoint("gcs", &["gcs"], 1_840, 184_101);
    gcs.systems = vec![system(255, 190, "gcs", 310, None)];
    let mut planner = endpoint("planner", &["planner"], 1_091, 184_220);
    planner.systems = vec![system(254, 190, "planner", 640, None)];
    let leg = |from: &str, to: &str, passed, msgs: &[(u32, u64, u64)]| LegStat {
        from: from.into(),
        to: to.into(),
        enabled: true,
        passed,
        msgs: msgs.to_vec(),
        ..LegStat::default()
    };
    let down =
        [(30, 46_012, 0), (33, 46_010, 0), (74, 23_004, 0), (1, 9_210, 0), (24, 9_204, 0), (0, 1_842, 0), (253, 61, 0)];
    let mut to_gcs = leg("fc", "gcs", 184_101, &down);
    to_gcs.via_in = 184_101;
    to_gcs.bypassed = 119;
    let mut from_gcs = leg("gcs", "fc", 1_840, &[(0, 1_802, 0), (76, 31, 0), (66, 7, 0)]);
    from_gcs.via_in = 1_840;
    let mut from_planner = leg("planner", "fc", 1_079, &[(0, 1_066, 0), (23, 0, 9), (21, 13, 0), (39, 0, 3)]);
    from_planner.armed = 12;
    let mut to_logger =
        leg("fc", "logger", 161_208, &[(30, 46_012, 0), (33, 46_010, 0), (35, 0, 11_506), (36, 0, 11_506)]);
    to_logger.filtered = 23_012;
    let link_stat = |name: &str, addr: &str, state| LinkStat {
        name: name.into(),
        addr: addr.parse().unwrap(),
        state,
        dropped: 0,
        skipped: 0,
    };
    let snapshot = Snapshot {
        endpoints: vec![
            fc,
            gcs,
            planner,
            endpoint("logger", &["logger"], 0, 161_208),
            endpoint("spare", &["spare"], 0, 0),
        ],
        legs: vec![to_gcs, from_gcs, leg("fc", "planner", 184_220, &down), from_planner, to_logger],
        passes: vec![PassStat {
            name: "guard".into(),
            enabled: true,
            forward: PassState::Through,
            back: PassState::Through,
            sent: 185_941,
            returned: 185_822,
        }],
        links: vec![
            link_stat("radio", "serial:COM5:57600", Some(link::State::Connected)),
            link_stat("lte", "udpin:0.0.0.0:14560", Some(link::State::Listening { peers: 1 })),
            link_stat("gcs", "udpout:127.0.0.1:14550", Some(link::State::Connected)),
            link_stat("planner", "tcpin:0.0.0.0:5760", Some(link::State::Listening { peers: 1 })),
            link_stat("logger", "udpout:127.0.0.1:14570", Some(link::State::Connected)),
            link_stat("spare", "udpin:0.0.0.0:14580", None),
            link_stat("guard:a", "udpout:127.0.0.1:14601", Some(link::State::Connected)),
            link_stat("guard:b", "udpin:127.0.0.1:14602", Some(link::State::Listening { peers: 1 })),
        ],
        tlogs: vec![TlogStat {
            endpoint: "logger".into(),
            path: "logger-20261211-072000.tlog".into(),
            bytes: 7_415_568,
        }],
        tlog_dropped: 0,
        warnings: Vec::new(),
    };
    Status {
        version: env!("CARGO_PKG_VERSION").into(),
        config_path: PathBuf::from("charon.toml"),
        file_errors: Vec::new(),
        warnings: Vec::new(),
        snapshot,
        discovering: true,
    }
}

pub fn found() -> Vec<Found> {
    vec![
        Found {
            link: "udpin:0.0.0.0:14550".into(),
            from: Some("192.168.1.20:51234".into()),
            systems: vec![(2, 1), (2, 191)],
            frames: 4_812,
            last_heard_secs: Some(0),
        },
        Found {
            link: "udpin:0.0.0.0:14551".into(),
            from: Some("127.0.0.1:60112".into()),
            systems: vec![(7, 1)],
            frames: 96,
            last_heard_secs: Some(431),
        },
        Found { link: "serial:COM7:57600".into(), from: None, systems: Vec::new(), frames: 0, last_heard_secs: None },
    ]
}

/// The sample station on screen, with rates as after a second of traffic.
pub fn app() -> App {
    let mut app = App::default();
    let now = Instant::now();
    let mut before = status();
    for (e, per_sec) in before.snapshot.endpoints.iter_mut().zip([(212, 3), (2, 105), (1, 106), (0, 93), (0, 0)]) {
        e.frames_in = e.frames_in.saturating_sub(per_sec.0);
        e.frames_out = e.frames_out.saturating_sub(per_sec.1);
    }
    app.update(before, CONFIG.into(), found(), Vec::new(), now);
    app.update(status(), CONFIG.into(), found(), Vec::new(), now + Duration::from_secs(1));
    app
}
