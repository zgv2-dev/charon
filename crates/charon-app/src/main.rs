//! The `charon` command: `check` a file, `run` the service (or a file, or flags, with no service), and `ctl` to
//! talk to a running service.

mod ctl;

use std::{process::ExitCode, time::Duration};

use charon::{
    Config, Router, Snapshot,
    config::{Gate, Issue, Kind, LegCfg, Loaded},
    link::State,
};

const USAGE: &str = "\
charon, a MAVLink router

  charon run                     run the service: it owns charon.toml in Charon's folder and answers ctl
  charon ctl COMMAND             talk to the running service (charon ctl help lists the commands)
  charon tui                     the running service on one terminal screen

  charon check FILE              read a config and report every problem with its line
  charon run FILE [--stats [N]]  no service: route this file in the foreground until Ctrl+C
  charon run --endpoint NAME=ADDRESS ... --route \"A <-> C\" ... [--stats [N]]
                                 the same without a file

  --stats [N]   print counters every N seconds (5 if N is left out)

addresses: udpin:0.0.0.0:14551  udpout:127.0.0.1:14550  tcp:host:5760  tcpin:0.0.0.0:5760  serial:COM5:57600
routes:    \"A -> C\" is one way, \"A <-> C\" both ways";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("check") => check(&args[1..]),
        Some("run") if args.len() == 1 => service(),
        Some("run") => run(&args[1..]),
        Some("ctl") => ctl::main(&args[1..]),
        Some("tui") => {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
            match runtime.block_on(charon_tui::run(&charon::platform::data_dir())) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("{e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("--version" | "-V") => {
            println!("charon {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn usage(problem: &str) -> ExitCode {
    eprintln!("{problem}\n\n{USAGE}");
    ExitCode::from(2)
}

fn logging() {
    tracing_subscriber::fmt()
        .with_target(false)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_writer(std::io::stderr)
        .init();
}

/// The service, in the foreground of whatever started it (a terminal, systemd, a login item).
fn service() -> ExitCode {
    logging();
    let dir = charon::platform::data_dir();
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("charon: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(charon_service::server::run(&dir, async {
        let _ = tokio::signal::ctrl_c().await;
    }));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("charon: {e}");
            ExitCode::FAILURE
        }
    }
}

fn load(file: &str) -> Result<Loaded, ExitCode> {
    let text = std::fs::read_to_string(file).map_err(|e| {
        eprintln!("{file}: {e}");
        ExitCode::FAILURE
    })?;
    Config::parse(&text).map_err(|errors| report(file, &errors))
}

fn report(source: &str, errors: &[Issue]) -> ExitCode {
    for e in errors {
        eprintln!("{source}: {e}");
    }
    eprintln!("{} problem{}; nothing was started", errors.len(), if errors.len() == 1 { "" } else { "s" });
    ExitCode::FAILURE
}

fn check(args: &[String]) -> ExitCode {
    let [file] = args else { return usage("check takes one file") };
    let loaded = match load(file) {
        Ok(l) => l,
        Err(code) => return code,
    };
    print!("{}", describe(&loaded.config));
    for w in &loaded.warnings {
        println!("warning, {w}");
    }
    println!("{file}: ok");
    ExitCode::SUCCESS
}

/// The config as Charon understood it, so a person can see that it matches what they meant.
pub fn describe(config: &Config) -> String {
    let mut out = String::from("endpoints\n");
    let width = config.endpoints.iter().map(|e| e.name.chars().count()).max().unwrap_or(0);
    for e in &config.endpoints {
        let what = match &e.kind {
            Kind::Link(addr) => match config.group_of(&e.name) {
                Some(g) => format!("{addr}  (in group {})", g.name),
                None => addr.to_string(),
            },
            Kind::Group { members, mode } => format!("group, {mode:?}: {}", members.join(", ")).to_lowercase(),
            Kind::Passthrough { a, b, on_fail } => {
                format!("passthrough a {a}, b {b}, on fail {on_fail:?}").to_lowercase()
            }
        };
        let mut notes = Vec::new();
        if e.auto {
            notes.push("auto");
        }
        if !e.enabled {
            notes.push("disabled");
        }
        if !e.filter_in.is_empty() {
            notes.push("in filter");
        }
        if !e.filter_out.is_empty() {
            notes.push("out filter");
        }
        let notes = if notes.is_empty() { String::new() } else { format!("  [{}]", notes.join(", ")) };
        out += &format!("  {:width$}  {what}{notes}\n", e.name);
    }
    out += "routes\n";
    if config.legs.is_empty() {
        out += "  none\n";
    }
    for (i, l) in config.legs.iter().enumerate() {
        // both directions on one line when nothing sets them apart
        let back = config.legs.iter().position(|b| b.from == l.to && b.to == l.from);
        match back.filter(|&b| leg_notes(&config.legs[b]) == leg_notes(l)) {
            Some(b) if b < i => {}
            Some(_) => out += &format!("  {} <-> {}{}\n", l.from, l.to, leg_notes(l)),
            None => out += &format!("  {} -> {}{}\n", l.from, l.to, leg_notes(l)),
        }
    }
    let autos: Vec<&str> = config.endpoints.iter().filter(|e| e.auto).map(|e| e.name.as_str()).collect();
    if autos.len() > 1 {
        out += &format!("  auto, by target: {}\n", autos.join(", "));
    }
    out
}

fn leg_notes(l: &LegCfg) -> String {
    let mut notes = Vec::new();
    if !l.enabled {
        notes.push("disabled".to_string());
    }
    if !l.two_way {
        notes.push("one way".to_string());
    }
    let f = &l.filter;
    if let Some(a) = &f.allow_msgs {
        notes.push(format!("allows {} message{}", a.len(), if a.len() == 1 { "" } else { "s" }));
    }
    if !f.block_msgs.is_empty() {
        notes.push(format!("blocks {} message{}", f.block_msgs.len(), if f.block_msgs.len() == 1 { "" } else { "s" }));
    }
    if f.allow_src_sys.is_some() || !f.block_src_sys.is_empty() {
        notes.push("source system filter".into());
    }
    if f.allow_src_comp.is_some() || !f.block_src_comp.is_empty() {
        notes.push("source component filter".into());
    }
    if let Some(t) = &f.allow_target_sys {
        notes.push(format!("target systems {t:?}"));
    }
    match &l.disarmed_only {
        Gate::Off => {}
        Gate::All => notes.push("disarmed only".into()),
        Gate::Msgs(m) => {
            notes.push(format!("{} message{} disarmed only", m.len(), if m.len() == 1 { "" } else { "s" }))
        }
    }
    if !l.via.is_empty() {
        notes.push(format!("via {}", l.via.join(", ")));
    }
    if notes.is_empty() { String::new() } else { format!("  [{}]", notes.join("; ")) }
}

fn run(args: &[String]) -> ExitCode {
    let (mut file, mut endpoints, mut routes, mut stats) = (None, Vec::new(), Vec::new(), None);
    let mut it = args.iter().peekable();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--endpoint" | "-e" => match it.next().and_then(|v| v.split_once('=')) {
                Some((name, addr)) => endpoints.push((name.trim().to_string(), addr.trim().to_string())),
                None => return usage("--endpoint takes NAME=ADDRESS"),
            },
            "--route" | "-r" => match it.next() {
                Some(r) => routes.push(r.clone()),
                None => return usage("--route takes a route, e.g. \"A <-> C\""),
            },
            "--stats" => {
                let secs = it.next_if(|v| v.parse::<u64>().is_ok()).and_then(|v| v.parse().ok()).unwrap_or(5);
                stats = Some(Duration::from_secs(secs.max(1)));
            }
            flag if flag.starts_with('-') => return usage(&format!("unknown option {flag}")),
            path if file.is_none() => file = Some(path.to_string()),
            extra => return usage(&format!("unexpected \"{extra}\"")),
        }
    }
    let flags = !endpoints.is_empty() || !routes.is_empty();
    let loaded = match (&file, flags) {
        (Some(_), true) => return usage("give a file or --endpoint/--route flags, not both"),
        (None, false) => return usage("run needs a file, or --endpoint and --route flags"),
        (Some(file), false) => match load(file) {
            Ok(l) => l,
            Err(code) => return code,
        },
        (None, true) => match Config::from_flags(&endpoints, &routes) {
            Ok(l) => l,
            Err(errors) => return report("charon", &errors),
        },
    };
    logging();
    for w in &loaded.warnings {
        tracing::warn!("{w}");
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("charon: {e}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async {
        let router = match Router::start(loaded.config).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("charon: {e}");
                return ExitCode::FAILURE;
            }
        };
        let mut events = router.subscribe();
        let mut every = tokio::time::interval(stats.unwrap_or(Duration::from_secs(3600)));
        every.tick().await;
        let mut warned: Vec<String> = Vec::new();
        let mut look = tokio::time::interval(Duration::from_secs(2));
        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => break,
                Ok(event) = events.recv() => match event {
                    charon::Event::Link { name, state } => tracing::info!("{name}: {}", state_text(&state)),
                    charon::Event::Active { .. } | charon::Event::Pass { .. } => {} // the router logs these
                },
                _ = every.tick(), if stats.is_some() => print!("{}", table(&router.snapshot())),
                _ = look.tick() => {
                    // say each warning once, when it first shows
                    let now = router.snapshot().warnings;
                    now.iter().filter(|w| !warned.contains(w)).for_each(|w| tracing::warn!("{w}"));
                    warned = now;
                }
            }
        }
        router.stop().await;
        ExitCode::SUCCESS
    })
}

pub fn state_text(state: &State) -> String {
    match state {
        State::Listening { peers: 0 } => "listening, nobody there".into(),
        State::Listening { peers: 1 } => "listening, 1 far end".into(),
        State::Listening { peers } => format!("listening, {peers} far ends"),
        State::Connected => "open".into(),
        State::Retrying(why) => format!("retrying ({why})"),
    }
}

pub fn table(snap: &Snapshot) -> String {
    let mut out = String::from("\nendpoint          in frames   out frames   lost   systems\n");
    for e in &snap.endpoints {
        let systems: Vec<String> = e
            .systems
            .iter()
            .map(|s| match s.armed {
                Some(true) => format!("{}/{} armed", s.sysid, s.compid),
                Some(false) => format!("{}/{} disarmed", s.sysid, s.compid),
                None => format!("{}/{}", s.sysid, s.compid),
            })
            .collect();
        let name = match &e.active {
            Some(active) => format!("{} ({active})", e.name),
            None => e.name.clone(),
        };
        out += &format!("{name:<16} {:>10} {:>12} {:>6}   {}\n", e.frames_in, e.frames_out, e.lost, systems.join(", "));
    }
    out += "link              state\n";
    for l in &snap.links {
        let state = l.state.as_ref().map_or("disabled".to_string(), state_text);
        let dropped = if l.dropped > 0 { format!(", {} not written", l.dropped) } else { String::new() };
        out += &format!("{:<16}  {} {state}{dropped}\n", l.name, l.addr);
    }
    out += "route                         passed   filtered   elsewhere   held (armed)\n";
    for l in &snap.legs {
        let name = format!("{} -> {}{}", l.from, l.to, if l.auto { " (auto)" } else { "" });
        out += &format!("{name:<26} {:>9} {:>10} {:>11} {:>14}\n", l.passed, l.filtered, l.elsewhere, l.armed);
    }
    for p in &snap.passes {
        let state = |s: charon::core::PassState| format!("{s:?}").to_lowercase();
        out += &format!(
            "passthrough {}: a to b {}, b to a {}, {} in, {} back\n",
            p.name,
            state(p.forward),
            state(p.back),
            p.sent,
            p.returned
        );
    }
    for w in &snap.warnings {
        out += &format!("warning: {w}\n");
    }
    out
}
