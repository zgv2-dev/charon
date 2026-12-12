//! `layout.toml`, beside `charon.toml` but apart from it: where each card sits, how the canvas is scrolled and
//! zoomed, and the accent. Nothing in it changes what is routed, so the service never reads it.

use std::{collections::HashMap, io, path::Path};

use toml_edit::{Array, DocumentMut, Item, Table, value};
use vitrum::{Pt, canvas::View, pt};

use crate::ACCENTS;

#[derive(Debug, Default, PartialEq)]
pub struct Layout {
    pub at: HashMap<String, Pt>,
    pub view: View,
    /// Which of [`ACCENTS`].
    pub accent: usize,
}

impl Layout {
    /// Reads what it can; anything missing or odd is left at its default, a layout is never worth an error.
    pub fn parse(text: &str) -> Layout {
        let mut out = Layout::default();
        let Ok(doc) = text.parse::<DocumentMut>() else { return out };
        let num =
            |i: Option<&Item>| i.and_then(|v| v.as_float().or(v.as_integer().map(|n| n as f64))).map(|n| n as f32);
        if let Some(name) = doc.get("accent").and_then(Item::as_str) {
            out.accent = ACCENTS.iter().position(|a| a.0 == name).unwrap_or(0);
        }
        if let Some(v) = doc.get("view").and_then(Item::as_table_like) {
            let d = View::default();
            out.view.x = num(v.get("x")).unwrap_or(d.x);
            out.view.y = num(v.get("y")).unwrap_or(d.y);
            out.view.zoom = num(v.get("zoom"))
                .filter(|z| z.is_finite())
                .map_or(d.zoom, |z| z.clamp(View::MIN_ZOOM, View::MAX_ZOOM));
        }
        for (name, at) in doc.get("cards").and_then(Item::as_table_like).into_iter().flat_map(|t| t.iter()) {
            let xy: Vec<f32> = at
                .as_array()
                .into_iter()
                .flat_map(Array::iter)
                .filter_map(|v| v.as_float().or(v.as_integer().map(|n| n as f64)))
                .map(|n| n as f32)
                .collect();
            if let [x, y] = xy[..]
                && x.is_finite()
                && y.is_finite()
            {
                out.at.insert(name.to_string(), pt(x, y));
            }
        }
        out
    }

    pub fn text(&self) -> String {
        let mut doc = DocumentMut::new();
        doc["accent"] = value(ACCENTS[self.accent.min(ACCENTS.len() - 1)].0);
        let mut view = Table::new();
        for (k, v) in [("x", self.view.x), ("y", self.view.y), ("zoom", self.view.zoom)] {
            view[k] = value(((v as f64) * 100.0).round() / 100.0);
        }
        doc["view"] = Item::Table(view);
        let mut cards = Table::new();
        let mut names: Vec<&String> = self.at.keys().collect();
        names.sort();
        for name in names {
            let p = self.at[name];
            let mut xy = Array::new();
            xy.push(p.x.round() as i64);
            xy.push(p.y.round() as i64);
            cards[name.as_str()] = value(xy);
        }
        doc["cards"] = Item::Table(cards);
        doc.to_string()
    }

    pub fn load(dir: &Path) -> Layout {
        std::fs::read_to_string(dir.join("layout.toml")).map_or_else(|_| Layout::default(), |t| Layout::parse(&t))
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join("layout.toml.new");
        std::fs::write(&tmp, self.text())?;
        std::fs::rename(tmp, dir.join("layout.toml"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layout_comes_back_as_it_was_saved() {
        let mut l = Layout { accent: 2, ..Layout::default() };
        l.at.insert("fc".into(), pt(30.0, 170.0));
        l.at.insert("my gcs".into(), pt(-562.0, 50.0));
        l.view.x = 12.5;
        l.view.zoom = 1.25;
        let text = l.text();
        assert!(text.contains("accent = \"Blue\"") && text.contains("fc = [30, 170]"), "{text}");
        assert_eq!(Layout::parse(&text), l);
    }

    #[test]
    fn a_broken_layout_is_only_a_default_one() {
        assert_eq!(Layout::parse("cards = 3\naccent = 7\n[view]\nzoom = \"big\""), Layout::default());
        assert_eq!(Layout::parse("not toml ["), Layout::default());
        let l =
            Layout::parse("accent = \"Mauve\"\n[cards]\nfc = [1, 2]\nbad = [1]\nworse = \"x\"\n[view]\nzoom = 900.0\n");
        assert_eq!(l.accent, 0);
        assert_eq!(l.at.len(), 1);
        assert_eq!(l.view.zoom, View::MAX_ZOOM);
    }
}
