//! Integration tests for Neovim backend.
//!
//! These tests spawn a real headless Neovim process and verify the
//! communication protocol. They require `nvim` in PATH and are gated
//! behind `#[ignore]` — run with `cargo test -- --ignored`.

use std::collections::VecDeque;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use super::protocol::PendingState;
use super::{CANCEL_KEY, Edited, Enter, FromNeovim, Mode, Move, Neovim, ReadStatus};
use crate::config::Config;
use crate::model::Model;
use crate::reedit::Reedit;
use crate::state::{Modifiers, SentKey};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const MSG_TIMEOUT: Duration = Duration::from_secs(5);

fn clean_config_with_startinsert(startinsert: bool) -> Config {
    let mut config = Config {
        clean: true,
        ..Config::default()
    };
    config.behavior.startinsert = startinsert;
    config
}

/// A Neovim backend whose every message is applied to a `Model` as it is
/// handled, so the buffer mirror, mode, recording and screen follow Neovim
/// like in jacin. Handled messages are also kept for the test to inspect.
struct Probe {
    nvim: Neovim,
    model: Model,
    /// Handled messages not taken by `recv_timeout` yet
    received: VecDeque<FromNeovim>,
    exited: bool,
}

impl Probe {
    /// Spawn Neovim with --clean and wait for Ready.
    fn spawn(startinsert: bool) -> Self {
        Self::spawn_with(startinsert, None)
    }

    /// Like `spawn`, with the UI sized cols x rows.
    fn spawn_with(startinsert: bool, ui_size: Option<(usize, usize)>) -> Self {
        Self::spawn_config(&clean_config_with_startinsert(startinsert), ui_size)
    }

    /// Like `spawn_with`, with a given config.
    fn spawn_config(config: &Config, ui_size: Option<(usize, usize)>) -> Self {
        let nvim = Neovim::spawn(config, ui_size).expect("failed to spawn neovim");
        let mut model = Model::new();
        model.ime.start_enabling();
        model.ime.complete_enabling();
        let mut probe = Self {
            nvim,
            model,
            received: VecDeque::new(),
            exited: false,
        };
        probe
            .recv_until(|m| matches!(m, FromNeovim::Ready), STARTUP_TIMEOUT)
            .expect("Neovim did not send Ready");
        probe
    }

    fn apply(&mut self, events: Vec<FromNeovim>) {
        for event in events {
            self.model.reduce(event.clone());
            self.received.push_back(event);
        }
    }

    /// Wait up to `timeout` for Neovim's pipes, then handle what it sent
    fn pump(&mut self, timeout: Duration) {
        if self.exited {
            std::thread::sleep(timeout);
            return;
        }
        let mut fds = [
            libc::pollfd {
                fd: self.nvim.read_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.nvim.write_fd().as_raw_fd(),
                events: if self.nvim.wants_write() {
                    libc::POLLOUT
                } else {
                    0
                },
                revents: 0,
            },
        ];
        // SAFETY: fds is a valid pollfd array for the duration of the call
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout.as_millis() as i32) };
        if ready <= 0 {
            return;
        }
        if fds[1].revents != 0 {
            self.nvim.flush();
        }
        if fds[0].revents == 0 {
            return;
        }
        let status = self.nvim.read();
        loop {
            let mode = self.model.view.mode;
            match self.nvim.next_message(mode).expect("broken stream") {
                Some(events) => self.apply(events),
                None => break,
            }
        }
        if status == ReadStatus::Eof {
            self.exited = true;
            self.apply(vec![FromNeovim::NvimExited]);
        }
    }

    /// The next handled message, waiting up to `timeout` for one
    fn recv_timeout(&mut self, timeout: Duration) -> Option<FromNeovim> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(msg) = self.received.pop_front() {
                return Some(msg);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            self.pump(remaining.min(Duration::from_millis(100)));
        }
    }

    /// Receive messages until one matches, or timeout.
    fn recv_until(
        &mut self,
        predicate: impl Fn(&FromNeovim) -> bool,
        timeout: Duration,
    ) -> Option<FromNeovim> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let msg = self.recv_timeout(remaining)?;
            if predicate(&msg) {
                return Some(msg);
            }
        }
    }

    /// Receive messages until the model satisfies `cond`, or panic.
    fn wait(&mut self, what: &str, cond: impl Fn(&Model) -> bool) {
        let deadline = Instant::now() + MSG_TIMEOUT;
        while !cond(&self.model) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if self.recv_timeout(remaining).is_none() {
                panic!(
                    "timed out waiting for {what}: buffer={:?} mode={:?}",
                    self.model.view.buffer.text(),
                    self.model.view.mode
                );
            }
        }
    }

    fn wait_buffer(&mut self, text: &str) {
        self.wait(&format!("buffer {text:?}"), |m| {
            m.view.buffer.text() == text
        });
    }

    /// Send a key without waiting; returns its sequence number.
    fn send(&mut self, key: &str) -> u64 {
        let seq = self.model.sent_keys.push(SentKey {
            keycode: 0,
            mods: Modifiers::default(),
        });
        let events = self.nvim.push_key(seq, key, self.model.view.mode);
        self.apply(events);
        seq
    }

    /// Send a key and collect messages up to and including its `KeyProcessed`.
    fn key(&mut self, key: &str) -> Vec<FromNeovim> {
        let seq = self.send(key);
        let mut msgs = Vec::new();
        loop {
            let msg = self
                .recv_timeout(MSG_TIMEOUT)
                .unwrap_or_else(|| panic!("no KeyProcessed for key {key:?}"));
            let done = matches!(msg, FromNeovim::KeyProcessed { seq: s, .. } if s == seq);
            msgs.push(msg);
            if done {
                return msgs;
            }
        }
    }

    fn keys(&mut self, keys: &[&str]) -> Vec<FromNeovim> {
        keys.iter().flat_map(|k| self.key(k)).collect()
    }

    /// Reset Neovim like IME off (`insert: false`) or a commit / enabling
    fn reset(&mut self, insert: bool) {
        let events = self.nvim.reset(insert, false, self.model.view.mode);
        self.apply(events);
    }

    /// Reset like a focus change: the text thrown away goes to the stash
    /// register, if one is set
    fn reset_with_stash(&mut self) {
        let events = self.nvim.reset(false, true, self.model.view.mode);
        self.apply(events);
    }

    /// Reset, then wait until Neovim reports the mode it leaves
    fn reset_and_wait(&mut self, insert: bool) {
        self.reset(insert);
        let mode = if insert { Mode::Insert } else { Mode::Normal };
        self.wait(&format!("{mode:?} after reset"), |m| {
            m.view.buffer.text().is_empty() && m.view.mode == mode
        });
    }

    /// Whether a message matching `predicate` is among `msgs` (already
    /// received) or arrives within the timeout.
    fn saw(&mut self, msgs: &[FromNeovim], predicate: impl Fn(&FromNeovim) -> bool) -> bool {
        msgs.iter().any(&predicate) || self.recv_until(predicate, MSG_TIMEOUT).is_some()
    }

    fn shutdown(self) {
        self.nvim.shutdown();
    }
}

fn ack_pending(msgs: &[FromNeovim]) -> PendingState {
    match msgs.last() {
        Some(FromNeovim::KeyProcessed { pending, .. }) => *pending,
        other => panic!("expected KeyProcessed last, got {other:?}"),
    }
}

fn has_passthrough(msgs: &[FromNeovim]) -> bool {
    msgs.iter()
        .any(|m| matches!(m, FromNeovim::PassthroughKey { .. }))
}

#[test]
#[ignore]
fn spawn_and_shutdown() {
    Probe::spawn(true).shutdown();
}

/// Typing in insert mode updates the buffer mirror and the window grid.
#[test]
#[ignore]
fn insert_mode_typing_updates_buffer_and_window() {
    let mut probe = Probe::spawn(true);

    for ch in ["h", "e", "l", "l", "o"] {
        probe.send(ch);
    }
    probe.wait_buffer("hello");
    probe.wait("window row 'hello'", |m| {
        m.view.screen.window_view(8).is_some_and(|v| {
            let row: String = v.rows[0].iter().map(|c| c.text.as_str()).collect();
            row == "hello" && v.cursor == (0, 5)
        })
    });

    probe.shutdown();
}

#[test]
#[ignore]
fn escape_switches_to_normal_mode() {
    let mut probe = Probe::spawn(true);

    probe.keys(&["h", "i"]);
    probe.wait_buffer("hi");
    probe.key("<Esc>");
    probe.wait("normal mode", |m| m.view.mode == Mode::Normal);

    probe.shutdown();
}

#[test]
#[ignore]
fn startinsert_true_starts_in_insert_mode() {
    let mut probe = Probe::spawn(true);

    // No 'i' needed
    probe.key("h");
    probe.wait_buffer("h");

    probe.shutdown();
}

#[test]
#[ignore]
fn startinsert_false_starts_in_normal_mode() {
    let mut probe = Probe::spawn(false);

    // 'h' is a normal-mode motion: nothing is inserted
    probe.key("h");
    probe.key("l");
    assert!(probe.model.view.buffer.is_empty());

    probe.keys(&["i", "h"]);
    probe.wait_buffer("h");

    probe.shutdown();
}

#[test]
#[ignore]
fn getchar_completion_acknowledges_key_with_pending_state() {
    let mut probe = Probe::spawn(false);

    probe.keys(&["i", "a", "b", "c", "<Esc>"]);

    // "r" blocks in getchar → acknowledged with Getchar pending
    let msgs = probe.key("r");
    assert_eq!(ack_pending(&msgs), PendingState::Getchar);

    // Completing getchar is acknowledged with no pending state
    let msgs = probe.key("x");
    assert_eq!(ack_pending(&msgs), PendingState::None);
    probe.wait_buffer("abx");

    probe.shutdown();
}

/// Operator-pending (d) waits for the motion, then applies it.
#[test]
#[ignore]
fn operator_pending_then_motion() {
    let mut probe = Probe::spawn(false);

    probe.keys(&["i", "a", "b", "<Esc>", "0"]);
    let msgs = probe.key("d");
    assert_eq!(ack_pending(&msgs), PendingState::Motion);
    let msgs = probe.key("l");
    assert_eq!(ack_pending(&msgs), PendingState::None);
    probe.wait_buffer("b");

    probe.shutdown();
}

/// q{reg} starts recording, q stops it (REC indicator).
#[test]
#[ignore]
fn macro_recording_is_reported() {
    let mut probe = Probe::spawn(false);

    probe.keys(&["q", "a"]);
    probe.wait("recording a", |m| m.view.recording == "a");
    probe.key("q");
    probe.wait("recording stopped", |m| m.view.recording.is_empty());

    probe.shutdown();
}

/// Leaving the command line ends the command-line pending state.
#[test]
#[ignore]
fn leaving_cmdline_clears_pending() {
    let mut probe = Probe::spawn(false);

    let msgs = probe.keys(&[":", "echo 1"]);
    assert_eq!(ack_pending(&msgs), PendingState::CommandLine);
    let msgs = probe.key("<CR>");
    assert!(
        probe.saw(&msgs, |m| matches!(m, FromNeovim::CmdlineHide { level: 1 })),
        "expected cmdline_hide"
    );

    // Back to normal keys: a motion is not forwarded as command-line input
    let msgs = probe.key("l");
    assert_eq!(ack_pending(&msgs), PendingState::None);

    probe.shutdown();
}

#[test]
#[ignore]
fn quit_exits_with_modified_buffer() {
    let mut probe = Probe::spawn(true);
    // buftype=nofile: plain :q must exit even with a modified buffer (no E37)
    probe.keys(&["a", "b", "<Esc>", ":", "q"]);
    // Neovim exits before answering, so <CR> is never acknowledged
    probe.send("<CR>");
    assert!(
        probe
            .recv_until(|m| matches!(m, FromNeovim::NvimExited), MSG_TIMEOUT)
            .is_some(),
        "expected NvimExited after :q"
    );
}

/// After resizing the UI, a line longer than the width wraps in the window
/// grid and window_view shows it as two rows of one buffer line.
#[test]
#[ignore]
fn resized_ui_wraps_long_line_in_window_view() {
    let mut probe = Probe::spawn_with(true, Some((20, 9)));

    let text = "abcdefghijklmnopqrstuvwxy"; // 25 chars > 20 columns
    for c in text.chars() {
        probe.send(&c.to_string());
    }
    probe.wait("wrapped view", |m| {
        m.view.screen.window_view(8).is_some_and(|view| {
            let rows: Vec<String> = view
                .rows
                .iter()
                .map(|r| r.iter().map(|c| c.text.as_str()).collect())
                .collect();
            rows.len() == 2 && rows.concat() == text && view.cursor == (1, 5)
        })
    });

    probe.shutdown();
}

/// Focus mode resizes the UI: the whole screen takes the new size
#[test]
#[ignore]
fn resize_ui_resizes_the_screen() {
    let mut probe = Probe::spawn_with(true, Some((20, 9)));
    probe.nvim.resize_ui((30, 12));
    probe.wait("resized screen", |m| {
        m.view
            .screen
            .screen_view()
            .is_some_and(|view| view.rows.len() == 12 && view.rows.iter().all(|r| r.len() == 30))
    });
    probe.shutdown();
}

/// A float opened with focus (e.g. a dictionary registration window) is
/// overlaid on the text window, with the cursor drawn in it.
#[test]
#[ignore]
fn focused_float_is_overlaid_with_cursor() {
    let mut probe = Probe::spawn_with(true, Some((20, 9)));

    probe.keys(&["a", "b", "<Esc>", ":"]);
    probe.keys(&[
        "call nvim_open_win(nvim_create_buf(0, 1), 1, {'relative': 'cursor', \
         'row': 1, 'col': 0, 'width': 8, 'height': 1, 'border': 'single'})",
        "<CR>",
        "i",
        "x",
        "y",
    ]);
    probe.wait("float with cursor", |m| {
        m.view.screen.window_view(8).is_some_and(|view| {
            let text: Vec<String> = view
                .rows
                .iter()
                .map(|r| r.iter().map(|c| c.text.as_str()).collect())
                .collect();
            let [float] = view.floats.as_slice() else {
                return false;
            };
            let float_text: String = float.rows[1].iter().map(|c| c.text.as_str()).collect();
            // Border row, then the text row; the cursor after "xy"
            text == ["ab"]
                && float.row == 1
                && float_text.contains("xy")
                && view.cursor_on_float
                && view.cursor == (2, float.col + 3)
        })
    });

    probe.shutdown();
}

/// Neovim is started with `g:jacin = 1` so user config can detect jacin.
#[test]
#[ignore]
fn g_jacin_is_set_for_user_config() {
    let mut probe = Probe::spawn(false);

    let msgs = probe.keys(&[":", "echo g:jacin", "<CR>"]);
    assert!(
        probe.saw(&msgs, |m| {
            matches!(m, FromNeovim::CmdlineMessage { text, .. } if text == "1")
        }),
        "expected `:echo g:jacin` to print 1"
    );

    probe.shutdown();
}

/// Text thrown away by a focus change is kept in the stash register; an
/// empty buffer thrown away later doesn't overwrite it
#[test]
#[ignore]
fn reset_with_stash_keeps_the_text_in_the_stash_register() {
    let mut config = clean_config_with_startinsert(true);
    config.behavior.stash_register = Some('j');
    let mut probe = Probe::spawn_config(&config, None);
    probe.keys(&["a", "<CR>", "b"]);
    probe.wait_buffer("a\nb");

    probe.reset_with_stash();
    probe.wait("empty normal mode", |m| {
        m.view.buffer.text().is_empty() && m.view.mode == Mode::Normal
    });
    probe.reset_with_stash();
    probe.reset_and_wait(true);

    probe.keys(&["<C-r>", "j"]);
    probe.wait_buffer("a\nb");

    probe.shutdown();
}

/// Without a stash register, text thrown away by a focus change is not kept
#[test]
#[ignore]
fn reset_with_stash_without_a_stash_register_keeps_nothing() {
    let mut probe = Probe::spawn(true);
    probe.keys(&["a"]);
    probe.wait_buffer("a");

    probe.reset_with_stash();
    probe.reset_and_wait(true);

    probe.keys(&["<C-r>", "j", "b"]);
    probe.wait_buffer("b");

    probe.shutdown();
}

/// Multiline: <CR> is a native newline, <CR>/<BS> on an empty 2nd line stay
/// in Neovim, and the commit key commits all lines joined with "\n"
/// (trailing empty line kept).
#[test]
#[ignore]
fn multiline_enter_and_commit() {
    let mut probe = Probe::spawn(true);

    let msgs = probe.keys(&["a", "<CR>", "<CR>", "<BS>", "b", "<CR>"]);
    assert!(!has_passthrough(&msgs), "unexpected passthrough: {msgs:?}");
    probe.wait_buffer("a\nb\n");

    let msgs = probe.key("<C-CR>");
    assert!(
        msgs.iter()
            .any(|m| matches!(m, FromNeovim::Commit(text) if text == "a\nb\n")),
        "expected Commit 'a\\nb\\n', got {msgs:?}"
    );

    probe.shutdown();
}

/// Passthrough only when the whole buffer is empty.
#[test]
#[ignore]
fn empty_buffer_passes_through_enter_bs_and_commit() {
    let mut probe = Probe::spawn(true);

    for key in ["<CR>", "<BS>", "<C-CR>"] {
        let msgs = probe.key(key);
        assert!(
            has_passthrough(&msgs),
            "expected passthrough for {key}: {msgs:?}"
        );
    }

    probe.shutdown();
}

/// Another buffer in the main window (:enew, :e memo.md) only hides the
/// main buffer: it stays attached, and a reset brings it back.
#[test]
#[ignore]
fn main_buffer_survives_another_buffer_in_its_window() {
    let mut probe = Probe::spawn(true);

    probe.keys(&["a", "<CR>", "b"]);
    probe.wait_buffer("a\nb");

    probe.keys(&["<Esc>", ":", "enew", "<CR>", "i", "x"]);
    probe.keys(&["<Esc>", ":", "echo 'synced'", "<CR>"]);
    probe.wait("the echo", |m| {
        m.view.transient_message.as_deref() == Some("synced")
    });
    assert_eq!(probe.model.view.buffer.text(), "a\nb");

    // Toggle-off clears the main buffer; typing goes to it again
    probe.reset_and_wait(false);
    probe.keys(&["i", "z"]);
    probe.wait_buffer("z");

    probe.shutdown();
}

/// Toggle-off clears the buffer even while an insert-mode key waits for its
/// argument (the keys must not be inserted as text).
#[test]
#[ignore]
fn reset_works_after_pending_insert_keys() {
    let mut probe = Probe::spawn(true);

    for pending_key in ["<C-r>", "<C-v>", "<C-k>"] {
        probe.keys(&["a", "b", "c", pending_key]);
        probe.reset_and_wait(false);
        // Back to insert mode for the next case, as re-enabling does
        probe.reset_and_wait(true);
    }
    probe.key("x");
    probe.wait_buffer("x");

    probe.shutdown();
}

/// A reset gets back to an empty buffer from any mode.
#[test]
#[ignore]
fn reset_works_from_any_mode() {
    let mut probe = Probe::spawn(true);

    let cases: &[&[&str]] = &[
        // command line
        &["a", "<Esc>", ":", "echo 1"],
        // input() from insert mode: leaving it returns to insert mode
        &["a", "<C-o>", ":", "call input('x: ')", "<CR>", "zz"],
        // operator pending with a count
        &["a", "<Esc>", "2", "d"],
        &["a", "<Esc>", "v"],
        // r waiting for its argument
        &["a", "<Esc>", "r"],
    ];
    for keys in cases {
        probe.keys(keys);
        probe.reset_and_wait(true);
        probe.key("x");
        probe.wait_buffer("x");
        probe.reset_and_wait(true);
    }

    probe.shutdown();
}

/// A floating window with the cursor (like a plugin's prompt) is closed,
/// and the main buffer is cleared rather than the float's.
#[test]
#[ignore]
fn reset_closes_a_focused_float() {
    let mut probe = Probe::spawn(true);

    probe.keys(&["a", "b"]);
    probe.wait_buffer("ab");
    open_focused_float(&mut probe);
    probe.keys(&["f", "o", "o"]);

    probe.reset_and_wait(true);
    probe.key("x");
    probe.wait_buffer("x");

    probe.shutdown();
}

/// The commit key commits the main buffer even while a floating window has
/// the cursor, and the reset after it closes the float.
#[test]
#[ignore]
fn commit_from_a_focused_float_commits_the_main_buffer() {
    let mut probe = Probe::spawn(true);

    probe.keys(&["a", "b"]);
    probe.wait_buffer("ab");
    open_focused_float(&mut probe);
    probe.keys(&["f", "o", "o"]);

    let msgs = probe.key("<C-CR>");
    assert!(
        msgs.iter()
            .any(|m| matches!(m, FromNeovim::Commit(text) if text == "ab")),
        "expected Commit 'ab', got {msgs:?}"
    );
    probe.wait("reset after commit", |m| {
        m.view.buffer.text().is_empty() && m.view.mode == Mode::Insert
    });
    probe.key("x");
    probe.wait_buffer("x");

    probe.shutdown();
}

/// A reset brings back one window showing the main buffer: jacin shows
/// neither the tabline nor other windows.
#[test]
#[ignore]
fn reset_closes_other_tabs_and_windows() {
    let mut probe = Probe::spawn(true);

    probe.keys(&["a", "b"]);
    probe.wait_buffer("ab");
    for command in ["tabnew", "new"] {
        probe.keys(&["<Esc>", ":", command, "<CR>", "i", "x", "y"]);
    }

    let msgs = probe.key("<C-CR>");
    assert!(
        msgs.iter()
            .any(|m| matches!(m, FromNeovim::Commit(text) if text == "ab")),
        "expected Commit 'ab', got {msgs:?}"
    );
    probe.wait("reset after commit", |m| {
        m.view.buffer.text().is_empty() && m.view.mode == Mode::Insert
    });

    // Typing goes to the main buffer, in the only window
    probe.key("z");
    probe.wait_buffer("z");
    probe.keys(&["<Esc>", ":", "echo tabpagenr('$') .. winnr('$')", "<CR>"]);
    probe.wait("one tab page and one window", |m| {
        m.view.transient_message.as_deref() == Some("11")
    });

    probe.shutdown();
}

/// Open a floating window with the cursor in it, in insert mode
fn open_focused_float(probe: &mut Probe) {
    probe.keys(&[
        "<C-o>",
        ":",
        "call nvim_open_win(nvim_create_buf(0, 1), 1, #{relative: 'editor', row: 1, col: 1, width: 20, height: 1})",
        "<CR>",
    ]);
    probe.wait("insert mode in the float", |m| m.view.mode == Mode::Insert);
}

/// A reset is not acknowledged, so the next key's wait ends only at its own
/// `KeyProcessed`.
#[test]
#[ignore]
fn reset_is_not_acknowledged() {
    let mut probe = Probe::spawn(true);

    probe.keys(&["a", "b"]);
    probe.reset(true);
    let msgs = probe.key("c");
    let acks = msgs
        .iter()
        .filter(|m| matches!(m, FromNeovim::KeyProcessed { .. }))
        .count();
    assert_eq!(acks, 1, "unexpected acknowledgments: {msgs:?}");
    probe.wait_buffer("c");

    probe.shutdown();
}

/// A passthrough names the key it belongs to.
#[test]
#[ignore]
fn passthrough_carries_its_key_seq() {
    let mut probe = Probe::spawn(true);

    let seq = probe.send("<BS>");
    let msg = probe.recv_until(
        |m| matches!(m, FromNeovim::PassthroughKey { .. }),
        MSG_TIMEOUT,
    );
    assert!(
        matches!(msg, Some(FromNeovim::PassthroughKey { seq: s }) if s == seq),
        "expected PassthroughKey for key #{seq}, got {msg:?}"
    );

    probe.shutdown();
}

/// Leaving insert mode by a mapping is followed: `r` then waits for its
/// argument, and a <BS> right after it neither deadlocks nor edits the
/// buffer (nvim_buf_get_lines would not answer while blocked in getchar).
#[test]
#[ignore]
fn escape_by_mapping_then_getchar_key() {
    let mut probe = Probe::spawn(true);

    probe.keys(&["<Esc>", ":", "inoremap jj <lt>Esc>", "<CR>", "i", "a", "b"]);
    probe.wait_buffer("ab");
    // Sent back to back: r may start before mode_change reports normal mode
    probe.send("j");
    probe.send("j");
    probe.send("r");
    // Cancels r
    probe.key("<BS>");
    probe.wait("normal mode", |m| m.view.mode == Mode::Normal);

    let msgs = probe.key("r");
    assert_eq!(ack_pending(&msgs), PendingState::Getchar);
    probe.key("x");
    probe.wait_buffer("ax");

    probe.shutdown();
}

/// The key right after executing a command line is a normal-mode key, even
/// before cmdline_hide / mode_change arrive.
#[test]
#[ignore]
fn key_right_after_cmdline_is_normal_mode_key() {
    let mut probe = Probe::spawn(false);

    probe.keys(&["i", "a", "<Esc>", ":", "echo 1"]);
    probe.send("<CR>");
    let msgs = probe.key("r");
    assert_eq!(ack_pending(&msgs), PendingState::Getchar);
    probe.key("x");
    probe.wait_buffer("x");

    probe.shutdown();
}

/// Keys typed right after the commit key (queued before the commit is
/// known) are not cleared with the committed text.
#[test]
#[ignore]
fn key_typed_right_after_commit_is_kept() {
    let mut probe = Probe::spawn(true);

    probe.keys(&["a", "b"]);
    probe.wait_buffer("ab");
    probe.send("<C-CR>");
    probe.send("c");
    assert!(
        probe
            .recv_until(
                |m| matches!(m, FromNeovim::Commit(text) if text == "ab"),
                MSG_TIMEOUT
            )
            .is_some(),
        "expected Commit 'ab'"
    );
    probe.wait_buffer("c");

    probe.shutdown();
}

/// A prompt opened while the completion menu is shown (like a plugin's
/// confirm()) shows its question and prompt instead of the menu.
#[test]
#[ignore]
fn prompt_over_completion_menu_is_shown() {
    let mut probe = Probe::spawn(true);

    probe.keys(&[
        "<C-o>",
        ":",
        "set completeopt=menuone,noselect \
         | inoremap <lt>F2> <lt>Cmd>call confirm('Really?', \"&Yes\\n&No\")<lt>CR>\
         | inoremap <lt>F3> <lt>Cmd>call complete(1, ['foo', 'bar'])<lt>CR>",
        "<CR>",
    ]);
    probe.send("<F3>");
    probe.wait("completion menu", |m| m.view.candidates.len() == 2);
    // Nothing selected ('completeopt' noselect)
    assert_eq!(probe.model.view.selected_candidate, None);

    probe.send("<F2>");
    probe.wait("confirm prompt", |m| {
        m.view
            .cmdline
            .as_ref()
            .is_some_and(|c| c.text.contains("(N)o"))
    });
    assert_eq!(
        probe.model.view.transient_message.as_deref(),
        Some("Really?")
    );
    assert!(probe.model.view.visible_candidates().is_empty());

    probe.key("n");
    probe.wait("prompt closed", |m| m.view.cmdline.is_none());

    probe.shutdown();
}

/// Every Vim key name jacin sends is one Neovim knows: unknown names come
/// back from keytrans() as `<lt>Name>`
#[test]
#[ignore]
fn special_key_names_are_known_to_neovim() {
    let mut probe = Probe::spawn(false);

    let names = crate::keysym::special_key_names();
    let list = names
        .iter()
        .map(|n| format!("'{n}'"))
        .collect::<Vec<_>>()
        .join(",");
    // nr2char(60) is '<': a literal one would start a key in nvim_input
    let command = format!(
        "echo 'unknown:' .. join(filter([{list}], {{_, n -> \
         keytrans(nvim_replace_termcodes(nr2char(60) .. n .. '>', 1, 1, 1)) \
         !=# nr2char(60) .. n .. '>'}}), ',')"
    );
    let msgs = probe.keys(&[":", &command, "<CR>"]);
    let is_result = |m: &FromNeovim| matches!(m, FromNeovim::CmdlineMessage { text, .. } if text.starts_with("unknown:"));
    let result = msgs
        .iter()
        .find(|m| is_result(m))
        .cloned()
        .or_else(|| probe.recv_until(is_result, MSG_TIMEOUT));
    let text = match result {
        Some(FromNeovim::CmdlineMessage { text, .. }) => Some(text),
        _ => None,
    };
    assert_eq!(text.as_deref(), Some("unknown:"));

    probe.shutdown();
}

/// Keys written with all their modifiers act as the plain keys when
/// unmapped: <S-Tab> as <Tab>, <kHome> as <Home>
#[test]
#[ignore]
fn modified_keys_act_as_plain_keys_when_unmapped() {
    let mut probe = Probe::spawn(true);

    probe.keys(&["a", "<S-Tab>", "<kHome>", "b", "<S-Space>"]);
    probe.wait_buffer("b a\t");

    probe.shutdown();
}

/// The reedit key asks for the line; it goes in the buffer with the cursor
/// where the text cursor was, and committing replaces it.
#[test]
#[ignore]
fn reedit_puts_the_line_and_commit_replaces_it() {
    let mut config = clean_config_with_startinsert(true);
    config.keybinds.reedit = Some("<A-e>".into());
    let mut probe = Probe::spawn_config(&config, None);

    let msgs = probe.key("<A-e>");
    assert!(
        msgs.iter().any(|m| matches!(m, FromNeovim::RequestReedit)),
        "expected RequestReedit, got {msgs:?}"
    );

    // Only the line with the text cursor (after "あ") is taken
    let reedit = Reedit::from_surrounding("one\nあいう", 7, 7).unwrap();
    let events = probe.nvim.reedit(reedit.clone(), probe.model.view.mode);
    probe.apply(events);
    // Typed right away: goes where the text cursor was
    probe.key("x");
    probe.wait_buffer("あxいう");

    let msgs = probe.key("<C-CR>");
    assert!(
        msgs.iter().any(|m| matches!(
            m,
            FromNeovim::CommitReedit { text, reedit: r } if text == "あxいう" && *r == reedit
        )),
        "expected CommitReedit, got {msgs:?}"
    );

    probe.shutdown();
}

/// The text of a field takes the place of an empty buffer. It can't be
/// undone away, and the commit key asks to write it and keeps the buffer.
#[test]
#[ignore]
fn a_fields_text_is_loaded_and_written() {
    let mut probe = Probe::spawn(false);

    probe.nvim.hold();
    // Typed while the text is being loaded
    assert!(probe.nvim.push_key(1, "x", Mode::Normal).is_empty());
    let field = Reedit::whole_field("one two\nthree".into(), 4);
    let events = probe.nvim.release(Some(field), probe.model.view.mode);
    probe.apply(events);
    probe.wait_buffer("one wo\nthree");

    probe.keys(&["u", "u", "u"]);
    probe.wait_buffer("one two\nthree");
    probe.keys(&["j", "x"]);
    probe.wait_buffer("one two\nthre");

    let msgs = probe.key("<C-CR>");
    assert!(
        msgs.iter()
            .any(|m| matches!(m, FromNeovim::WriteField(text) if text == "one two\nthre")),
        "expected WriteField, got {msgs:?}"
    );
    probe.nvim.written("one two\nthre".into());
    let events = probe.nvim.release(None, probe.model.view.mode);
    probe.apply(events);
    // Still there, to go on editing, and undo still works
    probe.key("u");
    probe.wait_buffer("one two\nthree");
    assert_eq!(probe.nvim.reedit_text().unwrap().text, "one two\nthre");

    probe.shutdown();
}

/// Edits a field in place, as `normal_mode.rs` does
struct InPlace(Probe);

impl InPlace {
    fn enter(text: &str, cursor: usize) -> (Self, Edited) {
        let mut probe = Probe::spawn(true);
        probe.model.in_place = true;
        let mut in_place = Self(probe);
        let state = in_place.enter_again(Enter {
            text: text.into(),
            cursor,
            fresh: true,
            from_insert: true,
            ..Enter::default()
        });
        (in_place, state)
    }

    fn enter_again(&mut self, enter: Enter) -> Edited {
        let events = self.0.nvim.enter(enter, self.0.model.view.mode);
        self.0.apply(events);
        let state = self.state();
        assert!(state.entered);
        state
    }

    fn state(&mut self) -> Edited {
        let msg = self
            .0
            .recv_until(|m| matches!(m, FromNeovim::Edited(_)), MSG_TIMEOUT);
        match msg {
            Some(FromNeovim::Edited(state)) => *state,
            _ => panic!("no state"),
        }
    }

    /// The state after the last key
    fn keys(&mut self, keys: &[&str]) -> Edited {
        let msgs = self.0.keys(keys);
        let state = msgs.iter().rev().find_map(|m| match m {
            FromNeovim::Edited(state) => Some(state.as_ref().clone()),
            _ => None,
        });
        state.unwrap_or_else(|| panic!("no state after {keys:?}: {msgs:?}"))
    }

    fn typed(text: &str, cursor: usize, typed: &str) -> Enter {
        Enter {
            text: text.into(),
            cursor,
            typed: Some(typed.into()),
            from_insert: true,
            ..Enter::default()
        }
    }
}

#[test]
#[ignore]
fn in_place_reports_text_cursor_and_selection() {
    let (mut field, state) = InPlace::enter("one two\nañ 😀x", 7);
    // Like Escape after typing: on the last typed character
    assert_eq!((state.cursor, state.mode), (6, Mode::Normal));
    assert_eq!((state.line, state.column), (1, 7));

    let state = field.keys(&["0", "x"]);
    assert_eq!((state.text.as_str(), state.cursor), ("ne two\nañ 😀x", 0));
    let state = field.keys(&["f", "w", "v", "e"]);
    assert_eq!(
        (state.select, state.label.as_str()),
        (Some((4, 6)), "VISUAL")
    );
    let state = field.keys(&["V"]);
    assert_eq!(
        (state.select, state.label.as_str()),
        (Some((0, 6)), "V-LINE")
    );
    // The whole emoji
    let state = field.keys(&["<Esc>", "G", "$", "h", "v"]);
    assert_eq!(state.select, Some((11, 15)));
    assert_eq!((state.line, state.column), (2, 4));
    field.0.shutdown();
}

#[test]
#[ignore]
fn in_place_counts_registers_and_find_work() {
    let (mut field, _) = InPlace::enter("a;b;c;d", 0);
    assert_eq!(field.keys(&["f", ";", "x"]).text, "ab;c;d");
    assert_eq!(field.keys(&["3", "p"]).text, "ab;;;;c;d");
    assert_eq!(
        field
            .keys(&["0", "\"", "q", "y", "l", "$", "\"", "q", "2", "p"])
            .text,
        "ab;;;;c;daa"
    );
    assert_eq!(field.keys(&["0", "2", "d", "2", "l"]).text, ";;c;daa");
    field.0.shutdown();
}

#[test]
#[ignore]
fn in_place_command_line_and_search() {
    let (mut field, _) = InPlace::enter("one two one", 0);
    let state = field.keys(&["/", "t", "w", "<CR>"]);
    assert_eq!((state.cursor, state.mode), (4, Mode::Normal));
    let keys: Vec<String> = ":s/one/x/g".chars().map(String::from).collect();
    let mut keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    keys.push("<CR>");
    assert_eq!(field.keys(&keys).text, "x two x");
    // Cancelled
    let state = field.keys(&[":", "q", CANCEL_KEY]);
    assert_eq!((state.text.as_str(), state.mode), ("x two x", Mode::Normal));
    field.0.shutdown();
}

#[test]
#[ignore]
fn in_place_typed_text_is_repeated_and_undone() {
    let (mut field, _) = InPlace::enter("one two", 0);
    let state = field.keys(&["c", "i", "w"]);
    assert_eq!((state.text.as_str(), state.mode), (" two", Mode::Insert));
    // The user types "né<x>" in the application
    let state = field.enter_again(InPlace::typed("né<x> two", 6, "né<x>"));
    assert_eq!((state.text.as_str(), state.cursor), ("né<x> two", 5));
    assert_eq!(state.mode, Mode::Normal);
    assert_eq!(field.keys(&["w", "."]).text, "né<x> né<x>");
    assert_eq!(field.keys(&["u"]).text, "né<x> two");
    assert_eq!(field.keys(&["u"]).text, "one two");
    assert_eq!(field.keys(&["u"]).text, "one two");
    field.0.shutdown();
}

#[test]
#[ignore]
fn in_place_count_repeats_what_was_typed() {
    let (mut field, _) = InPlace::enter("x", 0);
    field.keys(&["3", "i"]);
    assert_eq!(
        field.enter_again(InPlace::typed("abx", 2, "ab")).text,
        "abababx"
    );
    field.0.shutdown();
}

#[test]
#[ignore]
fn in_place_field_wins_over_what_was_typed() {
    let (mut field, _) = InPlace::enter("  x", 0);
    // Neovim indents the new line, the application doesn't
    field.keys(&["A"]);
    let state = field.enter_again(InPlace::typed("  x\ny", 5, "\ny"));
    assert_eq!((state.text.as_str(), state.cursor), ("  x\ny", 4));
    assert_eq!(state.mode, Mode::Normal);
    field.0.shutdown();
}

#[test]
#[ignore]
fn in_place_failed_change_is_undone() {
    let (mut field, _) = InPlace::enter("one\ntwo", 0);
    let before = field.keys(&["x"]);
    field.keys(&["d", "d"]);
    let state = field.enter_again(Enter {
        text: before.text.clone(),
        undo: Some(before.undo),
        ..Enter::default()
    });
    assert_eq!((state.text, state.undo), (before.text, before.undo));
    assert_eq!(field.keys(&["u"]).text, "one\ntwo");
    field.0.shutdown();
}

#[test]
#[ignore]
fn in_place_another_field_has_no_undo_history() {
    let (mut field, _) = InPlace::enter("one", 0);
    field.keys(&["x"]);
    let state = field.enter_again(Enter {
        text: "two\n\n".into(),
        fresh: true,
        ..Enter::default()
    });
    assert_eq!(state.text, "two\n\n");
    assert_eq!(field.keys(&["u"]).text, "two\n\n");
    field.0.shutdown();
}

#[test]
#[ignore]
fn in_place_macros_are_recorded_and_played() {
    let (mut field, _) = InPlace::enter("ab\ncd\nef", 0);
    let state = field.keys(&["q", "a"]);
    assert_eq!(state.recording, "a");
    // Neovim moves by lines itself while recording
    let state = field.keys(&["x", "j", "q"]);
    assert_eq!((state.recording.as_str(), state.line), ("", 2));
    assert_eq!(field.keys(&["@", "a"]).text, "b\nd\nef");
    field.0.shutdown();
}

#[test]
#[ignore]
fn in_place_moves_where_the_application_says() {
    let (mut field, _) = InPlace::enter("one\ntwo", 0);
    let msgs = field.0.keys(&["v", "j"]);
    assert!(msgs.contains(&FromNeovim::MoveRows {
        by: 1,
        again: false
    }));
    let events = field.0.nvim.move_cursor(Move::To(1, 1), Mode::Visual);
    field.0.apply(events);
    // The selection stays
    assert_eq!(field.state().select, Some((0, 6)));
    field.0.shutdown();
}

#[test]
#[ignore]
fn in_place_another_window_is_reported_and_closed() {
    let (mut field, _) = InPlace::enter("one", 0);
    let state = field.keys(&[":", "h", "e", "l", "p", "<CR>"]);
    assert!(state.elsewhere);
    let state = field.keys(&[":", "q", "<CR>"]);
    assert_eq!((state.elsewhere, state.text.as_str()), (false, "one"));
    field.0.shutdown();
}
