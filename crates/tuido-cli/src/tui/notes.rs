//! The Notes tab: an edtui editor over the list's notes, and its autosave state.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use edtui::{EditorEventHandler, EditorMode, EditorState, Index2, Lines};
use ratatui::crossterm::event::{KeyEvent, MouseEvent};

/// Autosave runs this long after the last keystroke that changed the text.
pub const AUTOSAVE: Duration = Duration::from_secs(2);

pub struct Notes {
    pub editor: EditorState,
    handler: EditorEventHandler,
    /// Text the service last confirmed (loaded or saved).
    pub saved: String,
    /// Armed by a text-changing key; consumed by autosave.
    pub last_edit: Option<Instant>,
    /// Set only by this pane's own successful save.
    pub saved_at: Option<DateTime<Utc>>,
    /// The first `GetNotes` answer arrived; until then nothing is editable.
    pub loaded: bool,
    /// The body of the save in flight. Saves are single-flight: while one
    /// runs, service text is ignored and further saves wait (see `resave`).
    pub saving: Option<String>,
    /// A save was asked for while one was in flight; send it on the reply.
    pub resave: bool,
    /// `updated_at` of the text the service last confirmed; older answers are stale.
    pub version: Option<DateTime<Utc>>,
    /// Set by a successful save, cleared by any answer carrying a time: one
    /// "no notes" answer may have been read before the save landed, and is
    /// ignored (once). Not gated on `version`, which would also swallow the
    /// "no notes" of a list that moved away.
    pub ignore_empty_once: bool,
}

impl Default for Notes {
    fn default() -> Notes {
        Notes::new()
    }
}

impl Notes {
    pub fn new() -> Notes {
        Notes {
            editor: EditorState::default(),
            handler: EditorEventHandler::vim_mode(),
            saved: String::new(),
            last_edit: None,
            saved_at: None,
            loaded: false,
            saving: None,
            resave: false,
            version: None,
            ignore_empty_once: false,
        }
    }

    pub fn text(&self) -> String {
        self.editor.lines.to_string()
    }

    pub fn dirty(&self) -> bool {
        self.loaded && self.text() != self.saved
    }

    /// The editor is in insert, visual or search mode.
    pub fn editing(&self) -> bool {
        self.editor.mode != EditorMode::Normal
    }

    /// Feed a key to edtui; arms `last_edit` only if the text changed.
    pub fn key(&mut self, key: KeyEvent, now: Instant) {
        let before = self.editor.lines.clone();
        self.handler.on_key_event(key, &mut self.editor);
        if self.editor.lines != before {
            self.last_edit = Some(now);
        }
    }

    /// Back to normal mode (visual, insert and search modes end).
    pub fn leave_modes(&mut self) {
        self.editor.mode = EditorMode::Normal;
    }

    /// Feed a mouse event to edtui (cursor and selection only).
    pub fn mouse(&mut self, ev: MouseEvent) {
        self.handler.on_mouse_event(ev, &mut self.editor);
    }

    /// Show `body` from the service, keeping the cursor row if it still
    /// exists (else the last row). A fresh editor state, because edtui has no
    /// way to clear undo history: `u` must not bring back the old text. Its
    /// yank register goes with it.
    pub fn replace(&mut self, body: &str) {
        if self.text() != body {
            let old = &self.editor;
            let mut fresh = EditorState::new(Lines::from(body));
            let rows = fresh.lines.len();
            let row = old.cursor.row.min(rows.saturating_sub(1));
            let cols = fresh.lines.len_col(row).unwrap_or(0);
            fresh.cursor = Index2::new(row, old.cursor.col.min(cols));
            // Visual and search mode refer to the old text.
            if old.mode == EditorMode::Insert {
                fresh.mode = EditorMode::Insert;
            }
            let (x, y) = old.viewport_offset();
            fresh.set_viewport_offset(x, y);
            self.editor = fresh;
        }
        self.saved = body.to_string();
        self.loaded = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn k(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn loaded(body: &str) -> Notes {
        let mut n = Notes::new();
        n.editor = EditorState::new(Lines::from(body));
        n.saved = body.into();
        n.loaded = true;
        n
    }

    #[test]
    fn new_is_empty_and_not_loaded() {
        let n = Notes::new();
        assert_eq!(n.text(), "");
        assert!(!n.loaded);
        assert!(!n.dirty());
        assert!(!n.editing());
        assert_eq!(n.last_edit, None);
    }

    #[test]
    fn typing_arms_last_edit_and_dirties() {
        let t0 = Instant::now();
        let mut n = loaded("");
        n.key(k('i'), t0);
        assert!(n.editing());
        assert_eq!(n.last_edit, None, "entering insert mode changes no text");
        n.key(k('h'), t0);
        assert_eq!(n.text(), "h");
        assert_eq!(n.last_edit, Some(t0));
        assert!(n.dirty());
        n.key(KeyEvent::from(KeyCode::Esc), t0);
        assert!(!n.editing());
    }

    #[test]
    fn motion_does_not_arm() {
        let mut n = loaded("a\nb");
        n.key(k('j'), Instant::now());
        assert_eq!(n.editor.cursor.row, 1);
        assert_eq!(n.last_edit, None);
        assert!(!n.dirty());
    }

    #[test]
    fn text_round_trips_trailing_newline() {
        let n = loaded("one\ntwo\n");
        assert_eq!(n.text(), "one\ntwo\n");
    }

    #[test]
    fn not_dirty_until_loaded() {
        let mut n = Notes::new();
        n.editor = EditorState::new(Lines::from("x"));
        assert!(!n.dirty());
    }
}
