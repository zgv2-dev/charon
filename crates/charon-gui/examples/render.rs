//! Charon's window in the states that matter, drawn by the real drawing code over a blurred stand-in desktop:
//! `cargo run -p charon-gui --example render -- <dir>`.

use std::{path::Path, time::Instant};

use charon::core::PassState;
use charon_gui::{Confirm, Form, Gui};
use charon_service::proto::Found;
use charon_tui::{model::App, sample};
use vitrum::{Color, Fonts, Input, Rect, Scene, canvas::Sel, pt, soft, theme as t};

const DESK: (f32, f32) = (1480.0, 920.0);
const WIN: (f32, f32) = (1320.0, 760.0);

/// The desktop behind the window: wallpaper, another app's window, the shadow, and the blur the system would
/// put behind the glass.
struct Stage {
    fonts: Fonts,
    back: soft::Image,
}

const SCALE: f32 = 2.0;

impl Stage {
    fn new() -> Stage {
        let fonts = Fonts::new();
        let ((dw, dh), (ww, wh)) = (DESK, WIN);
        let (ox, oy) = ((dw - ww) / 2.0, (dh - wh) / 2.0);
        let mut desk = Scene::default();
        desk.gradient(
            Rect::new(0.0, 0.0, dw, dh).pts(),
            pt(0.0, 0.0),
            pt(dw, dh),
            Color::hex(0x0d1424),
            Color::hex(0x06080e),
        );
        desk.circle(pt(180.0, 700.0), 330.0, Color::hex(0x1f8f86).alpha(0.8));
        desk.circle(pt(1280.0, 170.0), 310.0, Color::hex(0x6d48c9).alpha(0.75));
        desk.circle(pt(800.0, 820.0), 210.0, Color::hex(0xc98a2e).alpha(0.6));
        desk.circle(pt(540.0, 90.0), 150.0, Color::hex(0x2f62c9).alpha(0.55));
        desk.plate(Rect::new(1100.0, 560.0, 340.0, 300.0), 10.0, Color::hex(0xe9edf2), Color::hex(0xffffff));
        for i in 0..6 {
            desk.rect(
                Rect::new(1125.0, 610.0 + i as f32 * 34.0, 200.0 + (i % 3) as f32 * 36.0, 12.0),
                Color::hex(0x7d8794),
            );
        }
        for i in 0..12 {
            let k = i as f32 * 3.0;
            desk.fill(
                Rect::new(ox - k, oy - k + 12.0, ww + 2.0 * k, wh + 2.0 * k).round(8.0 + k),
                Color::hex(0x000000).alpha(0.035),
            );
        }
        let mut back = soft::image(&desk, &fonts, dw, dh, SCALE, None);
        let px = |v: f32| (v * SCALE) as u32;
        soft::blur(&mut back, (px(ox), px(oy), px(ww), px(wh)), (30.0 * SCALE) as u32);
        Stage { fonts, back }
    }

    fn shot(&self, dir: &Path, name: &str, gui: &mut Gui, last: Input) {
        // let eased states arrive
        for f in 0..40 {
            gui.draw(&Input { now: 1.0 + f as f64 / 60.0, mouse: last.mouse, ..Default::default() }, WIN.0, WIN.1);
        }
        let mut s = gui.draw(&Input { now: 2.0, ..last }, WIN.0, WIN.1);
        let ((dw, dh), (ww, wh)) = (DESK, WIN);
        let (ox, oy) = ((dw - ww) / 2.0, (dh - wh) / 2.0);
        s.zoom(1.0, ox, oy);
        let mut framed = Scene::default();
        framed.clip(Rect::new(ox, oy, ww, wh));
        framed.append(s);
        framed.unclip();
        framed.stroke(&Rect::new(ox, oy, ww, wh).round(10.0), true, 1.0, t::white(0.18));
        let mut pm = self.back.clone();
        soft::render(&framed, &self.fonts, SCALE, &mut pm);
        let path = dir.join(format!("{name}.png"));
        pm.save_png(&path).expect("png");
        println!("{}", path.display());
    }
}

/// The sample station laid out by hand, as a user would have left it.
fn station() -> Gui {
    let mut g = Gui::new(sample::app());
    for (name, x, y) in [
        ("fc", 30.0, 170.0),
        ("guard", 296.0, 50.0),
        ("gcs", 562.0, 50.0),
        ("planner", 562.0, 190.0),
        ("logger", 562.0, 330.0),
        ("spare", 30.0, 470.0),
    ] {
        g.at.insert(name.into(), pt(x, y));
    }
    g
}

fn node(g: &Gui, name: &str) -> u64 {
    let ends = g.app.endpoints().iter().map(|e| &e.name);
    ends.chain(g.app.programs().iter().map(|p| &p.name)).position(|n| n == name).unwrap() as u64 + 1
}

fn main() {
    let dir = std::env::args().nth(1).expect("a folder to write to");
    std::fs::create_dir_all(&dir).unwrap();
    let dir = Path::new(&dir);
    let stage = Stage::new();
    let rest = Input { mouse: Some(pt(700.0, 700.0)), ..Default::default() };

    // 1. a new install: nothing saved, the service listening, a vehicle heard
    let mut app = App::default();
    let mut status = sample::status();
    status.snapshot = Default::default();
    let heard = vec![
        Found {
            link: "udpin:0.0.0.0:14551".into(),
            from: Some("127.0.0.1:60112".into()),
            systems: vec![(1, 1)],
            frames: 96,
            last_heard_secs: Some(0),
        },
        Found { link: "serial:COM7:57600".into(), from: None, systems: vec![], frames: 0, last_heard_secs: None },
    ];
    app.update(status, "routes = []\n".into(), heard, vec![], Instant::now());
    let mut g = Gui::new(app);
    stage.shot(dir, "1-empty", &mut g, rest.clone());

    // 2. adding an endpoint by address
    g.form = Some(Form::Endpoint { name: "gcs".into(), kind: 1, a: "127.0.0.1".into(), b: "14550".into() });
    stage.shot(dir, "2-add-endpoint", &mut g, rest.clone());
    g.form = Some(Form::Program { name: "gate".into(), a: "udpout:127.0.0.1:14601".into(), b: String::new() });
    stage.shot(dir, "3-add-program", &mut g, rest.clone());

    // 4. a working station, nothing selected
    let mut g = station();
    stage.shot(dir, "4-station", &mut g, rest.clone());

    // 5. an endpoint selected
    let mut g = station();
    g.sel = Some(Sel::Card(node(&g, "fc")));
    stage.shot(dir, "5-endpoint", &mut g, rest.clone());

    // 6. a route selected: planner to fc, with its rules
    let mut g = station();
    g.sel = Some(Sel::Link(2 * 16));
    g.back = true;
    stage.shot(dir, "6-route", &mut g, rest.clone());

    // 7. a change that reaches an armed vehicle
    g.confirm = Some(Confirm {
        armed: "fc".into(),
        what: "Removing planner to fc changes what reaches it.".into(),
        action: "remove".into(),
        then: charon_gui::Then::Nothing,
    });
    stage.shot(dir, "7-armed", &mut g, rest.clone());

    // 8. the program has stalled; one direction of a route switched off
    let mut g = station();
    if let Some(s) = &mut g.app.status {
        s.snapshot.passes[0].forward = PassState::Bypassed;
        s.snapshot.passes[0].back = PassState::Bypassed;
        s.snapshot.legs[3].enabled = false;
    }
    g.sel = Some(Sel::Card(node(&g, "guard")));
    stage.shot(dir, "8-program-stalled", &mut g, rest.clone());

    // 9. settings
    let mut g = station();
    g.settings = true;
    stage.shot(dir, "9-settings", &mut g, rest.clone());

    // 10. the same station with the lime accent picked in Settings
    let mut g = station();
    g.set_accent(1);
    g.sel = Some(Sel::Card(node(&g, "fc")));
    stage.shot(dir, "10-station-lime-accent", &mut g, rest);
}
