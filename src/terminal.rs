//! Default host: full-screen terminal (alternate screen).
use std::io::stdout;
use std::time::Instant;

use anyhow::Result;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton,
    MouseEventKind,
};
use ratatui::crossterm::execute;

use crate::app::{Model, Mouse};
use crate::view;

pub fn run(mut model: Model) -> Result<()> {
    // init() enters the alternate screen + raw mode and installs a panic hook that restores both.
    let mut terminal = ratatui::init();
    // Mouse reporting too; stop it before init's hook restores the screen, or a crash leaves
    // the shell printing escape codes on every mouse move.
    let restore_screen = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(stdout(), DisableMouseCapture);
        restore_screen(info);
    }));
    execute!(stdout(), EnableMouseCapture)?;
    let result = event_loop(&mut terminal, &mut model);
    let _ = execute!(stdout(), DisableMouseCapture);
    ratatui::restore();
    result
}

fn event_loop(terminal: &mut DefaultTerminal, model: &mut Model) -> Result<()> {
    let mut last = Instant::now();
    while !model.should_quit {
        model.apply();
        terminal.draw(|frame| view::view(frame, model))?;

        let now = Instant::now();
        model.spinner_state.tick(now - last);
        last = now;

        if !event::poll(model.frame_interval())? {
            continue;
        }
        match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                // Raw mode swallows the signal, so Ctrl+C arrives as a key.
                if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    break;
                }
                model.handle(key.code);
            }
            Event::Mouse(mouse) => {
                let (col, row) = (mouse.column, mouse.row);
                let event = match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) => Mouse::Click { col, row },
                    MouseEventKind::ScrollDown => Mouse::Wheel { col, row, down: true },
                    MouseEventKind::ScrollUp => Mouse::Wheel { col, row, down: false },
                    _ => continue,
                };
                model.mouse(event);
            }
            _ => {}
        }
    }
    Ok(())
}
