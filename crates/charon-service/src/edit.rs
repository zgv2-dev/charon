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
        Edit::EndpointRemove { name } => {
            if endpoints(&mut doc)?.remove(name).is_none() {
                return Err(format!("there is no endpoint {name}"));
            }
            let mut legs = legs(&doc);
            legs.retain(|(from, to)| from != name && to != name);
            set_legs(&mut doc, &legs);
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
        Edit::RouteAdd { path } => {
            let (from, to, both) = split_path(path)?;
            let mut legs = legs(&doc);
            for leg in pairs(&from, &to, both) {
                if !legs.contains(&leg) {
                    legs.push(leg);
                }
            }
            set_legs(&mut doc, &legs);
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
            set_legs(&mut doc, &legs);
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
fn set_legs(doc: &mut DocumentMut, legs: &[(String, String)]) {
    let has = |from: &str, to: &str| legs.iter().any(|(f, t)| f == from && t == to);
    let old: Vec<String> = doc
        .get("routes")
        .and_then(Item::as_array)
        .into_iter()
        .flat_map(Array::iter)
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let mut written: Vec<(String, String)> = Vec::new();
    let mut entries: Vec<String> = Vec::new();
    for text in old {
        let Ok((from, to, both)) = split_path(&text) else {
            entries.push(text); // not ours to judge here: loading the config will say what is wrong with it
            continue;
        };
        let (forward, back) = (has(&from, &to), both && has(&to, &from));
        match (forward, back) {
            (true, true) => {
                entries.push(text);
                written.extend(pairs(&from, &to, true));
            }
            (true, false) if !both => {
                entries.push(text);
                written.push((from, to));
            }
            (true, false) => {
                entries.push(format!("{from} -> {to}"));
                written.push((from, to));
            }
            (false, true) => {
                entries.push(format!("{to} -> {from}"));
                written.push((to, from));
            }
            (false, false) => {}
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
            entries.push(format!("{from} <-> {to}"));
            done.push(back);
        } else if let Some(at) = entries.iter().position(|e| *e == format!("{to} -> {from}")) {
            // the other direction is there already: the two become one two-way route
            entries[at] = format!("{to} <-> {from}");
        } else {
            entries.push(format!("{from} -> {to}"));
        }
        done.push(leg);
    }
    let mut array = Array::new();
    for e in &entries {
        array.push(e.as_str());
    }
    match doc.get_mut("routes").and_then(Item::as_array_mut) {
        Some(existing) => {
            // keep the list's own look (one per line or not) by changing it in place
            let multiline =
                existing.iter().any(|v| v.decor().prefix().and_then(|p| p.as_str()).is_some_and(|p| p.contains('\n')));
            existing.clear();
            for e in &entries {
                existing.push(e.as_str());
            }
            if multiline {
                for v in existing.iter_mut() {
                    v.decor_mut().set_prefix("\n    ");
                }
                existing.set_trailing("\n");
                existing.set_trailing_comma(true);
            }
        }
        None => {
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
                if !forward && let Some(via) = t.get_mut("via").and_then(Item::as_array_mut) {
                    // via is written in the direction of the path, which has just turned around
                    let mut reversed: Vec<String> = via.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
                    reversed.reverse();
                    via.clear();
                    reversed.iter().for_each(|v| via.push(v.as_str()));
                }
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
        let text = format!(
            "{}\n[endpoints.f]\npassthrough = {{ a = \"udpout:127.0.0.1:7\", b = \"udpin:127.0.0.1:8\" }}\n[endpoints.g]\npassthrough = {{ a = \"udpout:127.0.0.1:17\", b = \"udpin:127.0.0.1:18\" }}\n[[route]]\npath = \"A <-> C\"\nvia = [\"f\", \"g\"]\n",
            BASE
        );
        let out = run(&text, Edit::RouteRemove { path: "A -> C".into() });
        assert!(out.contains("path = \"C -> A\"\nvia = [\"g\", \"f\"]"), "{out}");
        let c = Config::parse(&out).unwrap().config;
        assert_eq!(c.legs.iter().find(|l| l.from == "C").unwrap().via, ["g", "f"]);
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
}
