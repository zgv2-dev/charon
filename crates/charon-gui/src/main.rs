//! Charon's window. It joins the running service, or runs one itself when there is none; closing the window
//! leaves the routing going and an icon in the notification area, whose menu has Quit.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::{path::PathBuf, time::Instant};

use charon_gui::{
    Act, Gui, TITLE_H,
    layout::Layout,
    service::{FromService, Link},
};
use vitrum::{Input, Rect, canvas::View};
use vitrum_shell::{App, Command, Event, Output, Tray, WindowOptions};

struct Window {
    gui: Gui,
    link: Link,
    dir: PathBuf,
    /// The canvas view as last written to layout.toml.
    saved: View,
}

impl Window {
    /// Everything the service said since the last frame.
    fn pump(&mut self) {
        while let Ok(message) = self.link.from.try_recv() {
            match message {
                FromService::State { status, text, found, notes } => {
                    self.gui.app.update(*status, text, found, notes, Instant::now());
                }
                FromService::Offline(why) => self.gui.app.offline = Some(why),
                FromService::Answer(request, response) => self.gui.on_response(&request, response),
            }
        }
    }

    fn save(&mut self) {
        let mut layout = Layout { at: self.gui.at.clone(), view: self.gui.view, accent: self.gui.accent };
        if self.gui.app.status.is_some() {
            // cards of endpoints that are gone
            let app = &self.gui.app;
            layout.at.retain(|name, _| {
                app.endpoints().iter().any(|e| &e.name == name) || app.programs().iter().any(|p| &p.name == name)
            });
        }
        if let Err(e) = layout.save(&self.dir) {
            self.gui.message = Some(format!("layout.toml could not be saved: {e}"));
        }
        self.saved = self.gui.view;
        self.gui.moved = false;
    }

    fn quit(&mut self, all: bool) -> Command {
        self.save();
        self.link.end(all);
        Command::Quit
    }

    fn show_folder(&self) {
        let file = self.dir.join("charon.toml");
        let mut command = if cfg!(windows) {
            let mut c = std::process::Command::new("explorer");
            c.arg(format!("/select,{}", file.display()));
            c
        } else if cfg!(target_os = "macos") {
            let mut c = std::process::Command::new("open");
            c.arg("-R").arg(&file);
            c
        } else {
            let mut c = std::process::Command::new("xdg-open");
            c.arg(&self.dir);
            c
        };
        let _ = command.spawn();
    }
}

impl App for Window {
    fn frame(&mut self, input: &Input, w: f32, h: f32) -> Output {
        self.pump();
        let scene = self.gui.draw(input, w, h);
        for request in self.gui.send.drain(..) {
            self.link.send(request);
        }
        let mut commands = Vec::new();
        for act in std::mem::take(&mut self.gui.acts) {
            match act {
                Act::Minimize => commands.push(Command::Minimize),
                Act::Maximize => commands.push(Command::ToggleMaximize),
                Act::Close => commands.push(Command::Hide),
                Act::Quit => commands.push(self.quit(false)),
                Act::Stop => commands.push(self.quit(true)),
                Act::ShowFolder => self.show_folder(),
            }
        }
        if self.gui.moved || (self.gui.view != self.saved && !input.down) {
            self.save();
        }
        let app = &self.gui.app;
        let armed: Vec<&str> = app.endpoints().iter().filter(|e| app.armed(e)).map(|e| e.name.as_str()).collect();
        let th = &self.gui.theme;
        let tray = if app.offline.is_some() {
            Tray { tip: "Charon: no service".into(), color: th.bad }
        } else if !armed.is_empty() {
            Tray { tip: format!("Charon: {} armed", armed.join(", ")), color: th.warn }
        } else {
            Tray { tip: "Charon".into(), color: th.text }
        };
        let (cursor, interactive, redraw_in) = std::mem::take(&mut self.gui.frame);
        Output {
            scene,
            cursor,
            interactive,
            caption: Rect::new(0.0, 0.0, w, TITLE_H),
            redraw_in,
            content_h: h,
            commands,
            tray: Some(tray),
            clipboard: self.gui.clipboard.take(),
        }
    }

    fn event(&mut self, e: Event) -> Vec<Command> {
        match e {
            // while a vehicle is armed the window comes forward and asks first
            Event::Quit if self.gui.may_quit(Act::Quit) => vec![self.quit(false)],
            Event::Quit => vec![Command::Show],
            _ => vec![],
        }
    }
}

fn main() {
    let dir = charon::platform::data_dir();
    let opts = WindowOptions {
        title: "Charon".into(),
        mark: None,
        width: 1320.0,
        height: 760.0,
        min_width: 1000.0,
        min_height: 640.0,
        transparent: true,
        blur: true,
        tray: true,
    };
    let result = vitrum_shell::run(opts, move |waker| {
        let layout = Layout::load(&dir);
        let mut gui = Gui::new(Default::default());
        gui.set_accent(layout.accent);
        gui.at = layout.at;
        gui.view = layout.view;
        let link = Link::start(dir.clone(), move || waker.wake()).expect("a thread for the service");
        Box::new(Window { saved: gui.view, gui, link, dir })
    });
    if let Err(e) = result {
        eprintln!("charon-gui: {e}");
        std::process::exit(1);
    }
}
