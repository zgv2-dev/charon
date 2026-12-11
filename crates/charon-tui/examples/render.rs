//! Draws the sample station in a few states and writes each as an HTML page (a terminal look-alike) and as plain
//! text: `cargo run -p charon-tui --example render -- <dir>`.

use std::path::Path;

use charon_service::Request;
use charon_tui::{
    model::{App, Focus, Modal},
    sample, view,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};

fn key(app: &mut App, code: KeyCode) {
    app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
}

fn main() {
    let dir = std::env::args().nth(1).expect("a folder to write to");
    std::fs::create_dir_all(&dir).unwrap();
    let dir = Path::new(&dir);

    shot(dir, "1-endpoints", 120, 34, &sample::app());

    let mut app = sample::app();
    app.focus = Focus::Routes;
    app.route = 1;
    app.back = true;
    shot(dir, "2-routes", 120, 34, &app);

    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Down);
    shot(dir, "3-route-settings", 120, 34, &app);

    let mut app = sample::app();
    app.focus = Focus::Routes;
    app.back = true;
    app.on_response(
        &Request::Edit { edit: charon_service::Edit::RouteRemove { path: "gcs -> fc".into() }, force: false },
        charon_service::Response::Armed { endpoints: vec!["fc".into()] },
    );
    assert!(matches!(app.modal, Some(Modal::Confirm { .. })));
    shot(dir, "4-armed", 120, 34, &app);

    let mut app = sample::app();
    app.focus = Focus::Discovered;
    key(&mut app, KeyCode::Char('a'));
    for c in "second".chars() {
        key(&mut app, KeyCode::Char(c));
    }
    shot(dir, "5-discovered-add", 120, 34, &app);

    let mut app = sample::app();
    app.item = 5;
    if let Some(s) = &mut app.status {
        s.snapshot.passes[0].forward = charon::core::PassState::Bypassed;
        s.file_errors = vec![charon::config::Issue {
            line: 14,
            text: "route \"fc -> nope\": there is no endpoint \"nope\"".into(),
        }];
    }
    shot(dir, "6-small-program-stalled", 80, 24, &app);

    // a busy station: sixteen endpoints, the cursor far down and across
    let mut app = sample::app();
    if let Some(s) = &mut app.status {
        for n in 1..=11 {
            let mut e = s.snapshot.endpoints[3].clone();
            e.name = format!("viewer{n}");
            s.snapshot.endpoints.push(e);
            let mut leg = s.snapshot.legs[4].clone();
            leg.to = format!("viewer{n}");
            s.snapshot.legs.push(leg);
        }
    }
    app.focus = Focus::Routes;
    shot(dir, "8-many-start", 120, 34, &app);
    app.route = 12;
    if let Some(s) = &mut app.status {
        s.snapshot.legs[4].enabled = false;
        s.snapshot.legs[3].enabled = false;
    }
    shot(dir, "9-many-scrolled", 120, 34, &app);
    shot(dir, "10-many-small", 80, 24, &app);

    let mut app = App::default();
    app.offline = Some("No Charon service is running for /home/pilot/.config/charon.".into());
    shot(dir, "7-no-service", 80, 24, &app);
}

fn shot(dir: &Path, name: &str, w: u16, h: u16, app: &App) {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal.draw(|f| view::draw(f, app)).unwrap();
    let buf = terminal.backend().buffer();
    std::fs::write(dir.join(format!("{name}.txt")), charon_tui::shot::text(buf)).unwrap();
    std::fs::write(dir.join(format!("{name}.html")), charon_tui::shot::page(buf)).unwrap();
}
