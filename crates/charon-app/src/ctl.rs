//! `charon ctl`: every command is one or two requests to the running service.

use std::{process::ExitCode, time::Duration};

use charon::Config;
use charon_service::{Client, Edit, Request, Response};

const USAGE: &str = "\
charon ctl, talk to the running service

  status                      endpoints, links, routes and their counters (the default)
  endpoints                   the config as the service understands it
  config                      the text of charon.toml as it is running
  apply FILE                  replace the config with this file
  add NAME ADDRESS            a new endpoint
  remove NAME                 an endpoint, with its routes
  set NAME KEY VALUE          a key of an endpoint: set fc tlog true, set fc block_msgs_in '[\"VFR_HUD\"]'
  unset NAME KEY
  enable NAME | disable NAME
  route \"A <-> C\"             add a route (\"A -> C\" for one way)
  unroute \"A -> C\"            remove a route or one direction of it
  detail \"A -> C\" KEY [VALUE] a key of that route's detail; no VALUE removes it
  discover [SECONDS]          listen on 14550 and 14551 and list serial ports (5 s if left out)
  discover clear
  watch                       print events as they happen
  stop                        stop the service

  --force   go ahead although the change touches a route carrying an armed vehicle
  --json    print the service's answer as it came";

/// The service isn't running.
const NOT_RUNNING: u8 = 4;
/// An armed vehicle is on a route the change touches.
const ARMED: u8 = 3;

pub fn main(args: &[String]) -> ExitCode {
    let force = args.iter().any(|a| a == "--force");
    let json = args.iter().any(|a| a == "--json");
    let args: Vec<&str> = args.iter().map(String::as_str).filter(|a| !matches!(*a, "--force" | "--json")).collect();
    let edit = |edit: Edit| vec![Request::Edit { edit, force }];
    let some = |s: &str| Some(s.to_string());
    let requests = match args.as_slice() {
        [] | ["status"] => vec![Request::Status],
        ["help" | "--help" | "-h"] => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        ["endpoints"] | ["config"] => vec![Request::ConfigGet],
        ["apply", file] => match std::fs::read_to_string(file) {
            Ok(text) => vec![Request::ConfigSet { text, force }],
            Err(e) => {
                eprintln!("{file}: {e}");
                return ExitCode::FAILURE;
            }
        },
        ["add", name, link] => edit(Edit::EndpointAdd { name: name.to_string(), link: link.to_string() }),
        ["add", name, a, b] => edit(Edit::ProgramAdd { name: name.to_string(), a: a.to_string(), b: b.to_string() }),
        ["remove", name] => edit(Edit::EndpointRemove { name: name.to_string() }),
        ["set", name, key, value] => {
            edit(Edit::EndpointSet { name: name.to_string(), key: key.to_string(), value: some(value) })
        }
        ["unset", name, key] => edit(Edit::EndpointSet { name: name.to_string(), key: key.to_string(), value: None }),
        ["enable", name] => edit(Edit::EndpointSet { name: name.to_string(), key: "enabled".into(), value: None }),
        ["disable", name] => {
            edit(Edit::EndpointSet { name: name.to_string(), key: "enabled".into(), value: some("false") })
        }
        ["route", path] => edit(Edit::RouteAdd { path: path.to_string() }),
        ["unroute", path] => edit(Edit::RouteRemove { path: path.to_string() }),
        ["detail", path, key] => edit(Edit::DetailSet { path: path.to_string(), key: key.to_string(), value: None }),
        ["detail", path, key, value] => {
            edit(Edit::DetailSet { path: path.to_string(), key: key.to_string(), value: some(value) })
        }
        ["discover", "clear"] => vec![Request::DiscoverClear],
        ["discover"] | ["discover", _] => vec![Request::DiscoverStart],
        ["watch"] => vec![Request::Subscribe],
        ["stop"] => vec![Request::Stop],
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("charon: {e}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async {
        let dir = charon::platform::data_dir();
        let mut client = match Client::connect(&dir).await {
            Ok(c) => c,
            Err(_) => {
                eprintln!("the Charon service isn't running; start it with: charon run");
                return ExitCode::from(NOT_RUNNING);
            }
        };
        let mut code = ExitCode::SUCCESS;
        for request in requests {
            let response = match client.request(&request).await {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("charon: {e}");
                    return ExitCode::FAILURE;
                }
            };
            if request == Request::DiscoverStart {
                let secs = args.get(1).and_then(|s| s.parse::<u64>().ok()).unwrap_or(5).clamp(1, 600);
                eprintln!("listening for {secs} s...");
                tokio::time::sleep(Duration::from_secs(secs)).await;
                let found = client.request(&Request::Discovered).await;
                let _ = client.request(&Request::DiscoverStop).await;
                match found {
                    Ok(r) => code = show(&args, &r, json),
                    Err(e) => eprintln!("charon: {e}"),
                }
                continue;
            }
            code = show(&args, &response, json);
            if request == Request::Subscribe {
                loop {
                    match client.next().await {
                        Ok(r) => {
                            show(&args, &r, json);
                        }
                        Err(_) => return ExitCode::SUCCESS, // the service stopped
                    }
                }
            }
        }
        code
    })
}

fn show(args: &[&str], response: &Response, json: bool) -> ExitCode {
    if json {
        println!("{}", serde_json::to_string(response).unwrap_or_default());
    }
    let quiet = json;
    match response {
        Response::Ok => ExitCode::SUCCESS,
        Response::Status(s) => {
            if !quiet {
                println!("charon {}  {}", s.version, s.config_path.display());
                print!("{}", crate::table(&s.snapshot));
                for t in &s.snapshot.tlogs {
                    println!("recording {} to {} ({} KB)", t.endpoint, t.path.display(), t.bytes / 1024);
                }
                for w in &s.warnings {
                    println!("warning, {w}");
                }
                if !s.file_errors.is_empty() {
                    println!("charon.toml on disk doesn't load, the last good config is running:");
                    s.file_errors.iter().for_each(|e| println!("  {e}"));
                }
            }
            ExitCode::SUCCESS
        }
        Response::Config { text, .. } => {
            if quiet {
            } else if args.first() == Some(&"endpoints") {
                match Config::parse(text) {
                    Ok(loaded) => print!("{}", crate::describe(&loaded.config)),
                    Err(errors) => errors.iter().for_each(|e| println!("{e}")),
                }
            } else {
                print!("{text}");
            }
            ExitCode::SUCCESS
        }
        Response::Issues { errors, warnings } => {
            if !quiet {
                errors.iter().for_each(|e| eprintln!("{e}"));
                warnings.iter().for_each(|w| println!("warning, {w}"));
                if errors.is_empty() {
                    println!("ok");
                } else {
                    eprintln!("nothing was changed");
                }
            }
            if errors.is_empty() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
        }
        Response::Armed { endpoints } => {
            if !quiet {
                eprintln!(
                    "nothing was changed: {} {} an armed vehicle. Add --force to change it anyway",
                    endpoints.join(", "),
                    if endpoints.len() == 1 { "carries" } else { "carry" }
                );
            }
            ExitCode::from(ARMED)
        }
        Response::Event(event) => {
            if !quiet {
                match event {
                    charon::Event::Active { group, link } => println!("{group}: traffic now on {link}"),
                    charon::Event::Pass { name, back, state } => println!(
                        "{name} ({}): {}",
                        if *back { "b to a" } else { "a to b" },
                        format!("{state:?}").to_lowercase()
                    ),
                    charon::Event::Link { name, state } => println!("{name}: {}", crate::state_text(state)),
                }
            }
            ExitCode::SUCCESS
        }
        Response::Discovered { found, notes, .. } => {
            if !quiet {
                notes.iter().for_each(|n| println!("note: {n}"));
                if found.is_empty() {
                    println!("nothing found");
                }
                for f in found {
                    match &f.from {
                        Some(from) => {
                            let systems: Vec<String> = f.systems.iter().map(|(s, c)| format!("{s}/{c}")).collect();
                            println!(
                                "{}  from {from}, systems {}, {} frames, last heard {} s ago",
                                f.link,
                                systems.join(" "),
                                f.frames,
                                f.last_heard_secs.unwrap_or(0)
                            );
                        }
                        None => println!("{}  (serial port, not probed)", f.link),
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Response::Error { text } => {
            if !quiet {
                eprintln!("{text}");
            }
            ExitCode::FAILURE
        }
    }
}
