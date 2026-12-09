//! TUI state and input handling, independent of the terminal so it can be tested directly.

use crate::search::{Field, Hit, Mode, Searcher};
use crate::store::SessionRow;
use crate::text::Snippet;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};

const PAGE: usize = 10;
pub const PREVIEW_SNIPPETS: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Resume(Box<SessionRow>),
    Cancel,
}

pub struct App<'a> {
    pub searcher: Searcher<'a>,
    pub query: String,
    pub mode: Mode,
    pub hits: Vec<Hit>,
    pub selected: usize,
    pub preview_scroll: u16,
    /// A message for the status line (e.g. why a search or an index update failed).
    pub status: Option<String>,
    pub outcome: Option<Outcome>,
    /// `(session index, query)` the cached snippets belong to.
    snippets_for: Option<(usize, String)>,
    snippets: Vec<(Field, Snippet)>,
}

impl<'a> App<'a> {
    pub fn new(searcher: Searcher<'a>, mode: Mode, query: &str) -> Self {
        let mut app = Self {
            searcher,
            query: query.to_string(),
            mode,
            hits: Vec::new(),
            selected: 0,
            preview_scroll: 0,
            status: None,
            outcome: None,
            snippets_for: None,
            snippets: Vec::new(),
        };
        app.run_search();
        app
    }

    pub fn selected_session(&self) -> Option<&SessionRow> {
        self.hits
            .get(self.selected)
            .map(|h| self.searcher.session(h))
    }

    pub fn total(&self) -> usize {
        self.searcher.sessions().len()
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => self.outcome = Some(Outcome::Cancel),
            KeyCode::Char('c') if ctrl => self.outcome = Some(Outcome::Cancel),
            KeyCode::Enter => {
                if let Some(s) = self.selected_session() {
                    self.outcome = Some(Outcome::Resume(Box::new(s.clone())));
                }
            }
            KeyCode::Up => self.move_by(-1),
            KeyCode::Char('k' | 'p') if ctrl => self.move_by(-1),
            KeyCode::Down | KeyCode::Tab => self.move_by(1),
            KeyCode::Char('j' | 'n') if ctrl => self.move_by(1),
            KeyCode::PageUp => self.move_by(-(PAGE as isize)),
            KeyCode::PageDown => self.move_by(PAGE as isize),
            KeyCode::BackTab => {
                self.mode = self.mode.next();
                self.run_search();
            }
            KeyCode::Char('u') if ctrl => {
                self.preview_scroll = self.preview_scroll.saturating_sub(5)
            }
            KeyCode::Char('d') if ctrl => {
                self.preview_scroll = self.preview_scroll.saturating_add(5)
            }
            KeyCode::Char('w') if ctrl => self.delete_word(),
            KeyCode::Backspace if alt => self.delete_word(),
            KeyCode::Backspace => {
                if self.query.pop().is_some() {
                    self.query_changed();
                }
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.query.push(c);
                self.query_changed();
            }
            _ => {}
        }
    }

    pub fn handle_paste(&mut self, text: &str) {
        let line = text.lines().next().unwrap_or("");
        if !line.is_empty() {
            self.query.push_str(line);
            self.query_changed();
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollDown => self.move_by(1),
            MouseEventKind::ScrollUp => self.move_by(-1),
            _ => {}
        }
    }

    /// Match excerpts for the selected session, computed once per (session, query).
    pub fn snippets(&mut self) -> &[(Field, Snippet)] {
        let Some(hit) = self.hits.get(self.selected) else {
            return &[];
        };
        let key = (hit.index, self.query.clone());
        if self.snippets_for.as_ref() != Some(&key) {
            let session = self.searcher.session(hit);
            self.snippets = self
                .searcher
                .snippets(session, &self.query, PREVIEW_SNIPPETS)
                .unwrap_or_default();
            self.snippets_for = Some(key);
        }
        &self.snippets
    }

    fn query_changed(&mut self) {
        self.run_search();
    }

    pub fn run_search(&mut self) {
        match self.searcher.search(&self.query, self.mode) {
            Ok(hits) => {
                self.hits = hits;
                self.status = None;
            }
            Err(e) => {
                self.hits.clear();
                self.status = Some(format!("{e:#}"));
            }
        }
        self.selected = 0;
        self.preview_scroll = 0;
    }

    /// The background sync finished: reload if it changed anything, keeping the selected session
    /// selected.
    pub fn index_updated(&mut self, result: Result<usize, String>) {
        match result {
            Ok(0) => {}
            Ok(_) => {
                let selected = self.selected_session().map(|s| s.sid.clone());
                if let Err(e) = self.searcher.reload() {
                    self.status = Some(format!("{e:#}"));
                    return;
                }
                self.snippets_for = None;
                self.run_search();
                if let Some(sid) = selected
                    && let Some(i) = self
                        .hits
                        .iter()
                        .position(|h| self.searcher.session(h).sid == sid)
                {
                    self.selected = i;
                }
            }
            Err(e) => self.status = Some(format!("updating the index failed: {e}")),
        }
    }

    fn move_by(&mut self, delta: isize) {
        if self.hits.is_empty() {
            return;
        }
        let last = self.hits.len() - 1;
        let next = self.selected.saturating_add_signed(delta).min(last);
        if next != self.selected {
            self.selected = next;
            self.preview_scroll = 0;
        }
    }

    fn delete_word(&mut self) {
        let trimmed = self.query.trim_end();
        let cut = trimmed.rfind([' ', '-', '_', '/']).unwrap_or(0);
        self.query.truncate(cut);
        self.query_changed();
    }
}
