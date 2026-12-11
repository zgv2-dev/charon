//! `charon tui`: the service's state on one terminal screen, and the keys to change it. Everything goes through
//! the service's local API; this crate opens no MAVLink link of its own.

pub mod model;
pub mod sample;
pub mod shot;
pub mod view;

use std::{
    io,
    path::Path,
    time::{Duration, Instant},
};

use charon_service::{Client, Request, Response};
use crossterm::{
    event::{Event, KeyEventKind},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{Terminal, backend::CrosstermBackend};
use tokio::sync::mpsc;

use model::{App, Outcome};

/// How often the counters are read again.
const REFRESH: Duration = Duration::from_millis(500);

/// Puts the terminal back however this ends.
struct Screen;

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

/// Runs the screen for the service that owns `dir` until the user quits. With no service running it says so and
/// keeps trying.
pub async fn run(dir: &Path) -> io::Result<()> {
    enable_raw_mode()?;
    let _screen = Screen;
    execute!(io::stdout(), EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let (tx, mut keys) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        while let Ok(event) = crossterm::event::read() {
            if tx.send(event).is_err() {
                break;
            }
        }
    });
    let mut app = App::default();
    let mut client: Option<Client> = None;
    let mut every = tokio::time::interval(REFRESH);
    loop {
        tokio::select! {
            _ = every.tick() => {}
            event = keys.recv() => match event {
                Some(Event::Key(key)) if key.kind != KeyEventKind::Release => match app.on_key(key) {
                    Outcome::Quit => return Ok(()),
                    Outcome::Send(requests) => {
                        for request in requests {
                            let Some(c) = &mut client else { break };
                            match c.request(&request).await {
                                Ok(response) => app.on_response(&request, response),
                                Err(_) => client = None,
                            }
                        }
                    }
                    Outcome::Nothing => {}
                },
                Some(_) => {}
                None => return Ok(()),
            },
        }
        if client.is_none() {
            match Client::connect(dir).await {
                Ok(c) => client = Some(c),
                Err(_) => app.offline = Some(format!("No Charon service is running for {}.", dir.display())),
            }
        }
        if let Some(c) = &mut client
            && refresh(c, &mut app).await.is_err()
        {
            client = None;
        }
        terminal.draw(|f| view::draw(f, &app))?;
    }
}

/// Reads the service's state into `app`.
pub async fn refresh(client: &mut Client, app: &mut App) -> io::Result<()> {
    let unexpected = || io::Error::new(io::ErrorKind::InvalidData, "unexpected answer");
    let Response::Status(status) = client.request(&Request::Status).await? else { return Err(unexpected()) };
    let Response::Config { text, .. } = client.request(&Request::ConfigGet).await? else { return Err(unexpected()) };
    let Response::Discovered { found, notes, .. } = client.request(&Request::Discovered).await? else {
        return Err(unexpected());
    };
    app.update(*status, text, found, notes, Instant::now());
    Ok(())
}
