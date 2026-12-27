//! Key processing as a state machine without I/O
//!
//! Keys are queued and processed one at a time. Processing a key returns
//! `Cmd`s to run: inputs to Neovim, requests whose replies are fed back with
//! `on_reply`, and events for the model. At most one request is outstanding.
//!
//! Non-fast requests (`nvim_buf_get_lines`, `reg_recording()`) don't answer
//! while Neovim is blocked in getchar(), so they are only sent after
//! `nvim_get_mode` (fast) has shown Neovim is not blocked.

use std::collections::VecDeque;

use super::mode::Mode;
use super::protocol::{Edited, Enter, FromNeovim, Move, PendingState};
use crate::reedit::Reedit;

/// Keys input by a reset to leave the current mode, before giving up
const RESET_TRIES: u8 = 4;

/// Not a key Neovim knows: cancels what is pending and never goes to the
/// application, unlike `<Esc>` (in-place editing only)
pub const CANCEL_KEY: &str = "<Cancel>";

/// A queued unit of work
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// A user key, acknowledged with `KeyProcessed { seq }`
    Key { seq: u64, key: String },
    /// Return to normal mode, close floating windows and empty the main
    /// buffer, then enter insert mode if `insert` (not acknowledged).
    /// Done with the API rather than keys like `<Esc>ggdG`, which depend on
    /// mappings and on the main window having the cursor. With `stash`, the
    /// text thrown away goes to the stash register first.
    Reset { insert: bool, stash: bool },
    /// Put the text to re-edit in the main buffer, with the cursor where
    /// the text cursor is, if the buffer is still empty (not acknowledged)
    Reedit(Reedit),
    /// Edit a field in place from now on, until the next `Reset`: normal mode
    /// with the field's text in the main buffer (not acknowledged)
    Enter(Enter),
    /// Move the cursor in the field edited in place (not acknowledged)
    Move(Move),
}

/// State owned by the model that key processing reads
#[derive(Debug, Clone, Copy)]
pub struct Ctx {
    pub mode: Mode,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// `nvim_input` (reply ignored)
    Input(String),
    /// Call whose reply is only checked for errors
    Call(Call),
    /// Request whose reply is passed to `on_reply`
    Request(Req),
    /// Mode reported by `nvim_get_mode`, for the model
    SetMode(Mode),
    /// Event for the model
    Emit(FromNeovim),
    /// `nvim_buf_set_lines` putting `lines` in the main buffer, then
    /// `nvim_win_set_cursor` to `cursor` (0-based line, byte column)
    /// (replies only checked for errors)
    SetText {
        lines: Vec<String>,
        cursor: (usize, usize),
    },
    /// `nvim_feedkeys` as if typed, without mappings
    Feed(String),
    /// Give the main buffer a field's text, changing only the lines that
    /// differ, and put the cursor there
    SetField(Enter),
    /// `nvim_win_set_cursor` to a 0-based line and byte column
    MoveTo(usize, usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Req {
    /// `nvim_get_mode`
    GetMode,
    /// `nvim_buf_get_lines(buf, 0, -1, false)`
    BufLines(Buffer),
    /// `reg_recording()`
    RegRecording,
    /// Text, cursor, selection and mode (in-place editing)
    State,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Buffer {
    /// The buffer with the cursor (a floating window's while it has focus)
    Current,
    /// The attached buffer holding the text, mirrored in `BufferMirror`
    Main,
}

/// Non-fast calls made by a reset, once Neovim is not blocked
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Call {
    /// `:fclose!`
    CloseFloats,
    /// `nvim_win_set_buf` back to the main buffer (before closing the
    /// other windows, so the window left shows it)
    ShowMainBuffer,
    /// Close other tab pages and windows (jacin shows one window)
    CloseOtherWindows,
    /// Copy the main buffer to the stash register unless it is empty (the
    /// main buffer is shown)
    StashBuffer,
    /// `nvim_buf_set_lines` emptying the main buffer
    ClearBuffer,
    /// `:startinsert`
    StartInsert,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Mode { mode: Mode, blocking: bool },
    Lines(Vec<String>),
    Recording(String),
    State(Box<Edited>),
    Err(String),
}

/// Keys whose effect depends on whether the buffer is empty
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineKey {
    Commit,
    Backspace,
    Enter,
    /// The reedit key (`keybinds.reedit`)
    Reedit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegisterKey {
    /// <C-r> in insert mode
    Insert,
    /// " in normal or visual mode
    Normal,
}

/// What the item in progress waits for, and what to do with the reply
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    /// Mode after the key that answered getchar
    GetcharDone,
    /// Recording register after a key that may start/stop a recording
    Recording,
    /// Mode (blocked or not) before reading the buffer
    BeforeLines(LineKey),
    Lines(LineKey),
    /// Mode deciding whether the key starts a register name
    RegisterCheck(RegisterKey),
    /// Mode after a key in operator-pending mode
    MotionDone,
    /// Mode after an insert-mode key that may wait for an argument
    InsertArgument,
    /// Mode after any other key
    AfterKey,
    /// Mode during a reset, before its calls. `tries` keys have been input
    /// to leave the mode so far.
    ResetLeave {
        insert: bool,
        stash: bool,
        tries: u8,
    },
    /// Mode after a reset's (or a reedit's) calls
    ResetDone,
    /// Mode (blocked or not) before putting the text to re-edit
    ReeditMode,
    /// Main buffer lines, checked to be empty before putting the text
    ReeditLines,
    /// State after a key (in-place editing)
    State,
    /// Mode before a field's text is put in the buffer. `tries` keys have
    /// been input to leave the mode so far.
    EnterMode {
        tries: u8,
    },
    /// State after what was typed in the application, still in insert mode
    EnterTyped,
    /// State with the field's text
    EnterDone,
    /// State after an `Item::Move`
    Moved,
}

impl Wait {
    /// The key has not reached Neovim yet, or jacin acts on it itself with
    /// the reply (commit, passthrough)
    fn holds_key(self) -> bool {
        matches!(
            self,
            Wait::BeforeLines(_) | Wait::Lines(_) | Wait::RegisterCheck(_)
        )
    }
}

#[derive(Debug)]
struct Current {
    /// (seq, key) of a user key; None for `Item::Reset`
    key: Option<(u64, String)>,
    wait: Wait,
    /// The key was typed in an input session that has ended
    ended: bool,
}

pub struct KeyProcessor {
    queue: VecDeque<Item>,
    current: Option<Current>,
    /// Multi-key sequence in progress. Never CommandLine: that is derived
    /// from the mode.
    pending: PendingState,
    commit_key: String,
    reedit_key: Option<String>,
    /// The text being re-edited, from the time it is put in the buffer
    /// until it is committed or the buffer is reset
    reedit: Option<Reedit>,
    /// The text of the `Item::Reedit` in progress
    loading: Option<Reedit>,
    /// Keys wait in the queue: the field's text is being loaded or written
    held: bool,
    /// Editing in the field itself: the state is reported after each key
    in_place: bool,
    /// The `Item::Enter` in progress
    entering: Option<Enter>,
    /// A count or register was typed, the command comes next (in place)
    prefix: bool,
    /// The last key moved by rows on screen (in place)
    row_key: bool,
    /// A macro is being recorded (in place)
    recording: bool,
    /// Whole lines are selected (in place)
    linewise: bool,
    /// The key being finished was typed in an input session that has ended
    ended: bool,
}

/// How many rows on screen a key moves
fn rows(key: &str) -> Option<i32> {
    match key {
        "j" | "<Down>" => Some(1),
        "k" | "<Up>" => Some(-1),
        _ => None,
    }
}

impl KeyProcessor {
    pub fn new(commit_key: String, reedit_key: Option<String>) -> Self {
        Self {
            queue: VecDeque::new(),
            current: None,
            pending: PendingState::None,
            commit_key,
            reedit_key,
            reedit: None,
            loading: None,
            held: false,
            in_place: false,
            entering: None,
            prefix: false,
            row_key: false,
            recording: false,
            linewise: false,
            ended: false,
        }
    }

    /// Hold keys until `release`. Resets still run.
    pub fn hold(&mut self) {
        self.held = true;
    }

    pub fn is_held(&self) -> bool {
        self.held
    }

    /// Start the held keys, after `first`, if any
    pub fn release(&mut self, first: Option<Item>, ctx: &Ctx) -> Vec<Cmd> {
        self.held = false;
        if let Some(first) = first {
            let is_key = |item: &Item| matches!(item, Item::Key { .. });
            let at = self.queue.iter().position(is_key);
            let at = at.unwrap_or(self.queue.len());
            self.queue.insert(at, first);
        }
        let mut out = Vec::new();
        self.start_next(ctx.mode, &mut out);
        out
    }

    /// The text field holds `text` now: later changes are compared to it
    pub fn written(&mut self, text: String) {
        if let Some(reedit) = &mut self.reedit {
            *reedit = Reedit::whole_field(text, 0);
        }
    }

    /// The text being re-edited, if any
    pub fn reedit(&self) -> Option<&Reedit> {
        self.reedit.as_ref()
    }

    /// Queue an item and start it if nothing is in progress
    pub fn push(&mut self, item: Item, ctx: &Ctx) -> Vec<Cmd> {
        self.queue.push_back(item);
        let mut out = Vec::new();
        self.start_next(ctx.mode, &mut out);
        out
    }

    /// Continue the item in progress with the reply to its request, then
    /// start queued items.
    pub fn on_reply(&mut self, reply: Reply, ctx: &Ctx) -> Vec<Cmd> {
        let mut out = Vec::new();
        let Some(current) = self.current.take() else {
            log::warn!("[KEYS] Unexpected reply {reply:?}");
            return out;
        };
        // A mode reply is newer than the model's mode
        let mode = match &reply {
            Reply::Mode { mode, .. } => Some(*mode),
            Reply::State(state) => Some(state.mode),
            _ => None,
        };
        if let Some(mode) = mode {
            out.push(Cmd::SetMode(mode));
        }
        let mode = mode.unwrap_or(ctx.mode);
        self.resume(current, reply, mode, &mut out);
        self.start_next(mode, &mut out);
        out
    }

    /// End the input session (focus change, IME off): keys typed in it have
    /// no effect anymore. Queued items are dropped; returns the seqs of
    /// dropped keys. The key in progress finishes its exchange with Neovim,
    /// but if it still holds its effect (see `Wait::holds_key`) it is
    /// dropped too, leaving the text to the reset that follows.
    pub fn end_session(&mut self) -> Vec<u64> {
        if let Some(current) = &mut self.current {
            current.ended = true;
        }
        // The text stays in the text field as it was
        self.reedit = None;
        self.held = false;
        self.queue
            .drain(..)
            .filter_map(|item| match item {
                Item::Key { seq, .. } => Some(seq),
                Item::Reset { .. } | Item::Reedit(_) | Item::Enter(_) | Item::Move(_) => None,
            })
            .collect()
    }

    /// Take the queued keys, with their seqs. Someone else handles them.
    pub fn take_keys(&mut self) -> Vec<(u64, String)> {
        let mut keys = Vec::new();
        self.queue.retain(|item| match item {
            Item::Key { seq, key } => {
                keys.push((*seq, key.clone()));
                false
            }
            _ => true,
        });
        keys
    }

    /// An item is in progress or queued
    pub fn is_busy(&self) -> bool {
        self.current.is_some() || !self.queue.is_empty()
    }

    pub fn queued_len(&self) -> usize {
        self.queue.len()
    }

    fn start_next(&mut self, mode: Mode, out: &mut Vec<Cmd>) {
        while self.current.is_none() {
            if self.held && matches!(self.queue.front(), Some(Item::Key { .. })) {
                break;
            }
            match self.queue.pop_front() {
                Some(Item::Key { seq, key }) => self.start_key(seq, key, mode, out),
                Some(Item::Reset { insert, stash }) => {
                    log::debug!("[KEYS] Reset (insert: {insert}, stash: {stash})");
                    self.reedit = None;
                    self.in_place = false;
                    let wait = Wait::ResetLeave {
                        insert,
                        stash,
                        tries: 0,
                    };
                    self.request(None, wait, Req::GetMode, out);
                }
                Some(Item::Reedit(reedit)) => {
                    log::debug!("[KEYS] Reedit {reedit:?}");
                    self.loading = Some(reedit);
                    self.request(None, Wait::ReeditMode, Req::GetMode, out);
                }
                Some(Item::Enter(enter)) => {
                    self.reedit = None;
                    self.in_place = true;
                    self.prefix = false;
                    self.row_key = false;
                    self.entering = Some(enter);
                    self.request(None, Wait::EnterMode { tries: 0 }, Req::GetMode, out);
                }
                Some(Item::Move(to)) => {
                    out.push(match to {
                        Move::To(row, col) => Cmd::MoveTo(row, col),
                        Move::Lines(by) => Cmd::Input(if by > 0 { "j" } else { "k" }.into()),
                    });
                    self.request(None, Wait::Moved, Req::State, out);
                }
                None => break,
            }
        }
    }

    fn start_key(&mut self, seq: u64, key: String, mode: Mode, out: &mut Vec<Cmd>) {
        log::debug!(
            "[KEYS] #{seq} {key:?} (mode {mode:?}, pending {:?})",
            self.pending
        );
        self.ended = false;
        if self.in_place {
            self.start_key_in_place(seq, key, mode, out);
            return;
        }
        // Any command line (:, /, input() from a plugin, ...) edits the keys.
        // The mode is queried after each key: <CR> or <Esc> may have left it
        // before mode_change arrives.
        if mode == Mode::CmdLine {
            out.push(Cmd::Input(key.clone()));
            self.request(Some((seq, key)), Wait::AfterKey, Req::GetMode, out);
            return;
        }
        if self.pending == PendingState::Getchar {
            self.answer_getchar(seq, key, out);
            return;
        }
        let in_sequence = self.pending.is_motion() || self.pending.is_register();
        if !in_sequence && let Some(line_key) = self.line_key(&key) {
            self.request(
                Some((seq, key)),
                Wait::BeforeLines(line_key),
                Req::GetMode,
                out,
            );
            return;
        }
        if !self.pending.is_pending() {
            let register_key = match key.as_str() {
                "<C-r>" => Some(RegisterKey::Insert),
                "\"" => Some(RegisterKey::Normal),
                _ => None,
            };
            if let Some(register_key) = register_key {
                let wait = Wait::RegisterCheck(register_key);
                self.request(Some((seq, key)), wait, Req::GetMode, out);
                return;
            }
        }
        self.input_key(seq, key, mode, out);
    }

    /// Editing in the field itself: Neovim gets all keys, except those that
    /// mean something to the application, or that only it can handle
    fn start_key_in_place(&mut self, seq: u64, key: String, mode: Mode, out: &mut Vec<Cmd>) {
        let after_row_key = std::mem::take(&mut self.row_key);
        let prefix = std::mem::take(&mut self.prefix);
        let cancel = key == CANCEL_KEY;
        let key = if cancel { "<Esc>".to_string() } else { key };
        if mode == Mode::CmdLine {
            out.push(Cmd::Input(key.clone()));
            self.request(Some((seq, key)), Wait::AfterKey, Req::GetMode, out);
            return;
        }
        if self.pending == PendingState::Getchar {
            self.answer_getchar(seq, key, out);
            return;
        }
        if !self.pending.is_pending() && !prefix {
            let name = crate::keysym::key_name(&key);
            if mode == Mode::Normal && !cancel && (name == Some("CR") || key == "<Esc>") {
                self.held = true;
                out.push(Cmd::Emit(FromNeovim::PassthroughKey { seq }));
                self.acknowledge(seq, mode, out);
                return;
            }
            // Not in a macro, which Neovim plays without us
            let charwise = mode == Mode::Normal || mode == Mode::Visual && !self.linewise;
            if let Some(by) = rows(&key)
                && charwise
                && !self.recording
            {
                self.held = true;
                self.row_key = true;
                out.push(Cmd::Emit(FromNeovim::MoveRows {
                    by,
                    again: after_row_key,
                }));
                self.acknowledge(seq, mode, out);
                return;
            }
        }
        if !self.pending.is_pending() && matches!(mode, Mode::Normal | Mode::Visual) {
            if key == "\"" {
                let wait = Wait::RegisterCheck(RegisterKey::Normal);
                self.request(Some((seq, key)), wait, Req::GetMode, out);
                return;
            }
            self.prefix = matches!(key.as_bytes(), [b'1'..=b'9']) || prefix && key == "0";
        }
        if self.pending == PendingState::NormalRegister {
            self.prefix = true;
        }
        self.input_key(seq, key, mode, out);
    }

    fn line_key(&self, key: &str) -> Option<LineKey> {
        if key == self.commit_key {
            Some(LineKey::Commit)
        } else if self.reedit_key.as_deref() == Some(key) {
            Some(LineKey::Reedit)
        } else if key == "<BS>" {
            Some(LineKey::Backspace)
        } else if crate::keysym::key_name(key) == Some("CR") {
            Some(LineKey::Enter)
        } else {
            None
        }
    }

    /// Input a key Neovim reads with getchar() (q, f, t, r, m, ...)
    fn answer_getchar(&mut self, seq: u64, key: String, out: &mut Vec<Cmd>) {
        out.push(Cmd::Input(key.clone()));
        self.pending = PendingState::None;
        self.request(Some((seq, key)), Wait::GetcharDone, Req::GetMode, out);
    }

    /// Input a key, continuing a register or motion sequence if one is
    /// pending
    fn input_key(&mut self, seq: u64, key: String, mode: Mode, out: &mut Vec<Cmd>) {
        out.push(Cmd::Input(key.clone()));
        match self.pending {
            PendingState::InsertRegister => {
                // <C-r><C-r> inserts a register literally: still waiting
                if key == "<C-r>" {
                    self.finish(seq, mode, out);
                    return;
                }
                self.pending = PendingState::None;
            }
            PendingState::NormalRegister => {
                // Register selected, the operator comes next
                self.pending = PendingState::None;
                self.finish(seq, mode, out);
                return;
            }
            PendingState::Motion => {
                self.request(Some((seq, key)), Wait::MotionDone, Req::GetMode, out);
                return;
            }
            _ => {}
        }
        self.after_key(seq, key, mode, out);
    }

    /// Follow a key that was input. `mode` is the mode before the key.
    fn after_key(&mut self, seq: u64, key: String, mode: Mode, out: &mut Vec<Cmd>) {
        // Insert mode is fire-and-forget: the display follows from redraw
        // and buffer events
        if mode == Mode::Insert && !matches!(key.as_str(), "<Esc>" | "<C-c>") {
            if matches!(key.as_str(), "<C-k>" | "<C-v>" | "<C-q>") {
                self.request(Some((seq, key)), Wait::InsertArgument, Req::GetMode, out);
            } else {
                self.finish(seq, mode, out);
            }
            return;
        }
        self.request(Some((seq, key)), Wait::AfterKey, Req::GetMode, out);
    }

    fn resume(&mut self, current: Current, reply: Reply, mode: Mode, out: &mut Vec<Cmd>) {
        let Current { key, wait, ended } = current;
        self.ended = ended;
        let Some((seq, key)) = key else {
            if matches!(
                wait,
                Wait::EnterMode { .. } | Wait::EnterTyped | Wait::EnterDone
            ) {
                self.resume_enter(wait, reply, out);
            } else if wait == Wait::Moved {
                match reply {
                    Reply::State(state) if !ended => self.report(*state, out),
                    reply => log::debug!("[KEYS] Move: nothing to report ({reply:?})"),
                }
            } else if matches!(wait, Wait::ReeditMode | Wait::ReeditLines) {
                self.resume_reedit(wait, reply, ended, out);
            } else {
                self.resume_reset(wait, reply, out);
            }
            return;
        };
        if ended && wait.holds_key() {
            log::debug!("[KEYS] #{seq} {key:?}: session ended, dropped");
            self.finish(seq, mode, out);
            return;
        }

        let blocking = match reply {
            Reply::Mode { blocking, .. } => blocking,
            Reply::Lines(lines) => {
                if let Wait::Lines(line_key) = wait {
                    self.edit_lines(seq, line_key, &lines, out);
                } else {
                    log::warn!("[KEYS] #{seq}: unexpected lines while in {wait:?}");
                }
                self.finish(seq, mode, out);
                return;
            }
            Reply::Recording(reg) => {
                out.push(Cmd::Emit(FromNeovim::Recording(reg)));
                self.finish(seq, mode, out);
                return;
            }
            Reply::State(state) => {
                if !ended {
                    self.report(*state, out);
                }
                self.acknowledge(seq, mode, out);
                return;
            }
            Reply::Err(e) => {
                log::warn!("[KEYS] #{seq} {key:?}: request failed in {wait:?}: {e}");
                self.acknowledge(seq, mode, out);
                return;
            }
        };

        match wait {
            Wait::GetcharDone => {
                if blocking {
                    self.pending = PendingState::Getchar;
                } else {
                    if mode == Mode::OperatorPending {
                        self.pending = PendingState::Motion;
                    }
                    // q{reg} starts a recording
                    self.request(Some((seq, key)), Wait::Recording, Req::RegRecording, out);
                    return;
                }
            }
            Wait::BeforeLines(line_key) => {
                if blocking {
                    self.answer_getchar(seq, key, out);
                } else if mode == Mode::CmdLine {
                    // The command line opened before mode_change arrived
                    out.push(Cmd::Input(key.clone()));
                    self.request(Some((seq, key)), Wait::AfterKey, Req::GetMode, out);
                } else {
                    // The commit key commits the text, wherever the cursor
                    // is; BS and Enter edit where the cursor is
                    let buffer = match line_key {
                        LineKey::Commit | LineKey::Reedit => Buffer::Main,
                        LineKey::Backspace | LineKey::Enter => Buffer::Current,
                    };
                    let wait = Wait::Lines(line_key);
                    self.request(Some((seq, key)), wait, Req::BufLines(buffer), out);
                }
                return;
            }
            Wait::RegisterCheck(register_key) => {
                if blocking {
                    self.answer_getchar(seq, key, out);
                    return;
                }
                let starts_register = match register_key {
                    RegisterKey::Insert => mode == Mode::Insert,
                    RegisterKey::Normal => matches!(mode, Mode::Normal | Mode::Visual),
                };
                if !starts_register {
                    self.input_key(seq, key, mode, out);
                    return;
                }
                out.push(Cmd::Input(key));
                self.pending = match register_key {
                    RegisterKey::Insert => PendingState::InsertRegister,
                    RegisterKey::Normal => PendingState::NormalRegister,
                };
            }
            Wait::MotionDone => {
                // Otherwise still pending: blocked for an argument (df) or
                // waiting for more (di)
                if !blocking && mode != Mode::OperatorPending {
                    self.pending = PendingState::None;
                }
            }
            Wait::InsertArgument => {
                if blocking {
                    self.pending = PendingState::Getchar;
                }
            }
            Wait::AfterKey => {
                if blocking {
                    self.pending = PendingState::Getchar;
                } else if mode == Mode::OperatorPending {
                    self.pending = PendingState::Motion;
                } else {
                    self.pending = PendingState::None;
                    if key == "q" && mode != Mode::CmdLine {
                        // q while recording stops it
                        let wait = Wait::Recording;
                        self.request(Some((seq, key)), wait, Req::RegRecording, out);
                        return;
                    }
                }
            }
            Wait::Lines(_)
            | Wait::Recording
            | Wait::ResetLeave { .. }
            | Wait::ResetDone
            | Wait::ReeditMode
            | Wait::ReeditLines
            | Wait::State
            | Wait::EnterMode { .. }
            | Wait::EnterTyped
            | Wait::EnterDone
            | Wait::Moved => {
                log::warn!("[KEYS] #{seq}: unexpected mode reply while in {wait:?}");
            }
        }
        self.finish(seq, mode, out);
    }

    /// Commit, Backspace and Enter act on Neovim's buffer unless it is
    /// empty, in which case the app gets the key. The reedit key asks for
    /// the text to re-edit when the buffer is empty.
    ///
    /// While re-editing, the app never gets the key: its text cursor must
    /// stay where the text was taken. Committing an empty buffer cancels.
    fn edit_lines(&mut self, seq: u64, line_key: LineKey, lines: &[String], out: &mut Vec<Cmd>) {
        // The whole buffer, not the current line: an empty 2nd line must not
        // pass the key to the app
        let empty = lines.len() <= 1 && lines.iter().all(String::is_empty);
        if line_key == LineKey::Reedit {
            if empty {
                out.push(Cmd::Emit(FromNeovim::RequestReedit));
            } else {
                log::debug!("[KEYS] #{seq}: reedit key with text in the buffer, ignored");
            }
            return;
        }
        if empty && self.reedit.is_none() {
            out.push(Cmd::Emit(FromNeovim::PassthroughKey { seq }));
            return;
        }
        match line_key {
            // The buffer stays as it is, to go on editing
            LineKey::Commit if self.reedit.as_ref().is_some_and(|r| r.whole_field) => {
                self.held = true;
                out.push(Cmd::Emit(FromNeovim::WriteField(lines.join("\n"))));
            }
            LineKey::Commit => {
                let text = lines.join("\n");
                match self.reedit.take() {
                    Some(reedit) => match reedit.replacement(&text) {
                        Some(text) => out.push(Cmd::Emit(FromNeovim::CommitReedit {
                            text: text.to_string(),
                            reedit,
                        })),
                        None => log::debug!("[KEYS] #{seq}: re-edit unchanged or emptied"),
                    },
                    None => out.push(Cmd::Emit(FromNeovim::Commit(text))),
                }
                // Here rather than by the model, and ahead of the queue, so
                // keys typed after the commit key (already queued) are not
                // cleared
                self.queue.push_front(Item::Reset {
                    insert: true,
                    stash: false,
                });
            }
            LineKey::Backspace => out.push(Cmd::Input("<BS>".into())),
            LineKey::Enter => out.push(Cmd::Input("<CR>".into())),
            LineKey::Reedit => {}
        }
    }

    /// Report the state (in-place editing). The application gets the keys
    /// after one that starts insert mode, so they are held.
    fn report(&mut self, state: Edited, out: &mut Vec<Cmd>) {
        self.recording = !state.recording.is_empty();
        self.linewise = state.label == "V-LINE";
        self.held |= state.mode == Mode::Insert;
        out.push(Cmd::Emit(FromNeovim::Edited(Box::new(state))));
    }

    /// Continue an `Item::Enter`. If Neovim waits in insert mode, it first
    /// gets what was typed in the application. Then, or if that doesn't give
    /// the field's text, normal mode with exactly that text.
    fn resume_enter(&mut self, wait: Wait, reply: Reply, out: &mut Vec<Cmd>) {
        let Some(mut enter) = self.entering.take() else {
            log::warn!("[KEYS] Enter: no text in {wait:?}");
            return;
        };
        if self.ended {
            log::debug!("[KEYS] Enter: session ended, dropped");
            return;
        }
        match (wait, reply) {
            (Wait::EnterMode { tries }, Reply::Mode { mode, blocking }) => {
                if tries == 0
                    && !blocking
                    && mode == Mode::Insert
                    && let Some(typed) = &enter.typed
                {
                    if !typed.is_empty() {
                        out.push(Cmd::Feed(typed.replace('\n', "\r")));
                    }
                    self.request(None, Wait::EnterTyped, Req::State, out);
                } else if (blocking || mode != Mode::Normal || tries == 0) && tries < RESET_TRIES {
                    let keys = if blocking { "<Esc>" } else { "<C-\\><C-n>" };
                    out.push(Cmd::Input(keys.into()));
                    let wait = Wait::EnterMode { tries: tries + 1 };
                    self.request(None, wait, Req::GetMode, out);
                } else {
                    if blocking || mode != Mode::Normal {
                        log::warn!("[KEYS] Enter: still in mode {mode:?} (blocking: {blocking})");
                    }
                    self.pending = PendingState::None;
                    out.push(Cmd::Call(Call::CloseFloats));
                    out.push(Cmd::Call(Call::ShowMainBuffer));
                    out.push(Cmd::Call(Call::CloseOtherWindows));
                    out.push(Cmd::SetField(enter.clone()));
                    self.request(None, Wait::EnterDone, Req::State, out);
                }
            }
            (Wait::EnterTyped, Reply::State(state)) => {
                if state.text == enter.text && state.cursor == enter.cursor {
                    self.pending = PendingState::None;
                    out.push(Cmd::Feed("\x1b".into()));
                    self.request(None, Wait::EnterDone, Req::State, out);
                } else {
                    log::debug!("[KEYS] Enter: what was typed doesn't give the field's text");
                    enter.typed = None;
                    self.request(None, Wait::EnterMode { tries: 0 }, Req::GetMode, out);
                }
            }
            (Wait::EnterDone, Reply::State(state)) => {
                let state = Edited {
                    entered: true,
                    ..*state
                };
                self.report(state, out);
                return;
            }
            (wait, reply) => {
                log::warn!("[KEYS] Enter: unexpected reply {reply:?} in {wait:?}");
                return;
            }
        }
        self.entering = Some(enter);
    }

    /// Continue an `Item::Reedit`: once Neovim is not blocked (the calls
    /// are non-fast) and the buffer is still empty (keys typed after the
    /// reedit key may have filled it), put the text
    fn resume_reedit(&mut self, wait: Wait, reply: Reply, ended: bool, out: &mut Vec<Cmd>) {
        let Some(reedit) = self.loading.take() else {
            log::warn!("[KEYS] Reedit: no text in {wait:?}");
            return;
        };
        if ended {
            log::debug!("[KEYS] Reedit: session ended, dropped");
            return;
        }
        match (wait, reply) {
            (Wait::ReeditMode, Reply::Mode { mode, blocking }) => {
                if blocking || mode == Mode::CmdLine {
                    log::info!("[REEDIT] Neovim is busy (mode {mode:?}), not re-editing");
                    self.sync_pending(mode, blocking);
                    return;
                }
                self.loading = Some(reedit);
                self.request(None, Wait::ReeditLines, Req::BufLines(Buffer::Main), out);
            }
            (Wait::ReeditLines, Reply::Lines(lines)) => {
                if lines.len() <= 1 && lines.iter().all(String::is_empty) {
                    out.push(Cmd::SetText {
                        lines: reedit.lines(),
                        cursor: reedit.cursor(),
                    });
                    self.reedit = Some(reedit);
                    // Keys wait until the calls are done: nvim_input (fast)
                    // would otherwise get ahead of the cursor move
                    self.request(None, Wait::ResetDone, Req::GetMode, out);
                } else {
                    log::info!("[REEDIT] Text was typed meanwhile, not re-editing");
                }
            }
            (wait, reply) => log::warn!("[KEYS] Reedit: unexpected reply {reply:?} in {wait:?}"),
        }
    }

    /// Continue a reset: leave the mode with keys until Neovim is in normal
    /// mode and not blocked, then make the calls (non-fast, so they need
    /// Neovim not blocked in getchar)
    fn resume_reset(&mut self, wait: Wait, reply: Reply, out: &mut Vec<Cmd>) {
        let Reply::Mode { mode, blocking } = reply else {
            log::warn!("[KEYS] Reset: unexpected reply {reply:?} in {wait:?}");
            return;
        };
        let Wait::ResetLeave {
            insert,
            stash,
            tries,
        } = wait
        else {
            if wait != Wait::ResetDone {
                log::warn!("[KEYS] Reset: unexpected mode reply in {wait:?}");
            }
            self.sync_pending(mode, blocking);
            return;
        };
        // <C-\><C-n> at least once: normal mode may have a count or an
        // operator pending
        let left = !blocking && mode == Mode::Normal && tries > 0;
        if !left {
            if tries < RESET_TRIES {
                // A key answering getchar() is not mapped; <C-\><C-n> leaves
                // any other mode
                let keys = if blocking { "<Esc>" } else { "<C-\\><C-n>" };
                out.push(Cmd::Input(keys.into()));
                let wait = Wait::ResetLeave {
                    insert,
                    stash,
                    tries: tries + 1,
                };
                self.request(None, wait, Req::GetMode, out);
                return;
            }
            if blocking {
                log::warn!("[KEYS] Reset: still blocked (mode {mode:?}), giving up");
                self.sync_pending(mode, blocking);
                return;
            }
            log::warn!("[KEYS] Reset: still in mode {mode:?}, resetting anyway");
        }
        out.push(Cmd::Call(Call::CloseFloats));
        out.push(Cmd::Call(Call::ShowMainBuffer));
        if stash {
            out.push(Cmd::Call(Call::StashBuffer));
        }
        out.push(Cmd::Call(Call::CloseOtherWindows));
        out.push(Cmd::Call(Call::ClearBuffer));
        if insert {
            out.push(Cmd::Call(Call::StartInsert));
        }
        self.request(None, Wait::ResetDone, Req::GetMode, out);
    }

    /// Pending state after a reset
    fn sync_pending(&mut self, mode: Mode, blocking: bool) {
        self.pending = if blocking {
            PendingState::Getchar
        } else if mode == Mode::OperatorPending {
            PendingState::Motion
        } else {
            PendingState::None
        };
    }

    fn request(&mut self, key: Option<(u64, String)>, wait: Wait, req: Req, out: &mut Vec<Cmd>) {
        out.push(Cmd::Request(req));
        self.current = Some(Current {
            key,
            wait,
            ended: false,
        });
    }

    fn finish(&mut self, seq: u64, mode: Mode, out: &mut Vec<Cmd>) {
        // The state can only be asked when Neovim isn't waiting for more keys
        let complete = !self.pending.is_pending() && mode != Mode::CmdLine;
        if self.in_place && complete && !self.ended {
            let key = Some((seq, String::new()));
            self.request(key, Wait::State, Req::State, out);
            return;
        }
        self.acknowledge(seq, mode, out);
    }

    fn acknowledge(&mut self, seq: u64, mode: Mode, out: &mut Vec<Cmd>) {
        let pending = if mode == Mode::CmdLine {
            PendingState::CommandLine
        } else {
            self.pending
        };
        out.push(Cmd::Emit(FromNeovim::KeyProcessed { seq, pending }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT: &str = "<C-CR>";
    const REEDIT: &str = "<A-e>";

    struct Harness {
        kp: KeyProcessor,
        mode: Mode,
        seq: u64,
    }

    impl Harness {
        fn new(mode: Mode) -> Self {
            Self {
                kp: KeyProcessor::new(COMMIT.into(), Some(REEDIT.into())),
                mode,
                seq: 0,
            }
        }

        fn ctx(&self) -> Ctx {
            Ctx { mode: self.mode }
        }

        /// Apply mode updates like the model would
        fn apply(&mut self, cmds: Vec<Cmd>) -> Vec<Cmd> {
            for cmd in &cmds {
                if let Cmd::SetMode(mode) = cmd {
                    self.mode = *mode;
                }
            }
            cmds
        }

        fn key(&mut self, key: &str) -> Vec<Cmd> {
            self.seq += 1;
            let item = Item::Key {
                seq: self.seq,
                key: key.into(),
            };
            let cmds = self.kp.push(item, &self.ctx());
            self.apply(cmds)
        }

        fn reply(&mut self, reply: Reply) -> Vec<Cmd> {
            let cmds = self.kp.on_reply(reply, &self.ctx());
            self.apply(cmds)
        }

        fn mode(&mut self, mode: Mode, blocking: bool) -> Vec<Cmd> {
            self.reply(Reply::Mode { mode, blocking })
        }
    }

    fn input(keys: &str) -> Cmd {
        Cmd::Input(keys.into())
    }

    fn call(call: Call) -> Cmd {
        Cmd::Call(call)
    }

    fn get_mode() -> Cmd {
        Cmd::Request(Req::GetMode)
    }

    fn done(seq: u64, pending: PendingState) -> Cmd {
        Cmd::Emit(FromNeovim::KeyProcessed { seq, pending })
    }

    fn lines(lines: &[&str]) -> Reply {
        Reply::Lines(lines.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn held_keys_wait_for_the_fields_text() {
        let mut h = Harness::new(Mode::Normal);
        h.kp.hold();
        assert_eq!(h.key("x"), vec![]);
        assert!(h.kp.is_busy());
        let field = Reedit::whole_field("one\ntwo".into(), 5);
        let cmds = h.kp.release(Some(Item::Reedit(field.clone())), &h.ctx());
        assert_eq!(cmds, vec![get_mode()]);
        h.mode(Mode::Normal, false);
        assert_eq!(
            h.reply(lines(&[""])),
            vec![
                Cmd::SetText {
                    lines: vec!["one".into(), "two".into()],
                    cursor: (1, 1),
                },
                get_mode()
            ]
        );
        assert_eq!(h.kp.reedit(), Some(&field));
        // Only now the key
        let cmds = h.mode(Mode::Normal, false);
        assert!(cmds.contains(&input("x")), "{cmds:?}");
    }

    #[test]
    fn held_keys_go_on_without_a_text() {
        let mut h = Harness::new(Mode::Insert);
        h.kp.hold();
        h.key("a");
        let cmds = h.kp.release(None, &h.ctx());
        assert_eq!(cmds, vec![input("a"), done(1, PendingState::None)]);
    }

    #[test]
    fn a_reset_runs_while_keys_are_held() {
        let mut h = Harness::new(Mode::Normal);
        h.kp.hold();
        let item = Item::Reset {
            insert: false,
            stash: false,
        };
        assert_eq!(h.kp.push(item, &h.ctx()), vec![get_mode()]);
        // The text goes behind the reset
        h.key("x");
        assert_eq!(
            h.kp.release(
                Some(Item::Reedit(Reedit::whole_field("a".into(), 0))),
                &h.ctx()
            ),
            vec![]
        );
        assert!(matches!(h.kp.queue[0], Item::Reedit(_)));
        // Ending the session drops keys and stops holding later ones
        h.kp.hold();
        assert_eq!(h.kp.end_session(), vec![1]);
        assert!(!h.kp.held);
    }

    #[test]
    fn commit_key_writes_the_whole_field_and_keeps_the_buffer() {
        let mut h = Harness::new(Mode::Normal);
        h.kp.reedit = Some(Reedit::whole_field("one".into(), 0));
        for buffer in ["two", ""] {
            h.key(COMMIT);
            h.mode(Mode::Normal, false);
            let cmds = h.reply(lines(&[buffer]));
            assert_eq!(cmds[0], Cmd::Emit(FromNeovim::WriteField(buffer.into())));
            assert_eq!(cmds.len(), 2, "no reset: {cmds:?}");
            // Keys wait until it's written
            assert_eq!(h.key("x"), vec![]);
            h.kp.written(buffer.into());
            let cmds = h.kp.release(None, &h.ctx());
            assert!(cmds.contains(&input("x")), "{cmds:?}");
            assert_eq!(h.kp.reedit().unwrap().text, buffer);
            h.mode(Mode::Normal, false);
        }
    }

    #[test]
    fn insert_key_is_fire_and_forget() {
        let mut h = Harness::new(Mode::Insert);
        assert_eq!(h.key("a"), vec![input("a"), done(1, PendingState::None)]);
        assert!(!h.kp.is_busy());
    }

    #[test]
    fn completion_insert_modes_take_the_same_path() {
        // Pull reports "ic" while push stays "insert"; both classify as Insert
        let mut h = Harness::new(Mode::from_get_mode("ic"));
        assert_eq!(h.key("a"), vec![input("a"), done(1, PendingState::None)]);
        let mut h = Harness::new(Mode::from_ui("insert").unwrap());
        assert_eq!(h.key("a"), vec![input("a"), done(1, PendingState::None)]);
    }

    #[test]
    fn escape_in_insert_queries_the_mode() {
        let mut h = Harness::new(Mode::Insert);
        assert_eq!(h.key("<Esc>"), vec![input("<Esc>"), get_mode()]);
        assert_eq!(
            h.mode(Mode::Normal, false),
            vec![Cmd::SetMode(Mode::Normal), done(1, PendingState::None)]
        );
    }

    #[test]
    fn other_mode_is_not_fire_and_forget() {
        let mut h = Harness::new(Mode::Other);
        assert_eq!(h.key("a"), vec![input("a"), get_mode()]);
    }

    #[test]
    fn getchar_key_then_argument() {
        let mut h = Harness::new(Mode::Normal);
        assert_eq!(h.key("r"), vec![input("r"), get_mode()]);
        assert_eq!(
            h.mode(Mode::Replace, true),
            vec![Cmd::SetMode(Mode::Replace), done(1, PendingState::Getchar)]
        );
        assert_eq!(h.key("x"), vec![input("x"), get_mode()]);
        assert_eq!(
            h.mode(Mode::Normal, false),
            vec![Cmd::SetMode(Mode::Normal), Cmd::Request(Req::RegRecording)]
        );
        assert_eq!(
            h.reply(Reply::Recording(String::new())),
            vec![
                Cmd::Emit(FromNeovim::Recording(String::new())),
                done(2, PendingState::None)
            ]
        );
    }

    #[test]
    fn r_after_leaving_insert_by_mapping_queries_the_mode() {
        // `inoremap jj <Esc>`: jj is fire-and-forget, then mode_change pushes
        // normal before r is processed
        let mut h = Harness::new(Mode::Insert);
        h.key("j");
        h.key("j");
        h.mode = Mode::from_ui("normal").unwrap();
        assert_eq!(h.key("r"), vec![input("r"), get_mode()]);
        assert_eq!(
            h.mode(Mode::Replace, true),
            vec![Cmd::SetMode(Mode::Replace), done(3, PendingState::Getchar)]
        );
    }

    #[test]
    fn backspace_while_blocked_does_not_read_the_buffer() {
        // r was sent before the mode push arrived, so it looked like insert
        // mode; Neovim is now blocked in getchar
        let mut h = Harness::new(Mode::Insert);
        assert_eq!(h.key("r"), vec![input("r"), done(1, PendingState::None)]);
        assert_eq!(h.key("<BS>"), vec![get_mode()]);
        assert_eq!(
            h.mode(Mode::Replace, true),
            vec![Cmd::SetMode(Mode::Replace), input("<BS>"), get_mode()]
        );
        assert_eq!(
            h.mode(Mode::Normal, false),
            vec![Cmd::SetMode(Mode::Normal), Cmd::Request(Req::RegRecording)]
        );
    }

    #[test]
    fn operator_then_motion() {
        let mut h = Harness::new(Mode::Normal);
        assert_eq!(h.key("d"), vec![input("d"), get_mode()]);
        assert_eq!(
            h.mode(Mode::OperatorPending, false),
            vec![
                Cmd::SetMode(Mode::OperatorPending),
                done(1, PendingState::Motion)
            ]
        );
        assert_eq!(h.key("w"), vec![input("w"), get_mode()]);
        assert_eq!(
            h.mode(Mode::Normal, false),
            vec![Cmd::SetMode(Mode::Normal), done(2, PendingState::None)]
        );
    }

    #[test]
    fn operator_with_text_object_stays_pending() {
        let mut h = Harness::new(Mode::Normal);
        h.key("d");
        h.mode(Mode::OperatorPending, false);
        h.key("i");
        assert_eq!(
            h.mode(Mode::OperatorPending, false),
            vec![
                Cmd::SetMode(Mode::OperatorPending),
                done(2, PendingState::Motion)
            ]
        );
    }

    #[test]
    fn change_motion_into_insert_is_fire_and_forget_afterwards() {
        let mut h = Harness::new(Mode::Normal);
        h.key("c");
        h.mode(Mode::OperatorPending, false);
        h.key("w");
        assert_eq!(
            h.mode(Mode::Insert, false),
            vec![Cmd::SetMode(Mode::Insert), done(2, PendingState::None)]
        );
    }

    #[test]
    fn insert_register() {
        let mut h = Harness::new(Mode::Insert);
        assert_eq!(h.key("<C-r>"), vec![get_mode()]);
        assert_eq!(
            h.mode(Mode::Insert, true),
            vec![Cmd::SetMode(Mode::Insert), input("<C-r>"), get_mode()],
            "blocking before <C-r> is input means an earlier getchar"
        );
    }

    #[test]
    fn insert_register_name() {
        let mut h = Harness::new(Mode::Insert);
        h.key("<C-r>");
        assert_eq!(
            h.mode(Mode::Insert, false),
            vec![
                Cmd::SetMode(Mode::Insert),
                input("<C-r>"),
                done(1, PendingState::InsertRegister)
            ]
        );
        // <C-r><C-r> keeps waiting for the name
        assert_eq!(
            h.key("<C-r>"),
            vec![input("<C-r>"), done(2, PendingState::InsertRegister)]
        );
        assert_eq!(h.key("a"), vec![input("a"), done(3, PendingState::None)]);
    }

    #[test]
    fn ctrl_r_outside_insert_is_a_normal_key() {
        // <C-r> is redo in normal mode
        let mut h = Harness::new(Mode::Normal);
        h.key("<C-r>");
        assert_eq!(
            h.mode(Mode::Normal, false),
            vec![Cmd::SetMode(Mode::Normal), input("<C-r>"), get_mode()]
        );
    }

    #[test]
    fn normal_register() {
        let mut h = Harness::new(Mode::Normal);
        assert_eq!(h.key("\""), vec![get_mode()]);
        assert_eq!(
            h.mode(Mode::Normal, false),
            vec![
                Cmd::SetMode(Mode::Normal),
                input("\""),
                done(1, PendingState::NormalRegister)
            ]
        );
        assert_eq!(h.key("a"), vec![input("a"), done(2, PendingState::None)]);
        assert_eq!(h.key("y"), vec![input("y"), get_mode()]);
    }

    #[test]
    fn quote_in_insert_is_text() {
        let mut h = Harness::new(Mode::Insert);
        h.key("\"");
        assert_eq!(
            h.mode(Mode::Insert, false),
            vec![
                Cmd::SetMode(Mode::Insert),
                input("\""),
                done(1, PendingState::None)
            ]
        );
    }

    #[test]
    fn line_keys_pass_through_on_empty_buffer() {
        for (key, buffer) in [
            ("<BS>", Buffer::Current),
            ("<CR>", Buffer::Current),
            ("<S-CR>", Buffer::Current),
            ("<A-C-CR>", Buffer::Current),
            (COMMIT, Buffer::Main),
        ] {
            let mut h = Harness::new(Mode::Insert);
            assert_eq!(h.key(key), vec![get_mode()]);
            assert_eq!(
                h.mode(Mode::Insert, false),
                vec![
                    Cmd::SetMode(Mode::Insert),
                    Cmd::Request(Req::BufLines(buffer))
                ]
            );
            assert_eq!(
                h.reply(lines(&[""])),
                vec![
                    Cmd::Emit(FromNeovim::PassthroughKey { seq: 1 }),
                    done(1, PendingState::None)
                ],
                "{key}"
            );
        }
    }

    #[test]
    fn line_keys_edit_non_empty_buffer() {
        for (key, sent) in [("<BS>", "<BS>"), ("<A-CR>", "<CR>"), ("<S-CR>", "<CR>")] {
            let mut h = Harness::new(Mode::Insert);
            h.key(key);
            h.mode(Mode::Insert, false);
            // An empty 2nd line is not an empty buffer
            assert_eq!(
                h.reply(lines(&["", ""])),
                vec![input(sent), done(1, PendingState::None)]
            );
        }
    }

    #[test]
    fn commit_joins_lines_and_resets_before_later_keys() {
        let mut h = Harness::new(Mode::Insert);
        h.key(COMMIT);
        // Typed right after the commit key: must run after the reset
        assert!(h.key("x").is_empty());
        h.mode(Mode::Insert, false);
        assert_eq!(
            h.reply(lines(&["foo", "bar"])),
            vec![
                Cmd::Emit(FromNeovim::Commit("foo\nbar".into())),
                done(1, PendingState::None),
                get_mode(),
            ]
        );
        assert_eq!(
            h.mode(Mode::Insert, false),
            vec![Cmd::SetMode(Mode::Insert), input("<C-\\><C-n>"), get_mode()]
        );
        assert_eq!(
            h.mode(Mode::Normal, false),
            vec![
                Cmd::SetMode(Mode::Normal),
                call(Call::CloseFloats),
                call(Call::ShowMainBuffer),
                call(Call::CloseOtherWindows),
                call(Call::ClearBuffer),
                call(Call::StartInsert),
                get_mode()
            ]
        );
        assert_eq!(
            h.mode(Mode::Insert, false),
            vec![
                Cmd::SetMode(Mode::Insert),
                input("x"),
                done(2, PendingState::None)
            ]
        );
    }

    #[test]
    fn line_key_in_a_command_line_opened_meanwhile_is_input() {
        // <C-o>: was fire-and-forget in insert mode
        let mut h = Harness::new(Mode::Insert);
        assert_eq!(h.key("<CR>"), vec![get_mode()]);
        assert_eq!(
            h.mode(Mode::CmdLine, false),
            vec![Cmd::SetMode(Mode::CmdLine), input("<CR>"), get_mode()]
        );
        assert_eq!(
            h.mode(Mode::Insert, false),
            vec![Cmd::SetMode(Mode::Insert), done(1, PendingState::None)]
        );
    }

    #[test]
    fn line_keys_continue_a_register_sequence() {
        let mut h = Harness::new(Mode::Insert);
        h.key("<C-r>");
        h.mode(Mode::Insert, false);
        assert_eq!(
            h.key("<BS>"),
            vec![input("<BS>"), done(2, PendingState::None)]
        );
    }

    #[test]
    fn cmdline_keys_are_input_then_mode_is_queried() {
        // Same for :, / and input() from a plugin
        let mut h = Harness::new(Mode::CmdLine);
        for key in ["a", "<BS>", "<C-r>", "\"", "q"] {
            assert_eq!(h.key(key), vec![input(key), get_mode()]);
            assert_eq!(
                h.mode(Mode::CmdLine, false),
                vec![
                    Cmd::SetMode(Mode::CmdLine),
                    done(h.seq, PendingState::CommandLine)
                ]
            );
        }
    }

    #[test]
    fn enter_leaving_cmdline_reports_the_new_mode() {
        let mut h = Harness::new(Mode::CmdLine);
        h.key("<CR>");
        assert_eq!(
            h.mode(Mode::Normal, false),
            vec![Cmd::SetMode(Mode::Normal), done(1, PendingState::None)]
        );
        // The next key is not a command-line key, whatever push says later
        assert_eq!(h.key("r"), vec![input("r"), get_mode()]);
    }

    #[test]
    fn register_in_cmdline_blocks_then_completes() {
        let mut h = Harness::new(Mode::CmdLine);
        h.key("<C-r>");
        assert_eq!(
            h.mode(Mode::CmdLine, true),
            vec![
                Cmd::SetMode(Mode::CmdLine),
                done(1, PendingState::CommandLine)
            ]
        );
        h.key("a");
        assert_eq!(
            h.mode(Mode::CmdLine, false),
            vec![
                Cmd::SetMode(Mode::CmdLine),
                done(2, PendingState::CommandLine)
            ]
        );
        assert!(!h.kp.is_busy());
    }

    #[test]
    fn colon_enters_cmdline_through_the_mode_query() {
        let mut h = Harness::new(Mode::Normal);
        assert_eq!(h.key(":"), vec![input(":"), get_mode()]);
        assert_eq!(
            h.mode(Mode::CmdLine, false),
            vec![
                Cmd::SetMode(Mode::CmdLine),
                done(1, PendingState::CommandLine)
            ]
        );
        assert_eq!(h.key("w"), vec![input("w"), get_mode()]);
    }

    #[test]
    fn q_updates_recording() {
        let mut h = Harness::new(Mode::Normal);
        h.key("q");
        h.mode(Mode::Normal, true);
        h.key("a");
        h.mode(Mode::Normal, false);
        assert_eq!(
            h.reply(Reply::Recording("a".into())),
            vec![
                Cmd::Emit(FromNeovim::Recording("a".into())),
                done(2, PendingState::None)
            ]
        );
        // q again stops it
        h.key("q");
        assert_eq!(
            h.mode(Mode::Normal, false),
            vec![Cmd::SetMode(Mode::Normal), Cmd::Request(Req::RegRecording)]
        );
    }

    #[test]
    fn insert_keys_waiting_for_an_argument() {
        for key in ["<C-k>", "<C-v>", "<C-q>"] {
            let mut h = Harness::new(Mode::Insert);
            assert_eq!(h.key(key), vec![input(key), get_mode()]);
            assert_eq!(
                h.mode(Mode::Insert, true),
                vec![Cmd::SetMode(Mode::Insert), done(1, PendingState::Getchar)]
            );
        }
    }

    #[test]
    fn keys_are_processed_one_at_a_time() {
        let mut h = Harness::new(Mode::Normal);
        assert_eq!(h.key("x"), vec![input("x"), get_mode()]);
        assert!(h.key("y").is_empty());
        assert!(h.key("z").is_empty());
        assert_eq!(h.kp.queued_len(), 2);
        assert_eq!(
            h.mode(Mode::Normal, false),
            vec![
                Cmd::SetMode(Mode::Normal),
                done(1, PendingState::None),
                input("y"),
                get_mode()
            ]
        );
    }

    fn reset(h: &mut Harness, insert: bool) -> Vec<Cmd> {
        let cmds = h.kp.push(
            Item::Reset {
                insert,
                stash: false,
            },
            &h.ctx(),
        );
        h.apply(cmds)
    }

    fn reset_calls(insert: bool) -> Vec<Cmd> {
        let mut cmds = vec![
            call(Call::CloseFloats),
            call(Call::ShowMainBuffer),
            call(Call::CloseOtherWindows),
            call(Call::ClearBuffer),
        ];
        if insert {
            cmds.push(call(Call::StartInsert));
        }
        cmds.push(get_mode());
        cmds
    }

    #[test]
    fn reset_with_stash_copies_the_main_buffer_before_clearing_it() {
        let mut h = Harness::new(Mode::Normal);
        let cmds = h.kp.push(
            Item::Reset {
                insert: false,
                stash: true,
            },
            &h.ctx(),
        );
        assert_eq!(h.apply(cmds), vec![get_mode()]);
        assert_eq!(
            h.mode(Mode::Normal, false),
            vec![Cmd::SetMode(Mode::Normal), input("<C-\\><C-n>"), get_mode()]
        );
        assert_eq!(
            h.mode(Mode::Normal, false),
            vec![
                Cmd::SetMode(Mode::Normal),
                call(Call::CloseFloats),
                call(Call::ShowMainBuffer),
                call(Call::StashBuffer),
                call(Call::CloseOtherWindows),
                call(Call::ClearBuffer),
                get_mode(),
            ]
        );
    }

    #[test]
    fn reset_leaves_the_mode_then_calls() {
        for insert in [false, true] {
            let mut h = Harness::new(Mode::Visual);
            assert_eq!(reset(&mut h, insert), vec![get_mode()]);
            assert_eq!(
                h.mode(Mode::Visual, false),
                vec![Cmd::SetMode(Mode::Visual), input("<C-\\><C-n>"), get_mode()]
            );
            let mut expected = vec![Cmd::SetMode(Mode::Normal)];
            expected.extend(reset_calls(insert));
            assert_eq!(h.mode(Mode::Normal, false), expected);
            let mode = if insert { Mode::Insert } else { Mode::Normal };
            assert_eq!(h.mode(mode, false), vec![Cmd::SetMode(mode)]);
            assert!(!h.kp.is_busy());
        }
    }

    #[test]
    fn reset_leaves_normal_mode_too() {
        // A count or register may be pending in normal mode
        let mut h = Harness::new(Mode::Normal);
        reset(&mut h, false);
        assert_eq!(
            h.mode(Mode::Normal, false),
            vec![Cmd::SetMode(Mode::Normal), input("<C-\\><C-n>"), get_mode()]
        );
    }

    #[test]
    fn reset_answers_getchar_with_escape() {
        let mut h = Harness::new(Mode::Insert);
        reset(&mut h, true);
        // <C-r> waiting for a register name
        assert_eq!(
            h.mode(Mode::Insert, true),
            vec![Cmd::SetMode(Mode::Insert), input("<Esc>"), get_mode()]
        );
        // Back in insert mode
        assert_eq!(
            h.mode(Mode::Insert, false),
            vec![Cmd::SetMode(Mode::Insert), input("<C-\\><C-n>"), get_mode()]
        );
        let mut expected = vec![Cmd::SetMode(Mode::Normal)];
        expected.extend(reset_calls(true));
        assert_eq!(h.mode(Mode::Normal, false), expected);
    }

    #[test]
    fn reset_gives_up_while_still_blocked() {
        let mut h = Harness::new(Mode::Normal);
        reset(&mut h, false);
        for _ in 0..RESET_TRIES {
            assert_eq!(
                h.mode(Mode::Other, true),
                vec![Cmd::SetMode(Mode::Other), input("<Esc>"), get_mode()]
            );
        }
        // No non-fast call: it would not be answered
        assert_eq!(h.mode(Mode::Other, true), vec![Cmd::SetMode(Mode::Other)]);
        assert!(!h.kp.is_busy());
        // The next key answers the getchar
        assert_eq!(h.key("x"), vec![input("x"), get_mode()]);
    }

    #[test]
    fn reset_calls_anyway_when_the_mode_stays() {
        let mut h = Harness::new(Mode::Normal);
        reset(&mut h, false);
        for _ in 0..RESET_TRIES {
            h.mode(Mode::Other, false);
        }
        let mut expected = vec![Cmd::SetMode(Mode::Other)];
        expected.extend(reset_calls(false));
        assert_eq!(h.mode(Mode::Other, false), expected);
    }

    #[test]
    fn reset_is_not_acknowledged_and_runs_after_queued_keys() {
        let mut h = Harness::new(Mode::Normal);
        h.key("x");
        assert!(reset(&mut h, true).is_empty());
        assert_eq!(
            h.mode(Mode::Normal, false),
            vec![
                Cmd::SetMode(Mode::Normal),
                done(1, PendingState::None),
                get_mode()
            ]
        );
    }

    #[test]
    fn queued_key_starts_with_the_replied_mode() {
        // The model still says Normal, but the reset just replied Insert
        let mut h = Harness::new(Mode::Normal);
        reset(&mut h, true);
        h.mode(Mode::Normal, false);
        h.mode(Mode::Normal, false);
        h.key("a");
        let cmds = h.kp.on_reply(
            Reply::Mode {
                mode: Mode::Insert,
                blocking: false,
            },
            &Ctx { mode: Mode::Normal },
        );
        assert_eq!(
            cmds,
            vec![
                Cmd::SetMode(Mode::Insert),
                input("a"),
                done(1, PendingState::None)
            ]
        );
    }

    #[test]
    fn end_session_drops_unstarted_items() {
        let mut h = Harness::new(Mode::Normal);
        h.key("x");
        h.key("y");
        reset(&mut h, true);
        h.key("z");
        assert_eq!(h.kp.end_session(), vec![2, 3]);
        assert_eq!(
            h.mode(Mode::Normal, false),
            vec![Cmd::SetMode(Mode::Normal), done(1, PendingState::None)]
        );
        assert!(!h.kp.is_busy());
    }

    #[test]
    fn commit_key_of_an_ended_session_is_dropped() {
        // Waiting for the lines: no commit, the reset gets the text
        let mut h = Harness::new(Mode::Insert);
        h.key(COMMIT);
        h.mode(Mode::Insert, false);
        assert!(h.kp.end_session().is_empty());
        assert_eq!(h.reply(lines(&["foo"])), vec![done(1, PendingState::None)]);
        assert!(!h.kp.is_busy());

        // Waiting for the mode: the lines are not even read
        let mut h = Harness::new(Mode::Insert);
        h.key(COMMIT);
        h.kp.end_session();
        assert_eq!(
            h.mode(Mode::Insert, false),
            vec![Cmd::SetMode(Mode::Insert), done(1, PendingState::None)]
        );
    }

    #[test]
    fn line_keys_of_an_ended_session_neither_pass_through_nor_edit() {
        for buffer in [&[""][..], &["foo"][..]] {
            let mut h = Harness::new(Mode::Insert);
            h.key("<CR>");
            h.mode(Mode::Insert, false);
            h.kp.end_session();
            assert_eq!(h.reply(lines(buffer)), vec![done(1, PendingState::None)]);
        }
    }

    #[test]
    fn input_key_of_an_ended_session_completes() {
        // Already in Neovim: its mode query still updates the state
        let mut h = Harness::new(Mode::Normal);
        h.key("d");
        h.kp.end_session();
        assert_eq!(
            h.mode(Mode::OperatorPending, false),
            vec![
                Cmd::SetMode(Mode::OperatorPending),
                done(1, PendingState::Motion)
            ]
        );
    }

    #[test]
    fn request_error_still_acknowledges() {
        let mut h = Harness::new(Mode::Insert);
        h.key("<BS>");
        h.mode(Mode::Insert, false);
        assert_eq!(
            h.reply(Reply::Err("boom".into())),
            vec![done(1, PendingState::None)]
        );
        assert!(!h.kp.is_busy());
    }

    #[test]
    fn unexpected_reply_is_ignored() {
        let mut h = Harness::new(Mode::Insert);
        assert!(h.reply(lines(&["x"])).is_empty());
    }

    fn text(text: &str, before: usize) -> Reedit {
        Reedit {
            text: text.into(),
            before,
            after: text.len() - before,
            whole_field: false,
        }
    }

    /// Put `reedit` in an empty buffer, as after the reedit key
    fn start_reedit(h: &mut Harness, reedit: Reedit) {
        let cmds = h.kp.push(Item::Reedit(reedit.clone()), &h.ctx());
        assert_eq!(cmds, vec![get_mode()]);
        assert_eq!(
            h.mode(Mode::Insert, false),
            vec![
                Cmd::SetMode(Mode::Insert),
                Cmd::Request(Req::BufLines(Buffer::Main))
            ]
        );
        assert_eq!(
            h.reply(lines(&[""])),
            vec![
                Cmd::SetText {
                    lines: reedit.lines(),
                    cursor: reedit.cursor()
                },
                get_mode()
            ]
        );
        // Keys typed meanwhile wait for the calls
        assert!(h.kp.is_busy());
        assert_eq!(
            h.mode(Mode::Insert, false),
            vec![Cmd::SetMode(Mode::Insert)]
        );
        assert_eq!(h.kp.reedit(), Some(&reedit));
        assert!(!h.kp.is_busy());
    }

    #[test]
    fn reedit_key_asks_for_the_text_when_the_buffer_is_empty() {
        let mut h = Harness::new(Mode::Insert);
        assert_eq!(h.key(REEDIT), vec![get_mode()]);
        assert_eq!(
            h.mode(Mode::Insert, false),
            vec![
                Cmd::SetMode(Mode::Insert),
                Cmd::Request(Req::BufLines(Buffer::Main))
            ]
        );
        assert_eq!(
            h.reply(lines(&[""])),
            vec![
                Cmd::Emit(FromNeovim::RequestReedit),
                done(1, PendingState::None)
            ]
        );

        // With text: neither asks nor reaches Neovim or the app
        let mut h = Harness::new(Mode::Insert);
        h.key(REEDIT);
        h.mode(Mode::Insert, false);
        assert_eq!(h.reply(lines(&["foo"])), vec![done(1, PendingState::None)]);
    }

    #[test]
    fn reedit_text_is_not_put_over_text_typed_meanwhile() {
        let mut h = Harness::new(Mode::Insert);
        h.kp.push(Item::Reedit(text("abc", 1)), &h.ctx());
        h.mode(Mode::Insert, false);
        assert!(h.reply(lines(&["x"])).is_empty());
        assert_eq!(h.kp.reedit(), None);

        // Nor while Neovim is blocked
        let mut h = Harness::new(Mode::Insert);
        h.kp.push(Item::Reedit(text("abc", 1)), &h.ctx());
        assert_eq!(h.mode(Mode::Normal, true), vec![Cmd::SetMode(Mode::Normal)]);
        assert_eq!(h.kp.reedit(), None);
        assert!(!h.kp.is_busy());
    }

    #[test]
    fn commit_replaces_the_reedited_text() {
        let mut h = Harness::new(Mode::Insert);
        let reedit = text("abc", 1);
        start_reedit(&mut h, reedit.clone());
        h.key(COMMIT);
        h.mode(Mode::Insert, false);
        let cmds = h.reply(lines(&["abd"]));
        assert_eq!(
            cmds[..2],
            [
                Cmd::Emit(FromNeovim::CommitReedit {
                    text: "abd".into(),
                    reedit
                }),
                done(1, PendingState::None)
            ]
        );
        assert_eq!(h.kp.reedit(), None);
    }

    #[test]
    fn commit_of_an_unchanged_or_emptied_line_sends_nothing() {
        for buffer in [&["abc"][..], &[""][..]] {
            let mut h = Harness::new(Mode::Insert);
            start_reedit(&mut h, text("abc", 1));
            h.key(COMMIT);
            h.mode(Mode::Insert, false);
            // No commit and no passthrough; the reset follows
            assert_eq!(
                h.reply(lines(buffer)),
                vec![done(1, PendingState::None), get_mode()]
            );
            assert_eq!(h.kp.reedit(), None);
        }
    }

    #[test]
    fn line_keys_do_not_pass_through_while_reediting() {
        for (key, sent) in [("<BS>", "<BS>"), ("<CR>", "<CR>")] {
            let mut h = Harness::new(Mode::Insert);
            start_reedit(&mut h, text("abc", 1));
            h.key(key);
            h.mode(Mode::Insert, false);
            assert_eq!(
                h.reply(lines(&[""])),
                vec![input(sent), done(1, PendingState::None)]
            );
        }
    }

    #[test]
    fn reset_and_session_end_forget_the_reedited_text() {
        let mut h = Harness::new(Mode::Insert);
        start_reedit(&mut h, text("abc", 1));
        h.kp.push(
            Item::Reset {
                insert: true,
                stash: false,
            },
            &h.ctx(),
        );
        assert_eq!(h.kp.reedit(), None);

        let mut h = Harness::new(Mode::Insert);
        start_reedit(&mut h, text("abc", 1));
        h.kp.end_session();
        assert_eq!(h.kp.reedit(), None);

        // While the line is being put: dropped
        let mut h = Harness::new(Mode::Insert);
        h.kp.push(Item::Reedit(text("abc", 1)), &h.ctx());
        h.kp.end_session();
        assert_eq!(
            h.mode(Mode::Insert, false),
            vec![Cmd::SetMode(Mode::Insert)]
        );
        assert_eq!(h.kp.reedit(), None);
        assert!(!h.kp.is_busy());
    }

    // ── Editing in the field itself ──

    fn state(text: &str, mode: Mode) -> Reply {
        Reply::State(Box::new(Edited {
            text: text.into(),
            mode,
            ..Edited::default()
        }))
    }

    fn get_state() -> Cmd {
        Cmd::Request(Req::State)
    }

    fn enter(text: &str, typed: Option<&str>) -> Enter {
        Enter {
            text: text.into(),
            typed: typed.map(str::to_string),
            ..Enter::default()
        }
    }

    /// In normal mode with the field's text
    fn in_place() -> Harness {
        let mut h = Harness::new(Mode::Normal);
        let cmds = h.kp.push(Item::Enter(enter("abc", None)), &h.ctx());
        assert_eq!(cmds, vec![get_mode()]);
        assert_eq!(
            h.mode(Mode::Normal, false),
            vec![Cmd::SetMode(Mode::Normal), input("<C-\\><C-n>"), get_mode()]
        );
        assert!(
            h.mode(Mode::Normal, false)
                .contains(&Cmd::SetField(enter("abc", None)))
        );
        let cmds = h.reply(state("abc", Mode::Normal));
        assert!(
            matches!(&cmds[1], Cmd::Emit(FromNeovim::Edited(state)) if state.entered),
            "{cmds:?}"
        );
        h
    }

    #[test]
    fn state_is_reported_after_a_complete_command() {
        let mut h = in_place();
        h.key("d");
        let cmds = h.mode(Mode::OperatorPending, false);
        assert!(cmds.contains(&done(1, PendingState::Motion)), "{cmds:?}");
        h.key("w");
        assert!(h.mode(Mode::Normal, false).contains(&get_state()));
        let cmds = h.reply(state("", Mode::Normal));
        assert!(matches!(&cmds[1], Cmd::Emit(FromNeovim::Edited(state)) if state.text.is_empty()));
        assert_eq!(cmds[2], done(2, PendingState::None));
    }

    #[test]
    fn keys_after_insert_mode_starts_are_held() {
        let mut h = in_place();
        h.key("i");
        h.key("x");
        h.mode(Mode::Insert, false);
        let cmds = h.reply(state("abc", Mode::Insert));
        assert_eq!(cmds.last(), Some(&done(1, PendingState::None)));
        assert!(h.kp.is_held());
        assert_eq!(h.kp.take_keys(), vec![(2, "x".into())]);
        assert_eq!(h.kp.end_session(), Vec::<u64>::new());
    }

    #[test]
    fn the_application_gets_return_and_escape_when_nothing_is_pending() {
        for key in ["<CR>", "<S-CR>", "<Esc>"] {
            let mut h = in_place();
            assert_eq!(
                h.key(key),
                vec![
                    Cmd::Emit(FromNeovim::PassthroughKey { seq: 1 }),
                    done(1, PendingState::None)
                ]
            );
            // Later keys wait until the application has it
            assert_eq!(h.key("x"), vec![]);
            assert_eq!(h.kp.release(None, &h.ctx())[0], input("x"));
        }
    }

    #[test]
    fn neovim_gets_return_and_escape_when_something_is_pending() {
        for key in ["<CR>", "<Esc>"] {
            // A count
            let mut h = in_place();
            h.key("2");
            h.mode(Mode::Normal, false);
            h.reply(state("abc", Mode::Normal));
            assert_eq!(h.key(key)[0], input(key));
            // An operator, a selection and the command line
            for mode in [Mode::OperatorPending, Mode::Visual, Mode::CmdLine] {
                let mut h = in_place();
                h.key("v");
                h.mode(mode, false);
                if mode == Mode::Visual {
                    h.reply(state("abc", mode));
                }
                assert_eq!(h.key(key)[0], input(key), "{mode:?}");
            }
        }
    }

    #[test]
    fn cancel_key_never_goes_to_the_application() {
        let mut h = in_place();
        assert_eq!(h.key(CANCEL_KEY), vec![input("<Esc>"), get_mode()]);
    }

    #[test]
    fn rows_are_asked_from_the_application() {
        let mut h = in_place();
        let rows = |by, again| Cmd::Emit(FromNeovim::MoveRows { by, again });
        assert_eq!(h.key("j")[0], rows(1, false));
        assert_eq!(h.key("<Up>"), vec![]);
        let cmds = h.kp.release(Some(Item::Move(Move::To(1, 2))), &h.ctx());
        assert_eq!(cmds, vec![Cmd::MoveTo(1, 2), get_state()]);
        // Right after the first, so it keeps the horizontal position
        assert_eq!(h.reply(state("abc", Mode::Normal))[2], rows(-1, true));
        let cmds = h.kp.release(Some(Item::Move(Move::Lines(-1))), &h.ctx());
        assert_eq!(cmds, vec![input("k"), get_state()]);
    }

    #[test]
    fn neovim_moves_by_lines_with_a_count_or_in_a_macro() {
        let mut h = in_place();
        h.key("3");
        h.mode(Mode::Normal, false);
        h.reply(state("abc", Mode::Normal));
        assert_eq!(h.key("j")[0], input("j"));

        let mut h = in_place();
        h.kp.recording = true;
        assert_eq!(h.key("j")[0], input("j"));
    }

    #[test]
    fn typed_text_goes_through_insert_mode() {
        let mut h = Harness::new(Mode::Insert);
        let item = Item::Enter(enter("xy", Some("x\ny")));
        h.kp.push(item, &h.ctx());
        assert_eq!(
            h.mode(Mode::Insert, false)[1..],
            [Cmd::Feed("x\ry".into()), get_state()]
        );
        // Neovim has the field's text: end insert mode
        assert_eq!(
            h.reply(state("xy", Mode::Insert))[1..],
            [Cmd::Feed("\x1b".into()), get_state()]
        );
        h.reply(state("xy", Mode::Normal));
        assert!(!h.kp.is_busy());

        // It doesn't: the field's text is put in the buffer
        let mut h = Harness::new(Mode::Insert);
        h.kp.push(Item::Enter(enter("xy", Some("x"))), &h.ctx());
        h.mode(Mode::Insert, false);
        assert_eq!(h.reply(state("  x", Mode::Insert))[1..], [get_mode()]);
        h.mode(Mode::Insert, false);
        let cmds = h.mode(Mode::Normal, false);
        assert!(cmds.contains(&Cmd::SetField(enter("xy", None))));
    }

    #[test]
    fn an_ended_session_reports_nothing() {
        let mut h = in_place();
        h.key("x");
        h.kp.end_session();
        let cmds = h.mode(Mode::Normal, false);
        assert_eq!(cmds[1..], [done(1, PendingState::None)]);

        h.key("x");
        h.mode(Mode::Normal, false);
        h.kp.end_session();
        let cmds = h.reply(state("bc", Mode::Normal));
        assert_eq!(cmds[1..], [done(2, PendingState::None)]);
    }

    #[test]
    fn the_popup_ends_editing_in_place() {
        let mut h = in_place();
        let item = Item::Reset {
            insert: false,
            stash: false,
        };
        h.kp.push(item, &h.ctx());
        h.mode(Mode::Normal, false);
        h.mode(Mode::Normal, false);
        h.mode(Mode::Normal, false);
        h.key("j");
        let cmds = h.mode(Mode::Normal, false);
        assert_eq!(cmds[1..], [done(1, PendingState::None)]);
    }
}
