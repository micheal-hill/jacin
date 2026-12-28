//! Vim editing in the text field itself: the states (pure, no I/O)
//!
//! While typing, the application has the keyboard and jacin sees no keys. In
//! normal mode, Neovim gets the keys, and its text, cursor and selection are
//! copied to the field by the field helper. When Neovim enters insert mode,
//! the application gets the keyboard back, and Neovim waits in insert mode:
//! the next time, it gets what was typed meanwhile, so `.` repeats it.
//!
//! The helper does one thing at a time. While it is busy, only Neovim's
//! latest state is kept (`next`), so a held key doesn't lag behind.
//!
//! When the field and Neovim differ, the field wins.

use crate::field::{Content, Place};
use crate::neovim::{Edited, Enter, Mode};
use crate::state::SentKey;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
    /// The application has the keyboard
    #[default]
    Typing,
    /// The field is being read. Keys are held.
    Entering,
    /// Neovim has the keyboard
    Normal,
    /// The window lost the keyboard for a moment, such as to select a part of
    /// the screen. The toolbar stays.
    Paused,
}

/// What to do after the field has Neovim's latest state
#[derive(Debug, Clone, PartialEq)]
enum Then {
    MoveRows(i32),
    Pass { key: SentKey, leave: bool },
    Type,
}

/// The next thing to do, now that the helper has nothing to do
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Copy this to the field
    Sync(Content),
    /// Ask for the position `by` rows on screen further
    Row {
        cursor: usize,
        by: i32,
        x: Option<i32>,
    },
    /// Send a key to the application, then give it the keyboard if `leave`
    Pass { key: SentKey, leave: bool },
    /// Give the application the keyboard
    Type,
}

#[derive(Debug, Default)]
pub struct InPlace {
    phase: Phase,
    /// What the field holds
    field: Content,
    /// Neovim's undo position with that text
    undo: Option<u64>,
    /// Neovim's state, not copied to the field yet
    next: Option<Edited>,
    /// What is being copied to the field, with its undo position
    syncing: Option<(Content, u64)>,
    then: Option<Then>,
    /// Neovim is getting the field's text: its states until then are old
    waiting: bool,
    /// A change couldn't be copied: Neovim gets the field's text again
    restoring: bool,
    /// Normal mode ended for a moment, probably in the same field
    resuming: bool,
    /// Where the cursor was before the last change or move
    back: Option<usize>,
    /// The horizontal position to keep while moving by rows
    x: Option<i32>,
    /// Neovim still has the text of the field with the focus
    same_field: bool,
    /// Neovim waits in insert mode, with this text
    typing_from: Option<Content>,
    /// Neovim's last state, for the toolbar
    pub shown: Option<Edited>,
    pub place: Place,
}

impl InPlace {
    /// Neovim has the keyboard, or is about to get it
    pub fn is_active(&self) -> bool {
        matches!(self.phase, Phase::Entering | Phase::Normal)
    }

    pub fn is_normal(&self) -> bool {
        self.phase == Phase::Normal
    }

    /// The user went back to typing in a field where normal mode worked
    pub fn is_typing(&self) -> bool {
        self.phase == Phase::Typing && self.same_field
    }

    pub fn cursor(&self) -> usize {
        self.field.cursor
    }

    /// Where the cursor can go back to, if the application doesn't allow it
    /// where it was just put
    pub fn back(&self) -> Option<usize> {
        match &self.syncing {
            Some((content, _)) => before(&self.field, content),
            None => self.back,
        }
    }

    /// The focus moved, or Neovim's text is used for something else
    pub fn new_field(&mut self) {
        *self = Self::default();
    }

    pub fn start(&mut self) {
        self.phase = Phase::Entering;
    }

    /// Give up the keyboard, but keep what is shown
    pub fn pause(&mut self) {
        let shown = self.shown.take();
        let place = std::mem::take(&mut self.place);
        self.leave();
        (self.shown, self.place) = (shown, place);
        self.phase = Phase::Paused;
    }

    /// Start again where normal mode has just ended or paused
    pub fn resume(&mut self) {
        self.start();
        self.restoring = true;
        self.resuming = true;
    }

    /// The field has been read: what Neovim gets
    pub fn entered(&mut self, text: String, cursor: usize, place: Place) -> Enter {
        let restoring = std::mem::take(&mut self.restoring);
        if std::mem::take(&mut self.resuming) && text != self.field.text {
            self.new_field(); // it may be another one
        }
        let typed = self
            .typing_from
            .take()
            .and_then(|before| typed(&before, &text));
        let enter = Enter {
            text: text.clone(),
            cursor,
            typed,
            fresh: !self.same_field,
            from_insert: !restoring,
            undo: self.undo.filter(|_| restoring),
        };
        self.phase = Phase::Normal;
        self.same_field = true;
        self.place = place;
        self.take_text(text, cursor);
        enter
    }

    /// The application or the user changed the field: what Neovim gets.
    /// None while Neovim's text is being copied, which replaces the change.
    pub fn changed(&mut self, text: String, cursor: usize) -> Option<Enter> {
        if !self.is_normal() || self.syncing.is_some() {
            return None;
        }
        self.take_text(text.clone(), cursor);
        Some(Enter {
            text,
            cursor,
            ..Enter::default()
        })
    }

    fn take_text(&mut self, text: String, cursor: usize) {
        self.field = Content {
            text,
            cursor,
            select: None,
        };
        self.next = None;
        self.then = None;
        self.back = None;
        self.x = None;
        self.waiting = true;
    }

    /// Neovim's state after a key
    pub fn edited(&mut self, state: Edited) {
        if !self.is_normal() || self.waiting && !state.entered {
            return;
        }
        self.waiting = false;
        self.shown = Some(state.clone());
        if state.elsewhere {
            return;
        }
        if state.mode == Mode::Insert {
            self.then = Some(Then::Type);
        }
        self.next = Some(state);
    }

    pub fn move_rows(&mut self, by: i32, again: bool) {
        if !again {
            self.x = None;
        }
        self.then = Some(Then::MoveRows(by));
    }

    /// The application gets a key, and with `leave` also the keyboard
    pub fn pass(&mut self, key: SentKey, leave: bool) {
        self.then = Some(Then::Pass { key, leave });
    }

    /// What to do next. To be called when the helper has nothing to do.
    pub fn step(&mut self) -> Option<Step> {
        if !self.is_normal() || self.waiting {
            return None;
        }
        if let Some(state) = self.next.take() {
            let content = Content {
                text: state.text,
                cursor: state.cursor,
                select: state.select,
            };
            if content != self.field {
                self.syncing = Some((content.clone(), state.undo));
                return Some(Step::Sync(content));
            }
            self.undo = Some(state.undo);
        }
        Some(match self.then.take()? {
            Then::MoveRows(by) => Step::Row {
                cursor: self.field.cursor,
                by,
                x: self.x,
            },
            Then::Pass { key, leave } => Step::Pass { key, leave },
            Then::Type => {
                self.typing_from = Some(self.field.clone());
                Step::Type
            }
        })
    }

    /// The field has what `Step::Sync` said
    pub fn synced(&mut self, place: Place) {
        if let Some((content, undo)) = self.syncing.take() {
            self.back = before(&self.field, &content);
            self.field = content;
            self.undo = Some(undo);
        }
        self.place = place;
    }

    /// The field couldn't get Neovim's state. Read it again.
    pub fn restore(&mut self) {
        self.leave();
        self.phase = Phase::Entering;
        self.restoring = true;
    }

    /// The answer to `Step::Row`: Neovim's new line and byte column. None if
    /// the text changed meanwhile.
    pub fn moved(&mut self, cursor: usize, x: i32) -> Option<(usize, usize)> {
        let head = self.field.text.get(..cursor)?;
        if !self.is_normal() || self.waiting {
            return None;
        }
        self.x = Some(x);
        let start = head.rfind('\n').map_or(0, |i| i + 1);
        Some((head.matches('\n').count(), cursor - start))
    }

    /// The application has the keyboard again
    pub fn leave(&mut self) {
        self.phase = Phase::Typing;
        self.next = None;
        self.then = None;
        self.syncing = None;
        self.back = None;
        self.waiting = false;
        self.restoring = false;
        self.resuming = false;
        self.x = None;
        self.shown = None;
        self.place = Place::default();
    }
}

/// A place for the cursor other than `new`'s: where it was, or after a change
/// the character before
fn before(old: &Content, new: &Content) -> Option<usize> {
    if old.text == new.text {
        return (old.cursor != new.cursor).then_some(old.cursor);
    }
    let previous = new.text.get(..new.cursor)?.chars().next_back()?;
    (previous != '\n').then(|| new.cursor - previous.len_utf8())
}

/// What was typed at the cursor since `before`. None if anything else
/// changed too, or if Neovim could take it for a command.
fn typed(before: &Content, text: &str) -> Option<String> {
    let (head, tail) = before.text.split_at_checked(before.cursor)?;
    let typed = text.strip_prefix(head)?.strip_suffix(tail)?;
    let is_text = |c: char| !c.is_control() || c == '\n' || c == '\t';
    typed.chars().all(is_text).then(|| typed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Modifiers;

    fn state(text: &str, cursor: usize, mode: Mode) -> Edited {
        Edited {
            text: text.into(),
            cursor,
            mode,
            undo: 7,
            ..Edited::default()
        }
    }

    fn entered(text: &str, cursor: usize) -> InPlace {
        let mut session = InPlace::default();
        session.start();
        session.entered(text.into(), cursor, Place::default());
        session.edited(Edited {
            entered: true,
            ..state(text, cursor, Mode::Normal)
        });
        assert_eq!(session.step(), None);
        session
    }

    fn sync(text: &str, cursor: usize) -> Option<Step> {
        Some(Step::Sync(Content {
            text: text.into(),
            cursor,
            select: None,
        }))
    }

    fn key() -> SentKey {
        SentKey {
            keycode: 28,
            mods: Modifiers::default(),
        }
    }

    #[test]
    fn neovims_cursor_is_copied_after_entering() {
        let mut session = InPlace::default();
        session.start();
        assert!(session.is_active() && !session.is_normal());
        let enter = session.entered("abc".into(), 3, Place::default());
        assert!(enter.fresh && enter.from_insert);
        assert_eq!((enter.typed, enter.undo), (None, None));
        // Nothing until Neovim has the text
        session.edited(state("old", 0, Mode::Normal));
        assert_eq!(session.step(), None);
        session.edited(Edited {
            entered: true,
            ..state("abc", 2, Mode::Normal)
        });
        assert_eq!(session.step(), sync("abc", 2));
    }

    #[test]
    fn typing_is_known_until_the_focus_moves() {
        let mut session = InPlace::default();
        assert!(!session.is_typing());
        session.start();
        assert!(!session.is_typing());
        let mut session = entered("abc", 0);
        assert!(!session.is_typing());
        session.leave();
        assert!(session.is_typing());
        session.start();
        assert!(!session.is_typing());
        session.leave();
        session.new_field();
        assert!(!session.is_typing());
    }

    #[test]
    fn cursor_can_go_back() {
        let mut session = entered("añ b", 0);
        assert_eq!(session.back(), None);
        // While it's being moved, and after that
        session.edited(state("añ b", 4, Mode::Normal));
        session.step();
        assert_eq!(session.back(), Some(0));
        session.synced(Place::default());
        assert_eq!(session.back(), Some(0));
        // After a change: the character before
        session.edited(state("añb", 3, Mode::Normal));
        session.step();
        assert_eq!(session.back(), Some(1));
        session.leave();
        assert_eq!(session.back(), None);
    }

    #[test]
    fn resumes_in_the_same_field() {
        for (text, same) in [("abc", true), ("other", false)] {
            let mut session = entered("abc", 0);
            session.edited(state("abc", 1, Mode::Normal));
            session.step();
            session.synced(Place::default());
            session.leave();
            session.resume();
            let enter = session.entered(text.into(), 0, Place::default());
            // The cursor stays where it is
            assert!(!enter.from_insert);
            assert_eq!((enter.fresh, enter.undo), (!same, same.then_some(7)));
        }
    }

    #[test]
    fn a_pause_keeps_what_is_shown() {
        let mut states = entered("one", 0);
        states.edited(state("one", 2, Mode::Normal));
        let shown = states.shown.clone();
        assert!(shown.is_some());
        states.pause();
        assert!(!states.is_active());
        assert_eq!(states.step(), None);
        assert_eq!(states.shown, shown);
        states.start();
        states.resume();
        assert!(states.is_active() && states.shown == shown);
        let enter = states.entered("one".into(), 0, Place::default());
        assert!(!enter.fresh && !enter.from_insert);
        states.leave();
        assert_eq!(states.shown, None);
    }

    #[test]
    fn only_the_latest_state_is_copied() {
        let mut session = entered("abc", 0);
        session.edited(state("bc", 0, Mode::Normal));
        assert_eq!(session.step(), sync("bc", 0));
        // Meanwhile
        session.edited(state("c", 0, Mode::Normal));
        session.edited(state("", 0, Mode::Normal));
        session.synced(Place::default());
        assert_eq!(session.step(), sync("", 0));
        session.synced(Place::default());
        assert_eq!(session.step(), None);
    }

    #[test]
    fn insert_mode_gives_the_keyboard_back() {
        let mut session = entered("abc", 0);
        session.edited(state("bc", 0, Mode::Insert));
        assert_eq!(session.step(), sync("bc", 0));
        session.synced(Place::default());
        assert_eq!(session.step(), Some(Step::Type));
        session.leave();
        assert!(!session.is_active());

        session.start();
        let enter = session.entered("xybc".into(), 2, Place::default());
        assert_eq!(enter.typed.as_deref(), Some("xy"));
        assert!(!enter.fresh);
    }

    #[test]
    fn another_field_starts_afresh() {
        let mut session = entered("abc", 0);
        session.edited(state("abc", 0, Mode::Insert));
        assert_eq!(session.step(), Some(Step::Type));
        session.new_field();
        session.start();
        let enter = session.entered("xabc".into(), 1, Place::default());
        assert_eq!((enter.typed, enter.fresh), (None, true));
    }

    #[test]
    fn typed_text_is_found_at_the_cursor() {
        let before = Content {
            text: "añ b".into(),
            cursor: 3,
            select: None,
        };
        assert_eq!(typed(&before, "añ b").as_deref(), Some(""));
        assert_eq!(typed(&before, "añxñ\n b").as_deref(), Some("xñ\n"));
        assert_eq!(typed(&before, "xañ b"), None);
        assert_eq!(typed(&before, "a b"), None);
        assert_eq!(typed(&before, "añ\x16 b"), None);
        // The text before and after may not overlap
        let before = Content {
            text: "aa".into(),
            cursor: 1,
            select: None,
        };
        assert_eq!(typed(&before, "a"), None);
    }

    #[test]
    fn a_key_for_the_application_waits_for_the_text() {
        let mut session = entered("abc", 0);
        session.edited(state("bc", 0, Mode::Normal));
        assert_eq!(session.step(), sync("bc", 0));
        session.pass(key(), true);
        session.synced(Place::default());
        let pass = Step::Pass {
            key: key(),
            leave: true,
        };
        assert_eq!(session.step(), Some(pass));
    }

    #[test]
    fn a_change_that_fails_is_undone() {
        let mut session = entered("abc", 0);
        session.edited(state("bc", 0, Mode::Normal));
        assert_eq!(session.step(), sync("bc", 0));
        session.synced(Place::default());
        session.edited(Edited {
            undo: 8,
            ..state("c", 0, Mode::Normal)
        });
        assert_eq!(session.step(), sync("c", 0));
        session.pass(key(), true);
        session.restore();
        // The message isn't sent without the change
        assert_eq!(session.step(), None);
        let enter = session.entered("bc".into(), 0, Place::default());
        assert_eq!((enter.undo, enter.from_insert), (Some(7), false));
        assert!(!enter.fresh);
    }

    #[test]
    fn the_applications_change_wins() {
        let mut session = entered("abc", 0);
        session.edited(state("bc", 0, Mode::Normal));
        let enter = session.changed("".into(), 0).unwrap();
        assert_eq!((enter.text.as_str(), enter.from_insert), ("", false));
        // Neovim's state from before that
        session.edited(state("c", 0, Mode::Normal));
        assert_eq!(session.step(), None);
        // Not while typing
        session.leave();
        assert_eq!(session.changed("x".into(), 0), None);
    }

    #[test]
    fn rows_keep_the_horizontal_position() {
        let mut session = entered("añc\ndef", 0);
        let row = |cursor, x| Some(Step::Row { cursor, by: 1, x });
        session.move_rows(1, false);
        assert_eq!(session.step(), row(0, None));
        assert_eq!(session.moved(6, 120), Some((1, 1)));
        session.edited(state("añc\ndef", 6, Mode::Normal));
        assert_eq!(session.step(), sync("añc\ndef", 6));
        session.synced(Place::default());
        session.move_rows(1, true);
        assert_eq!(session.step(), row(6, Some(120)));
        session.move_rows(1, false);
        assert_eq!(session.step(), row(6, None));
        // Not inside a character
        assert_eq!(session.moved(2, 120), None);
    }

    #[test]
    fn another_window_isnt_copied() {
        let mut session = entered("abc", 0);
        session.edited(Edited {
            elsewhere: true,
            ..state("abc", 1, Mode::Normal)
        });
        assert_eq!(session.step(), None);
        assert!(session.shown.unwrap().elsewhere);
    }
}
