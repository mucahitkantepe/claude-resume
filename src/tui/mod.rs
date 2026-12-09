//! Interactive session picker.

mod app;
mod view;

pub use app::{App, Outcome, PREVIEW_SNIPPETS};
pub use view::{pr_summary, render};

use crate::search::{Mode, Searcher};
use crate::store::SessionRow;
use anyhow::Result;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::ExecutableCommand;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyEventKind,
};
use ratatui::crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::{Terminal, TerminalOptions, Viewport};
use std::io::{self, IsTerminal, Write};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Duration;

/// How long the picker waits for input before drawing again.
const IDLE_POLL: Duration = Duration::from_millis(500);
/// How often the picker checks whether the background sync has finished.
const UPDATE_POLL: Duration = Duration::from_millis(100);

/// How much of the terminal the picker takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Height {
    /// The whole screen (the alternate screen, like a full-screen app).
    Full,
    /// This many rows below the prompt, like `fzf --height`; the screen above stays visible.
    Rows(u16),
    /// This share of the terminal's rows, below the prompt.
    Percent(u16),
}

impl std::str::FromStr for Height {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let bad =
            || format!("{s:?} is not a height: give rows (20) or a share of the screen (40%)");
        match s.strip_suffix('%') {
            _ if s == "100%" => Ok(Height::Full),
            Some(p) => match p.parse::<u16>() {
                Ok(p) if (1..100).contains(&p) => Ok(Height::Percent(p)),
                _ => Err(bad()),
            },
            None => match s.parse::<u16>() {
                Ok(r) if r > 0 => Ok(Height::Rows(r)),
                _ => Err(bad()),
            },
        }
    }
}

/// Smallest inline picker that still shows a few sessions.
const MIN_INLINE_ROWS: u16 = 8;

fn screen() -> io::Result<Box<dyn Write>> {
    Ok(Box::new(io::stdout()))
}

/// While alive, stdout is the terminal. When stdout is captured (`cmd=$(claude-resume --print)`,
/// the way a shell key binding uses it) the picker must still draw on the terminal, and
/// crossterm writes its cursor-position query to stdout and waits for the terminal to answer, so
/// it would hang. The captured stdout is put back on drop, before the result is printed.
struct StdoutOnTty {
    #[cfg(unix)]
    saved: Option<i32>,
}

impl StdoutOnTty {
    fn enter() -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            if io::stdout().is_terminal() {
                return Ok(Self { saved: None });
            }
            let tty = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/tty")?;
            io::stdout().flush()?;
            // SAFETY: plain fd duplication; fd 1 is restored from `saved` on drop.
            let saved = unsafe { libc::dup(1) };
            if saved < 0 || unsafe { libc::dup2(tty.as_raw_fd(), 1) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { saved: Some(saved) })
        }
        #[cfg(not(unix))]
        Ok(Self {})
    }
}

impl Drop for StdoutOnTty {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(saved) = self.saved.take() {
            let _ = io::stdout().flush();
            // SAFETY: `saved` is the original fd 1, duplicated in `enter`.
            unsafe {
                libc::dup2(saved, 1);
                libc::close(saved);
            }
        }
    }
}

/// Show the picker; returns the session to resume, or `None` if the user backed out.
pub fn run(
    searcher: Searcher,
    mode: Mode,
    query: &str,
    height: Height,
    updates: Option<Receiver<Result<usize, String>>>,
) -> Result<Option<SessionRow>> {
    let mut app = App::new(searcher, mode, query);
    let inline = height != Height::Full;
    let _stdout = StdoutOnTty::enter()?;
    let _guard = TerminalGuard::enter(inline)?;
    let viewport = match height {
        Height::Full => Viewport::Fullscreen,
        Height::Rows(rows) => Viewport::Inline(rows.max(MIN_INLINE_ROWS)),
        Height::Percent(p) => {
            let (_, rows) = terminal::size()?;
            Viewport::Inline((rows * p / 100).max(MIN_INLINE_ROWS).min(rows))
        }
    };
    let mut terminal = Terminal::with_options(
        CrosstermBackend::new(screen()?),
        TerminalOptions { viewport },
    )?;
    let outcome = picker_loop(&mut terminal, &mut app, updates);
    if inline {
        // Leave nothing behind, and the cursor where the picker started (fzf does the same),
        // so the shell redraws its prompt in place.
        let area = terminal.get_frame().area();
        terminal.clear()?;
        terminal.set_cursor_position((0, area.y))?;
    }
    outcome
}

fn picker_loop(
    terminal: &mut Terminal<CrosstermBackend<Box<dyn Write>>>,
    app: &mut App,
    mut updates: Option<Receiver<Result<usize, String>>>,
) -> Result<Option<SessionRow>> {
    loop {
        terminal.draw(|f| render(f, app))?;
        let mut timeout = IDLE_POLL;
        if let Some(rx) = &updates {
            timeout = timeout.min(UPDATE_POLL);
            match rx.try_recv() {
                Ok(result) => {
                    app.index_updated(result);
                    updates = None;
                    continue;
                }
                Err(TryRecvError::Disconnected) => updates = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if event::poll(timeout)? {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => app.handle_key(key),
                Event::Paste(text) => app.handle_paste(&text),
                Event::Mouse(mouse) => app.handle_mouse(mouse),
                _ => {}
            }
        }
        match app.outcome.take() {
            Some(Outcome::Resume(session)) => return Ok(Some(*session)),
            Some(Outcome::Cancel) => return Ok(None),
            None => {}
        }
    }
}

/// Puts the terminal into TUI mode and restores it when dropped, including during a panic.
/// Inline, it neither switches screens nor captures the mouse, so the scrollback above stays
/// selectable.
struct TerminalGuard {
    inline: bool,
}

impl TerminalGuard {
    fn enter(inline: bool) -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let mut out = screen()?;
        if !inline {
            out.execute(EnterAlternateScreen)?;
            out.execute(EnableMouseCapture)?;
        }
        out.execute(EnableBracketedPaste)?;
        Ok(Self { inline })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if let Ok(mut out) = screen() {
            let _ = out.execute(DisableBracketedPaste);
            if !self.inline {
                let _ = out.execute(DisableMouseCapture);
                let _ = out.execute(LeaveAlternateScreen);
            }
            let _ = out.flush();
        }
        let _ = terminal::disable_raw_mode();
    }
}

#[cfg(test)]
mod tests {
    use super::Height;

    #[test]
    fn heights_parse_like_fzf() {
        assert_eq!("40%".parse(), Ok(Height::Percent(40)));
        assert_eq!("20".parse(), Ok(Height::Rows(20)));
        assert_eq!("100%".parse(), Ok(Height::Full));
        for bad in ["0", "0%", "150%", "x", "-3", ""] {
            assert!(bad.parse::<Height>().is_err(), "{bad}");
        }
    }
}
