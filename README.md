# Charon

A MAVLink router. Any number of named endpoints (UDP, TCP, serial), joined by routes you write down: `A -> C` carries frames one way, `A <-> C` both ways. Filters go on an endpoint or on a single route. Frames are passed on byte for byte; Charon sends no MAVLink of its own. Windows, macOS and Linux.

This is version 0.3, a rewrite. The 0.2 library (one source, several outputs) is the commit `fbd8300`.

## Config

```toml
routes = ["A <-> C", "A -> D", "B <-> D"]    # must come before the first [table]

[endpoints.A]
link = "udpin:0.0.0.0:14551"
[endpoints.B]
link = "udpin:0.0.0.0:14552"
[endpoints.C]
link = "udpout:127.0.0.1:14553"
[endpoints.D]
link = "udpout:127.0.0.1:14554"

[[route]]                                    # optional detail on one route
path = "A -> D"
block_msgs = ["RC_CHANNELS_RAW", "PARAM_*"]
```

Addresses: `udpin:ip:port`, `udpout:ip:port`, `tcp:host:port`, `tcpin:ip:port`, `serial:port:baud`.

How frames travel:

- A one-way route is a tap: it carries everything its filters allow.
- On a two-way route, a frame addressed to a system goes only where that system was heard in the last 30 s. A frame for a system nobody has heard goes everywhere its sender is routed.
- A listening endpoint can have several far ends (UDP senders, TCP clients). They share its routes, and an addressed frame goes to the one far end where its target sits.
- `mode = "auto"` endpoints are connected to each other without routes and behave like mavlink-router.

`[[route]]` keys, all optional: `allow_msgs`, `block_msgs` (names, ids, `*` globs; block wins), `allow_src_sys`, `block_src_sys`, `allow_src_comp`, `block_src_comp`, `allow_target_sys`, `disarmed_only` (`true` or a list of messages: they pass only while the target autopilot's heartbeat says disarmed; unknown counts as armed), `enabled`, `via`. The same filter keys with `_in` or `_out` go on an endpoint and apply to all of its routes. A frame must pass the source's In filter, the route, and the target's Out filter.

Redundant links to one vehicle form a group, which is routed as one endpoint:

```toml
[endpoints.radio]
link = "serial:COM5:57600"
[endpoints.starlink]
link = "udpin:0.0.0.0:14551"
[endpoints.vehicle1]
group = ["radio", "starlink"]    # in order of preference
group_mode = "failover"          # default: one link carries traffic, both ways; or "dedup"
```

Loading is strict: an unknown key, message name or endpoint is an error with its line.

## Service

`charon run` with nothing after it runs the service. It owns `charon.toml` in Charon's own folder (`%APPDATA%\Charon`, `~/Library/Application Support/Charon`, `~/.config/charon`; `CHARON_HOME` overrides it), routes from it, and answers clients over a pipe that only the same user can open. There is no network API. The first start makes an empty config.

`charon ctl` talks to the running service:

```
charon ctl status                         # endpoints, links, routes, counters, warnings
charon ctl add fc udpin:0.0.0.0:14551
charon ctl add gcs udpout:127.0.0.1:14550
charon ctl add gate udpout:127.0.0.1:14601 udpin:127.0.0.1:14602   # a program: side a, side b
charon ctl route "fc <-> gcs"
charon ctl detail "gcs -> fc" disarmed_only '["PARAM_SET"]'
charon ctl set fc tlog true
charon ctl unroute "gcs -> fc"            # one direction of a route, or all of it
charon ctl disable gcs
charon ctl apply other.toml               # replace the whole config
charon ctl discover 10                    # listen on 14550 and 14551 for 10 s, list serial ports
charon ctl watch                          # events as they happen
charon ctl stop
```

Every change is checked first and refused with the line of each problem if it doesn't load; then it is applied and written to `charon.toml`, keeping the file's comments. Links whose address didn't change stay open, and a change whose new links can't be opened changes nothing. A change that reaches an armed vehicle (its endpoint, a route it is on, the endpoint at the other end, or a program on that route) is refused unless `--force` is given. A file edited by hand is picked up within two seconds; if it doesn't load, the last good config keeps running and `status` says why. A hand edit that reaches an armed vehicle waits until it disarms (`charon ctl apply FILE --force` loads it now), and `ctl` edits are refused while the file holds a change that isn't running.

Discovery only looks: what it finds is listed, never routed, and stays listed until `charon ctl discover clear`.

To have the service start with the machine, run `charon run` from a systemd user unit, a login item or Task Scheduler. A tray icon comes with the GUI.

## Without the service

```
charon check charon.toml              # every problem with its line, or the config as understood
charon run charon.toml --stats 5      # route this file in the foreground, counters every 5 s
charon run -e fc=udpin:0.0.0.0:14551 -e gcs=udpout:127.0.0.1:14550 -r "fc <-> gcs"
```

Build with `cargo build --release`; the binary is `target/release/charon`.

## Library

The `charon` crate is the whole router and has no UI.

```toml
[dependencies]
charon = { git = "https://github.com/zgv2-dev/charon", rev = "<commit>" }
```

```rust
let loaded = charon::Config::parse(&std::fs::read_to_string("charon.toml")?).expect("valid config");
let router = charon::Router::start(loaded.config).await?;
let mut events = router.subscribe();        // group switches, link state changes
println!("{:#?}", router.snapshot());       // endpoints, systems heard, per-route counters, warnings
router.apply(new_config).await?;            // unchanged links stay open
```

`charon::core::Core` is the routing engine alone, with no sockets and no clock, for tests and simulations.

`charon-service` is the service as a crate: `server::run` and a `Client` that speaks its line-per-request JSON, for programs that want to drive a running Charon.

## Passthrough

A passthrough endpoint is a program that frames are handed to on their way along a route: a filter, a logger, a guard. It has two sides. Frames going left to right along the route's path go in at side `a` and are expected back at side `b`; frames going right to left go in at `b` and come back at `a`.

```toml
routes = ["gcs <-> fc"]

[endpoints.guard]
passthrough = { a = "udpout:127.0.0.1:14701", b = "udpin:127.0.0.1:14702" }
on_fail = "bypass"               # default: skip it when it stalls; or "block"

[[route]]
path = "gcs <-> fc"
via = ["guard"]                  # several are crossed in order, and in reverse on the way back
```

Charon sends a PING from system 254, component 240 into each side every 250 ms and expects it out of the other side. The program must pass these on like any other frame; they never reach an endpoint. A program that returns no probe for 500 ms has stalled: with `bypass` its route skips it, with `block` the route carries nothing. It is used again after it has returned probes for one second without a break. What a program gives back is checked against the route's filters and `disarmed_only` again.

## Tlogs

```toml
[tlog]                 # optional; these are the defaults
max_files = 100        # the oldest files are deleted to stay within both limits
max_total_mb = 4096
# dir = "D:/tlogs"     # default: the tlogs folder in Charon's data folder

[endpoints.fc]
link = "udpin:0.0.0.0:14551"
tlog = true            # everything received from fc and everything sent to it
```

Files are named `<endpoint>-<UTC date>-<time>.tlog`, in the format Mission Planner and QGC read, and are cut at 256 MB. When a limit is reached, the oldest of Charon's own recordings go; other `.tlog` files in the folder are never touched.

## In a terminal

`charon tui` shows the running service on three pages: Endpoints, Routes and Discovered (Tab, or 1, 2, 3). Each page is a list with the selected line's detail under it, and its keys are on the bottom line. Everything `charon ctl` can change can be changed here, with the same armed check: a change that reaches an armed vehicle asks first.

On an empty config: `a` on page 1 adds an endpoint (`fc udpin:0.0.0.0:14551`), `p` adds a program (`gate udpout:127.0.0.1:14601 udpin:127.0.0.1:14602`), `a` on page 2 adds a route (`fc <> gcs`, or `fc -> gcs` for one way), and Enter on a route opens its settings, where `via` names the programs it crosses.

## In a window

`charon-gui` (Windows; macOS is next) is the same service on one canvas: endpoints are cards, routes are the lines between them, and whatever is selected opens at the right. Build it with `cargo build --release -p charon-gui`.

- It joins the running service. When none is running it runs one itself, which then lasts as long as the app.
- Closing the window leaves the routing going and an icon in the notification area; its menu has Quit. Quitting while a vehicle is armed asks first.
- A route is drawn from the small ring under an endpoint card to any ring of another card. Addresses under Heard can be dragged onto the canvas.
- Enter saves a text box, Esc puts it back. Delete removes the selected route; an endpoint is removed with Remove in its panel.
- Card positions, the canvas view and the accent are kept in `layout.toml` beside `charon.toml`. The service never reads it.

## Not built yet

The macOS window, mDNS, serial probing, the `charon-watch` helper for finding MAVLink on any port, and signing.
