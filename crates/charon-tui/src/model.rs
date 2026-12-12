//! What the screen shows and what each key does. Nothing here draws or talks to the service: keys turn into
//! requests, and responses and fresh status turn into state.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use charon::{
    Config,
    config::{Gate, LegCfg},
    core::{EndpointStat, LegStat, PassStat},
    frame,
};
use charon_service::{Edit, Request, Response, Status, proto::Found};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Endpoints,
    Routes,
    Discovered,
}

/// A line of the endpoint list: something routes can name, or a program routes pass through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item {
    Endpoint(usize),
    Program(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Then {
    /// "name address"
    AddEndpoint,
    /// "A -> C" or "A <> C"
    AddRoute,
    /// "name address-of-side-a address-of-side-b"
    AddProgram,
    /// A name for the discovered link.
    AddFound(String),
    SetLink(String),
    Detail {
        path: String,
        key: &'static str,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Modal {
    Prompt {
        title: String,
        hint: String,
        text: String,
        then: Then,
    },
    /// The service refused because a vehicle is armed (or the step removes something): `request` goes ahead.
    Confirm {
        text: String,
        /// What `y` does, in a word or two.
        yes: String,
        request: Request,
    },
    /// One leg's settings, with the selected row.
    Route {
        from: String,
        to: String,
        row: usize,
    },
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Nothing,
    Quit,
    Send(Vec<Request>),
}

/// The keys of a `[[route]]` entry, in the order the editor lists them.
/// Rates are averaged over this long.
const RATE_WINDOW: Duration = Duration::from_secs(2);

pub const DETAIL_KEYS: [&str; 10] = [
    "enabled",
    "allow_msgs",
    "block_msgs",
    "allow_src_sys",
    "block_src_sys",
    "allow_src_comp",
    "block_src_comp",
    "allow_target_sys",
    "disarmed_only",
    "via",
];

/// Frames in and out so far, by endpoint name.
type Counts = HashMap<String, (u64, u64)>;

/// Two endpoints and the routes between them: `forward` from `a` to `b`, `back` from `b` to `a`.
pub struct Pair<'a> {
    pub a: &'a str,
    pub b: &'a str,
    pub forward: Option<&'a LegStat>,
    pub back: Option<&'a LegStat>,
}

pub struct App {
    pub status: Option<Status>,
    /// The running config, for what the counters don't say: addresses, filters, groups.
    pub config: Option<Config>,
    pub text: String,
    pub found: Vec<Found>,
    pub notes: Vec<String>,
    /// Frames per second in and out, by endpoint name.
    pub rates: HashMap<String, (f64, f64)>,
    /// Counters as read over the last couple of seconds, oldest first: rates are taken across all of it, so a
    /// once-a-second sender reads 1.0 and not 0 and 2.0 by turns.
    history: std::collections::VecDeque<(Instant, Counts)>,
    pub focus: Focus,
    pub item: usize,
    /// The selected line of the route list, and whether its right-to-left direction is the one picked.
    pub route: usize,
    pub back: bool,
    pub found_at: usize,
    pub modal: Option<Modal>,
    /// The last thing the service said about a change, and whether it was a refusal.
    pub message: Option<(String, bool)>,
    /// Why there is no service to talk to.
    pub offline: Option<String>,
}

impl Default for App {
    fn default() -> App {
        App {
            status: None,
            config: None,
            text: String::new(),
            found: Vec::new(),
            notes: Vec::new(),
            rates: HashMap::new(),
            history: Default::default(),
            focus: Focus::Endpoints,
            item: 0,
            route: 0,
            back: false,
            found_at: 0,
            modal: None,
            message: None,
            offline: None,
        }
    }
}

/// A route setting as typed, as the TOML the config takes. A bare list of words is what people type:
/// `ATTITUDE, PARAM_*` becomes `["ATTITUDE", "PARAM_*"]`. Nothing typed takes the setting away.
pub fn typed_value(key: &str, text: &str) -> Option<String> {
    match text.trim() {
        "" => None,
        t if t.starts_with('[') || t == "true" || t == "false" => Some(t.to_string()),
        t => {
            let words = t.split([',', ' ']).filter(|w| !w.is_empty());
            let quoted = |w: &str| {
                if w.parse::<u32>().is_ok() && !key.ends_with("msgs") && key != "disarmed_only" {
                    w.to_string()
                } else {
                    format!("{w:?}")
                }
            };
            Some(format!("[{}]", words.map(quoted).collect::<Vec<_>>().join(", ")))
        }
    }
}

impl App {
    pub fn endpoints(&self) -> &[EndpointStat] {
        self.status.as_ref().map_or(&[], |s| &s.snapshot.endpoints)
    }

    pub fn programs(&self) -> &[PassStat] {
        self.status.as_ref().map_or(&[], |s| &s.snapshot.passes)
    }

    pub fn items(&self) -> Vec<Item> {
        let (e, p) = (self.endpoints().len(), self.programs().len());
        (0..e).map(Item::Endpoint).chain((0..p).map(Item::Program)).collect()
    }

    pub fn item_name(&self, item: Item) -> &str {
        match item {
            Item::Endpoint(i) => &self.endpoints()[i].name,
            Item::Program(i) => &self.programs()[i].name,
        }
    }

    pub fn leg(&self, from: &str, to: &str) -> Option<&LegStat> {
        self.status.as_ref()?.snapshot.legs.iter().find(|l| l.from == from && l.to == to)
    }

    pub fn leg_cfg(&self, from: &str, to: &str) -> Option<&LegCfg> {
        self.config.as_ref()?.legs.iter().find(|l| l.from == from && l.to == to)
    }

    /// The route list: one line per two endpoints with a route between them, in the order the routes appear.
    pub fn pairs(&self) -> Vec<Pair<'_>> {
        let mut out: Vec<Pair> = Vec::new();
        for leg in self.status.iter().flat_map(|s| &s.snapshot.legs) {
            match out.iter_mut().find(|p| p.a == leg.to && p.b == leg.from) {
                Some(pair) => pair.back = Some(leg),
                None => out.push(Pair { a: &leg.from, b: &leg.to, forward: Some(leg), back: None }),
            }
        }
        out
    }

    /// The picked direction of the selected line as (from, to). There may be no route in that direction yet.
    pub fn selected_leg(&self) -> Option<(&str, &str)> {
        let pairs = self.pairs();
        let pair = pairs.get(self.route)?;
        Some(if self.back { (pair.b, pair.a) } else { (pair.a, pair.b) })
    }

    pub fn armed(&self, endpoint: &EndpointStat) -> bool {
        endpoint.systems.iter().any(|s| s.armed == Some(true))
    }

    /// Fresh state from the service.
    pub fn update(&mut self, status: Status, text: String, found: Vec<Found>, notes: Vec<String>, now: Instant) {
        let counts: HashMap<String, (u64, u64)> =
            status.snapshot.endpoints.iter().map(|e| (e.name.clone(), (e.frames_in, e.frames_out))).collect();
        while self.history.len() > 1 && now.saturating_duration_since(self.history[1].0) >= RATE_WINDOW {
            self.history.pop_front();
        }
        // each endpoint against the oldest reading that has it, so a new one shows a rate at once
        self.rates = counts
            .iter()
            .filter_map(|(name, (i, o))| {
                let (at, (bi, bo)) = self.history.iter().find_map(|(at, c)| Some((at, c.get(name)?)))?;
                let secs = now.saturating_duration_since(*at).as_secs_f64();
                (secs >= 0.2)
                    .then(|| (name.clone(), (i.saturating_sub(*bi) as f64 / secs, o.saturating_sub(*bo) as f64 / secs)))
            })
            .collect();
        self.history.push_back((now, counts));
        if text != self.text || self.config.is_none() {
            self.config = Config::parse(&text).ok().map(|l| l.config);
            self.text = text;
        }
        self.status = Some(status);
        self.found = found;
        self.notes = notes;
        self.offline = None;
        self.clamp();
    }

    fn clamp(&mut self) {
        let items = self.items().len();
        self.item = self.item.min(items.saturating_sub(1));
        self.route = self.route.min(self.pairs().len().saturating_sub(1));
        self.found_at = self.found_at.min(self.found.len().saturating_sub(1));
    }

    /// What the service answered to a request this screen sent.
    pub fn on_response(&mut self, request: &Request, response: Response) {
        match response {
            Response::Armed { endpoints } => {
                let forced = match request.clone() {
                    Request::Edit { edit, .. } => Request::Edit { edit, force: true },
                    Request::ConfigSet { text, .. } => Request::ConfigSet { text, force: true },
                    other => other,
                };
                let what = match &forced {
                    Request::Edit { edit, .. } => match edit {
                        Edit::EndpointAdd { name, .. } | Edit::ProgramAdd { name, .. } => format!("Add {name}"),
                        Edit::EndpointRemove { name } => format!("Remove {name}"),
                        Edit::EndpointSet { name, key, .. } => format!("Change {key} of {name}"),
                        Edit::RouteAdd { path } => format!("Add route {path}"),
                        Edit::RouteRemove { path } => format!("Remove route {path}"),
                        Edit::DetailSet { path, key, .. } => format!("Change {key} of {path}"),
                        Edit::EndpointRename { name, to } => format!("Rename {name} to {to}"),
                        Edit::TlogSet { key, .. } => format!("Change the recording setting {key}"),
                    },
                    _ => "Change the config".to_string(),
                };
                let text = format!("{what}? A vehicle on {} is armed and this reaches it.", endpoints.join(", "));
                self.modal = Some(Modal::Confirm { text, yes: "do it while armed".into(), request: forced });
            }
            Response::Issues { errors, .. } if !errors.is_empty() => {
                self.message = Some((errors.iter().map(|e| e.text.clone()).collect::<Vec<_>>().join("; "), true));
            }
            Response::Error { text } => self.message = Some((text, true)),
            Response::Issues { .. } => self.message = None,
            _ => {}
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Outcome {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Outcome::Quit;
        }
        match self.modal.take() {
            Some(modal) => self.modal_key(modal, key),
            None => self.screen_key(key),
        }
    }

    fn modal_key(&mut self, modal: Modal, key: KeyEvent) -> Outcome {
        match (modal, key.code) {
            (_, KeyCode::Esc) => Outcome::Nothing,
            // only y: Enter is too easy to hit twice
            (Modal::Confirm { request, .. }, KeyCode::Char('y')) => Outcome::Send(vec![request]),
            (Modal::Confirm { .. }, KeyCode::Char('n')) => Outcome::Nothing,
            (Modal::Prompt { text, then, .. }, KeyCode::Enter) => self.prompted(text.trim(), then),
            (Modal::Prompt { title, hint, mut text, then }, code) => {
                match code {
                    KeyCode::Char(c) => text.push(c),
                    KeyCode::Backspace => drop(text.pop()),
                    _ => {}
                }
                self.modal = Some(Modal::Prompt { title, hint, text, then });
                Outcome::Nothing
            }
            (Modal::Route { from, to, row }, code) => {
                let mut row = row;
                let mut out = Outcome::Nothing;
                match code {
                    KeyCode::Up => row = row.saturating_sub(1),
                    KeyCode::Down => row = (row + 1).min(DETAIL_KEYS.len() - 1),
                    KeyCode::Char(' ') | KeyCode::Enter if DETAIL_KEYS[row] == "enabled" => {
                        let on = self.leg(&from, &to).is_none_or(|l| l.enabled);
                        out = self.detail(&from, &to, "enabled", on.then(|| "false".to_string()));
                    }
                    KeyCode::Enter => {
                        let key = DETAIL_KEYS[row];
                        let path = self.detail_path(&from, &to, key);
                        let text = self.detail_value(&from, &to, key).unwrap_or_default();
                        let hint = match key {
                            "via" => "program names in the order crossed; empty to remove".to_string(),
                            "disarmed_only" => "true, or message names; empty to remove".to_string(),
                            k if k.ends_with("msgs") => "names, ids or globs like PARAM_*; empty to remove".to_string(),
                            _ => "numbers; empty to remove".to_string(),
                        };
                        self.modal = Some(Modal::Prompt {
                            title: format!("{path}  {key}"),
                            hint,
                            text,
                            then: Then::Detail { path, key },
                        });
                        return Outcome::Nothing;
                    }
                    KeyCode::Delete | KeyCode::Backspace => out = self.detail(&from, &to, DETAIL_KEYS[row], None),
                    _ => {}
                }
                self.modal = Some(Modal::Route { from, to, row });
                out
            }
            (modal, _) => {
                self.modal = Some(modal);
                Outcome::Nothing
            }
        }
    }

    fn prompted(&mut self, text: &str, then: Then) -> Outcome {
        let edit = match then {
            Then::AddEndpoint => match text.split_once(char::is_whitespace) {
                Some((name, link)) => Edit::EndpointAdd { name: name.to_string(), link: link.trim().to_string() },
                None => {
                    self.message = Some(("a name, a space, then an address like udpin:0.0.0.0:14551".into(), true));
                    return Outcome::Nothing;
                }
            },
            Then::AddProgram => match text.split_whitespace().collect::<Vec<_>>()[..] {
                [name, a, b] => Edit::ProgramAdd { name: name.into(), a: a.into(), b: b.into() },
                _ => {
                    self.message = Some((
                        "a name, then the address of each side: gate udpout:127.0.0.1:14601 udpin:127.0.0.1:14602"
                            .into(),
                        true,
                    ));
                    return Outcome::Nothing;
                }
            },
            Then::AddRoute if text.is_empty() => return Outcome::Nothing,
            Then::AddRoute => Edit::RouteAdd { path: text.replace("<->", "<>").replace("<>", "<->") },
            Then::AddFound(_) if text.is_empty() => return Outcome::Nothing,
            Then::AddFound(link) => Edit::EndpointAdd { name: text.to_string(), link },
            Then::SetLink(name) => Edit::EndpointSet { name, key: "link".into(), value: Some(text.to_string()) },
            Then::Detail { path, key } => {
                let value = typed_value(key, text);
                Edit::DetailSet { path, key: key.to_string(), value }
            }
        };
        Outcome::Send(vec![Request::Edit { edit, force: false }])
    }

    fn detail(&self, from: &str, to: &str, key: &'static str, value: Option<String>) -> Outcome {
        let edit = Edit::DetailSet { path: self.detail_path(from, to, key), key: key.to_string(), value };
        Outcome::Send(vec![Request::Edit { edit, force: false }])
    }

    /// The `[[route]]` path a key of this leg is written under. `via` of a two-way route lives on the route as
    /// it is written in `routes`; everything else is per direction.
    pub fn detail_path(&self, from: &str, to: &str, key: &str) -> String {
        let two_way = self.leg_cfg(from, to).is_some_and(|l| l.two_way);
        if key == "via" && two_way {
            let (ab, ba) = (format!("{from} <-> {to}"), format!("{to} <-> {from}"));
            return if self.text.contains(&format!("\"{ba}\"")) { ba } else { ab };
        }
        format!("{from} -> {to}")
    }

    /// A leg's setting as it would be typed, or `None` when it isn't set.
    pub fn detail_value(&self, from: &str, to: &str, key: &str) -> Option<String> {
        let leg = self.leg_cfg(from, to)?;
        let msgs = |ids: &[u32]| {
            ids.iter()
                .map(|id| frame::msg_name(*id).map_or(id.to_string(), str::to_string))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let nums = |n: &[u8]| n.iter().map(u8::to_string).collect::<Vec<_>>().join(", ");
        let f = &leg.filter;
        match key {
            "enabled" => (!leg.enabled).then(|| "false".to_string()),
            "allow_msgs" => f.allow_msgs.as_deref().map(msgs),
            "block_msgs" => (!f.block_msgs.is_empty()).then(|| msgs(&f.block_msgs)),
            "allow_src_sys" => f.allow_src_sys.as_deref().map(nums),
            "block_src_sys" => (!f.block_src_sys.is_empty()).then(|| nums(&f.block_src_sys)),
            "allow_src_comp" => f.allow_src_comp.as_deref().map(nums),
            "block_src_comp" => (!f.block_src_comp.is_empty()).then(|| nums(&f.block_src_comp)),
            "allow_target_sys" => f.allow_target_sys.as_deref().map(nums),
            "disarmed_only" => match &leg.disarmed_only {
                Gate::Off => None,
                Gate::All => Some("true".to_string()),
                Gate::Msgs(ids) => Some(msgs(ids)),
            },
            "via" => {
                let mut via = leg.via.clone();
                if leg.via_back {
                    via.reverse(); // shown the way the route writes it
                }
                (!via.is_empty()).then(|| via.join(", "))
            }
            _ => None,
        }
    }

    fn screen_key(&mut self, key: KeyEvent) -> Outcome {
        let edit = |edit: Edit| Outcome::Send(vec![Request::Edit { edit, force: false }]);
        match (self.focus, key.code) {
            (_, KeyCode::Char('q')) => return Outcome::Quit,
            (_, KeyCode::Char('1')) => self.focus = Focus::Endpoints,
            (_, KeyCode::Char('2')) => self.focus = Focus::Routes,
            (_, KeyCode::Char('3')) => self.focus = Focus::Discovered,
            (_, KeyCode::Tab) => {
                self.focus = match self.focus {
                    Focus::Endpoints => Focus::Routes,
                    Focus::Routes => Focus::Discovered,
                    Focus::Discovered => Focus::Endpoints,
                }
            }
            (_, KeyCode::BackTab) => {
                self.focus = match self.focus {
                    Focus::Endpoints => Focus::Discovered,
                    Focus::Routes => Focus::Endpoints,
                    Focus::Discovered => Focus::Routes,
                }
            }
            (Focus::Endpoints, KeyCode::Up) => self.item = self.item.saturating_sub(1),
            (Focus::Endpoints, KeyCode::Down) => self.item += 1,
            (Focus::Endpoints, KeyCode::Char('a')) => {
                self.modal = Some(Modal::Prompt {
                    title: "Add endpoint".into(),
                    hint: "name address, e.g. gcs udpout:127.0.0.1:14550".into(),
                    text: String::new(),
                    then: Then::AddEndpoint,
                });
            }
            (Focus::Endpoints, KeyCode::Char('p')) => {
                self.modal = Some(Modal::Prompt {
                    title: "Add program".into(),
                    hint: "name, where Charon sends to it (side a), where it sends back (side b)".into(),
                    text: String::new(),
                    then: Then::AddProgram,
                });
            }
            (Focus::Endpoints, code) => {
                let Some(&item) = self.items().get(self.item) else { return Outcome::Nothing };
                let name = self.item_name(item).to_string();
                let cfg = self.config.as_ref().and_then(|c| c.endpoint(&name));
                match code {
                    KeyCode::Char('e') => {
                        let on = cfg.is_none_or(|c| c.enabled);
                        return edit(Edit::EndpointSet {
                            name,
                            key: "enabled".into(),
                            value: on.then(|| "false".into()),
                        });
                    }
                    KeyCode::Char('t') if matches!(item, Item::Endpoint(_)) => {
                        let on = cfg.is_some_and(|c| c.tlog);
                        return edit(Edit::EndpointSet {
                            name,
                            key: "tlog".into(),
                            value: (!on).then(|| "true".into()),
                        });
                    }
                    KeyCode::Char('d') | KeyCode::Delete => {
                        let request = Request::Edit { edit: Edit::EndpointRemove { name: name.clone() }, force: false };
                        self.modal = Some(Modal::Confirm {
                            text: format!("Remove {name} and its routes?"),
                            yes: "remove".into(),
                            request,
                        });
                    }
                    KeyCode::Enter => {
                        if let Some(charon::config::Kind::Link(addr)) = cfg.map(|c| &c.kind) {
                            self.modal = Some(Modal::Prompt {
                                title: format!("{name}  link"),
                                hint: "udpin:  udpout:  tcp:  tcpin:  serial:".into(),
                                text: addr.to_string(),
                                then: Then::SetLink(name),
                            });
                        }
                    }
                    _ => {}
                }
            }
            (Focus::Routes, KeyCode::Up) => self.route = self.route.saturating_sub(1),
            (Focus::Routes, KeyCode::Down) => self.route += 1,
            (Focus::Routes, KeyCode::Left) => self.back = true,
            (Focus::Routes, KeyCode::Right) => self.back = false,
            (Focus::Routes, KeyCode::Char('a')) => {
                self.modal = Some(Modal::Prompt {
                    title: "Add route".into(),
                    hint: "fc -> gcs for one way, fc <> gcs for both".into(),
                    text: String::new(),
                    then: Then::AddRoute,
                });
            }
            (Focus::Routes, code) => {
                let Some((from, to)) = self.selected_leg().map(|(f, t)| (f.to_string(), t.to_string())) else {
                    return Outcome::Nothing;
                };
                let leg = self.leg(&from, &to);
                let path = format!("{from} -> {to}");
                match (code, leg) {
                    (KeyCode::Char(' ' | 'd') | KeyCode::Enter | KeyCode::Delete, Some(l)) if l.auto => {
                        self.message =
                            Some((format!("{from} and {to} are both auto: they route between themselves"), true));
                    }
                    (KeyCode::Char('b'), None) => return edit(Edit::RouteAdd { path }),
                    (KeyCode::Char('d') | KeyCode::Delete, Some(_)) => return edit(Edit::RouteRemove { path }),
                    (KeyCode::Char(' '), Some(l)) => {
                        return self.detail(&from, &to, "enabled", l.enabled.then(|| "false".to_string()));
                    }
                    (KeyCode::Enter, Some(_)) => self.modal = Some(Modal::Route { from, to, row: 0 }),
                    _ => {}
                }
            }
            (Focus::Discovered, KeyCode::Up) => self.found_at = self.found_at.saturating_sub(1),
            (Focus::Discovered, KeyCode::Down) => self.found_at += 1,
            (Focus::Discovered, KeyCode::Char('s')) => {
                let on = self.status.as_ref().is_some_and(|s| s.discovering);
                return Outcome::Send(vec![if on { Request::DiscoverStop } else { Request::DiscoverStart }]);
            }
            (Focus::Discovered, KeyCode::Char('c')) => return Outcome::Send(vec![Request::DiscoverClear]),
            (Focus::Discovered, KeyCode::Char('a') | KeyCode::Enter) => {
                if let Some(f) = self.found.get(self.found_at) {
                    self.modal = Some(Modal::Prompt {
                        title: format!("Add {}", f.link),
                        hint: "a name for the endpoint".into(),
                        text: String::new(),
                        then: Then::AddFound(f.link.clone()),
                    });
                }
            }
            _ => {}
        }
        self.clamp();
        Outcome::Nothing
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sample;

    fn press(app: &mut App, code: KeyCode) -> Outcome {
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn edit(outcome: Outcome) -> Edit {
        match outcome {
            Outcome::Send(mut r) => match r.remove(0) {
                Request::Edit { edit, force: false } => edit,
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_once_a_second_sender_reads_one_per_second() {
        let mut app = App::default();
        let start = Instant::now();
        let mut status = sample::status();
        let mut seen = Vec::new();
        for half in 0..10u64 {
            status.snapshot.endpoints[0].frames_in = 100 + half / 2;
            app.update(status.clone(), String::new(), vec![], vec![], start + Duration::from_millis(500 * half));
            if half >= 4 {
                seen.push(app.rates[&status.snapshot.endpoints[0].name].0);
            }
        }
        assert!(seen.iter().all(|r| (0.9..=1.1).contains(r)), "{seen:?}");
    }

    #[test]
    fn the_route_list_pairs_directions_and_keys_act_on_the_picked_one() {
        let mut app = sample::app();
        app.focus = Focus::Routes;
        let lines: Vec<(String, bool, bool)> =
            app.pairs().iter().map(|p| (format!("{} {}", p.a, p.b), p.forward.is_some(), p.back.is_some())).collect();
        assert_eq!(
            lines,
            [
                ("fc gcs".to_string(), true, true),
                ("fc planner".to_string(), true, true),
                ("fc logger".to_string(), true, false)
            ]
        );
        press(&mut app, KeyCode::Left);
        assert_eq!(edit(press(&mut app, KeyCode::Char('d'))), Edit::RouteRemove { path: "gcs -> fc".into() });
        let off = Edit::DetailSet { path: "gcs -> fc".into(), key: "enabled".into(), value: Some("false".into()) };
        assert_eq!(edit(press(&mut app, KeyCode::Char(' '))), off);
        app.route = 2;
        assert_eq!(press(&mut app, KeyCode::Enter), Outcome::Nothing, "no route from logger to fc to open");
        assert_eq!(edit(press(&mut app, KeyCode::Char('b'))), Edit::RouteAdd { path: "logger -> fc".into() });
        press(&mut app, KeyCode::Char('a'));
        for c in "gcs <> planner".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert_eq!(edit(press(&mut app, KeyCode::Enter)), Edit::RouteAdd { path: "gcs <-> planner".into() });
    }

    #[test]
    fn an_armed_refusal_asks_and_only_y_goes_ahead() {
        let mut app = sample::app();
        let request = Request::Edit { edit: Edit::RouteRemove { path: "gcs -> fc".into() }, force: false };
        app.on_response(&request, Response::Armed { endpoints: vec!["fc".into()] });
        assert_eq!(press(&mut app, KeyCode::Enter), Outcome::Nothing);
        assert!(app.modal.is_some(), "Enter doesn't answer it");
        let forced = Request::Edit { edit: Edit::RouteRemove { path: "gcs -> fc".into() }, force: true };
        assert_eq!(press(&mut app, KeyCode::Char('y')), Outcome::Send(vec![forced]));
        assert!(app.modal.is_none());
    }

    #[test]
    fn route_settings_are_typed_as_plain_words() {
        let mut app = sample::app();
        app.focus = Focus::Routes;
        app.route = 1;
        app.back = true;
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        for c in "ATTITUDE, PARAM_*".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        let value = Some(r#"["ATTITUDE", "PARAM_*"]"#.to_string());
        assert_eq!(
            edit(press(&mut app, KeyCode::Enter)),
            Edit::DetailSet { path: "planner -> fc".into(), key: "block_msgs".into(), value }
        );
        // via of a two-way route is written on the route as routes has it
        assert_eq!(app.detail_path("gcs", "fc", "via"), "fc <-> gcs");
        assert_eq!(app.detail_value("gcs", "fc", "via").as_deref(), Some("guard"));
        assert_eq!(app.detail_value("planner", "fc", "disarmed_only").as_deref(), Some("PARAM_SET, MISSION_ITEM_INT"));
    }
}
