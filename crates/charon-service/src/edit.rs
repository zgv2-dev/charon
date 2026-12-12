//! Single changes to the text of `charon.toml`. The file is edited in place, so comments, order and spacing a
//! person gave it survive. The result is only text: whether it is a valid config is decided by loading it.

use charon::config::split_path;
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, Value, value};

use crate::proto::Edit;

/// Applies one edit and returns the new text.
pub fn apply(text: &str, edit: &Edit) -> Result<String, String> {
    let mut doc: DocumentMut = text.parse().map_err(|e| format!("the current config doesn't parse: {e}"))?;
    match edit {
        Edit::EndpointAdd { name, link } => {
            let endpoints = endpoints(&mut doc)?;
            if endpoints.contains_key(name) {
                return Err(format!("there is already an endpoint {name}"));
            }
            let mut t = Table::new();
            t.insert("link", value(link.as_str()));
            endpoints.insert(name, Item::Table(t));
        }
        Edit::ProgramAdd { name, a, b } => {
            let endpoints = endpoints(&mut doc)?;
            if endpoints.contains_key(name) {
                return Err(format!("there is already an endpoint {name}"));
            }
            let mut sides = toml_edit::InlineTable::new();
            sides.insert("a", a.as_str().into());
            sides.insert("b", b.as_str().into());
            let mut t = Table::new();
            t.insert("passthrough", value(sides));
            endpoints.insert(name, Item::Table(t));
        }
        Edit::EndpointRemove { name } => {
            if endpoints(&mut doc)?.remove(name).is_none() {
                return Err(format!("there is no endpoint {name}"));
            }
            let mut legs = legs(&doc);
            legs.retain(|(from, to)| from != name && to != name);
            set_legs(&mut doc, &legs)?;
            for (_, e) in endpoints(&mut doc)?.iter_mut() {
                if let Some(group) = e.get_mut("group").and_then(Item::as_array_mut) {
                    group.retain(|m| m.as_str() != Some(name));
                }
            }
            if let Some(routes) = doc.get_mut("route").and_then(Item::as_array_of_tables_mut) {
                for t in routes.iter_mut() {
                    if let Some(via) = t.get_mut("via").and_then(Item::as_array_mut) {
                        via.retain(|m| m.as_str() != Some(name));
                        if via.is_empty() {
                            t.remove("via");
                        }
                    }
                }
            }
        }
        Edit::EndpointSet { name, key, value } => {
            let Some(e) = endpoints(&mut doc)?.get_mut(name).and_then(Item::as_table_like_mut) else {
                return Err(format!("there is no endpoint {name}"));
            };
            match value {
                Some(v) => {
                    e.insert(key, Item::Value(parse_value(v)));
                }
                None => {
                    e.remove(key);
                }
            }
        }
        Edit::EndpointRename { name, to } => {
            let to = to.trim();
            if to.is_empty() || to.contains(['<', '>', '-', ' ', '.', '"']) {
                return Err("a name is letters, digits and _ with no spaces".into());
            }
            let table = endpoints(&mut doc)?;
            if table.contains_key(to) {
                return Err(format!("there is already an endpoint {to}"));
            }
            let Some(item) = table.remove(name) else {
                return Err(format!("there is no endpoint {name}"));
            };
            table.insert(to, item);
            let swap = |n: &str| if n == name { to.to_string() } else { n.to_string() };
            let path = |text: &str| {
                let (from, to, both) = split_path(text).ok()?;
                (from == *name || to == *name)
                    .then(|| format!("{} {} {}", swap(&from), if both { "<->" } else { "->" }, swap(&to)))
            };
            let names = |list: &mut Array| {
                for v in list.iter_mut() {
                    if v.as_str() == Some(name) {
                        let decor = v.decor().clone();
                        *v = Value::from(to);
                        *v.decor_mut() = decor;
                    }
                }
            };
            if let Some(routes) = doc.get_mut("routes").and_then(Item::as_array_mut) {
                for v in routes.iter_mut() {
                    if let Some(new) = v.as_str().and_then(path) {
                        let decor = v.decor().clone();
                        *v = Value::from(new);
                        *v.decor_mut() = decor;
                    }
                }
            }
            if let Some(details) = doc.get_mut("route").and_then(Item::as_array_of_tables_mut) {
                for t in details.iter_mut() {
                    if let Some(new) = t.get("path").and_then(Item::as_str).and_then(path) {
                        t.insert("path", value(new));
                    }
                    if let Some(via) = t.get_mut("via").and_then(Item::as_array_mut) {
                        names(via);
                    }
                }
            }
            for (_, e) in endpoints(&mut doc)?.iter_mut() {
                if let Some(group) = e.get_mut("group").and_then(Item::as_array_mut) {
                    names(group);
                }
            }
        }
        Edit::TlogSet { key, value: v } => {
            let item = doc.entry("tlog").or_insert(Item::Table(Table::new()));
            let Some(t) = item.as_table_like_mut() else {
                return Err("tlog settings are a table: [tlog]".into());
            };
            match v {
                Some(v) => {
                    t.insert(key, Item::Value(parse_value(v)));
                }
                None => {
                    t.remove(key);
                }
            }
            if t.is_empty() {
                doc.remove("tlog");
            }
        }
        Edit::RouteAdd { path } => {
            let (from, to, both) = split_path(path)?;
            let mut legs = legs(&doc);
            for leg in pairs(&from, &to, both) {
                if !legs.contains(&leg) {
                    legs.push(leg);
                }
            }
            set_legs(&mut doc, &legs)?;
        }
        Edit::RouteRemove { path } => {
            let (from, to, both) = split_path(path)?;
            let mut legs = legs(&doc);
            let before = legs.len();
            let gone = pairs(&from, &to, both);
            legs.retain(|l| !gone.contains(l));
            if legs.len() == before {
                return Err(format!("there is no route {path}"));
            }
            set_legs(&mut doc, &legs)?;
        }
        Edit::DetailSet { path, key, value } => {
            let wanted = split_path(path)?;
            if key == "path" {
                return Err("path names the entry and can't be changed".into());
            }
            let details = doc.entry("route").or_insert(Item::ArrayOfTables(ArrayOfTables::new()));
            let Some(details) = details.as_array_of_tables_mut() else {
                return Err("route detail must be written as [[route]] entries".into());
            };
            let same = |t: &Table| {
                t.get("path").and_then(Item::as_str).and_then(|p| split_path(p).ok()) == Some(wanted.clone())
            };
            let found = details.iter().position(same);
            let at = match found {
                Some(at) => at,
                None => {
                    let mut t = Table::new();
                    t.insert("path", toml_edit::value(path.trim()));
                    details.push(t);
                    details.len() - 1
                }
            };
            let t = details.get_mut(at).expect("just found or pushed");
            match value {
                Some(v) => {
                    t.insert(key, Item::Value(parse_value(v)));
                }
                None => {
                    t.remove(key);
                }
            }
            if t.len() <= 1 {
                details.remove(at);
            }
        }
    }
    tidy(&mut doc);
    Ok(doc.to_string())
}

fn endpoints(doc: &mut DocumentMut) -> Result<&mut Table, String> {
    let item = doc.entry("endpoints").or_insert_with(|| {
        let mut t = Table::new();
        t.set_implicit(true); // only [endpoints.NAME] headers, no bare [endpoints]
        Item::Table(t)
    });
    item.as_table_mut().ok_or_else(|| "endpoints must be tables: [endpoints.NAME]".to_string())
}

fn parse_value(text: &str) -> Value {
    text.trim().parse::<Value>().unwrap_or_else(|_| Value::from(text))
}

fn pairs(from: &str, to: &str, both: bool) -> Vec<(String, String)> {
    let mut out = vec![(from.to_string(), to.to_string())];
    if both {
        out.push((to.to_string(), from.to_string()));
    }
    out
}

/// Every leg the `routes` list stands for, in its order.
fn legs(doc: &DocumentMut) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for entry in doc.get("routes").and_then(Item::as_array).into_iter().flat_map(Array::iter) {
        if let Some((from, to, both)) = entry.as_str().and_then(|s| split_path(s).ok()) {
            out.extend(pairs(&from, &to, both));
        }
    }
    out
}

/// Rewrites `routes` to stand for exactly `legs`, touching as few entries as it can: an entry whose legs all
/// remain stays as it was written; `A <-> C` that lost a leg becomes the other one; new legs are added at the
/// end, joined into `<->` where both directions are new. `[[route]]` entries follow their routes.
fn set_legs(doc: &mut DocumentMut, legs: &[(String, String)]) -> Result<(), String> {
    let has = |from: &str, to: &str| legs.iter().any(|(f, t)| f == from && t == to);
    let old: Vec<String> = doc
        .get("routes")
        .and_then(Item::as_array)
        .into_iter()
        .flat_map(Array::iter)
        .map(|v| v.as_str().unwrap_or_default().to_string())
        .collect();
    let mut written: Vec<(String, String)> = Vec::new();
    // what each entry of the list becomes (`None`: it goes), then the entries to add
    let mut entries: Vec<Option<String>> = Vec::new();
    for text in &old {
        let Ok((from, to, both)) = split_path(text) else {
            entries.push(Some(text.clone())); // not ours to judge here: loading the config will say what is wrong
            continue;
        };
        let (forward, back) = (has(&from, &to), both && has(&to, &from));
        match (forward, back) {
            (true, true) => {
                entries.push(Some(text.clone()));
                written.extend(pairs(&from, &to, true));
            }
            (true, false) if !both => {
                entries.push(Some(text.clone()));
                written.push((from, to));
            }
            (true, false) => {
                entries.push(Some(format!("{from} -> {to}")));
                written.push((from, to));
            }
            (false, true) => {
                entries.push(Some(format!("{to} -> {from}")));
                written.push((to, from));
            }
            (false, false) => entries.push(None),
        }
    }
    let new: Vec<&(String, String)> = legs.iter().filter(|l| !written.contains(l)).collect();
    let mut done: Vec<&(String, String)> = Vec::new();
    for leg in &new {
        if done.contains(leg) {
            continue;
        }
        let (from, to) = (&leg.0, &leg.1);
        if let Some(back) = new.iter().find(|l| l.0 == *to && l.1 == *from) {
            entries.push(Some(format!("{from} <-> {to}")));
            done.push(back);
        } else if let Some(at) = entries.iter().position(|e| e.as_deref() == Some(&format!("{to} -> {from}"))) {
            // the other direction is there already: the two become one two-way route
            entries[at] = Some(format!("{to} <-> {from}"));
        } else {
            entries.push(Some(format!("{from} -> {to}")));
        }
        done.push(leg);
    }
    // a two-way route with programs on it can't lose its left-to-right leg: the leg that stays crosses them from
    // side b to side a, and a one-way route is always written from side a
    for t in doc.get("route").and_then(Item::as_array_of_tables).into_iter().flatten() {
        let Some((from, to, true)) = t.get("path").and_then(Item::as_str).and_then(|p| split_path(p).ok()) else {
            continue;
        };
        let via = t.get("via").and_then(Item::as_array).is_some_and(|v| !v.is_empty());
        if via && !has(&from, &to) && has(&to, &from) {
            return Err(format!(
                "{to} -> {from} goes through the programs of \"{from} <-> {to}\" backwards, which a one-way route can't say; \
                 take `via` off that route first, or remove both directions"
            ));
        }
    }
    match doc.get_mut("routes").and_then(Item::as_array_mut) {
        Some(existing) => {
            // change the list in place: entries that stay keep their comments and the list keeps its look
            let multiline =
                existing.iter().any(|v| v.decor().prefix().and_then(|p| p.as_str()).is_some_and(|p| p.contains('\n')));
            for (i, entry) in entries.iter().enumerate().take(old.len()) {
                let Some(text) = entry else { continue };
                if *text != old[i] {
                    let decor = existing.get(i).expect("same list").decor().clone();
                    let mut v = Value::from(text.as_str());
                    *v.decor_mut() = decor;
                    existing.replace_formatted(i, v);
                }
            }
            for i in (0..old.len()).rev() {
                if entries[i].is_none() {
                    existing.remove(i);
                }
            }
            for text in entries.iter().skip(old.len()).flatten() {
                existing.push(text.as_str());
                if multiline {
                    let last = existing.len() - 1;
                    existing.get_mut(last).expect("just pushed").decor_mut().set_prefix("\n    ");
                }
            }
            if multiline {
                if existing.trailing().as_str().is_none_or(|t| !t.contains('\n')) {
                    existing.set_trailing("\n");
                }
                existing.set_trailing_comma(true);
            }
        }
        None => {
            let mut array = Array::new();
            entries.iter().flatten().for_each(|e| array.push(e.as_str()));
            doc.insert("routes", Item::Value(Value::Array(array)));
        }
    }
    // route detail follows: an entry for a leg that is gone goes; a two-way entry that lost one leg names the other
    let two_way = |from: &str, to: &str| has(from, to) && has(to, from);
    let mut empty = false;
    if let Some(details) = doc.get_mut("route").and_then(Item::as_array_of_tables_mut) {
        let mut keep = Vec::new();
        for (i, t) in details.iter_mut().enumerate() {
            let Some((from, to, both)) = t.get("path").and_then(Item::as_str).and_then(|p| split_path(p).ok()) else {
                keep.push(i);
                continue;
            };
            if (both && two_way(&from, &to)) || (!both && has(&from, &to)) {
                keep.push(i);
            } else if both && (has(&from, &to) || has(&to, &from)) {
                let forward = has(&from, &to);
                let path = if forward { format!("{from} -> {to}") } else { format!("{to} -> {from}") };
                t.insert("path", value(path));
                keep.push(i);
            }
        }
        for i in (0..details.len()).rev() {
            if !keep.contains(&i) {
                details.remove(i);
            }
        }
        empty = details.is_empty();
    }
    if empty {
        doc.remove("route");
    }
    Ok(())
}

/// An `endpoints` table emptied by a removal would print as a bare header.
fn tidy(doc: &mut DocumentMut) {
    if doc.get("endpoints").and_then(Item::as_table).is_some_and(Table::is_empty) {
        doc.remove("endpoints");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use charon::Config;

    const BASE: &str = r#"# my routes
routes = ["A <-> C", "A -> D"]   # the tap is for the logger

[endpoints.A]
link = "udpin:0.0.0.0:14551"   # telemetry radio
[endpoints.C]
link = "udpout:127.0.0.1:14553"
[endpoints.D]
link = "udpout:127.0.0.1:14554"

[[route]]
path = "A -> D"
block_msgs = ["RC_CHANNELS_RAW"]
"#;

    fn run(text: &str, edit: Edit) -> String {
        let out = apply(text, &edit).unwrap();
        Config::parse(&out).unwrap_or_else(|e| panic!("{e:#?}\n{out}"));
        out
    }

    fn routes(text: &str) -> Vec<String> {
        let doc: DocumentMut = text.parse().unwrap();
        doc["routes"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn adding_an_endpoint_keeps_comments() {
        let out = run(BASE, Edit::EndpointAdd { name: "B".into(), link: "udpin:0.0.0.0:14552".into() });
        assert!(
            out.contains("# my routes")
                && out.contains("# telemetry radio")
                && out.contains("# the tap is for the logger")
        );
        assert!(out.contains("[endpoints.B]\nlink = \"udpin:0.0.0.0:14552\""));
        assert!(apply(BASE, &Edit::EndpointAdd { name: "A".into(), link: "x".into() }).is_err());
        let fresh = run("routes = []\n", Edit::EndpointAdd { name: "fc".into(), link: "udpin:0.0.0.0:1".into() });
        assert_eq!(fresh, "routes = []\n\n[endpoints.fc]\nlink = \"udpin:0.0.0.0:1\"\n");
    }

    #[test]
    fn routes_are_added_and_removed_leg_by_leg() {
        let out = run(BASE, Edit::RouteAdd { path: "D -> A".into() });
        assert_eq!(routes(&out), ["A <-> C", "A <-> D"], "the two directions became one route");
        assert!(out.contains("path = \"A -> D\""), "detail for the one leg stays");
        let out = run(&out, Edit::RouteRemove { path: "A -> C".into() });
        assert_eq!(routes(&out), ["C -> A", "A <-> D"]);
        let out = run(&out, Edit::RouteRemove { path: "A <-> D".into() });
        assert_eq!(routes(&out), ["C -> A"]);
        assert!(!out.contains("[[route]]"), "its detail went with it");
        let out = run(&out, Edit::RouteAdd { path: "A <-> C".into() });
        assert_eq!(routes(&out), ["C <-> A"], "the leg that was there keeps its place");
        assert!(apply(&out, &Edit::RouteRemove { path: "A -> D".into() }).is_err());
        assert_eq!(run(&out, Edit::RouteAdd { path: "C -> A".into() }), out, "already there: nothing changes");
    }

    #[test]
    fn two_way_detail_follows_the_leg_that_is_left() {
        let text = format!("{BASE}\n[[route]]\npath = \"A <-> C\"\nblock_src_sys = [7]\n");
        let out = run(&text, Edit::RouteRemove { path: "A -> C".into() });
        assert!(out.contains("path = \"C -> A\"\nblock_src_sys = [7]"), "{out}");
        Config::parse(&out).unwrap();
    }

    #[test]
    fn removing_an_endpoint_takes_its_routes_detail_and_memberships() {
        let text = "routes = [\"v <-> gcs\", \"v -> log\"]\n[endpoints.radio]\nlink = \"serial:COM5\"\n[endpoints.sat]\nlink = \"udpin:0.0.0.0:1\"\n[endpoints.v]\ngroup = [\"radio\", \"sat\"]\n[endpoints.gcs]\nlink = \"udpout:127.0.0.1:2\"\n[endpoints.log]\nlink = \"udpout:127.0.0.1:3\"\n[[route]]\npath = \"v -> log\"\nallow_msgs = [\"HEARTBEAT\"]\n";
        let out = run(text, Edit::EndpointRemove { name: "log".into() });
        assert_eq!(routes(&out), ["v <-> gcs"]);
        assert!(!out.contains("log") && !out.contains("[[route]]"));
        let out = run(&out, Edit::EndpointRemove { name: "sat".into() });
        assert!(out.contains("group = [\"radio\"]"));
        assert!(apply(&out, &Edit::EndpointRemove { name: "nope".into() }).is_err());
    }

    #[test]
    fn keys_are_set_from_toml_text_or_taken_as_strings() {
        let out = run(BASE, Edit::EndpointSet { name: "A".into(), key: "tlog".into(), value: Some("true".into()) });
        assert!(out.contains("tlog = true"));
        let out = run(
            &out,
            Edit::EndpointSet { name: "A".into(), key: "link".into(), value: Some("udpin:0.0.0.0:14600".into()) },
        );
        assert!(out.contains("link = \"udpin:0.0.0.0:14600\""));
        let out = run(
            &out,
            Edit::EndpointSet {
                name: "A".into(),
                key: "block_msgs_in".into(),
                value: Some("[\"VFR_HUD\", 30]".into()),
            },
        );
        assert!(out.contains("block_msgs_in = [\"VFR_HUD\", 30]"));
        let out = run(&out, Edit::EndpointSet { name: "A".into(), key: "tlog".into(), value: None });
        assert!(!out.contains("tlog"));
    }

    #[test]
    fn detail_entries_are_made_changed_and_dropped_when_empty() {
        let set = |text: &str, path: &str, key: &str, v: Option<&str>| {
            run(text, Edit::DetailSet { path: path.into(), key: key.into(), value: v.map(str::to_string) })
        };
        let out = set(BASE, "C -> A", "disarmed_only", Some("[\"PARAM_SET\"]"));
        assert!(out.ends_with("[[route]]\npath = \"C -> A\"\ndisarmed_only = [\"PARAM_SET\"]\n"), "{out}");
        let out = set(&out, "C  ->  A", "enabled", Some("false"));
        assert_eq!(out.matches("[[route]]").count(), 2, "the same path however it is spaced");
        let out = set(&out, "C -> A", "enabled", None);
        let out = set(&out, "C -> A", "disarmed_only", None);
        assert_eq!(out.matches("[[route]]").count(), 1);
        let out = set(&out, "A -> D", "block_msgs", None);
        assert!(!out.contains("route]]"));
    }

    #[test]
    fn a_list_written_one_per_line_stays_that_way() {
        let text = BASE.replace(
            "routes = [\"A <-> C\", \"A -> D\"]   # the tap is for the logger",
            "routes = [\n    \"A <-> C\",\n    \"A -> D\",\n]",
        );
        let out = run(&text, Edit::RouteAdd { path: "C -> D".into() });
        assert!(out.contains("routes = [\n    \"A <-> C\",\n    \"A -> D\",\n    \"C -> D\",\n]"), "{out}");
    }

    #[test]
    fn comments_inside_the_route_list_survive() {
        let text = "routes = [\n    \"A <-> C\", # main\n    # the tap is for the logger\n    \"A -> D\",\n]\n\
                    [endpoints.A]\nlink = \"udpin:0.0.0.0:1\"\n[endpoints.C]\nlink = \"udpout:127.0.0.1:2\"\n\
                    [endpoints.D]\nlink = \"udpout:127.0.0.1:3\"\n";
        let out = run(text, Edit::RouteAdd { path: "C -> D".into() });
        assert!(out.starts_with("routes = [\n    \"A <-> C\", # main\n    # the tap is for the logger\n    \"A -> D\",\n    \"C -> D\",\n]\n"), "{out}");
        let out = run(&out, Edit::RouteRemove { path: "C -> A".into() });
        assert!(out.starts_with("routes = [\n    \"A -> C\", # main\n    # the tap is for the logger\n    \"A -> D\",\n    \"C -> D\",\n]\n"), "{out}");
        let out = run(&out, Edit::RouteRemove { path: "C -> D".into() });
        assert!(
            out.contains("# main") && out.contains("# the tap is for the logger") && !out.contains("C -> D"),
            "{out}"
        );
    }

    #[test]
    fn a_route_through_a_program_cannot_be_left_running_backwards() {
        let text = "routes = [\"C <-> A\"]\n[endpoints.A]\nlink = \"udpin:0.0.0.0:1\"\n[endpoints.C]\nlink = \"udpout:127.0.0.1:2\"\n\
                    [endpoints.f]\npassthrough = { a = \"udpout:127.0.0.1:7\", b = \"udpin:127.0.0.1:8\" }\n\
                    [[route]]\npath = \"C <-> A\"\nvia = [\"f\"]\n";
        let refused = apply(text, &Edit::RouteRemove { path: "C -> A".into() }).unwrap_err();
        assert!(refused.contains("backwards"), "{refused}");
        // the other leg keeps its direction through the program
        let out = run(text, Edit::RouteRemove { path: "A -> C".into() });
        assert!(out.contains("routes = [\"C -> A\"]") && out.contains("path = \"C -> A\"\nvia = [\"f\"]"), "{out}");
        let out = run(text, Edit::RouteRemove { path: "A <-> C".into() });
        assert!(!out.contains("via"), "{out}");
    }

    #[test]
    fn a_rename_follows_the_name_everywhere() {
        let text = "routes = [\n  \"A <-> C\", # main\n  \"A -> D\",\n]\n\n# radio\n[endpoints.A]\nlink = \"udpin:0.0.0.0:1\"\n[endpoints.C]\nlink = \"udpout:127.0.0.1:2\"\n[endpoints.D]\nlink = \"udpout:127.0.0.1:3\"\n[endpoints.g]\npassthrough = { a = \"udpout:127.0.0.1:17\", b = \"udpin:127.0.0.1:18\" }\n\n[[route]]\npath = \"A <-> C\"\nvia = [\"g\"]\n";
        let out = run(text, Edit::EndpointRename { name: "A".into(), to: "fc".into() });
        assert_eq!(routes(&out), ["fc <-> C", "fc -> D"]);
        assert!(
            out.contains("# main") && out.contains("# radio\n[endpoints.fc]") && out.contains("path = \"fc <-> C\"")
        );
        assert!(out.find("[endpoints.fc]").unwrap() < out.find("[endpoints.C]").unwrap(), "{out}");
        let out = run(&out, Edit::EndpointRename { name: "g".into(), to: "gate".into() });
        assert!(out.contains("via = [\"gate\"]") && out.contains("[endpoints.gate]"));
        assert!(apply(&out, &Edit::EndpointRename { name: "fc".into(), to: "C".into() }).is_err());
        assert!(apply(&out, &Edit::EndpointRename { name: "fc".into(), to: "a b".into() }).is_err());
        assert!(apply(&out, &Edit::EndpointRename { name: "nope".into(), to: "x".into() }).is_err());
    }

    #[test]
    fn recording_settings_are_set_and_taken_back() {
        let out = run(BASE, Edit::TlogSet { key: "max_files".into(), value: Some("20".into()) });
        assert!(out.contains("[tlog]\nmax_files = 20"), "{out}");
        let out = run(&out, Edit::TlogSet { key: "dir".into(), value: Some("D:\\logs".into()) });
        assert_eq!(Config::parse(&out).unwrap().config.tlog.dir.unwrap().to_str(), Some("D:\\logs"));
        let out = run(&out, Edit::TlogSet { key: "dir".into(), value: None });
        let out = run(&out, Edit::TlogSet { key: "max_files".into(), value: None });
        assert!(!out.contains("tlog"), "{out}");
    }

    #[test]
    fn adding_a_program_writes_both_sides() {
        let out = run(
            BASE,
            Edit::ProgramAdd { name: "gate".into(), a: "udpout:127.0.0.1:7".into(), b: "udpin:127.0.0.1:8".into() },
        );
        assert!(
            out.contains("[endpoints.gate]\npassthrough = { a = \"udpout:127.0.0.1:7\", b = \"udpin:127.0.0.1:8\" }"),
            "{out}"
        );
        Config::parse(&out).unwrap();
    }
}
