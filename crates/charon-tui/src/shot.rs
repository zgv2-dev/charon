//! Screens as text or HTML, for renders: what the drawing code put in a buffer, shown outside a terminal.

use std::fmt::Write;

use ratatui::{
    buffer::Buffer,
    style::{Color, Modifier},
};

/// The style sheet [`html`]'s output is meant for.
pub const STYLE: &str = "body{margin:0;background:#0c0e11}pre{margin:0;padding:14px 16px;font:14px/1.3 'JetBrains Mono',monospace;\
    color:#dfe2e8;background:#0c0e11;display:inline-block}b{font-weight:700}";

/// One screen as a whole HTML page.
pub fn page(buf: &Buffer) -> String {
    format!("<!doctype html><meta charset=utf-8><style>{STYLE}</style>{}", html(buf))
}

pub fn text(buf: &Buffer) -> String {
    let mut out = String::new();
    for y in 0..buf.area.height {
        let line: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn css(color: Color, default: &str) -> String {
    match color {
        Color::Rgb(r, g, b) => format!("rgb({r},{g},{b})"),
        Color::Black => "#0c0e11".into(),
        _ => default.into(),
    }
}

/// The screen as an HTML `<pre>`, colours and bold kept.
pub fn html(buf: &Buffer) -> String {
    let mut out = String::from("<pre>");
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            let cell = &buf[(x, y)];
            let symbol = cell.symbol().replace('&', "&amp;").replace('<', "&lt;");
            let (fg, bg) = (css(cell.fg, ""), css(cell.bg, ""));
            let bold = cell.modifier.contains(Modifier::BOLD);
            if fg.is_empty() && bg.is_empty() && !bold {
                out.push_str(&symbol);
                continue;
            }
            let mut style = String::new();
            if !fg.is_empty() {
                write!(style, "color:{fg};").unwrap();
            }
            if !bg.is_empty() {
                write!(style, "background:{bg};").unwrap();
            }
            let tag = if bold { "b" } else { "span" };
            write!(out, "<{tag} style=\"{style}\">{symbol}</{tag}>").unwrap();
        }
        out.push('\n');
    }
    out.push_str("</pre>");
    out
}
