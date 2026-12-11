//! `charon.toml`: named endpoints, the routes between them, and optional detail per route.
//!
//! Loading is strict. Anything not understood is an error with its line, because a typo in a filter that is
//! silently ignored lets through exactly the traffic the filter was written to stop.

use std::{collections::HashMap, fmt, ops::Range};

use toml_edit::{Document, Item, Table, Value};

use crate::{addr::Addr, frame};

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Config {
    pub endpoints: Vec<EndpointCfg>,
    /// One entry per direction: `A <-> C` is two legs.
    pub legs: Vec<LegCfg>,
    pub tlog: TlogCfg,
}

/// Where endpoints with `tlog = true` record, and how much may pile up there.
#[derive(Debug, Clone, PartialEq)]
pub struct TlogCfg {
    /// `None` is the `tlogs` folder in Charon's data folder.
    pub dir: Option<std::path::PathBuf>,
    /// The oldest files are deleted to stay within both limits.
    pub max_files: usize,
    pub max_total_mb: u64,
}

impl Default for TlogCfg {
    fn default() -> Self {
        TlogCfg { dir: None, max_files: 100, max_total_mb: 4096 }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EndpointCfg {
    pub name: String,
    pub kind: Kind,
    /// Auto endpoints form one bus and route among themselves by target, as mavlink-router does.
    pub auto: bool,
    pub enabled: bool,
    /// Record what this endpoint receives and what is sent to it.
    pub tlog: bool,
    /// Applied to everything this endpoint receives, before any route.
    pub filter_in: Filter,
    /// Applied to everything about to be sent to this endpoint, after the route.
    pub filter_out: Filter,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Link(Addr),
    /// Several links to the same far end, in order of preference. Members are endpoints of their own in the file
    /// but can't be routed directly.
    Group {
        members: Vec<String>,
        mode: GroupMode,
    },
    /// A program that frames are passed through on a route: side `a` faces the route's left name, `b` its right.
    Passthrough {
        a: Addr,
        b: Addr,
        on_fail: OnFail,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GroupMode {
    /// Only the active link carries traffic, both ways.
    #[default]
    Failover,
    /// Every link carries traffic; a frame already seen on another member is dropped.
    Dedup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnFail {
    #[default]
    Bypass,
    Block,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct LegCfg {
    pub from: String,
    pub to: String,
    /// The opposite leg exists too, so targeted frames go only where their target was heard.
    pub two_way: bool,
    pub filter: Filter,
    pub disarmed_only: Gate,
    pub enabled: bool,
    /// Passthrough endpoints in the order this leg crosses them.
    pub via: Vec<String>,
    /// This leg crosses them from side `b` to side `a`: it is the right-to-left leg of the path `via` is on.
    pub via_back: bool,
    pub line: usize,
}

/// `None` in an allow list means "no list": everything is allowed. Block wins over allow.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Filter {
    pub allow_msgs: Option<Vec<u32>>,
    pub block_msgs: Vec<u32>,
    pub allow_src_sys: Option<Vec<u8>>,
    pub block_src_sys: Vec<u8>,
    pub allow_src_comp: Option<Vec<u8>>,
    pub block_src_comp: Vec<u8>,
    /// Frames addressed to everyone (target 0) always pass this one.
    pub allow_target_sys: Option<Vec<u8>>,
}

impl Filter {
    pub fn is_empty(&self) -> bool {
        *self == Filter::default()
    }

    pub fn passes(&self, msgid: u32, sys: u8, comp: u8, target_sys: u8) -> bool {
        fn ok<T: PartialEq>(allow: &Option<Vec<T>>, block: &[T], v: &T) -> bool {
            !block.contains(v) && allow.as_ref().is_none_or(|a| a.contains(v))
        }
        ok(&self.allow_msgs, &self.block_msgs, &msgid)
            && ok(&self.allow_src_sys, &self.block_src_sys, &sys)
            && ok(&self.allow_src_comp, &self.block_src_comp, &comp)
            && (target_sys == 0 || self.allow_target_sys.as_ref().is_none_or(|a| a.contains(&target_sys)))
    }
}

/// `disarmed_only`: which messages pass a leg only while the vehicle they are for is disarmed.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Gate {
    #[default]
    Off,
    /// Everything except HEARTBEAT.
    All,
    Msgs(Vec<u32>),
}

impl Gate {
    pub fn holds(&self, msgid: u32) -> bool {
        match self {
            Gate::Off => false,
            Gate::All => msgid != 0,
            Gate::Msgs(m) => msgid != 0 && m.contains(&msgid),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Issue {
    /// 1-based; 0 when the issue has no place in the file.
    pub line: usize,
    pub text: String,
}

impl fmt::Display for Issue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line == 0 { write!(f, "{}", self.text) } else { write!(f, "line {}: {}", self.line, self.text) }
    }
}

/// A config that loaded, with what is worth a second look.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Loaded {
    pub config: Config,
    pub warnings: Vec<Issue>,
}

impl Config {
    pub fn endpoint(&self, name: &str) -> Option<&EndpointCfg> {
        self.endpoints.iter().find(|e| e.name == name)
    }

    /// The group that owns the link endpoint `name`, if one does.
    pub fn group_of(&self, name: &str) -> Option<&EndpointCfg> {
        self.endpoints
            .iter()
            .find(|e| matches!(&e.kind, Kind::Group { members, .. } if members.iter().any(|m| m == name)))
    }

    /// Parses and checks a whole file. Every problem found is returned, not only the first.
    pub fn parse(text: &str) -> Result<Loaded, Vec<Issue>> {
        let doc = match Document::parse(text.to_string()) {
            Ok(d) => d,
            Err(e) => {
                let line = e.span().map_or(0, |s| line_of(text, s.start));
                return Err(vec![Issue { line, text: e.message().to_string() }]);
            }
        };
        let mut p = Parser { text, errors: Vec::new(), warnings: Vec::new() };
        let config = p.document(doc.as_table());
        if p.errors.is_empty() {
            p.warnings.sort_by_key(|w| w.line);
            Ok(Loaded { config, warnings: p.warnings })
        } else {
            p.errors.sort_by_key(|e| e.line);
            p.errors.dedup();
            Err(p.errors)
        }
    }

    /// A config from `name=address` pairs and route strings, as the command line gives them.
    pub fn from_flags(endpoints: &[(String, String)], routes: &[String]) -> Result<Loaded, Vec<Issue>> {
        let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
        let mut text = format!("routes = [{}]\n", routes.iter().map(|r| quote(r)).collect::<Vec<_>>().join(", "));
        for (name, addr) in endpoints {
            text += &format!("[endpoints.{}]\nlink = {}\n", quote(name), quote(addr));
        }
        // lines of a generated file mean nothing to the person who typed flags
        Config::parse(&text).map_err(|mut errs| {
            errs.iter_mut().for_each(|e| e.line = 0);
            errs
        })
    }
}

fn line_of(text: &str, offset: usize) -> usize {
    text.as_bytes()[..offset.min(text.len())].iter().filter(|&&b| b == b'\n').count() + 1
}

const FILTER_KEYS: [&str; 7] = [
    "allow_msgs",
    "block_msgs",
    "allow_src_sys",
    "block_src_sys",
    "allow_src_comp",
    "block_src_comp",
    "allow_target_sys",
];

/// What one `[[route]]` entry says, before it is laid over the legs it names.
struct Detail {
    from: String,
    to: String,
    both: bool,
    line: usize,
    /// (key, line) of everything it sets, to catch a key set twice for one leg.
    keys: Vec<(&'static str, usize)>,
    filter: Filter,
    disarmed_only: Option<Gate>,
    enabled: Option<bool>,
    via: Option<Vec<String>>,
}

struct Parser<'a> {
    text: &'a str,
    errors: Vec<Issue>,
    warnings: Vec<Issue>,
}

impl Parser<'_> {
    fn err(&mut self, span: Option<Range<usize>>, text: impl Into<String>) {
        let line = span.map_or(0, |s| line_of(self.text, s.start));
        self.errors.push(Issue { line, text: text.into() });
    }

    fn err_at(&mut self, line: usize, text: impl Into<String>) {
        self.errors.push(Issue { line, text: text.into() });
    }

    fn warn_at(&mut self, line: usize, text: impl Into<String>) {
        self.warnings.push(Issue { line, text: text.into() });
    }

    fn line(&self, span: Option<Range<usize>>) -> usize {
        span.map_or(0, |s| line_of(self.text, s.start))
    }

    fn document(&mut self, root: &Table) -> Config {
        let mut config = Config::default();
        let mut routes: Vec<(String, usize)> = Vec::new();
        let mut details: Vec<Detail> = Vec::new();
        for (key, item) in root.iter() {
            let span = root.key(key).and_then(|k| k.span());
            match key {
                "version" => {
                    if item.as_integer().is_none() {
                        self.err(span, "version must be a number");
                    }
                }
                "routes" => routes = self.strings(item, "routes"),
                "endpoints" => match item.as_table() {
                    Some(t) => {
                        for (name, e) in t.iter() {
                            let span = t.key(name).and_then(|k| k.span());
                            if let Some(e) = self.endpoint(name, e, span) {
                                config.endpoints.push(e);
                            }
                        }
                    }
                    None => self.err(span, "endpoints must be tables: [endpoints.NAME]"),
                },
                "tlog" => match item.as_table_like() {
                    Some(t) => {
                        for (k, v) in t.iter() {
                            let size = |p: &mut Self| {
                                let n = v.as_integer().and_then(|n| u64::try_from(n).ok()).filter(|n| *n > 0);
                                if n.is_none() {
                                    p.err(v.span(), format!("tlog.{k} must be a number above 0"));
                                }
                                n
                            };
                            match k {
                                "dir" => match v.as_str() {
                                    Some(d) if !d.trim().is_empty() => config.tlog.dir = Some(d.into()),
                                    _ => self.err(v.span(), "tlog.dir must be a folder path"),
                                },
                                "max_files" => config.tlog.max_files = size(self).map_or(100, |n| n as usize),
                                "max_total_mb" => config.tlog.max_total_mb = size(self).unwrap_or(4096),
                                _ => self.err(
                                    v.span(),
                                    format!("unknown key \"{k}\" in [tlog]: dir, max_files or max_total_mb"),
                                ),
                            }
                        }
                    }
                    None => self.err(span, "tlog settings are a table: [tlog]"),
                },
                "route" => match item.as_array_of_tables() {
                    Some(tables) => details.extend(tables.iter().filter_map(|t| self.detail(t))),
                    None => self.err(span, "route detail is written as [[route]] with a path"),
                },
                other => self.err(
                    span,
                    format!("unknown key \"{other}\"; expected version, routes, [tlog], [endpoints.NAME] or [[route]]"),
                ),
            }
        }
        // by position in the file, so errors and listings follow what the person wrote
        config.endpoints.sort_by_key(|e| e.line);
        self.endpoints(&mut config);
        self.routes(&mut config, &routes);
        self.details(&mut config, details);
        self.loops(&config);
        self.unrouted(&config);
        config
    }

    /// An array of strings with the line of each.
    fn strings(&mut self, item: &Item, what: &str) -> Vec<(String, usize)> {
        let Some(arr) = item.as_array() else {
            self.err(item.span(), format!("{what} must be a list of strings"));
            return Vec::new();
        };
        let mut out = Vec::new();
        for v in arr.iter() {
            match v.as_str() {
                Some(s) => out.push((s.to_string(), self.line(v.span()))),
                None => self.err(v.span(), format!("{what}: expected a string")),
            }
        }
        out
    }

    fn addr(&mut self, v: &Value) -> Option<Addr> {
        let Some(s) = v.as_str() else {
            self.err(v.span(), "expected an address string, e.g. \"udpin:0.0.0.0:14551\"");
            return None;
        };
        match s.parse() {
            Ok(a) => Some(a),
            Err(e) => {
                self.err(v.span(), e);
                None
            }
        }
    }

    fn bool(&mut self, item: &Item, key: &str) -> Option<bool> {
        let b = item.as_bool();
        if b.is_none() {
            self.err(item.span(), format!("{key} must be true or false"));
        }
        b
    }

    /// Message names, ids and `*` globs, as ids.
    fn msgs(&mut self, item: &Item, key: &str) -> Vec<u32> {
        let Some(arr) = item.as_array() else {
            self.err(item.span(), format!("{key} must be a list of message names or ids"));
            return Vec::new();
        };
        let mut out = Vec::new();
        for v in arr.iter() {
            if let Some(id) = v.as_integer() {
                match u32::try_from(id).ok().filter(|id| *id < 1 << 24) {
                    Some(id) => out.push(id),
                    None => self.err(v.span(), format!("{key}: {id} isn't a message id")),
                }
                continue;
            }
            let Some(s) = v.as_str() else {
                self.err(v.span(), format!("{key}: expected a message name or id"));
                continue;
            };
            let name = s.trim().to_ascii_uppercase();
            if name.contains('*') {
                let before = out.len();
                out.extend(frame::all_msgs().iter().filter(|(_, n)| glob(&name, n)).map(|(id, _)| *id));
                if out.len() == before {
                    self.err(v.span(), format!("{key}: no message matches \"{s}\""));
                }
            } else if let Ok(id) = name.parse::<u32>() {
                if id < 1 << 24 {
                    out.push(id);
                } else {
                    self.err(v.span(), format!("{key}: {id} isn't a message id"));
                }
            } else if let Some(id) = frame::msg_id(&name) {
                out.push(id);
            } else {
                self.err(v.span(), format!("{key}: unknown message \"{s}\""));
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    fn ids(&mut self, item: &Item, key: &str) -> Vec<u8> {
        let Some(arr) = item.as_array() else {
            self.err(item.span(), format!("{key} must be a list of numbers 0 to 255"));
            return Vec::new();
        };
        let mut out = Vec::new();
        for v in arr.iter() {
            match v.as_integer().and_then(|i| u8::try_from(i).ok()) {
                Some(id) => out.push(id),
                None => self.err(v.span(), format!("{key}: expected a number 0 to 255")),
            }
        }
        out
    }

    /// Reads `key` into `filter` if it is one of the filter keys (with `suffix` removed already).
    fn filter_key(&mut self, filter: &mut Filter, key: &str, shown: &str, item: &Item) -> bool {
        match key {
            "allow_msgs" => filter.allow_msgs = Some(self.msgs(item, shown)),
            "block_msgs" => filter.block_msgs = self.msgs(item, shown),
            "allow_src_sys" => filter.allow_src_sys = Some(self.ids(item, shown)),
            "block_src_sys" => filter.block_src_sys = self.ids(item, shown),
            "allow_src_comp" => filter.allow_src_comp = Some(self.ids(item, shown)),
            "block_src_comp" => filter.block_src_comp = self.ids(item, shown),
            "allow_target_sys" => filter.allow_target_sys = Some(self.ids(item, shown)),
            _ => return false,
        }
        true
    }

    fn endpoint(&mut self, name: &str, item: &Item, span: Option<Range<usize>>) -> Option<EndpointCfg> {
        let line = self.line(span.clone());
        if let Err(e) = check_name(name) {
            self.err(span.clone(), e);
        }
        let Some(t) = item.as_table_like() else {
            self.err(span, format!("endpoint {name} must be a table: [endpoints.{name}]"));
            return None;
        };
        let mut e = EndpointCfg {
            name: name.to_string(),
            kind: Kind::Group { members: Vec::new(), mode: GroupMode::Failover },
            auto: false,
            enabled: true,
            tlog: false,
            filter_in: Filter::default(),
            filter_out: Filter::default(),
            line,
        };
        let (mut link, mut group, mut pass) = (None, None, None);
        let (mut mode, mut on_fail) = (None, None);
        let mut extra: Vec<(String, usize)> = Vec::new();
        for (key, v) in t.iter() {
            let kspan = t.key(key).and_then(|k| k.span()).or_else(|| v.span());
            let kline = self.line(kspan.clone());
            match key {
                "link" => link = v.as_value().and_then(|v| self.addr(v)).map(|a| (a, kline)),
                "group" => group = Some((self.strings(v, "group"), kline)),
                "group_mode" => match v.as_str() {
                    Some("failover") => mode = Some((GroupMode::Failover, kline)),
                    Some("dedup") => mode = Some((GroupMode::Dedup, kline)),
                    _ => self.err(kspan, "group_mode must be \"failover\" or \"dedup\""),
                },
                "passthrough" => {
                    let sides = v.as_table_like().map(|p| {
                        for (k, _) in p.iter().filter(|(k, _)| !matches!(*k, "a" | "b")) {
                            self.err(kspan.clone(), format!("passthrough has sides a and b, not \"{k}\""));
                        }
                        let mut side = |k| p.get(k).and_then(|v| v.as_value()).and_then(|v| self.addr(v));
                        (side("a"), side("b"))
                    });
                    match sides {
                        Some((Some(a), Some(b))) => pass = Some((a, b, kline)),
                        Some(_) => self.err(kspan, "passthrough needs both sides: { a = \"...\", b = \"...\" }"),
                        None => self.err(kspan, "passthrough must be { a = \"...\", b = \"...\" }"),
                    }
                }
                "on_fail" => match v.as_str() {
                    Some("bypass") => on_fail = Some((OnFail::Bypass, kline)),
                    Some("block") => on_fail = Some((OnFail::Block, kline)),
                    _ => self.err(kspan, "on_fail must be \"bypass\" or \"block\""),
                },
                "mode" => match v.as_str() {
                    Some("auto") => {
                        e.auto = true;
                        extra.push((key.to_string(), kline));
                    }
                    Some("routed") => {}
                    _ => self.err(kspan, "mode must be \"routed\" or \"auto\""),
                },
                "enabled" => e.enabled = self.bool(v, "enabled").unwrap_or(true),
                "tlog" => {
                    e.tlog = self.bool(v, "tlog").unwrap_or(false);
                    if e.tlog {
                        extra.push((key.to_string(), kline));
                    }
                }
                "routes" | "route" => self.err(
                    kspan,
                    format!(
                        "{key} ended up inside [endpoints.{name}]: in TOML everything after a [table] header belongs to \
                         that table. Move routes above the first [endpoints...] header"
                    ),
                ),
                _ => {
                    let read = if let Some(k) = key.strip_suffix("_in") {
                        self.filter_key(&mut e.filter_in, k, key, v)
                    } else if let Some(k) = key.strip_suffix("_out") {
                        self.filter_key(&mut e.filter_out, k, key, v)
                    } else {
                        false
                    };
                    if read {
                        extra.push((key.to_string(), kline));
                    } else if FILTER_KEYS.contains(&key) {
                        self.err(kspan, format!("on an endpoint write {key}_in or {key}_out"));
                    } else {
                        self.err(kspan, format!("unknown key \"{key}\" in endpoint {name}"));
                    }
                }
            }
        }
        let kinds = link.is_some() as u8 + group.is_some() as u8 + pass.is_some() as u8;
        if kinds != 1 {
            self.err_at(line, format!("endpoint {name} needs exactly one of link, group or passthrough"));
            return None;
        }
        if let Some((m, l)) = mode.filter(|_| group.is_none()) {
            let _ = m;
            self.err_at(l, "group_mode only applies to an endpoint with group = [...]");
        }
        if let Some((_, l)) = on_fail.filter(|_| pass.is_none()) {
            self.err_at(l, "on_fail only applies to a passthrough endpoint");
        }
        if let Some((a, _)) = link {
            e.kind = Kind::Link(a);
        } else if let Some((members, gline)) = group {
            if members.is_empty() {
                self.err_at(gline, format!("group {name} has no members"));
            }
            e.kind = Kind::Group {
                members: members.into_iter().map(|(m, _)| m).collect(),
                mode: mode.map_or(GroupMode::Failover, |(m, _)| m),
            };
        } else if let Some((a, b, _)) = pass {
            for (key, l) in &extra {
                let hint = if key == "tlog" { "" } else { "; filter on the route instead" };
                self.err_at(*l, format!("{key} doesn't apply to a passthrough endpoint{hint}"));
            }
            e.kind = Kind::Passthrough { a, b, on_fail: on_fail.map_or(OnFail::Bypass, |(f, _)| f) };
        }
        Some(e)
    }

    /// Checks that need every endpoint: groups and their members.
    fn endpoints(&mut self, config: &mut Config) {
        let mut owner: HashMap<String, String> = HashMap::new();
        for g in config.endpoints.clone() {
            let Kind::Group { members, .. } = &g.kind else { continue };
            if g.enabled
                && !members.is_empty()
                && members.iter().all(|m| config.endpoint(m).is_some_and(|e| !e.enabled))
            {
                self.err_at(g.line, format!("group {}: every member is disabled; disable the group instead", g.name));
            }
            for (i, m) in members.iter().enumerate() {
                if members[..i].contains(m) {
                    self.err_at(g.line, format!("group {}: {m} is listed twice", g.name));
                    continue;
                }
                match config.endpoint(m) {
                    None => self.err_at(g.line, format!("group {}: there is no endpoint {m}", g.name)),
                    Some(e) => match &e.kind {
                        Kind::Group { .. } => self.err_at(
                            g.line,
                            format!("group {}: {m} is a group itself; a group lists links, not other groups", g.name),
                        ),
                        Kind::Passthrough { .. } => {
                            self.err_at(g.line, format!("group {}: {m} is a passthrough, not a link", g.name))
                        }
                        Kind::Link(_) => {
                            if e.auto || e.tlog || !e.filter_in.is_empty() || !e.filter_out.is_empty() {
                                self.err_at(
                                    e.line,
                                    format!("{m} belongs to group {}: set mode, tlog and filters on the group", g.name),
                                );
                            }
                        }
                    },
                }
                if let Some(other) = owner.insert(m.clone(), g.name.clone()) {
                    self.err_at(g.line, format!("{m} is in two groups, {other} and {}", g.name));
                }
            }
        }
    }

    fn routes(&mut self, config: &mut Config, routes: &[(String, usize)]) {
        for (text, line) in routes {
            let (from, to, both) = match split_path(text) {
                Ok(p) => p,
                Err(e) => {
                    self.err_at(*line, e);
                    continue;
                }
            };
            let mut ok = true;
            for name in [&from, &to] {
                match config.endpoint(name) {
                    None => {
                        self.err_at(*line, format!("route \"{text}\": there is no endpoint {name}"));
                        ok = false;
                    }
                    Some(e) if matches!(e.kind, Kind::Passthrough { .. }) => {
                        self.err_at(
                            *line,
                            format!(
                                "route \"{text}\": {name} is a passthrough; put it on a route with via = [\"{name}\"]"
                            ),
                        );
                        ok = false;
                    }
                    Some(_) => {
                        if let Some(g) = config.group_of(name) {
                            self.err_at(
                                *line,
                                format!(
                                    "route \"{text}\": {name} belongs to group {}; route to {} instead",
                                    g.name, g.name
                                ),
                            );
                            ok = false;
                        }
                    }
                }
            }
            if from == to {
                self.err_at(*line, format!("route \"{text}\" goes from {from} to itself"));
                ok = false;
            }
            if ok && config.endpoint(&from).is_some_and(|e| e.auto) && config.endpoint(&to).is_some_and(|e| e.auto) {
                self.err_at(
                    *line,
                    format!(
                        "route \"{text}\": {from} and {to} are both mode = \"auto\", so they are connected already"
                    ),
                );
                ok = false;
            }
            if !ok {
                continue;
            }
            let mut pairs = vec![(from.clone(), to.clone())];
            if both {
                pairs.push((to, from));
            }
            for (from, to) in pairs {
                if let Some(old) = config.legs.iter().find(|l| l.from == from && l.to == to) {
                    self.err_at(*line, format!("{from} -> {to} is already routed on line {}", old.line));
                    continue;
                }
                config.legs.push(LegCfg { from, to, enabled: true, line: *line, ..LegCfg::default() });
            }
        }
        for i in 0..config.legs.len() {
            let (from, to) = (config.legs[i].from.clone(), config.legs[i].to.clone());
            config.legs[i].two_way = config.legs.iter().any(|l| l.from == to && l.to == from);
        }
    }

    fn detail(&mut self, t: &Table) -> Option<Detail> {
        let line = self.line(t.span());
        let Some(path) = t.get("path") else {
            self.err(t.span(), "[[route]] needs a path, e.g. path = \"A -> C\"");
            return None;
        };
        let parsed = path.as_str().ok_or_else(|| "path must be a string".to_string()).and_then(split_path);
        let (from, to, both) = match parsed {
            Ok(p) => p,
            Err(e) => {
                self.err(path.span(), e);
                return None;
            }
        };
        let mut d = Detail {
            from,
            to,
            both,
            line,
            keys: Vec::new(),
            filter: Filter::default(),
            disarmed_only: None,
            enabled: None,
            via: None,
        };
        for (key, v) in t.iter() {
            let kspan = t.key(key).and_then(|k| k.span());
            let kline = self.line(kspan.clone());
            let known: &'static str = match key {
                "path" => continue,
                "disarmed_only" => {
                    d.disarmed_only = Some(match v.as_bool() {
                        Some(true) => Gate::All,
                        Some(false) => Gate::Off,
                        None => {
                            if v.as_array().is_some_and(|a| a.is_empty()) {
                                self.err(v.span(), "disarmed_only = [] holds nothing; write true or list messages");
                            }
                            Gate::Msgs(self.msgs(v, "disarmed_only"))
                        }
                    });
                    "disarmed_only"
                }
                "enabled" => {
                    d.enabled = self.bool(v, "enabled");
                    "enabled"
                }
                "via" => {
                    d.via = Some(self.strings(v, "via").into_iter().map(|(s, _)| s).collect());
                    "via"
                }
                _ => match FILTER_KEYS.iter().find(|k| **k == key) {
                    Some(k) => {
                        self.filter_key(&mut d.filter, key, key, v);
                        k
                    }
                    None => {
                        self.err(kspan, format!("unknown key \"{key}\" in [[route]]"));
                        continue;
                    }
                },
            };
            d.keys.push((known, kline));
        }
        Some(d)
    }

    /// Lays `[[route]]` entries over the legs. `A <-> C` and `A -> C` entries may both exist, as long as no key
    /// is set twice for the same leg.
    fn details(&mut self, config: &mut Config, details: Vec<Detail>) {
        // (leg index, key) -> line that set it
        let mut set: HashMap<(usize, &'static str), usize> = HashMap::new();
        for d in &details {
            let shown = format!("{} {} {}", d.from, if d.both { "<->" } else { "->" }, d.to);
            let leg = |from: &str, to: &str| config.legs.iter().position(|l| l.from == from && l.to == to);
            let forward = leg(&d.from, &d.to);
            let back = leg(&d.to, &d.from);
            let legs: Vec<usize> = match (forward, back, d.both) {
                (Some(f), Some(b), true) => vec![f, b],
                (Some(f), _, false) => vec![f],
                (_, _, true) => {
                    self.err_at(d.line, format!("path \"{shown}\": routes has no such two-way route"));
                    continue;
                }
                (None, _, false) => {
                    self.err_at(d.line, format!("path \"{shown}\": routes has no such route"));
                    continue;
                }
            };
            if let Some(via) = &d.via {
                if !d.both && back.is_some() {
                    self.err_at(
                        d.line,
                        format!(
                            "via on \"{shown}\": the route is two-way, so write via once on path = \"{} <-> {}\"",
                            d.from, d.to
                        ),
                    );
                    continue;
                }
                for (i, name) in via.iter().enumerate() {
                    match config.endpoint(name).map(|e| &e.kind) {
                        Some(Kind::Passthrough { .. }) => {}
                        Some(_) => self.err_at(d.line, format!("via: {name} isn't a passthrough endpoint")),
                        None => self.err_at(d.line, format!("via: there is no endpoint {name}")),
                    }
                    if via[..i].contains(name) {
                        self.err_at(d.line, format!("via: {name} is in the chain twice"));
                    }
                }
            }
            for (n, &i) in legs.iter().enumerate() {
                let mut clash = false;
                for (key, kline) in &d.keys {
                    if let Some(old) = set.insert((i, key), *kline) {
                        let l = &config.legs[i];
                        self.err_at(*kline, format!("{key} for {} -> {} is already set on line {old}", l.from, l.to));
                        clash = true;
                    }
                }
                if clash {
                    continue;
                }
                let l = &mut config.legs[i];
                let (f, t) = (&d.filter, &mut l.filter);
                macro_rules! lay {
                    ($($field:ident: $key:literal),*) => {$(
                        if d.keys.iter().any(|(k, _)| *k == $key) { t.$field = f.$field.clone(); }
                    )*};
                }
                lay!(allow_msgs: "allow_msgs", block_msgs: "block_msgs", allow_src_sys: "allow_src_sys",
                     block_src_sys: "block_src_sys", allow_src_comp: "allow_src_comp",
                     block_src_comp: "block_src_comp", allow_target_sys: "allow_target_sys");
                if let Some(g) = &d.disarmed_only {
                    l.disarmed_only = g.clone();
                }
                if let Some(e) = d.enabled {
                    l.enabled = e;
                }
                if let Some(via) = &d.via {
                    // the chain is written left to right for the path; the leg back crosses it in reverse
                    l.via = if n == 0 { via.clone() } else { via.iter().rev().cloned().collect() };
                    l.via_back = n == 1;
                }
            }
        }
        // a passthrough program sits on one route only
        let mut used: HashMap<&str, (&str, &str)> = HashMap::new();
        let mut errs = Vec::new();
        for l in &config.legs {
            let pair = if l.from < l.to { (l.from.as_str(), l.to.as_str()) } else { (l.to.as_str(), l.from.as_str()) };
            for v in &l.via {
                if let Some(other) = used.insert(v, pair).filter(|o| *o != pair) {
                    errs.push((
                        l.line,
                        format!(
                            "passthrough {v} is on two routes ({} and {}, {} and {}); it can sit on one",
                            other.0, other.1, pair.0, pair.1
                        ),
                    ));
                }
            }
        }
        for (line, text) in errs {
            self.err_at(line, text);
        }
    }

    /// Links that would feed Charon its own output, and two endpoints on one address.
    fn loops(&mut self, config: &Config) {
        let mut addrs: Vec<(&str, usize, &Addr)> = Vec::new();
        for e in &config.endpoints {
            match &e.kind {
                Kind::Link(a) => addrs.push((&e.name, e.line, a)),
                Kind::Passthrough { a, b, .. } => {
                    addrs.push((&e.name, e.line, a));
                    addrs.push((&e.name, e.line, b));
                }
                Kind::Group { .. } => {}
            }
        }
        for (i, (name, line, addr)) in addrs.iter().enumerate() {
            for (other, _, listen) in &addrs {
                if addr.reaches(listen) && !matches!((addr, listen), (Addr::Serial { .. }, _)) {
                    self.err_at(
                        *line,
                        format!("{name} ({addr}) would send to {other} ({listen}), which is Charon itself"),
                    );
                }
            }
            for (other, _, same) in &addrs[..i] {
                let clash = match (addr, same) {
                    (Addr::Serial { port: a, .. }, Addr::Serial { port: b, .. }) => a.eq_ignore_ascii_case(b),
                    (Addr::UdpIn(a), Addr::UdpIn(b)) | (Addr::TcpServer(a), Addr::TcpServer(b)) => {
                        a.port() != 0
                            && a.port() == b.port()
                            && (a.ip() == b.ip() || a.ip().is_unspecified() || b.ip().is_unspecified())
                    }
                    (a, b) => a == b,
                };
                if clash {
                    self.err_at(*line, format!("{name} and {other} use the same address ({addr})"));
                }
            }
        }
    }

    fn unrouted(&mut self, config: &Config) {
        for e in &config.endpoints {
            let routed = config.legs.iter().any(|l| l.from == e.name || l.to == e.name || l.via.contains(&e.name));
            if !routed && !e.auto && config.group_of(&e.name).is_none() {
                let text = match e.kind {
                    Kind::Passthrough { .. } => format!("{} is not on any route: nothing is sent through it", e.name),
                    _ => format!("{} has no routes: nothing goes to it or comes from it", e.name),
                };
                self.warn_at(e.line, text);
            }
        }
        let autos = config.endpoints.iter().filter(|e| e.auto).count();
        if autos == 1 {
            let e = config.endpoints.iter().find(|e| e.auto).unwrap();
            if !config.legs.iter().any(|l| l.from == e.name || l.to == e.name) {
                self.warn_at(e.line, format!("{} is the only mode = \"auto\" endpoint and has no routes", e.name));
            }
        }
    }
}

fn check_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
        && !name.starts_with('-')
        && !name.ends_with('-');
    if ok {
        Ok(())
    } else {
        Err(format!("endpoint name \"{name}\": use letters, digits, _ . and - (not at either end)"))
    }
}

/// `A <-> C` or `A -> C` as (from, to, two-way).
pub fn split_path(text: &str) -> Result<(String, String, bool), String> {
    let (a, b, both) = if let Some((a, b)) = text.split_once("<->") {
        (a, b, true)
    } else if let Some((a, b)) = text.split_once("->") {
        (a, b, false)
    } else {
        return Err(format!("\"{text}\": a route is written \"A -> C\" or \"A <-> C\""));
    };
    let (a, b) = (a.trim(), b.trim());
    if check_name(a).is_err() || check_name(b).is_err() {
        return Err(format!("\"{text}\": a route is written \"A -> C\" or \"A <-> C\""));
    }
    Ok((a.to_string(), b.to_string(), both))
}

/// `*` matches any run of characters.
fn glob(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    for (i, part) in parts.iter().enumerate() {
        if i == parts.len() - 1 {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FOUR: &str = r#"
version = 4
routes = ["A <-> C", "A -> D", "B <-> D"]

[endpoints.A]
link = "udpin:0.0.0.0:14551"
[endpoints.B]
link = "udpin:0.0.0.0:14552"
[endpoints.C]
link = "udpout:127.0.0.1:14553"
[endpoints.D]
link = "udpout:127.0.0.1:14554"

[[route]]
path = "A -> D"
block_msgs = ["RC_CHANNELS_RAW", "PARAM_*", 30]
"#;

    fn errors(text: &str) -> Vec<String> {
        Config::parse(text).expect_err("should not load").iter().map(|e| e.to_string()).collect()
    }

    fn one_error(text: &str, needle: &str) {
        let e = errors(text);
        assert!(e.iter().any(|e| e.contains(needle)), "expected \"{needle}\" in {e:#?}");
    }

    #[test]
    fn loads_the_four_port_example() {
        let l = Config::parse(FOUR).unwrap();
        assert!(l.warnings.is_empty(), "{:?}", l.warnings);
        let c = l.config;
        assert_eq!(c.endpoints.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["A", "B", "C", "D"]);
        let legs: Vec<_> = c.legs.iter().map(|l| (l.from.as_str(), l.to.as_str(), l.two_way)).collect();
        assert_eq!(legs, [("A", "C", true), ("C", "A", true), ("A", "D", false), ("B", "D", true), ("D", "B", true)]);
        let block = &c.legs[2].filter.block_msgs;
        assert!(block.contains(&35) && block.contains(&30) && block.contains(&22) && block.contains(&23));
        assert!(c.legs[0].filter.is_empty());
    }

    #[test]
    fn says_where_routes_went_when_written_after_a_table() {
        let text = "[endpoints.A]\nlink = \"udpin:0.0.0.0:1\"\nroutes = [\"A -> B\"]\n";
        let e = errors(text);
        assert!(e[0].starts_with("line 3:") && e[0].contains("above the first"), "{e:?}");
    }

    #[test]
    fn reports_every_problem_with_its_line() {
        let text = r#"routes = ["A -> Z", "A => C"]
colour = 1
[endpoints.A]
link = "udpin:0.0.0.0:14551"
block_msgs = ["ATTITUDE"]
block_msgs_in = ["ATTITUDEE"]
speed = 3
[endpoints.C]
link = "ftp:1.2.3.4:1"
"#;
        let e = errors(text);
        for needle in [
            "line 1: route \"A -> Z\": there is no endpoint Z",
            "line 1: \"A => C\"",
            "line 2: unknown key \"colour\"",
            "line 5: on an endpoint write block_msgs_in or block_msgs_out",
            "line 6: block_msgs_in: unknown message \"ATTITUDEE\"",
            "line 7: unknown key \"speed\"",
            "line 9: unknown kind \"ftp\"",
        ] {
            assert!(e.iter().any(|e| e.starts_with(needle)), "missing {needle} in {e:#?}");
        }
    }

    const AC: &str = "routes = [\"A <-> C\"]\n[endpoints.A]\nlink = \"udpin:0.0.0.0:1\"\n[endpoints.C]\nlink = \"udpout:127.0.0.1:2\"\n[endpoints.f]\npassthrough = { a = \"udpout:127.0.0.1:7\", b = \"udpout:127.0.0.1:8\" }\n";

    #[test]
    fn two_way_and_one_way_detail_coexist() {
        let text = format!(
            "{AC}[[route]]\npath = \"A <-> C\"\nvia = [\"f\"]\n[[route]]\npath = \"A -> C\"\nblock_msgs = [\"ATTITUDE\"]\n"
        );
        let c = Config::parse(&text).unwrap().config;
        assert_eq!(c.legs[0].via, ["f"]);
        assert_eq!(c.legs[1].via, ["f"]);
        assert_eq!(c.legs[0].filter.block_msgs, [30]);
        assert!(c.legs[1].filter.is_empty());
    }

    #[test]
    fn a_key_set_twice_for_one_leg_is_refused() {
        let twice = format!(
            "{AC}[[route]]\npath = \"A <-> C\"\nblock_msgs = [\"ATTITUDE\"]\n[[route]]\npath = \"A -> C\"\nblock_msgs = [\"VFR_HUD\"]\n"
        );
        one_error(&twice, "line 13: block_msgs for A -> C is already set on line 10");
        let same_path = format!(
            "{AC}[[route]]\npath = \"C -> A\"\nenabled = false\n[[route]]\npath = \"C -> A\"\nenabled = true\n"
        );
        one_error(&same_path, "enabled for C -> A is already set");
        let via_twice =
            format!("{AC}[[route]]\npath = \"A <-> C\"\nvia = [\"f\"]\n[[route]]\npath = \"A -> C\"\nvia = [\"f\"]\n");
        one_error(&via_twice, "write via once on path = \"A <-> C\"");
    }

    #[test]
    fn detail_must_name_a_route_that_exists() {
        one_error(&format!("{AC}[[route]]\npath = \"C -> f\"\n"), "routes has no such route");
        let one_way = AC.replace("<->", "->");
        one_error(&format!("{one_way}[[route]]\npath = \"A <-> C\"\n"), "no such two-way route");
        one_error(&format!("{AC}[[route]]\npath = \"A -> C\"\nblok = 1\n"), "unknown key \"blok\" in [[route]]");
    }

    #[test]
    fn via_runs_backwards_on_the_leg_back() {
        let text = format!(
            "{AC}[endpoints.g]\npassthrough = {{ a = \"udpout:127.0.0.1:17\", b = \"udpout:127.0.0.1:18\" }}\non_fail = \"block\"\n[[route]]\npath = \"A <-> C\"\nvia = [\"f\", \"g\"]\n"
        );
        let c = Config::parse(&text).unwrap().config;
        assert_eq!(c.legs[0].via, ["f", "g"]);
        assert_eq!(c.legs[1].via, ["g", "f"]);
        assert!(matches!(c.endpoint("g").unwrap().kind, Kind::Passthrough { on_fail: OnFail::Block, .. }));
        one_error(&text.replace("[\"f\", \"g\"]", "[\"f\", \"f\"]"), "f is in the chain twice");
        one_error(&text.replace("[\"f\", \"g\"]", "[\"A\"]"), "A isn't a passthrough");
    }

    const GROUP: &str = r#"routes = ["vehicle1 <-> gcs"]
[endpoints.radio]
link = "serial:COM5:57600"
[endpoints.starlink]
link = "udpin:0.0.0.0:14551"
[endpoints.vehicle1]
group = ["radio", "starlink"]
[endpoints.gcs]
link = "udpout:127.0.0.1:14550"
"#;

    #[test]
    fn groups_own_their_members() {
        let l = Config::parse(GROUP).unwrap();
        assert!(l.warnings.is_empty(), "{:?}", l.warnings);
        assert_eq!(l.config.group_of("radio").unwrap().name, "vehicle1");
        let dedup = GROUP
            .replace("group = [\"radio\", \"starlink\"]", "group = [\"radio\", \"starlink\"]\ngroup_mode = \"dedup\"");
        assert!(matches!(
            Config::parse(&dedup).unwrap().config.endpoint("vehicle1").unwrap().kind,
            Kind::Group { mode: GroupMode::Dedup, .. }
        ));
        one_error(
            &GROUP.replace("vehicle1 <-> gcs", "radio <-> gcs"),
            "radio belongs to group vehicle1; route to vehicle1 instead",
        );
        let nested = format!("{GROUP}[endpoints.both]\ngroup = [\"vehicle1\"]\n");
        one_error(&nested, "vehicle1 is a group itself");
        let shared = format!("{GROUP}[endpoints.other]\ngroup = [\"radio\"]\n");
        one_error(&shared, "radio is in two groups");
        one_error(&GROUP.replace("\"starlink\"]", "\"nope\"]"), "there is no endpoint nope");
    }

    #[test]
    fn refuses_links_into_itself_and_shared_addresses() {
        let text = "routes = [\"A -> B\"]\n[endpoints.A]\nlink = \"udpin:0.0.0.0:14551\"\n[endpoints.B]\nlink = \"udpout:127.0.0.1:14551\"\n";
        one_error(text, "which is Charon itself");
        one_error(&text.replace("udpout:127.0.0.1:14551", "udpin:127.0.0.1:14551"), "use the same address");
    }

    #[test]
    fn auto_endpoints_need_no_routes_between_them() {
        let text = "routes = []\n[endpoints.A]\nlink = \"udpin:0.0.0.0:1\"\nmode = \"auto\"\n[endpoints.B]\nlink = \"udpin:0.0.0.0:2\"\nmode = \"auto\"\n";
        assert!(Config::parse(text).unwrap().warnings.is_empty());
        one_error(&text.replace("[]", "[\"A <-> B\"]"), "connected already");
    }

    #[test]
    fn warns_about_an_endpoint_nothing_is_routed_to() {
        let l = Config::parse(&format!("{FOUR}[endpoints.E]\nlink = \"udpout:127.0.0.1:9\"\n")).unwrap();
        assert_eq!(l.warnings.len(), 1);
        assert!(l.warnings[0].text.starts_with("E has no routes"));
    }

    #[test]
    fn disarmed_only_takes_a_switch_or_a_list() {
        let c = Config::parse(&format!("{AC}[[route]]\npath = \"C -> A\"\ndisarmed_only = [\"PARAM_SET\"]\n"))
            .unwrap()
            .config;
        assert_eq!(c.legs[1].disarmed_only, Gate::Msgs(vec![23]));
        let c = Config::parse(&format!("{AC}[[route]]\npath = \"C -> A\"\ndisarmed_only = true\n")).unwrap().config;
        assert!(c.legs[1].disarmed_only.holds(76) && !c.legs[1].disarmed_only.holds(0));
    }

    #[test]
    fn refuses_what_would_quietly_do_nothing() {
        one_error(
            &format!("{AC}[[route]]\npath = \"C -> A\"\ndisarmed_only = []\n"),
            "disarmed_only = [] holds nothing",
        );
        one_error(
            &format!("{AC}[[route]]\npath = \"C -> A\"\nblock_msgs = [\"99999999\"]\n"),
            "99999999 isn't a message id",
        );
        let off = GROUP
            .replace("link = \"serial:COM5:57600\"", "link = \"serial:COM5:57600\"\nenabled = false")
            .replace("link = \"udpin:0.0.0.0:14551\"", "link = \"udpin:0.0.0.0:14551\"\nenabled = false");
        one_error(&off, "group vehicle1: every member is disabled");
    }

    #[test]
    fn builds_from_command_line_flags() {
        let l = Config::from_flags(
            &[("fc".into(), "udpin:0.0.0.0:14551".into()), ("gcs".into(), "udpout:127.0.0.1:14550".into())],
            &["fc <-> gcs".into()],
        )
        .unwrap();
        assert_eq!(l.config.legs.len(), 2);
        let e = Config::from_flags(&[("fc".into(), "nope".into())], &[]).unwrap_err();
        assert_eq!(e[0].line, 0);
    }

    #[test]
    fn globs() {
        assert!(glob("PARAM_*", "PARAM_SET"));
        assert!(glob("*_INT", "GLOBAL_POSITION_INT"));
        assert!(glob("MISSION_*_INT", "MISSION_ITEM_INT"));
        assert!(!glob("PARAM_*", "ATTITUDE"));
        assert!(!glob("PARAM", "PARAM_SET"));
    }
}
