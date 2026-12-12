//! Charon's window: one routing canvas. Endpoints are cards, routes are the lines between them, and whatever is
//! selected opens in a panel at the right. This crate only draws and reports what the user did; the service
//! does the routing.

use std::collections::HashMap;

use charon::{
    config::{Kind, OnFail},
    core::PassState,
    frame::msg_name,
    link,
};
use charon_service::proto::{Edit, Request, Response};
use charon_tui::model::{App, Pair, typed_value};
use vitrum::{
    Color, CursorIcon, Fonts, Input, Memory, Pt, Rect, Scene, Theme, Ui,
    canvas::{Event, Look, Port, PortRef, Sel, Side, View},
    pt,
    ui::{Align, Save, WindowIcon, id},
};

pub const TITLE_H: f32 = 44.0;
const LIST_W: f32 = 216.0;
const PANEL_W: f32 = 320.0;
const CARD: (f32, f32) = (212.0, 84.0);
/// The port under an endpoint card that new routes are drawn from.
const SPARE: u32 = 1000;
/// The accents offered in Settings. The first, the kit's neutral, is the default.
pub const ACCENTS: [(&str, Option<u32>); 5] = [
    ("Neutral", None),
    ("Lime", Some(0xbef23c)),
    ("Blue", Some(0x6aa8ff)),
    ("Violet", Some(0xb79bff)),
    ("Orange", Some(0xff9b5e)),
];

/// A form open in the side panel.
#[derive(Debug, Clone, PartialEq)]
pub enum Form {
    /// `kind` is one of [`conn::KINDS`]; `a` and `b` are its two fields.
    Endpoint {
        name: String,
        kind: usize,
        a: String,
        b: String,
    },
    Program {
        name: String,
        a: String,
        b: String,
    },
}

/// A change that reaches an armed vehicle, waiting for a held button.
#[derive(Debug, Clone, PartialEq)]
pub struct Confirm {
    pub armed: String,
    pub what: String,
    pub action: String,
    /// What the held button does.
    pub then: Then,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Then {
    /// Nothing: a picture of the box.
    Nothing,
    Send(Request),
    Act(Act),
}

/// What the window itself should do, for whoever owns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Minimize,
    Maximize,
    /// The close button: the window goes, the routing stays.
    Close,
    /// End the app; a service this window started ends with it.
    Quit,
    /// Stop the service, whoever started it, and end the app.
    Stop,
    ShowFolder,
}

pub mod conn;
pub mod layout;
pub mod service;

pub struct Gui {
    pub app: App,
    pub fonts: Fonts,
    pub mem: Memory,
    pub theme: Theme,
    /// Which of [`ACCENTS`] is in use (kept with the layout, not in the routing config).
    pub accent: usize,
    pub view: View,
    /// Where each card is (kept in layout.toml, apart from the routing config).
    pub at: HashMap<String, Pt>,
    /// What is selected on the canvas; its details fill the side panel.
    pub sel: Option<Sel>,
    pub form: Option<Form>,
    pub confirm: Option<Confirm>,
    pub settings: bool,
    /// Which direction of the selected route the panel shows: false is a to b.
    pub back: bool,
    /// Requests for the service, in the order the user made them. The owner sends them and hands each answer
    /// to [`Gui::on_response`].
    pub send: Vec<Request>,
    pub acts: Vec<Act>,
    /// A card was moved or the accent changed: layout.toml should be written.
    pub moved: bool,
    /// Why the service refused the last change.
    pub message: Option<String>,
    /// From the last frame: the cursor, where clicks go to controls, and when to draw again without input.
    pub frame: (CursorIcon, Vec<Rect>, Option<f64>),
    /// Text a box copied (Ctrl+C) in the last frame.
    pub clipboard: Option<String>,
    /// Where a heard address was dropped on the canvas: the endpoint made from it goes there.
    drop_at: Option<Pt>,
    /// Text boxes: what is typed, and the saved value it was typed over.
    drafts: HashMap<String, (String, String)>,
}

/// One line on the canvas: a route, or one stretch of a route that crosses programs.
struct Wire {
    id: u64,
    pair: usize,
    from: String,
    to: String,
    /// Frames go from `from` to `to`, and the other way: `None` no such direction, `Some(on)`.
    forward: Option<bool>,
    back: Option<bool>,
    look: Look,
}

fn num(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

fn rate(r: f64) -> String {
    match r {
        r if r < 0.05 => "0".into(),
        r if r < 10.0 => format!("{r:.1}"),
        r => format!("{r:.0}"),
    }
}

fn short(addr: &str) -> String {
    addr.replace("0.0.0.0:", ":").replace("127.0.0.1:", "local:")
}

impl Gui {
    pub fn new(app: App) -> Gui {
        Gui {
            app,
            fonts: Fonts::new(),
            mem: Memory::default(),
            theme: Theme::default(),
            accent: 0,
            view: View::default(),
            at: HashMap::new(),
            sel: None,
            form: None,
            confirm: None,
            settings: false,
            back: false,
            send: Vec::new(),
            acts: Vec::new(),
            moved: false,
            message: None,
            frame: Default::default(),
            clipboard: None,
            drop_at: None,
            drafts: HashMap::new(),
        }
    }

    pub fn set_accent(&mut self, i: usize) {
        self.accent = i;
        self.theme = match ACCENTS[i].1 {
            Some(h) => Theme::default().with_accent(Color::hex(h)),
            None => Theme::default(),
        };
    }

    fn edit(&mut self, edit: Edit) {
        self.message = None;
        self.send.push(Request::Edit { edit, force: false });
    }

    /// What the service answered to a request from [`Gui::send`].
    pub fn on_response(&mut self, request: &Request, response: Response) {
        match response {
            Response::Armed { endpoints } => {
                let (what, action) = match request {
                    Request::Edit { edit, .. } => match edit {
                        Edit::EndpointRemove { name } => {
                            (format!("Removing {name} changes what reaches it."), "remove")
                        }
                        Edit::RouteRemove { path } => (format!("Removing {path} changes what reaches it."), "remove"),
                        Edit::RouteAdd { path } => (format!("Adding {path} changes what reaches it."), "add"),
                        Edit::EndpointAdd { name, .. } | Edit::ProgramAdd { name, .. } => {
                            (format!("Adding {name} changes what reaches it."), "add")
                        }
                        Edit::EndpointRename { name, to } => {
                            (format!("Renaming {name} to {to} reopens its route."), "rename")
                        }
                        Edit::EndpointSet { name, key, .. } => {
                            (format!("Changing {key} of {name} reaches it."), "change")
                        }
                        Edit::DetailSet { path, key, .. } => {
                            (format!("Changing {key} of {path} reaches it."), "change")
                        }
                        Edit::TlogSet { .. } => ("This change reaches it.".to_string(), "change"),
                    },
                    _ => ("This change reaches it.".to_string(), "change"),
                };
                let forced = match request.clone() {
                    Request::Edit { edit, .. } => Request::Edit { edit, force: true },
                    other => other,
                };
                self.confirm = Some(Confirm {
                    armed: endpoints.join(", "),
                    what,
                    action: action.into(),
                    then: Then::Send(forced),
                });
            }
            Response::Issues { errors, .. } if !errors.is_empty() => {
                self.message = Some(errors.iter().map(|e| e.text.clone()).collect::<Vec<_>>().join("; "));
            }
            Response::Error { text } => self.message = Some(text),
            _ => {}
        }
    }

    /// The window is being closed for good (the tray's Quit). While a vehicle is armed this asks first, in the
    /// window, and returns false.
    pub fn may_quit(&mut self, act: Act) -> bool {
        let armed: Vec<&str> =
            self.app.endpoints().iter().filter(|e| self.app.armed(e)).map(|e| e.name.as_str()).collect();
        if armed.is_empty() {
            return true;
        }
        self.confirm = Some(Confirm {
            armed: armed.join(", "),
            what: "Quitting stops the routing.".into(),
            action: "quit".into(),
            then: Then::Act(act),
        });
        false
    }

    /// Cards that have no place yet (new, or a first run) go to the first free spot of a grid.
    fn place(&mut self) {
        let names: Vec<String> = (self.app.endpoints().iter().map(|e| e.name.clone()))
            .chain(self.app.programs().iter().map(|p| p.name.clone()))
            .collect();
        for name in names {
            if self.at.contains_key(&name) {
                continue;
            }
            let free = |p: Pt| {
                !self.at.values().any(|q| (q.x - p.x).abs() < CARD.0 + 20.0 && (q.y - p.y).abs() < CARD.1 + 20.0)
            };
            let spot = self.drop_at.take().filter(|p| free(*p)).unwrap_or_else(|| {
                (0..400)
                    .map(|i| pt(30.0 + (i / 4) as f32 * 266.0, 50.0 + (i % 4) as f32 * 140.0))
                    .find(|p| free(*p))
                    .unwrap_or(pt(30.0, 50.0))
            });
            self.at.insert(name, spot);
            self.moved = true;
        }
    }

    /// The text of box `key`, following the saved `value` until someone types in it.
    fn draft(&mut self, key: &str, value: &str) -> &mut String {
        let d = self.drafts.entry(key.to_string()).or_insert_with(|| (value.to_string(), value.to_string()));
        if d.0 == d.1 && d.1 != value {
            *d = (value.to_string(), value.to_string());
        }
        &mut d.0
    }

    /// The box was saved (Enter) or given up (Esc).
    fn settle(&mut self, key: &str, keep: bool) {
        if let Some(d) = self.drafts.get_mut(key) {
            if keep { d.1 = d.0.clone() } else { d.0 = d.1.clone() }
        }
    }

    fn node(&self, name: &str) -> u64 {
        let ends = self.app.endpoints().iter().map(|e| &e.name);
        let all = ends.chain(self.app.programs().iter().map(|p| &p.name));
        all.into_iter().position(|n| n == name).map_or(0, |i| i as u64 + 1)
    }

    fn name_of(&self, node: u64) -> Option<String> {
        let ends = self.app.endpoints().iter().map(|e| &e.name);
        ends.chain(self.app.programs().iter().map(|p| &p.name)).nth(node.checked_sub(1)? as usize).cloned()
    }

    fn wires(&self) -> Vec<Wire> {
        let mut out = Vec::new();
        for (i, p) in self.app.pairs().iter().enumerate() {
            let via: Vec<String> =
                self.app.leg_cfg(p.a, p.b).or(self.app.leg_cfg(p.b, p.a)).map(|l| l.via.clone()).unwrap_or_default();
            let stalled =
                via.iter().any(|v| self.app.programs().iter().any(|s| &s.name == v && s.forward != PassState::Through));
            let off = |name: &str| self.app.endpoints().iter().any(|e| e.name == name && !e.enabled);
            let (f, b) = (p.forward.map(|l| l.enabled), p.back.map(|l| l.enabled));
            let look = if off(p.a) || off(p.b) || !(f == Some(true) || b == Some(true)) {
                Look::Dim
            } else if stalled {
                Look::Dashed
            } else {
                Look::Solid
            };
            let stops: Vec<&str> =
                std::iter::once(p.a).chain(via.iter().map(|v| v.as_str())).chain(std::iter::once(p.b)).collect();
            for (k, s) in stops.windows(2).enumerate() {
                out.push(Wire {
                    id: (i as u64 + 1) * 16 + k as u64,
                    pair: i,
                    from: s[0].into(),
                    to: s[1].into(),
                    forward: f,
                    back: b,
                    look,
                });
            }
        }
        out
    }

    /// One frame of the window at `w` x `h`.
    pub fn draw(&mut self, input: &Input, w: f32, h: f32) -> Scene {
        self.place();
        let fonts = std::mem::take(&mut self.fonts);
        let mut mem = std::mem::take(&mut self.mem);
        let mut ui = Ui::new(&fonts, input, &mut mem);
        ui.theme = self.theme.clone();
        let th = self.theme.clone();

        let win = Rect::new(0.0, 0.0, w, h);
        ui.scene.rect(win, th.window());
        ui.scene.gradient(win.pts(), pt(0.0, 0.0), pt(0.0, 160.0), th.sheen(), th.sheen().alpha(0.0));
        ui.scene.hline(0.0, w, TITLE_H, th.rule());
        ui.text(Rect::new(18.0, 0.0, 120.0, TITLE_H), "Charon", th.name(), Align::Left);
        // what needs the user, and nothing when nothing does
        let mut x = 110.0;
        let armed: Vec<&str> =
            self.app.endpoints().iter().filter(|e| self.app.armed(e)).map(|e| e.name.as_str()).collect();
        if !armed.is_empty() {
            let s = format!("{} armed", armed.join(", "));
            let cw = fonts.width(&th.chip(), &s) + 20.0;
            ui.chip(Rect::new(x, 12.0, cw, 20.0), &s, th.warn, th.warn.alpha(0.14));
            x += cw + 10.0;
        }
        if let Some(e) = self.app.status.as_ref().and_then(|s| s.file_errors.first()) {
            let s = format!("charon.toml line {}: {}", e.line, e.text);
            ui.text(Rect::new(x, 0.0, w - x - 330.0, TITLE_H), &s, th.value().color(th.bad), Align::Left);
        } else if let Some(o) = self.app.offline.as_ref().or(self.message.as_ref()) {
            let o = fonts.ellipsize(&th.value(), o, w - x - 330.0);
            ui.text(Rect::new(x, 0.0, w - x - 330.0, TITLE_H), &o, th.value().color(th.bad), Align::Left);
        }
        let sw = fonts.width(&th.tab(), "Settings") + 28.0;
        if ui.tab(Rect::new(w - 3.0 * 46.0 - 18.0 - sw, 7.0, sw, 30.0), "Settings", self.settings) {
            self.settings = !self.settings;
        }
        let max = if input.maximized { WindowIcon::Restore } else { WindowIcon::Maximize };
        for (i, icon) in [WindowIcon::Minimize, max, WindowIcon::Close].into_iter().enumerate() {
            if ui.window_button(Rect::new(w - 3.0 * 46.0 + i as f32 * 46.0 - 6.0, 8.0, 40.0, 28.0), icon) {
                self.acts.push([Act::Minimize, Act::Maximize, Act::Close][i]);
            }
        }

        let body = Rect::new(0.0, TITLE_H, w, h - TITLE_H);
        if self.settings {
            self.settings_page(&mut ui, body);
        } else {
            self.canvas_page(&mut ui, body);
        }
        if let Some(c) = self.confirm.clone() {
            self.confirm_box(&mut ui, win, &c);
        }
        let (scene, cursor, interactive, redraw_in) = ui.finish();
        self.clipboard = mem.copy.take();
        self.mem = mem;
        self.fonts = fonts;
        self.frame = (cursor, interactive, redraw_in);
        scene
    }

    fn canvas_page(&mut self, ui: &mut Ui, body: Rect) {
        let th = ui.theme.clone();
        let selected = self.sel;
        let panel_open = self.form.is_some() || selected.is_some();
        let list = Rect::new(body.x, body.y, LIST_W, body.h);
        let panel_w = if panel_open { PANEL_W } else { 0.0 };
        let area = Rect::new(list.right(), body.y, body.w - LIST_W - panel_w, body.h);
        // thin lines mark the three parts; no fills
        ui.scene.line(pt(list.right(), body.y), pt(list.right(), body.bottom()), 1.0, th.rule());
        if panel_open {
            ui.scene.line(pt(area.right(), body.y), pt(area.right(), body.bottom()), 1.0, th.rule());
        }

        self.side_list(ui, list, selected);

        // the canvas
        let wires = self.wires();
        // each wire leaves a card on the side that faces the other card, one port per wire
        let centre = |g: &Gui, n: &str| g.at.get(n).map_or(0.0, |p| p.x + CARD.0 / 2.0);
        let mut ports: HashMap<String, Vec<Port>> = HashMap::new();
        let mut ends: Vec<(PortRef, PortRef)> = Vec::new();
        let mut used: HashMap<(String, bool), u32> = HashMap::new();
        for wi in &wires {
            let mut port = |g: &Gui, me: &str, other: &str| {
                let right = centre(g, other) >= centre(g, me);
                let k = used.entry((me.to_string(), right)).or_default();
                let list = ports.entry(me.to_string()).or_default();
                let p =
                    Port::new(list.len() as u32, if right { Side::Right } else { Side::Left }, 26.0 + *k as f32 * 22.0);
                *k += 1;
                list.push(p);
                PortRef { node: g.node(me), port: p.id }
            };
            let a = port(self, &wi.from, &wi.to);
            let b = port(self, &wi.to, &wi.from);
            ends.push((a, b));
        }
        let names: Vec<(String, bool)> = (self.app.endpoints().iter().map(|e| (e.name.clone(), false)))
            .chain(self.app.programs().iter().map(|p| (p.name.clone(), true)))
            .collect();
        // one more port under each endpoint: a new route is drawn from it to any port of another endpoint
        for (name, program) in &names {
            if !program {
                let list = ports.entry(name.clone()).or_default();
                list.push(Port::new(SPARE, Side::Bottom, CARD.0 / 2.0));
            }
        }
        let mut view = self.view;
        let mut at = std::mem::take(&mut self.at);
        let mut cv = ui.canvas(id("routes"), area, &mut view);
        cv.select(selected);
        for (wi, (a, b)) in wires.iter().zip(&ends) {
            cv.link(wi.id, *a, *b, wi.look);
        }
        for (name, program) in &names {
            let node = self.node(name);
            let p = at.entry(name.clone()).or_insert(pt(40.0, 40.0));
            let my_ports = ports.get(name).cloned().unwrap_or_default();
            let side = |s: Side| my_ports.iter().filter(|p| p.side == s).count();
            let most = side(Side::Left).max(side(Side::Right));
            let tall = CARD.1.max(26.0 + most.saturating_sub(1) as f32 * 22.0 + 26.0);
            cv.card(node, p, (CARD.0, tall), &my_ports, |ui, r, _| {
                if *program {
                    self.program_card(ui, r, name);
                } else {
                    self.endpoint_card(ui, r, name);
                }
            });
        }
        let mut picked = selected;
        let events = cv.finish();
        self.view = view;
        self.at = at;
        for e in events {
            match e {
                Event::Selected(s) => {
                    picked = s;
                    if s.is_some() {
                        self.form = None;
                    }
                }
                Event::Moved { .. } => self.moved = true,
                Event::Connect { from, to } => {
                    if let (Some(a), Some(b)) = (self.name_of(from.node), self.name_of(to.node)) {
                        self.edit(Edit::RouteAdd { path: format!("{a} <-> {b}") });
                    }
                }
                Event::Delete(Sel::Link(l)) => {
                    if let Some(wi) = wires.iter().find(|x| x.id == l) {
                        let pairs = self.app.pairs();
                        let path = pairs.get(wi.pair).map(|p| format!("{} <-> {}", p.a, p.b));
                        drop(pairs);
                        if let Some(path) = path {
                            self.edit(Edit::RouteRemove { path });
                            picked = None;
                        }
                    }
                }
                Event::Dropped { payload, at } => {
                    if let Some(f) = self.app.found.get(payload as usize) {
                        self.drop_at = Some(pt(at.x - CARD.0 / 2.0, at.y - CARD.1 / 2.0));
                        let (kind, a, b) = conn::split(&f.link);
                        self.form = Some(Form::Endpoint { name: String::new(), kind, a, b });
                        picked = None;
                    }
                }
                // an endpoint takes its routes and their rules with it: that is the panel's Remove, not a key
                Event::Delete(Sel::Card(_)) | Event::Rewire { .. } | Event::Open(_) => {}
            }
        }
        self.sel = picked;

        // arrowheads: which way each line carries frames. Hollow amber: that direction is switched off.
        ui.scene.clip(area);
        let to_screen = |p: Pt| pt(area.x + (p.x - view.x) * view.zoom, area.y + (p.y - view.y) * view.zoom);
        for (wi, (a, b)) in wires.iter().zip(&ends) {
            for (end, me, dir) in [(b, &wi.to, wi.forward), (a, &wi.from, wi.back)] {
                let (Some(on), Some(card), Some(port)) =
                    (dir, self.at.get(me), ports.get(me).and_then(|l| l.iter().find(|p| p.id == end.port)))
                else {
                    continue;
                };
                let right = port.side == Side::Right;
                let tip = to_screen(pt(if right { card.x + CARD.0 + 7.0 } else { card.x - 7.0 }, card.y + port.at));
                let s = if right { 1.0 } else { -1.0 };
                let tri = [tip, pt(tip.x + s * 9.0, tip.y - 5.0), pt(tip.x + s * 9.0, tip.y + 5.0)];
                let c = match wi.look {
                    Look::Solid => th.live,
                    Look::Dashed => th.text2,
                    Look::Dim => th.text3,
                };
                if on {
                    ui.scene.fill(tri.to_vec(), c);
                } else {
                    ui.scene.fill(tri.to_vec(), th.tint);
                    ui.scene.stroke(&tri, true, 1.4, th.warn);
                }
            }
        }
        if names.is_empty() {
            let r = Rect::new(area.x, area.cy() - 30.0, area.w, 24.0);
            ui.text(r, "No endpoints yet", th.name().color(th.text2), Align::Center);
            let r = Rect::new(area.x, area.cy(), area.w, 20.0);
            ui.text(r, "Drag one in from Heard, or add one by address.", th.value().color(th.text3), Align::Center);
        }
        ui.scene.unclip();

        if panel_open {
            let panel = Rect::new(area.right(), body.y, PANEL_W, body.h).inset(18.0, 16.0);
            match (self.form.clone(), selected) {
                (Some(f), _) => self.form_panel(ui, panel, f),
                (None, Some(Sel::Card(n))) => {
                    if let Some(name) = self.name_of(n) {
                        if self.app.programs().iter().any(|p| p.name == name) {
                            self.program_panel(ui, panel, &name);
                        } else {
                            self.endpoint_panel(ui, panel, &name);
                        }
                    }
                }
                (None, Some(Sel::Link(l))) => {
                    if let Some(wi) = wires.iter().find(|x| x.id == l) {
                        self.route_panel(ui, panel, wi.pair);
                    }
                }
                _ => {}
            }
        }
    }

    fn side_list(&mut self, ui: &mut Ui, list: Rect, selected: Option<Sel>) {
        let th = ui.theme.clone();
        let mut y = list.y + 16.0;
        let x = list.x + 18.0;
        let row = |y: f32| Rect::new(list.x + 8.0, y, list.w - 16.0, 30.0);
        ui.text(Rect::new(x, y, 150.0, 16.0), "Saved", th.label(), Align::Left);
        y += 24.0;
        let names: Vec<(String, String)> = self
            .app
            .endpoints()
            .iter()
            .map(|e| {
                let r = self.app.rates.get(&e.name).map_or(0.0, |r| r.0);
                (e.name.clone(), if !e.enabled { "off".into() } else { format!("{}/s", rate(r)) })
            })
            .chain(self.app.programs().iter().map(|p| (p.name.clone(), "program".to_string())))
            .collect();
        if names.is_empty() {
            ui.text(Rect::new(x, y, list.w - 36.0, 20.0), "Nothing saved", th.value().color(th.text3), Align::Left);
            y += 30.0;
        }
        for (name, value) in &names {
            let picked = selected == Some(Sel::Card(self.node(name)));
            if ui.list_row(row(y), name, value, picked).1 {
                self.sel = Some(Sel::Card(self.node(name)));
                self.form = None;
            }
            y += 32.0;
        }
        y += 14.0;
        ui.scene.hline(list.x, list.right(), y, th.rule());
        y += 14.0;
        let listening = self.app.status.as_ref().is_some_and(|s| s.discovering);
        ui.text(Rect::new(x, y, 80.0, 20.0), "Heard", th.label(), Align::Left);
        ui.text(Rect::new(list.right() - 122.0, y, 62.0, 20.0), "Listen", th.label(), Align::Right);
        if ui.toggle(Rect::new(list.right() - 52.0, y, 40.0, 20.0), listening) {
            self.send.push(if listening { Request::DiscoverStop } else { Request::DiscoverStart });
        }
        y += 28.0;
        if self.app.found.is_empty() {
            let s = if listening { "Nothing heard on 14550 or 14551" } else { "Not listening" };
            ui.text(Rect::new(x, y, list.w - 36.0, 20.0), s, th.value().color(th.text3), Align::Left);
            y += 30.0;
        }
        for (i, f) in self.app.found.clone().iter().enumerate() {
            let r = Rect::new(list.x + 8.0, y, list.w - 16.0, 44.0);
            ui.drag_source(r, i as u64, &short(&f.link));
            let quiet = f.last_heard_secs.is_some_and(|s| s > 5);
            let (h, _) = ui.area(r);
            if h {
                ui.scene.fill(r.round(th.radius_control), th.hover());
            }
            let name = th.value().color(if quiet { th.text3 } else { th.text });
            ui.text(Rect::new(r.x + 12.0, r.y + 4.0, r.w - 24.0, 18.0), &short(&f.link), name, Align::Left);
            let sys: Vec<String> = f.systems.iter().filter(|s| s.1 == 1).map(|s| s.0.to_string()).collect();
            let what = match (f.last_heard_secs, sys.is_empty()) {
                (None, _) => "serial port".to_string(),
                (Some(s), false) if s <= 5 => format!("vehicle {}", sys.join(", ")),
                (Some(s), _) if s <= 5 => "MAVLink".to_string(),
                (Some(s), _) => format!("last heard {s} s ago"),
            };
            ui.text(Rect::new(r.x + 12.0, r.y + 22.0, r.w - 24.0, 18.0), &what, th.label(), Align::Left);
            y += 46.0;
        }
        if !self.app.found.is_empty() && ui.link(Rect::new(x, y + 2.0, 60.0, 22.0), "Clear", true) {
            self.send.push(Request::DiscoverClear);
        }
        // adding by address, at the bottom
        let (bx, bw) = (list.x + 12.0, list.w - 24.0);
        let by = list.bottom() - 84.0;
        if ui.button(Rect::new(bx, by, bw, 30.0), "Add endpoint", matches!(self.form, Some(Form::Endpoint { .. }))) {
            self.form = Some(Form::Endpoint { name: String::new(), kind: 0, a: String::new(), b: String::new() });
            self.sel = None;
        }
        if ui.button(Rect::new(bx, by + 38.0, bw, 30.0), "Add program", matches!(self.form, Some(Form::Program { .. })))
        {
            self.form = Some(Form::Program { name: String::new(), a: String::new(), b: String::new() });
            self.sel = None;
        }
    }

    fn link_state(&self, name: &str) -> (String, Color) {
        let th = &self.theme;
        let Some(l) = self.app.status.as_ref().and_then(|s| s.snapshot.links.iter().find(|l| l.name == name)) else {
            return (String::new(), th.text3);
        };
        match &l.state {
            None => ("off".into(), th.text3),
            Some(link::State::Connected) => ("open".into(), th.text2),
            Some(link::State::Listening { peers: 0 }) => ("waiting".into(), th.text3),
            Some(link::State::Listening { peers }) => (format!("{peers} connected"), th.text2),
            Some(link::State::Retrying(_)) => ("retrying".into(), th.warn),
        }
    }

    fn addr(&self, link: &str) -> String {
        let s = self.app.status.as_ref();
        s.and_then(|s| s.snapshot.links.iter().find(|l| l.name == link)).map_or(String::new(), |l| l.addr.to_string())
    }

    fn endpoint_card(&self, ui: &mut Ui, r: Rect, name: &str) {
        let th = ui.theme.clone();
        let Some(e) = self.app.endpoints().iter().find(|e| e.name == name) else { return };
        let dim = !e.enabled;
        let x = r.x + 14.0;
        let w = r.w - 28.0;
        ui.text(
            Rect::new(x, r.y + 10.0, w - 70.0, 20.0),
            name,
            th.name().color(if dim { th.text3 } else { th.text }),
            Align::Left,
        );
        let (rin, _) = self.app.rates.get(name).copied().unwrap_or_default();
        let top = if dim { "off".to_string() } else { format!("{}/s", rate(rin)) };
        ui.text(Rect::new(r.right() - 84.0, r.y + 10.0, 70.0, 20.0), &top, th.value().color(th.text2), Align::Right);
        let line = if e.links.len() > 1 {
            let on = e.active.as_deref().unwrap_or("none");
            format!("{}  on {on}", e.links.join(" + "))
        } else {
            short(&self.addr(&e.links[0]))
        };
        ui.text(Rect::new(x, r.y + 34.0, w, 18.0), &line, th.value().color(th.text3), Align::Left);
        let vehicles: Vec<&charon::core::SystemStat> = e.systems.iter().filter(|s| s.compid == 1).collect();
        let (s, c) = if let Some(v) = vehicles.iter().find(|v| v.armed == Some(true)) {
            (format!("vehicle {} armed", v.sysid), th.warn)
        } else if let Some(v) = vehicles.first() {
            (format!("vehicle {}", v.sysid), th.text2)
        } else if e.links.len() == 1 {
            self.link_state(&e.links[0])
        } else {
            (String::new(), th.text3)
        };
        ui.text(Rect::new(x, r.y + 56.0, w, 18.0), &s, th.value().color(c), Align::Left);
        if self.app.status.as_ref().is_some_and(|s| s.snapshot.tlogs.iter().any(|t| t.endpoint == name)) {
            ui.text(Rect::new(r.right() - 84.0, r.y + 56.0, 70.0, 18.0), "recording", th.label(), Align::Right);
        }
    }

    fn program_card(&self, ui: &mut Ui, r: Rect, name: &str) {
        let th = ui.theme.clone();
        let Some(p) = self.app.programs().iter().find(|p| p.name == name) else { return };
        let x = r.x + 14.0;
        ui.text(Rect::new(x, r.y + 10.0, r.w - 28.0, 20.0), name, th.name(), Align::Left);
        ui.text(Rect::new(x, r.y + 34.0, r.w - 28.0, 18.0), "program", th.value().color(th.text3), Align::Left);
        let (s, c) = match p.forward {
            PassState::Unused => ("not on a route", th.text3),
            PassState::Through => ("frames pass through", th.text2),
            PassState::Bypassed => ("stalled, bypassed", th.warn),
            _ => ("stalled, route stopped", th.bad),
        };
        ui.text(Rect::new(x, r.y + 56.0, r.w - 28.0, 18.0), s, th.value().color(c), Align::Left);
    }

    /// A label over a text box; the draft lives here until Enter.
    #[allow(clippy::too_many_arguments)]
    fn field(
        &mut self,
        ui: &mut Ui,
        p: Rect,
        y: &mut f32,
        key: &str,
        label: &str,
        value: &str,
        hint: &str,
    ) -> Option<String> {
        let th = ui.theme.clone();
        ui.text(Rect::new(p.x, *y, p.w, 16.0), label, th.label(), Align::Left);
        let r = Rect::new(p.x, *y + 20.0, p.w, 32.0);
        *y += 62.0;
        self.text_box(ui, r, key, value, hint)
    }

    /// A text box over a saved value: what was typed, once, when Enter saves something new.
    fn text_box(&mut self, ui: &mut Ui, r: Rect, key: &str, value: &str, hint: &str) -> Option<String> {
        let text = self.draft(key, value);
        let dirty = text != value;
        let resp = ui.input(id(key), r, text, hint, Save::Draft { dirty });
        let typed = text.trim().to_string();
        if resp.escaped {
            self.settle(key, false);
        } else if resp.submitted {
            self.settle(key, true);
            return (typed != value).then_some(typed);
        }
        None
    }

    fn pair_row(ui: &mut Ui, p: Rect, y: &mut f32, label: &str, value: &str, c: Color) {
        let th = ui.theme.clone();
        let vw = ui.fonts.width(&th.value(), value) + 4.0;
        ui.text(Rect::new(p.x, *y, p.w - vw - 8.0, 22.0), label, th.value().color(th.text3), Align::Left);
        ui.text(Rect::new(p.right() - vw, *y, vw, 22.0), value, th.value().color(c), Align::Right);
        *y += 24.0;
    }

    fn switch_row(ui: &mut Ui, p: Rect, y: &mut f32, label: &str, on: bool) -> bool {
        let th = ui.theme.clone();
        ui.text(Rect::new(p.x, *y, p.w - 50.0, 28.0), label, th.value().color(th.text), Align::Left);
        let clicked = ui.toggle(Rect::new(p.right() - 36.0, *y, 40.0, 28.0), on);
        *y += 34.0;
        clicked
    }

    fn section(ui: &mut Ui, p: Rect, y: &mut f32, title: &str) {
        let th = ui.theme.clone();
        *y += 8.0;
        ui.scene.hline(p.x - 18.0, p.right() + 18.0, *y, th.rule());
        *y += 14.0;
        ui.text(Rect::new(p.x, *y, p.w, 16.0), title, th.label(), Align::Left);
        *y += 26.0;
    }

    fn endpoint_panel(&mut self, ui: &mut Ui, p: Rect, name: &str) {
        let th = ui.theme.clone();
        let Some(e) = self.app.endpoints().iter().find(|e| e.name == name).cloned() else { return };
        let mut y = p.y;
        ui.text(Rect::new(p.x, y, p.w, 24.0), name, th.name().with_size(18.0), Align::Left);
        y += 40.0;
        self.name_field(ui, p, &mut y, name);
        let set = |key: &str, value: Option<&str>| Edit::EndpointSet {
            name: name.to_string(),
            key: key.to_string(),
            value: value.map(str::to_string),
        };
        if e.links.len() > 1 {
            ui.text(Rect::new(p.x, y, p.w, 16.0), "Links, first is preferred", th.label(), Align::Left);
            y += 22.0;
            for l in &e.links {
                let (s, c) = self.link_state(l);
                let using = e.active.as_deref() == Some(l);
                let label = format!("{l}  {}", short(&self.addr(l)).replace("serial:", ""));
                Self::pair_row(
                    ui,
                    p,
                    &mut y,
                    &label,
                    if using { "in use" } else { &s },
                    if using { th.live } else { c },
                );
            }
            y += 8.0;
        } else {
            let addr = self.addr(&e.links[0]);
            if let Some(new) =
                self.field(ui, p, &mut y, &format!("{name}.link"), "Address", &addr, "udpin:0.0.0.0:14551")
                && !new.is_empty()
            {
                self.edit(set("link", Some(&new)));
            }
        }
        if Self::switch_row(ui, p, &mut y, "On", e.enabled) {
            self.edit(set("enabled", e.enabled.then_some("false")));
        }
        let tlog = self.app.status.as_ref().and_then(|s| s.snapshot.tlogs.iter().find(|t| t.endpoint == name)).cloned();
        let recording = self.app.config.as_ref().and_then(|c| c.endpoint(name)).map_or(tlog.is_some(), |c| c.tlog);
        if Self::switch_row(ui, p, &mut y, "Record a tlog", recording) {
            self.edit(set("tlog", (!recording).then_some("true")));
        }
        if let Some(t) = tlog {
            let s = format!("{}  {:.1} MB", t.path.display(), t.bytes as f64 / 1e6);
            let s = ui.fonts.ellipsize_start(&th.label(), &s, p.w);
            ui.text(Rect::new(p.x, y - 6.0, p.w, 18.0), &s, th.label(), Align::Left);
            y += 18.0;
        }
        Self::section(ui, p, &mut y, "Traffic");
        let (rin, rout) = self.app.rates.get(name).copied().unwrap_or_default();
        Self::pair_row(ui, p, &mut y, "In", &format!("{}   {}/s", num(e.frames_in), rate(rin)), th.text);
        Self::pair_row(ui, p, &mut y, "Out", &format!("{}   {}/s", num(e.frames_out), rate(rout)), th.text);
        if e.lost > 0 {
            Self::pair_row(ui, p, &mut y, "Lost on the way", &num(e.lost), th.warn);
        }
        if e.bad_crc > 0 {
            Self::pair_row(ui, p, &mut y, "Bad checksum", &num(e.bad_crc), th.warn);
        }
        if !e.systems.is_empty() {
            Self::section(ui, p, &mut y, "Heard here");
            for s in &e.systems {
                let what = match (s.compid, s.armed) {
                    (1, Some(true)) => "armed",
                    (1, Some(false)) => "disarmed",
                    _ => "",
                };
                let label = format!("{}/{}  {what}", s.sysid, s.compid);
                let c = if s.armed == Some(true) { th.warn } else { th.text };
                ui.text(Rect::new(p.x, y, p.w * 0.6, 22.0), &label, th.value().color(c), Align::Left);
                let age = format!("{:.1} s ago", s.age.as_secs_f64());
                ui.text(Rect::new(p.x + p.w * 0.5, y, p.w * 0.5, 22.0), &age, th.value().color(th.text3), Align::Right);
                y += 24.0;
            }
        }
        if ui.button_tone(Rect::new(p.x, p.bottom() - 32.0, 110.0, 30.0), "Remove", th.bad, false) {
            self.edit(Edit::EndpointRemove { name: name.to_string() });
            self.sel = None;
        }
    }

    /// The name box of an endpoint or program; a new name follows it everywhere, its card included.
    fn name_field(&mut self, ui: &mut Ui, p: Rect, y: &mut f32, name: &str) {
        if let Some(to) = self.field(ui, p, y, &format!("{name}.name"), "Name", name, "")
            && !to.is_empty()
        {
            if let Some(at) = self.at.get(name).copied() {
                self.at.insert(to.clone(), at);
            }
            self.edit(Edit::EndpointRename { name: name.to_string(), to });
        }
    }

    fn program_panel(&mut self, ui: &mut Ui, p: Rect, name: &str) {
        let th = ui.theme.clone();
        let Some(s) = self.app.programs().iter().find(|x| x.name == name).cloned() else { return };
        let mut y = p.y;
        ui.text(Rect::new(p.x, y, p.w, 24.0), name, th.name().with_size(18.0), Align::Left);
        y += 40.0;
        self.name_field(ui, p, &mut y, name);
        let set = |key: &str, value: Option<String>| Edit::EndpointSet {
            name: name.to_string(),
            key: key.to_string(),
            value,
        };
        let (a, b) = (self.addr(&format!("{name}:a")), self.addr(&format!("{name}:b")));
        let sides = |a: &str, b: &str| Some(format!("{{ a = {a:?}, b = {b:?} }}"));
        if let Some(new) = self.field(ui, p, &mut y, &format!("{name}.a"), "Side a, the route's first end", &a, "")
            && !new.is_empty()
        {
            self.edit(set("passthrough", sides(&new, &b)));
        }
        if let Some(new) = self.field(ui, p, &mut y, &format!("{name}.b"), "Side b, its other end", &b, "")
            && !new.is_empty()
        {
            self.edit(set("passthrough", sides(&a, &new)));
        }
        if Self::switch_row(ui, p, &mut y, "On", s.enabled) {
            self.edit(set("enabled", s.enabled.then(|| "false".to_string())));
        }
        ui.text(Rect::new(p.x, y, p.w, 16.0), "When it stalls", th.label(), Align::Left);
        y += 22.0;
        let stops = self
            .app
            .config
            .as_ref()
            .and_then(|c| c.endpoint(name))
            .is_some_and(|c| matches!(c.kind, Kind::Passthrough { on_fail: OnFail::Block, .. }));
        let bw = (p.w - 8.0) / 2.0;
        if ui.button(Rect::new(p.x, y, bw, 30.0), "Go around it", !stops) && stops {
            self.edit(set("on_fail", None));
        }
        if ui.button(Rect::new(p.x + bw + 8.0, y, bw, 30.0), "Stop route", stops) && !stops {
            self.edit(set("on_fail", Some("block".into())));
        }
        y += 38.0;
        Self::section(ui, p, &mut y, "Traffic");
        Self::pair_row(ui, p, &mut y, "Handed over", &num(s.sent), th.text);
        Self::pair_row(ui, p, &mut y, "Given back", &num(s.returned), th.text);
        if s.sent > s.returned {
            Self::pair_row(ui, p, &mut y, "Kept or dropped", &num(s.sent - s.returned), th.text2);
        }
        if ui.button_tone(Rect::new(p.x, p.bottom() - 32.0, 110.0, 30.0), "Remove", th.bad, false) {
            self.edit(Edit::EndpointRemove { name: name.to_string() });
            self.sel = None;
        }
    }

    fn route_panel(&mut self, ui: &mut Ui, p: Rect, pair: usize) {
        let th = ui.theme.clone();
        let pairs = self.app.pairs();
        let Some(Pair { a, b, forward, back }) = pairs.get(pair) else { return };
        let (a, b) = (a.to_string(), b.to_string());
        let (forward, back) = (forward.cloned(), back.cloned());
        drop(pairs);
        let mut y = p.y;
        ui.text(Rect::new(p.x, y, p.w, 24.0), &format!("{a} and {b}"), th.name().with_size(18.0), Align::Left);
        y += 40.0;
        // the two directions: each is switched, filtered and counted on its own
        for (i, (from, to, leg)) in [(&a, &b, &forward), (&b, &a, &back)].into_iter().enumerate() {
            let r = Rect::new(p.x - 8.0, y, p.w + 16.0, 36.0);
            let picked = self.back == (i == 1);
            let value = leg.as_ref().map_or("none".to_string(), |l| num(l.passed));
            let (_, clicked) =
                ui.list_row(Rect::new(r.x, r.y, r.w - 52.0, r.h), &format!("{from} to {to}"), &value, picked);
            if clicked {
                self.back = i == 1;
            }
            match leg {
                Some(l) => {
                    if ui.toggle(Rect::new(r.right() - 44.0, y, 40.0, 36.0), l.enabled) {
                        let value = l.enabled.then(|| "false".to_string());
                        let path = self.app.detail_path(from, to, "enabled");
                        self.edit(Edit::DetailSet { path, key: "enabled".into(), value });
                    }
                }
                None => {
                    if ui.link(Rect::new(r.right() - 44.0, y, 44.0, 36.0), "Add", true) {
                        self.edit(Edit::RouteAdd { path: format!("{from} -> {to}") });
                    }
                }
            }
            y += 40.0;
        }
        let (from, to, leg) = if self.back { (&b, &a, &back) } else { (&a, &b, &forward) };
        let Some(leg) = leg else {
            y += 12.0;
            let s = format!("Nothing goes from {from} to {to}.");
            ui.text(Rect::new(p.x, y, p.w, 20.0), &s, th.value().color(th.text3), Align::Left);
            return;
        };
        Self::section(ui, p, &mut y, &format!("Rules, {from} to {to}"));
        let rules = [
            ("via", "Through programs", "none"),
            ("allow_msgs", "Only these messages", "all"),
            ("block_msgs", "Never these messages", "none"),
            ("disarmed_only", "Only while disarmed", "nothing"),
            ("block_src_sys", "Not from systems", "none"),
        ];
        for (key, label, none) in rules {
            let value = self.app.detail_value(from, to, key).unwrap_or_default();
            let shown = value.trim_matches(['[', ']']).replace('"', "");
            ui.text(Rect::new(p.x, y, p.w, 16.0), label, th.label(), Align::Left);
            let k = format!("{from}>{to}.{key}");
            if let Some(new) = self.text_box(ui, Rect::new(p.x, y + 19.0, p.w, 30.0), &k, &shown, none) {
                let path = self.app.detail_path(from, to, key);
                self.edit(Edit::DetailSet { path, key: key.into(), value: typed_value(key, &new) });
            }
            y += 56.0;
        }
        Self::section(ui, p, &mut y, "Messages");
        let mut msgs = leg.msgs.clone();
        msgs.sort_by_key(|m| std::cmp::Reverse(m.1 + m.2));
        ui.text(Rect::new(p.right() - 150.0, y - 26.0, 80.0, 16.0), "passed", th.label(), Align::Right);
        ui.text(Rect::new(p.right() - 70.0, y - 26.0, 70.0, 16.0), "stopped", th.label(), Align::Right);
        let room = ((p.bottom() - 44.0 - y) / 22.0).max(0.0) as usize;
        for (id, passed, stopped) in msgs.iter().take(room) {
            let name = msg_name(*id).map_or(id.to_string(), str::to_string);
            let name = ui.fonts.ellipsize(&th.label(), &name, p.w - 136.0);
            ui.text(Rect::new(p.x, y, p.w - 136.0, 20.0), &name, th.label().color(th.text2), Align::Left);
            if *passed > 0 {
                ui.text(
                    Rect::new(p.right() - 150.0, y, 80.0, 20.0),
                    &num(*passed),
                    th.value().color(th.text),
                    Align::Right,
                );
            }
            if *stopped > 0 {
                ui.text(
                    Rect::new(p.right() - 70.0, y, 70.0, 20.0),
                    &num(*stopped),
                    th.value().color(th.warn),
                    Align::Right,
                );
            }
            y += 22.0;
        }
        if ui.button_tone(Rect::new(p.x, p.bottom() - 32.0, 150.0, 30.0), "Remove route", th.bad, false) {
            self.edit(Edit::RouteRemove { path: format!("{a} <-> {b}") });
            self.sel = None;
        }
    }

    fn form_panel(&mut self, ui: &mut Ui, p: Rect, form: Form) {
        let th = ui.theme.clone();
        let mut y = p.y;
        let mut entered = false;
        let mut box_ = |ui: &mut Ui, y: &mut f32, key: &str, label: &str, text: &mut String, hint: &str| {
            ui.text(Rect::new(p.x, *y, p.w, 16.0), label, th.label(), Align::Left);
            let r = Rect::new(p.x, *y + 20.0, p.w, 32.0);
            entered |= ui.input(id(key), r, text, hint, Save::Form { dirty: false }).submitted;
            *y += 62.0;
        };
        let mut form = form;
        let ready = match &mut form {
            Form::Endpoint { name, kind, a, b } => {
                ui.text(Rect::new(p.x, y, p.w, 24.0), "New endpoint", th.name().with_size(18.0), Align::Left);
                y += 40.0;
                box_(ui, &mut y, "new.name", "Name", name, "fc");
                ui.text(Rect::new(p.x, y, p.w, 16.0), "Connection", th.label(), Align::Left);
                let names: Vec<&str> = conn::KINDS.iter().map(|k| k.name).collect();
                let list = Rect::new(p.x, y + 20.0, p.w, 32.0);
                y += 62.0;
                let k = &conn::KINDS[(*kind).min(conn::KINDS.len() - 1)];
                // keys carry the type, so a box never shows what was typed for another type's field
                box_(ui, &mut y, &format!("new.{}.a", k.scheme), k.fields[0], a, k.hints[0]);
                box_(ui, &mut y, &format!("new.{}.b", k.scheme), k.fields[1], b, k.hints[1]);
                y += 8.0;
                // the list last: open, it lies over the boxes under it
                if ui.dropdown(id("new.kind"), list, &names, kind) {
                    a.clear();
                    b.clear();
                }
                !name.trim().is_empty() && conn::address(*kind, a, b).is_some()
            }
            Form::Program { name, a, b } => {
                ui.text(Rect::new(p.x, y, p.w, 24.0), "New program", th.name().with_size(18.0), Align::Left);
                y += 40.0;
                box_(ui, &mut y, "new.name", "Name", name, "gate");
                box_(ui, &mut y, "new.a", "Side a: where Charon sends to it", a, "udpout:127.0.0.1:14601");
                box_(ui, &mut y, "new.b", "Side b: where it sends back", b, "udpin:127.0.0.1:14602");
                let lines = [
                    "It sits on a route and may drop,",
                    "change or add frames. To use it,",
                    "name it in a route's rules.",
                ];
                for (i, l) in lines.iter().enumerate() {
                    ui.text(Rect::new(p.x, y + i as f32 * 20.0, p.w, 18.0), l, th.label(), Align::Left);
                }
                y += 3.0 * 20.0 + 16.0;
                !name.is_empty() && !a.is_empty() && !b.is_empty()
            }
        };
        let bw = (p.w - 8.0) / 2.0;
        let add = if ready {
            ui.button_primary(Rect::new(p.x, y, bw, 32.0), "Add")
        } else {
            ui.button(Rect::new(p.x, y, bw, 32.0), "Add", false);
            false
        };
        if ui.button(Rect::new(p.x + bw + 8.0, y, bw, 32.0), "Cancel", false) {
            self.form = None;
            self.drop_at = None;
            return;
        }
        if add || (ready && entered) {
            let t = |s: &String| s.trim().to_string();
            self.edit(match &form {
                Form::Endpoint { name, kind, a, b } => {
                    Edit::EndpointAdd { name: t(name), link: conn::address(*kind, a, b).unwrap_or_default() }
                }
                Form::Program { name, a, b } => Edit::ProgramAdd { name: t(name), a: t(a), b: t(b) },
            });
            self.form = None;
            return;
        }
        self.form = Some(form);
    }

    fn confirm_box(&mut self, ui: &mut Ui, win: Rect, c: &Confirm) {
        let th = ui.theme.clone();
        ui.scene.rect(win, th.tint.alpha(0.55));
        let r = Rect::new(win.cx() - 220.0, win.cy() - 90.0, 440.0, 180.0);
        ui.scene.plate(r, th.radius_card, th.popup(), th.edge());
        let p = r.inset(22.0, 20.0);
        ui.text(
            Rect::new(p.x, p.y, p.w, 24.0),
            &format!("{} is armed", c.armed),
            th.name().with_size(18.0).color(th.warn),
            Align::Left,
        );
        ui.text(Rect::new(p.x, p.y + 38.0, p.w, 20.0), &c.what, th.value().color(th.text), Align::Left);
        ui.text(
            Rect::new(p.x, p.y + 60.0, p.w, 20.0),
            "It takes effect at once.",
            th.value().color(th.text3),
            Align::Left,
        );
        let label = format!("Hold to {}", c.action);
        let held =
            ui.hold_button(id("confirm"), Rect::new(p.x, p.bottom() - 34.0, 200.0, 34.0), &label, th.warn, false);
        if ui.button(Rect::new(p.right() - 110.0, p.bottom() - 34.0, 110.0, 34.0), "Cancel", false) {
            self.confirm = None;
        } else if held > 0 {
            match &c.then {
                Then::Send(request) => self.send.push(request.clone()),
                Then::Act(act) => self.acts.push(*act),
                Then::Nothing => {}
            }
            self.confirm = None;
        }
    }

    fn settings_page(&mut self, ui: &mut Ui, body: Rect) {
        let th = ui.theme.clone();
        let p = Rect::new(body.x + 40.0, body.y + 28.0, 520.0, body.h - 56.0);
        let mut y = p.y;
        ui.text(Rect::new(p.x, y, p.w, 24.0), "Settings", th.name().with_size(18.0), Align::Left);
        y += 44.0;
        let tlog = self.app.config.as_ref().map(|c| c.tlog.clone()).unwrap_or_default();
        ui.text(Rect::new(p.x, y, p.w, 16.0), "Recordings", th.label(), Align::Left);
        y += 26.0;
        let dir = tlog.dir.as_ref().map_or(String::new(), |d| d.display().to_string());
        let set = |key: &str, new: String, text: bool| Edit::TlogSet {
            key: key.to_string(),
            value: (!new.is_empty()).then(|| if text { format!("{new:?}") } else { new }),
        };
        if let Some(new) = self.field(ui, p, &mut y, "tlog.dir", "Folder", &dir, "tlogs, in Charon's folder") {
            self.edit(set("dir", new, true));
        }
        let half = Rect::new(p.x, y, (p.w - 12.0) / 2.0, 0.0);
        let mut y2 = y;
        let files = tlog.max_files.to_string();
        if let Some(new) = self.field(ui, half, &mut y, "tlog.files", "Keep at most, files", &files, "100") {
            self.edit(set("max_files", new, false));
        }
        let other = Rect::new(half.right() + 12.0, y2, half.w, 0.0);
        let mb = tlog.max_total_mb.to_string();
        if let Some(new) = self.field(ui, other, &mut y2, "tlog.mb", "Keep at most, MB", &mb, "4096") {
            self.edit(set("max_total_mb", new, false));
        }
        Self::section(ui, p, &mut y, "Accent colour");
        let mut x = p.x;
        let mut pick = None;
        for (i, (name, col)) in ACCENTS.iter().enumerate() {
            let col = col.map_or(Theme::default().accent, Color::hex);
            let (fg, bg) = if self.accent == i { (th.on_accent, col) } else { (col, col.alpha(0.14)) };
            let cw = ui.fonts.width(&th.chip(), name) + 22.0;
            if ui.chip_button(Rect::new(x, y, cw, 26.0), name, fg, bg) {
                pick = Some(i);
            }
            x += cw + 8.0;
        }
        if let Some(i) = pick {
            self.set_accent(i);
            self.moved = true;
        }
        y += 36.0;
        Self::section(ui, p, &mut y, "Config file");
        let path = self.app.status.as_ref().map_or(String::new(), |s| s.config_path.display().to_string());
        ui.text(Rect::new(p.x, y, p.w - 170.0, 30.0), &path, th.value().color(th.text), Align::Left);
        if ui.button(Rect::new(p.right() - 160.0, y, 160.0, 30.0), "Show in folder", false) {
            self.acts.push(Act::ShowFolder);
        }
        y += 40.0;
        let s = "Edits made to the file by hand are picked up within two seconds.";
        ui.text(Rect::new(p.x, y, p.w, 18.0), s, th.label(), Align::Left);
        y += 22.0;
        Self::section(ui, p, &mut y, "Service");
        let v = self.app.status.as_ref().map_or(String::new(), |s| s.version.clone());
        Self::pair_row(ui, Rect::new(p.x, y, 300.0, 0.0), &mut y, "Charon", &v, th.text);
        if ui.button_tone(Rect::new(p.x, y + 10.0, 190.0, 30.0), "Stop the service", th.bad, false)
            && self.may_quit(Act::Stop)
        {
            self.acts.push(Act::Stop);
        }
    }
}
