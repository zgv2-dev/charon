//! The window's drawing code and its line to the service, against a real service, driven by mouse input as the
//! window would feed it. No window is opened.

use std::time::{Duration, Instant};

use charon_gui::{
    Form, Gui, TITLE_H,
    service::{FromService, Link},
};
use charon_service::proto::{Edit, Request, Response};
use vitrum::{Input, Pt, canvas::Sel, pt};

const W: f32 = 1320.0;
const H: f32 = 760.0;
/// The side panel's content: 320 wide at the right, inset 18 and 16.
const PX: f32 = W - 320.0 + 18.0;
const PY: f32 = TITLE_H + 16.0;

struct Rig {
    gui: Gui,
    link: Link,
    now: f64,
}

impl Rig {
    fn frame(&mut self, input: Input) {
        while let Ok(message) = self.link.from.try_recv() {
            match message {
                FromService::State { status, text, found, notes } => {
                    self.gui.app.update(*status, text, found, notes, Instant::now())
                }
                FromService::Offline(why) => self.gui.app.offline = Some(why),
                FromService::Answer(request, response) => self.gui.on_response(&request, response),
            }
        }
        self.now += 1.0 / 60.0;
        self.gui.draw(&Input { now: self.now, ..input }, W, H);
        for request in self.gui.send.drain(..) {
            self.link.send(request);
        }
    }

    fn click(&mut self, at: Pt) {
        self.frame(Input { mouse: Some(at), pressed: true, down: true, ..Default::default() });
        self.frame(Input { mouse: Some(at), ..Default::default() });
    }

    fn until(&mut self, what: &str, done: impl Fn(&Gui) -> bool) {
        for _ in 0..120 {
            self.frame(Input::default());
            if done(&self.gui) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("never happened: {what}; message {:?}, offline {:?}", self.gui.message, self.gui.app.offline);
    }
}

#[test]
fn a_station_is_set_up_by_mouse_against_a_real_service() {
    let dir = std::env::temp_dir().join(format!("charon-gui-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let link = Link::start(dir.clone(), || {}).unwrap();
    let mut rig = Rig { gui: Gui::new(Default::default()), link, now: 1.0 };

    // nobody runs a service for this folder: the window's line runs one
    rig.until("a service answers", |g| g.app.status.is_some());
    assert!(rig.link.hosting());
    assert!(rig.gui.app.endpoints().is_empty());

    // the form's Add button, twice
    let add = pt(PX + 60.0, PY + 40.0 + 4.0 * 62.0 + 8.0 + 16.0);
    for (name, kind, a, b) in [("fc", 0, "24551", "127.0.0.1"), ("gcs", 1, "127.0.0.1", "24550")] {
        rig.gui.form = Some(Form::Endpoint { name: name.into(), kind, a: a.into(), b: b.into() });
        rig.frame(Input::default());
        rig.click(add);
        assert!(rig.gui.form.is_none(), "Add took the form");
        let n = rig.gui.app.endpoints().len();
        rig.until("the endpoint is there", |g| g.app.endpoints().len() == n + 1);
    }
    assert!(rig.gui.app.text.contains("link = \"udpin:127.0.0.1:24551\""), "{}", rig.gui.app.text);
    assert!(rig.gui.app.text.contains("link = \"udpout:127.0.0.1:24550\""), "{}", rig.gui.app.text);
    let (fc, gcs) = (rig.gui.at["fc"], rig.gui.at["gcs"]);
    assert_ne!(fc, gcs, "new cards don't land on each other");

    // a route, drawn from the port under fc to the one under gcs
    let port = |card: Pt| pt(216.0 + card.x + 106.0, TITLE_H + card.y + 84.0);
    let (a, b) = (port(fc), port(gcs));
    rig.frame(Input { mouse: Some(a), ..Default::default() });
    rig.frame(Input { mouse: Some(a), pressed: true, down: true, ..Default::default() });
    rig.frame(Input { mouse: Some(pt((a.x + b.x) / 2.0, (a.y + b.y) / 2.0)), down: true, ..Default::default() });
    rig.frame(Input { mouse: Some(b), down: true, ..Default::default() });
    rig.frame(Input { mouse: Some(b), ..Default::default() });
    rig.until("the route is there", |g| g.app.pairs().len() == 1);
    assert!(rig.gui.app.text.contains("\"fc <-> gcs\""), "{}", rig.gui.app.text);

    // the route's panel: the switch of its first direction
    rig.gui.sel = Some(Sel::Link(16));
    rig.frame(Input::default());
    rig.click(pt(PX + 284.0 + 8.0 - 44.0 + 17.0, PY + 40.0 + 18.0));
    rig.until("fc to gcs is off", |g| g.app.leg("fc", "gcs").is_some_and(|l| !l.enabled));
    assert!(rig.gui.app.leg("gcs", "fc").is_some_and(|l| l.enabled));

    // a refusal because a vehicle is armed: nothing is sent again until the button has been held
    let remove = Request::Edit { edit: Edit::EndpointRemove { name: "fc".into() }, force: false };
    rig.gui.on_response(&remove, Response::Armed { endpoints: vec!["fc".into()] });
    let hold = pt(W / 2.0 - 220.0 + 22.0 + 100.0, H / 2.0 + 90.0 - 20.0 - 17.0);
    rig.frame(Input { mouse: Some(hold), pressed: true, down: true, ..Default::default() });
    rig.frame(Input { mouse: Some(hold), ..Default::default() });
    assert!(rig.gui.confirm.is_some(), "a click is not a hold");
    assert_eq!(rig.gui.app.endpoints().len(), 2);
    rig.frame(Input { mouse: Some(hold), pressed: true, down: true, ..Default::default() });
    for _ in 0..70 {
        rig.frame(Input { mouse: Some(hold), down: true, ..Default::default() });
    }
    assert!(rig.gui.confirm.is_none(), "held for over a second");
    rig.until("fc is gone, and its route with it", |g| g.app.endpoints().len() == 1 && g.app.pairs().is_empty());

    let started = Instant::now();
    rig.link.end(false);
    assert!(started.elapsed() < Duration::from_secs(4));
    let _ = std::fs::remove_dir_all(&dir);
}
