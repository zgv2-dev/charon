//! Draws the one screen: endpoints and the route matrix on top, the selection's detail and the discovered
//! list below, a line for what the service last said, and a line of keys.

use std::time::Duration;

use charon::{
    config::{GroupMode, Kind, OnFail},
    core::PassState,
    frame, link,
};
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::Clear,
};

use crate::model::{App, DETAIL_KEYS, Focus, Item, Modal};

const ACCENT: Color = Color::Rgb(190, 242, 60);
const WARN: Color = Color::Rgb(250, 190, 70);
const BAD: Color = Color::Rgb(250, 110, 100);
const DIM: Color = Color::Rgb(125, 130, 140);
const LINE: Color = Color::Rgb(70, 75, 85);
const PICKED: Color = Color::Rgb(50, 55, 64);

fn dim() -> Style {
    Style::new().fg(DIM)
}

/// `1 204 513`
pub fn num(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

/// A name cut to `width` so that names differing only at the end stay apart: `viewer10` in five is `vi…10`.
fn short(name: &str, width: usize) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= width || width < 4 {
        return chars.into_iter().take(width).collect();
    }
    let head: String = chars[..width - 3].iter().collect();
    let tail: String = chars[chars.len() - 2..].iter().collect();
    format!("{head}…{tail}")
}

fn rate(per_sec: f64) -> String {
    match per_sec {
        r if r < 0.05 => String::new(),
        r if r < 10.0 => format!("{r:.1}"),
        r if r < 1000.0 => format!("{r:.0}"),
        r => format!("{:.1}k", r / 1000.0),
    }
}

fn age(d: Duration) -> String {
    match d.as_secs_f64() {
        s if s < 10.0 => format!("{s:.1} s"),
        s => format!("{s:.0} s"),
    }
}

fn size(bytes: u64) -> String {
    match bytes {
        b if b < 1024 => format!("{b} B"),
        b if b < 1024 * 1024 => format!("{:.1} kB", b as f64 / 1024.0),
        b => format!("{:.1} MB", b as f64 / 1024.0 / 1024.0),
    }
}

fn link_state(state: Option<&link::State>) -> (String, Style) {
    match state {
        None => ("off".into(), dim()),
        Some(link::State::Listening { peers: 0 }) => ("listening".into(), dim()),
        Some(link::State::Listening { peers: 1 }) => ("1 far end".into(), Style::new()),
        Some(link::State::Listening { peers }) => (format!("{peers} far ends"), Style::new()),
        Some(link::State::Connected) => ("connected".into(), Style::new()),
        Some(link::State::Retrying(_)) => ("retrying".into(), Style::new().fg(WARN)),
    }
}

fn pass_state(state: PassState) -> (&'static str, Style) {
    match state {
        PassState::Unused => ("unused", dim()),
        PassState::Through => ("through", Style::new()),
        PassState::Bypassed => ("bypassed", Style::new().fg(WARN)),
        PassState::Blocked => ("blocked", Style::new().fg(BAD)),
    }
}

/// A pane's first line: its name, then a rule to the pane's edge.
fn title(buf: &mut Buffer, area: Rect, name: &str, focused: bool, note: &str) {
    let style = if focused {
        Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
    } else {
        Style::new().add_modifier(Modifier::BOLD)
    };
    buf.set_stringn(area.x, area.y, name, area.width as usize, style);
    let mut x = area.x + name.chars().count() as u16 + 1;
    if !note.is_empty() {
        buf.set_stringn(x, area.y, note, area.right().saturating_sub(x) as usize, dim());
        x += note.chars().count() as u16 + 1;
    }
    for x in x..area.right() {
        buf[(x, area.y)].set_symbol("─").set_fg(LINE);
    }
}

/// Lines of (text, style) spans written left to right, clipped to the area.
struct Lines<'a> {
    buf: &'a mut Buffer,
    area: Rect,
    y: u16,
}

impl Lines<'_> {
    fn line(&mut self, spans: &[(&str, Style)]) {
        if self.y < self.area.bottom() {
            let mut x = self.area.x;
            for (text, style) in spans {
                if x >= self.area.right() {
                    break;
                }
                let (nx, _) = self.buf.set_stringn(x, self.y, text, (self.area.right() - x) as usize, *style);
                x = nx;
            }
        }
        self.y += 1;
    }

    fn left(&self) -> u16 {
        self.area.bottom().saturating_sub(self.y)
    }
}

fn highlight(buf: &mut Buffer, area: Rect, focused: bool) {
    let style = if focused { Style::new().bg(ACCENT).fg(Color::Black) } else { Style::new().bg(PICKED) };
    buf.set_style(area, style);
}

pub fn draw(f: &mut Frame, app: &App) {
    let full = f.area();
    let buf = f.buffer_mut();
    if let Some(why) = &app.offline {
        buf.set_stringn(1, 0, "Charon", full.width as usize, Style::new().add_modifier(Modifier::BOLD));
        buf.set_stringn(1, 2, why, full.width.saturating_sub(2) as usize, Style::new());
        buf.set_stringn(
            1,
            3,
            "Start it with `charon run`. This screen connects by itself.",
            full.width.saturating_sub(2) as usize,
            dim(),
        );
        buf.set_stringn(1, full.height.saturating_sub(1), "q quit", full.width as usize, dim());
        return;
    }
    let main = Rect { height: full.height.saturating_sub(2), ..full };
    // one page at a time: its list on top, what is selected in it below
    let lines = match app.focus {
        Focus::Endpoints => app.items().len() + 3,
        Focus::Routes => app.pairs().len() + 2,
        Focus::Discovered => 0,
    } as u16;
    let list_h = lines.clamp(4, (main.height / 2).max(4)).min(main.height);
    // the lists put their own name on their first line; here the page bar goes over it
    // lines stay readable on a very wide terminal: nothing is spread further than this
    let body = Rect { y: 1, height: main.height.saturating_sub(1), width: main.width.min(100), ..main };
    let list_h = list_h.min(body.height);
    let list = Rect { height: list_h, ..body };
    let detail = Rect { y: body.y + list_h, height: body.height - list_h, ..body };
    match app.focus {
        Focus::Endpoints => {
            draw_endpoints(buf, list, app);
            draw_endpoint_detail(buf, detail, app);
        }
        Focus::Routes => {
            draw_routes(buf, list, app);
            draw_route_detail(buf, detail, app);
        }
        Focus::Discovered => draw_discovered(buf, Rect { y: 2, height: body.height.saturating_sub(1), ..body }, app),
    }
    if app.focus != Focus::Discovered {
        // the list's own name line becomes the gap under the page bar
        for x in 0..full.width {
            buf[(x, 1)].reset();
        }
    }
    let mut x = 0;
    for (n, (page, name)) in
        [(Focus::Endpoints, "Endpoints"), (Focus::Routes, "Routes"), (Focus::Discovered, "Discovered")]
            .iter()
            .enumerate()
    {
        let text = format!(" {} {name} ", n + 1);
        let style = if *page == app.focus {
            Style::new().bg(ACCENT).fg(Color::Black).add_modifier(Modifier::BOLD)
        } else {
            dim()
        };
        buf.set_stringn(x, 0, " ".repeat(full.width as usize - x as usize), (full.width - x) as usize, Style::new());
        let (nx, _) = buf.set_stringn(x, 0, &text, (full.width - x) as usize, style);
        x = nx + 1;
    }
    let right = "Tab next page   q quit";
    if full.width as usize > x as usize + right.len() + 2 {
        buf.set_stringn(full.width - right.len() as u16, 0, right, right.len(), dim());
    }
    draw_bottom(buf, Rect { y: main.height, height: full.height - main.height, ..full }, app);
    if let Some(modal) = &app.modal {
        draw_modal(f, modal, app);
    }
}

fn draw_endpoints(buf: &mut Buffer, area: Rect, app: &App) {
    let focused = app.focus == Focus::Endpoints;
    title(buf, area, "Endpoints", focused, "");
    let Some(status) = &app.status else { return };
    let snap = &status.snapshot;
    let items = app.items();
    if items.is_empty() {
        buf.set_stringn(
            area.x,
            area.y + 1,
            "No endpoints yet. a adds one: a name and an address. Page 3 lists what is being heard.",
            area.width as usize,
            dim(),
        );
        return;
    }
    let name_w = items.iter().map(|i| app.item_name(*i).chars().count()).max().unwrap_or(0).clamp(4, 12) as u16;
    let (state_w, rate_w) = (11u16, 8u16);
    let any_armed = app.endpoints().iter().any(|e| app.armed(e));
    let armed_w = if any_armed { 6 } else { 0 };
    // the address is in the pane below too: on a narrow screen it gives way here
    let room = area.width.saturating_sub(name_w + state_w + rate_w + armed_w + 3);
    let what_w = if room < 16 { 0 } else { room };
    let x_rate = area.x + name_w + 1 + what_w + 1 + armed_w;
    buf.set_stringn(x_rate + rate_w.saturating_sub(5), area.y + 1, "in/s", 4, dim());
    let area = Rect { y: area.y + 1, height: area.height.saturating_sub(1), ..area };
    let mut rows = area.height.saturating_sub(1) as usize;
    if rows < items.len() {
        rows = rows.saturating_sub(1).max(1);
        let first = app.item.saturating_sub(rows.saturating_sub(1));
        let text = format!("{}-{} of {}", first + 1, first + rows, items.len());
        buf.set_stringn(area.x, area.bottom().saturating_sub(1), &text, area.width as usize, dim());
    }
    let first = app.item.saturating_sub(rows.saturating_sub(1));
    for (row, item) in items.iter().enumerate().skip(first).take(rows) {
        let y = area.y + 1 + (row - first) as u16;
        let name = app.item_name(*item);
        let cfg = app.config.as_ref().and_then(|c| c.endpoint(name));
        let off = cfg.is_some_and(|c| !c.enabled);
        let base = if off { dim() } else { Style::new() };
        let (what, state, state_style) = match (item, cfg.map(|c| &c.kind)) {
            (Item::Program(i), _) => {
                let p = &app.programs()[*i];
                // the worse of its two directions is the one to know about
                let worst = [p.forward, p.back].into_iter().max_by_key(|s| *s as u8).unwrap_or_default();
                let (text, style) = pass_state(worst);
                ("program".to_string(), text.to_string(), style)
            }
            (Item::Endpoint(i), Some(Kind::Group { members, mode })) => {
                let e = &app.endpoints()[*i];
                // failover takes them in this order; dedup uses all at once
                let what = members.join(if *mode == GroupMode::Dedup { " + " } else { ", then " });
                let state =
                    e.active.clone().map_or(("no link".to_string(), dim()), |a| (format!("on {a}"), Style::new()));
                (what, state.0, state.1)
            }
            (Item::Endpoint(_), kind) => {
                let stat = snap.links.iter().find(|l| l.name == name);
                let (text, style) = link_state(stat.and_then(|l| l.state.as_ref()));
                let addr = match kind {
                    Some(Kind::Link(a)) => a.to_string(),
                    _ => stat.map(|l| l.addr.to_string()).unwrap_or_default(),
                };
                (addr, text, style)
            }
        };
        let state_style = if off { dim() } else { state_style };
        let state = if off { "off".to_string() } else { state };
        let mut x = area.x;
        buf.set_stringn(x, y, name, name_w as usize, base);
        x += name_w + 1;
        buf.set_stringn(x, y, &what, what_w as usize, if off { dim() } else { Style::new().fg(DIM) });
        x += what_w + 1;
        if any_armed {
            if let Item::Endpoint(i) = item
                && app.armed(&app.endpoints()[*i])
            {
                buf.set_stringn(x, y, "armed", 5, Style::new().fg(WARN));
            }
            x += armed_w;
        }
        let r = rate(app.rates.get(name).map_or(0.0, |r| r.0));
        buf.set_stringn(x + rate_w.saturating_sub(r.len() as u16 + 1), y, &r, rate_w as usize, base);
        x += rate_w;
        buf.set_stringn(x, y, &state, state_w as usize, state_style);
        if row == app.item {
            highlight(buf, Rect { x: area.x, y, width: area.width, height: 1 }, focused);
        }
    }
}

/// The arrow between two endpoints: `->` `<-` `<>` for the directions that exist, with `!` on a direction
/// that exists but is switched off: `!>`, `<!`, `< !>`.
pub fn arrow(forward: Option<bool>, back: Option<bool>) -> String {
    let (left, right) = (back.map(|on| if on { "<" } else { "<!" }), forward.map(|on| if on { ">" } else { "!>" }));
    match (left, right) {
        (None, None) => String::new(),
        (None, Some(">")) => "->".into(),
        (None, Some(r)) => r.into(),
        (Some("<"), None) => "<-".into(),
        (Some(l), None) => l.into(),
        (Some("<"), Some(">")) => "<>".into(),
        (Some(l), Some(r)) => format!("{l} {r}"),
    }
}

fn draw_routes(buf: &mut Buffer, area: Rect, app: &App) {
    let focused = app.focus == Focus::Routes;
    title(buf, area, "Routes", focused, "");
    let pairs = app.pairs();
    if pairs.is_empty() {
        buf.set_stringn(
            area.x,
            area.y + 1,
            "No routes yet. a adds one between two endpoints: fc -> gcs one way, fc <> gcs both.",
            area.width as usize,
            dim(),
        );
        return;
    }
    let wide = |names: &mut dyn Iterator<Item = &str>| names.map(|n| n.chars().count()).max().unwrap_or(0).clamp(2, 12);
    let (a_w, b_w) = (wide(&mut pairs.iter().map(|p| p.a)), wide(&mut pairs.iter().map(|p| p.b)));
    let mut rows = area.height.saturating_sub(1) as usize;
    if rows < pairs.len() {
        rows = rows.saturating_sub(1).max(1);
        let first = app.route.saturating_sub(rows.saturating_sub(1));
        let text = format!("{}-{} of {}", first + 1, first + rows, pairs.len());
        buf.set_stringn(area.x, area.bottom().saturating_sub(1), &text, area.width as usize, dim());
    }
    let first = app.route.saturating_sub(rows.saturating_sub(1));
    for (row, pair) in pairs.iter().enumerate().skip(first).take(rows) {
        let y = area.y + 1 + (row - first) as u16;
        let on = |leg: Option<&charon::core::LegStat>| leg.map(|l| l.enabled);
        let arrow = arrow(on(pair.forward), on(pair.back));
        let all_off = [pair.forward, pair.back].into_iter().flatten().all(|l| !l.enabled);
        let base = if all_off { dim() } else { Style::new() };
        let mut notes: Vec<String> = Vec::new();
        if pair.forward.or(pair.back).is_some_and(|l| l.auto) {
            notes.push("auto".into());
        }
        if let Some(via) = app.detail_value(pair.a, pair.b, "via").or_else(|| app.detail_value(pair.b, pair.a, "via")) {
            notes.push(format!("through {via}"));
        }
        let narrowed = |from: &str, to: &str| {
            crate::model::DETAIL_KEYS
                .iter()
                .any(|k| !matches!(*k, "via" | "enabled") && app.detail_value(from, to, k).is_some())
        };
        if narrowed(pair.a, pair.b) || narrowed(pair.b, pair.a) {
            notes.push("filtered".into());
        }
        let mut l = Lines { buf, area: Rect { y, height: 1, ..area }, y };
        l.line(&[
            (&format!("{:<a_w$}  ", short(pair.a, a_w)), base),
            (&format!("{arrow:^5}"), if all_off { dim() } else { Style::new().add_modifier(Modifier::BOLD) }),
            (&format!("  {:<b_w$}  ", short(pair.b, b_w)), base),
            (&notes.join(", "), dim()),
        ]);
        // what each direction carried, at the right edge when there is room
        let counts = match (pair.forward, pair.back) {
            (Some(f), Some(b)) => format!("{} >   < {}", num(f.passed), num(b.passed)),
            (Some(f), None) => format!("{} >", num(f.passed)),
            (None, Some(b)) => format!("< {}", num(b.passed)),
            (None, None) => String::new(),
        };
        let used = a_w + b_w + 11 + notes.join(", ").chars().count();
        if used + counts.len() + 3 <= area.width as usize {
            buf.set_stringn(area.right() - counts.len() as u16 - 1, y, &counts, counts.len(), dim());
        }
        if row == app.route {
            highlight(buf, Rect { x: area.x, y, width: area.width, height: 1 }, focused);
        }
    }
}

fn draw_endpoint_detail(buf: &mut Buffer, area: Rect, app: &App) {
    let items = app.items();
    // an empty list has nothing to detail, so no heading over an empty space
    let Some(&item) = items.get(app.item) else { return };
    let name = app.item_name(item);
    title(buf, area, name, false, "");
    let Some(status) = &app.status else { return };
    let snap = &status.snapshot;
    let mut l = Lines { buf, area, y: area.y + 1 };
    let link_line = |l: &mut Lines, label: &str, link: &str, extra: &str| {
        let stat = snap.links.iter().find(|s| s.name == link);
        let (state, style) = link_state(stat.and_then(|s| s.state.as_ref()));
        let addr = stat.map(|s| s.addr.to_string()).unwrap_or_default();
        let why = match stat.and_then(|s| s.state.as_ref()) {
            Some(link::State::Retrying(why)) => format!(": {why}"),
            _ => String::new(),
        };
        let dropped =
            stat.filter(|s| s.dropped > 0).map(|s| format!("  {} not sent", num(s.dropped))).unwrap_or_default();
        l.line(&[
            (label, dim()),
            (&format!("{addr:<23}"), Style::new()),
            ("  ", dim()),
            (&state, style),
            (&why, style),
            (&dropped, Style::new().fg(WARN)),
            (extra, dim()),
        ]);
    };
    match item {
        Item::Program(i) => {
            let p = &app.programs()[i];
            link_line(&mut l, "a  ", &format!("{name}:a"), "");
            link_line(&mut l, "b  ", &format!("{name}:b"), "");
            let ((f, fs), (b, bs)) = (pass_state(p.forward), pass_state(p.back));
            l.line(&[("a to b  ", dim()), (f, fs), ("    b to a  ", dim()), (b, bs)]);
            let on_fail = match app.config.as_ref().and_then(|c| c.endpoint(name)).map(|c| &c.kind) {
                Some(Kind::Passthrough { on_fail: OnFail::Block, .. }) => "when it stalls, its routes carry nothing",
                _ => "when it stalls, its routes skip it",
            };
            l.line(&[(on_fail, dim())]);
            l.line(&[("handed over  ", dim()), (&num(p.sent), Style::new())]);
            l.line(&[("given back   ", dim()), (&num(p.returned), Style::new())]);
        }
        Item::Endpoint(i) => {
            let e = &app.endpoints()[i];
            for link in &e.links {
                let active = if e.links.len() > 1 && e.active.as_deref() == Some(link) { "  in use" } else { "" };
                let wide = e.links.iter().map(|l| l.chars().count()).max().unwrap_or(0);
                let label = if e.links.len() > 1 { format!("{link:<wide$}  ") } else { String::new() };
                link_line(&mut l, &label, link, active);
            }
            let (rin, rout) = app.rates.get(name).copied().unwrap_or_default();
            let per = |r: f64| if rate(r).is_empty() { String::new() } else { format!(" ({}/s)", rate(r)) };
            l.line(&[
                ("in  ", dim()),
                (&format!("{}{}", num(e.frames_in), per(rin)), Style::new()),
                ("    out  ", dim()),
                (&format!("{}{}", num(e.frames_out), per(rout)), Style::new()),
            ]);
            let warn = |n: u64| if n > 0 { Style::new().fg(WARN) } else { Style::new() };
            l.line(&[
                ("lost  ", dim()),
                (&num(e.lost), warn(e.lost)),
                ("    bad crc  ", dim()),
                (&num(e.bad_crc), warn(e.bad_crc)),
                ("    filtered  ", dim()),
                (&num(e.filtered_in), Style::new()),
            ]);
            if let Some(t) = snap.tlogs.iter().find(|t| t.endpoint == name) {
                let file = t.path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                l.line(&[("recording  ", dim()), (&file, Style::new()), ("  ", dim()), (&size(t.bytes), dim())]);
            }
            if !e.systems.is_empty() {
                l.line(&[]);
                l.line(&[("Systems", Style::new().add_modifier(Modifier::BOLD))]);
                for s in &e.systems {
                    let id = format!("{:<9}", format!("{}/{}", s.sysid, s.compid));
                    let (armed, style) = match s.armed {
                        Some(true) => ("armed     ", Style::new().fg(WARN)),
                        Some(false) => ("disarmed  ", Style::new()),
                        None => ("          ", dim()),
                    };
                    let wide = e.links.iter().map(|l| l.chars().count()).max().unwrap_or(0);
                    let on = if e.links.len() > 1 { format!("on {:<wide$}  ", s.link) } else { String::new() };
                    l.line(&[(&id, Style::new()), (armed, style), (&on, dim()), (&age(s.age), dim()), (" ago", dim())]);
                }
            }
            let legs: Vec<_> = snap.legs.iter().filter(|g| g.from == name || g.to == name).collect();
            if !legs.is_empty() && l.left() > 2 {
                l.line(&[]);
                l.line(&[("Routes", Style::new().add_modifier(Modifier::BOLD))]);
                for g in legs {
                    let (way, other) = if g.from == name { ("to    ", &g.to) } else { ("from  ", &g.from) };
                    let stopped = g.filtered + g.elsewhere + g.armed + g.blocked;
                    let stopped_text =
                        if stopped > 0 { format!("    {} stopped", num(stopped)) } else { String::new() };
                    let off = if g.enabled { "" } else { "    off" };
                    l.line(&[
                        (way, dim()),
                        (&format!("{other:<12}"), Style::new()),
                        (&format!("{:>11} passed", num(g.passed)), Style::new()),
                        (&stopped_text, dim()),
                        (off, dim()),
                    ]);
                }
            }
        }
    }
}

fn draw_route_detail(buf: &mut Buffer, area: Rect, app: &App) {
    let Some((from, to)) = app.selected_leg() else {
        if !app.pairs().is_empty() {
            title(buf, area, "Route", false, "");
        }
        return;
    };
    title(buf, area, &format!("{from} to {to}"), false, "");
    let mut l = Lines { buf, area, y: area.y + 1 };
    let Some(leg) = app.leg(from, to) else {
        l.line(&[("No route in this direction. b adds it.", dim())]);
        return;
    };
    if leg.auto {
        l.line(&[("Both are auto: frames go by the system they are addressed to.", dim())]);
    }
    if !leg.enabled {
        l.line(&[("Off: it carries nothing.", Style::new().fg(WARN))]);
    }
    l.line(&[("passed  ", dim()), (&num(leg.passed), Style::new())]);
    let mut stopped: Vec<(&str, u64)> = vec![
        ("filtered", leg.filtered),
        ("addressed elsewhere", leg.elsewhere),
        ("held while armed", leg.armed),
        ("stopped at a stalled program", leg.blocked),
    ];
    stopped.retain(|(_, n)| *n > 0);
    for (what, n) in stopped {
        l.line(&[(&format!("{what}  "), dim()), (&num(n), Style::new())]);
    }
    if let Some(via) = app.detail_value(from, to, "via") {
        let skipped =
            if leg.bypassed > 0 { format!("    went around it {} times", num(leg.bypassed)) } else { String::new() };
        l.line(&[
            ("through  ", dim()),
            (&via, Style::new()),
            (&format!("    {} handed over", num(leg.via_in)), dim()),
            (&skipped, Style::new().fg(WARN)),
        ]);
    }
    let set: Vec<(&str, String)> = DETAIL_KEYS
        .iter()
        .filter(|k| !matches!(**k, "via" | "enabled"))
        .filter_map(|k| Some((*k, app.detail_value(from, to, k)?)))
        .collect();
    if !set.is_empty() {
        l.line(&[]);
        l.line(&[("Settings", Style::new().add_modifier(Modifier::BOLD))]);
        for (key, value) in set {
            l.line(&[(&format!("{key:<18}"), dim()), (&value, Style::new())]);
        }
    }
    if !leg.msgs.is_empty() && l.left() > 2 {
        l.line(&[]);
        l.line(&[
            ("Messages", Style::new().add_modifier(Modifier::BOLD)),
            (&format!("{:>29}{:>10}", "passed", "stopped"), dim()),
        ]);
        for (id, passed, stopped) in leg.msgs.iter().take(l.left() as usize) {
            let name = frame::msg_name(*id).map_or(format!("id {id}"), str::to_string);
            let stopped = if *stopped > 0 { num(*stopped) } else { String::new() };
            l.line(&[
                (&format!("{name:<26.26}"), Style::new()),
                (&format!("{:>11}", num(*passed)), Style::new()),
                (&format!("{stopped:>10}"), dim()),
            ]);
        }
    }
}

fn draw_discovered(buf: &mut Buffer, area: Rect, app: &App) {
    let focused = app.focus == Focus::Discovered;
    let listening = app.status.as_ref().is_some_and(|s| s.discovering);
    title(buf, area, if listening { "Listening on 14550 and 14551" } else { "Not listening" }, false, "");
    let mut l = Lines { buf, area, y: area.y + 1 };
    if app.found.is_empty() {
        let text =
            if listening { "Nothing heard yet." } else { "s listens on the default ports and lists serial ports." };
        l.line(&[(text, dim())]);
    }
    let link_w = app.found.iter().map(|f| f.link.len()).max().unwrap_or(0).min(28);
    let sys_w =
        app.found.iter().map(|f| f.systems.iter().map(|(s, c)| format!("{s}/{c} ").len()).sum()).max().unwrap_or(0);
    for (i, f) in app.found.iter().enumerate() {
        let y = l.y;
        let systems = f.systems.iter().map(|(s, c)| format!("{s}/{c}")).collect::<Vec<_>>().join(" ");
        let heard = match f.last_heard_secs {
            Some(s) if s < 2 => "now".to_string(),
            Some(s) if s < 120 => format!("{s} s ago"),
            Some(s) => format!("{} min ago", s / 60),
            None => String::new(),
        };
        // an entry that has gone quiet stays, dimmed, until the list is cleared
        let quiet = f.last_heard_secs.is_some_and(|s| s > 10);
        let style = if quiet { dim() } else { Style::new() };
        let from = f.from.as_deref().map(|a| format!("{a}  ")).unwrap_or_default();
        let frames = if f.frames > 0 { format!("{} frames", num(f.frames)) } else { String::new() };
        l.line(&[
            (&format!("{:<w$}  ", f.link, w = link_w), style),
            (&format!("{systems:<sys_w$}"), style),
            (&format!("{heard:<10}"), dim()),
            (&from, dim()),
            (if link_w + sys_w + 12 + from.len() + frames.len() <= area.width as usize { &frames } else { "" }, dim()),
        ]);
        if i == app.found_at && focused && y < area.bottom() {
            highlight(l.buf, Rect { x: area.x, y, width: area.width, height: 1 }, true);
        }
    }
    for note in &app.notes {
        l.line(&[(note, dim())]);
    }
}

fn draw_bottom(buf: &mut Buffer, area: Rect, app: &App) {
    if area.height < 2 {
        return;
    }
    let status = app.status.as_ref();
    let (text, style) = match (&app.message, status) {
        (Some((text, refused)), _) => (text.clone(), if *refused { Style::new().fg(BAD) } else { Style::new() }),
        (None, Some(s)) if !s.file_errors.is_empty() => {
            let file = s.config_path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
            (format!("{file}: {}", s.file_errors[0]), Style::new().fg(BAD))
        }
        (None, Some(s)) if !s.snapshot.warnings.is_empty() => (s.snapshot.warnings[0].clone(), Style::new().fg(WARN)),
        (None, Some(s)) if !s.warnings.is_empty() => (s.warnings[0].text.clone(), dim()),
        _ => (String::new(), dim()),
    };
    buf.set_stringn(area.x, area.y, &text, area.width as usize, style);
    let keys = match app.focus {
        Focus::Endpoints => "a add   p add program   Enter address   e on/off   t record   d remove",
        Focus::Routes => "a add  d remove  Space on/off  Left/Right direction  b add it  Enter settings",
        Focus::Discovered => "s listen on/off   a add as endpoint   c clear",
    };
    buf.set_stringn(area.x, area.y + 1, keys, area.width as usize, dim());
}

fn draw_modal(f: &mut Frame, modal: &Modal, app: &App) {
    let full = f.area();
    let confirm_keys;
    let (heading, lines, keys): (String, Vec<(String, Style)>, &str) = match modal {
        Modal::Prompt { title, hint, text, .. } => (
            title.clone(),
            vec![(format!("{text}█"), Style::new()), (String::new(), dim()), (hint.clone(), dim())],
            "Enter save   Esc cancel",
        ),
        Modal::Confirm { text, yes, .. } => {
            confirm_keys = format!("y {yes}   n leave it as it is");
            ("Confirm".into(), vec![(text.clone(), Style::new())], confirm_keys.as_str())
        }
        Modal::Route { from, to, .. } => {
            let rows = DETAIL_KEYS.iter().map(|key| {
                let value = app.detail_value(from, to, key);
                let shown = match (*key, &value) {
                    ("enabled", None) => "true".to_string(),
                    (_, Some(v)) => v.clone(),
                    (_, None) => "-".to_string(),
                };
                (format!("{key:<18}{shown}"), if value.is_some() || *key == "enabled" { Style::new() } else { dim() })
            });
            (format!("{from} to {to}"), rows.collect(), "Enter change   Del clear   Esc close")
        }
    };
    let inner_w =
        lines.iter().map(|(t, _)| t.chars().count()).chain([heading.len(), keys.len(), 44]).max().unwrap_or(44) as u16;
    let w = (inner_w + 4).min(full.width);
    let h = (lines.len() as u16 + 6).min(full.height);
    let area = Rect { x: (full.width - w) / 2, y: (full.height - h) / 2, width: w, height: h };
    f.render_widget(Clear, area);
    let buf = f.buffer_mut();
    for x in area.x..area.right() {
        for (y, s) in [(area.y, "─"), (area.bottom() - 1, "─")] {
            buf[(x, y)].set_symbol(s).set_fg(DIM);
        }
    }
    for y in area.y..area.bottom() {
        for x in [area.x, area.right() - 1] {
            buf[(x, y)].set_symbol("│").set_fg(DIM);
        }
    }
    for (x, y, s) in [
        (area.x, area.y, "┌"),
        (area.right() - 1, area.y, "┐"),
        (area.x, area.bottom() - 1, "└"),
        (area.right() - 1, area.bottom() - 1, "┘"),
    ] {
        buf[(x, y)].set_symbol(s);
    }
    let inner = Rect { x: area.x + 2, y: area.y + 1, width: w.saturating_sub(4), height: h.saturating_sub(2) };
    buf.set_stringn(inner.x, inner.y, &heading, inner.width as usize, Style::new().add_modifier(Modifier::BOLD));
    for (i, (text, style)) in lines.iter().enumerate() {
        let y = inner.y + 2 + i as u16;
        if y >= inner.bottom().saturating_sub(1) {
            break;
        }
        buf.set_stringn(inner.x, y, text, inner.width as usize, *style);
        if matches!(modal, Modal::Route { row, .. } if *row == i) {
            highlight(buf, Rect { x: inner.x, y, width: inner.width, height: 1 }, true);
        }
    }
    buf.set_stringn(inner.x, inner.bottom() - 1, keys, inner.width as usize, dim());
}
