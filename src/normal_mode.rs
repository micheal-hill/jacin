//! Vim editing in the text field itself: performs what `inplace.rs` decides
//!
//! Sway tells about the key, the field helper reads and changes the field,
//! Neovim gets the keys through the keyboard grab, and the toolbar and the
//! block cursor are drawn on top of the application.

use std::time::{Duration, Instant};

use calloop::generic::Generic;
use calloop::timer::{TimeoutAction, Timer};
use calloop::{Interest, Mode as Trigger, PostAction};
use wayland_client::globals::GlobalList;
use wayland_client::protocol::{wl_compositor, wl_output, wl_shm};
use wayland_client::{Proxy, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1;

use crate::State;
use crate::config::ToolbarPosition;
use crate::control::Watched;
use crate::field::{Arrow, Reply, Task};
use crate::inplace::{InPlace, Step};
use crate::neovim::{CANCEL_KEY, FromNeovim, Mode, Move};
use crate::state::SentKey;
use crate::sway::{Focus, FromSway, Sway, Window};
use crate::ui::{
    Overlay, TextRenderer, Theme, Toolbar, draw_block, draw_toolbar, toolbar_height, toolbar_place,
};

/// evdev code of the Escape key
const KEY_ESC: u32 = 1;
const KEY_LEFT: u32 = 105;
const KEY_RIGHT: u32 = 106;
/// How long a problem is shown
const NOTICE_DURATION: Duration = Duration::from_secs(2);
/// How often the positions are checked: the page may scroll
const CHECK_INTERVAL: Duration = Duration::from_millis(100);
/// The window's position is checked once in so many times
const WINDOW_CHECKS: u32 = 5;
/// The application turned text input off because of where the cursor was put,
/// if it happens this soon after
const REACTION: Duration = Duration::from_millis(300);
/// How long normal mode can be paused
const MAX_PAUSE: Duration = Duration::from_secs(60);
/// Pause before a helper that stopped is started again
const RESTART_DELAY: Duration = Duration::from_secs(1);

/// Why normal mode didn't start, or the popup didn't open
#[derive(Debug, Clone, PartialEq)]
pub enum Notice {
    NoPopup,
    NoField,
    Other(String),
}

/// The pictures on top of the application
pub struct Drawing {
    toolbar: Overlay,
    block: Overlay,
    renderer: TextRenderer,
}

impl Drawing {
    pub fn new(
        globals: &GlobalList,
        compositor: &wl_compositor::WlCompositor,
        shm: &wl_shm::WlShm,
        renderer: TextRenderer,
        qh: &QueueHandle<State>,
    ) -> Option<Self> {
        let shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 = globals
            .bind(qh, 1..=4, ())
            .inspect_err(|e| log::error!("[INPLACE] No layer shell: {e}"))
            .ok()?;
        Some(Self {
            toolbar: Overlay::new(compositor, &shell, shm, "jacin-toolbar"),
            block: Overlay::new(compositor, &shell, shm, "jacin-cursor"),
            renderer,
        })
    }

    pub fn overlays(&mut self) -> [&mut Overlay; 2] {
        [&mut self.toolbar, &mut self.block]
    }

    fn hide(&mut self) {
        self.toolbar.hide();
        self.block.hide();
    }
}

/// The field lost the focus, and normal mode goes on if it gets it back
#[derive(Debug)]
struct Pause {
    since: Instant,
    /// Sway's next answers that are about the time before the last change
    outdated: u32,
    /// Something other than a window had the focus
    overlay: bool,
    /// When the window was seen to have the focus again, without the field
    back: Option<Instant>,
}

/// Everything about normal mode that isn't in the states
#[derive(Default)]
pub struct NormalMode {
    pub states: InPlace,
    sway: Option<Sway>,
    window: Option<Window>,
    /// Name of the output that has the focus, or had it last
    output: Option<String>,
    /// Outputs with their names
    pub outputs: Vec<(wl_output::WlOutput, String)>,
    pub drawing: Option<Drawing>,
    /// Where the toolbar goes, until jacin ends
    toolbar_position: ToolbarPosition,
    /// When the cursor was last moved
    moved: Option<Instant>,
    /// When it was put back because the application turned text input off
    put_back: Option<Instant>,
    pause: Option<Pause>,
    /// Go on only if it's the same field as before
    only_same: bool,
    notice: Option<Notice>,
    /// Counts the notices, to tell whether a timer is outdated
    notices: u64,
    /// The timer that checks the positions runs
    checking: bool,
}

impl State {
    /// Listen for the key, if normal mode is configured
    pub(crate) fn set_up_normal_mode(&mut self) {
        if !self.config.inplace.enabled {
            return;
        }
        if !self.field.is_configured() {
            log::error!("[INPLACE] JACIN_FIELD_HELPER is not set: normal mode is off");
            return;
        }
        if let Err(e) = self.watch_sway() {
            log::error!("[INPLACE] No connection to Sway: {e}. Normal mode is off");
            return;
        }
        self.normal.toolbar_position = self.config.inplace.toolbar;
        self.keep_helper_running();
        log::info!("[INPLACE] Normal mode is available");
    }

    fn watch_sway(&mut self) -> anyhow::Result<()> {
        let sway = Sway::connect()?;
        let source = Generic::new(
            sway.fd().try_clone_to_owned()?,
            Interest::READ,
            Trigger::Level,
        );
        self.loop_handle.insert_source(source, |_, _, state| {
            let Some(sway) = state.normal.sway.as_mut() else {
                return Ok(PostAction::Remove);
            };
            match sway.read() {
                Ok(messages) => {
                    for message in messages {
                        state.handle_sway(message);
                    }
                    Ok(PostAction::Continue)
                }
                Err(e) => {
                    log::error!("[SWAY] Connection lost: {e}");
                    state.normal.sway = None;
                    Ok(PostAction::Remove)
                }
            }
        })?;
        self.normal.sway = Some(sway);
        self.request_window();
        Ok(())
    }

    /// The helper runs all the time for normal mode: the first key would
    /// have to wait for it, and AT-SPI turns itself off when the last program
    /// that listens to it ends
    pub(crate) fn keep_helper_running(&mut self) {
        if !self.config.inplace.enabled || self.field.is_running() {
            return;
        }
        if let Err(e) = self.start_field_helper() {
            log::error!("[FIELD] Failed to start the helper: {e}");
        }
    }

    pub(crate) fn restart_helper_later(&mut self) {
        if !self.config.inplace.enabled {
            return;
        }
        self.after(RESTART_DELAY, |state| state.keep_helper_running());
    }

    fn after(&mut self, delay: Duration, action: impl Fn(&mut State) + 'static) {
        let timer = Timer::from_duration(delay);
        let inserted = self.loop_handle.insert_source(timer, move |_, _, state| {
            action(state);
            TimeoutAction::Drop
        });
        if let Err(e) = inserted {
            log::error!("[INPLACE] Failed to insert a timer: {e}");
        }
    }

    fn handle_sway(&mut self, message: FromSway) {
        match message {
            FromSway::NormalMode => self.normal_mode_key(),
            FromSway::MoveToolbar => {
                self.move_toolbar();
            }
            FromSway::WindowChanged => {
                self.request_window();
            }
            FromSway::Focus(focus) => {
                let output = match &focus {
                    Focus::Window(window) => Some(&window.output),
                    Focus::Nothing(output) => Some(output),
                    Focus::Overlay => None,
                };
                if output.is_some() && output != self.normal.output.as_ref() {
                    self.normal.output = output.cloned();
                    self.update_popup();
                }
                if self.normal.pause.is_some() {
                    self.end_pause(focus);
                    return;
                }
                self.set_window(match focus {
                    Focus::Window(window) => Some(window),
                    Focus::Nothing(_) | Focus::Overlay => None,
                });
            }
        }
    }

    /// Move the toolbar, in normal mode: otherwise the key would do something
    /// that can't be seen. Positions that are the same here are skipped, such
    /// as above and below a field that fills the window.
    pub(crate) fn move_toolbar(&mut self) -> ToolbarPosition {
        let old = self.normal.toolbar_position;
        if self.toolbar().is_none() {
            return old;
        }
        let mut new = old.next();
        while new.next() != old && self.toolbar_place(new) == self.toolbar_place(old) {
            new = new.next();
        }
        self.normal.toolbar_position = new;
        self.update_popup();
        new
    }

    /// Where the toolbar would be, relative to the window, if it isn't hidden
    fn toolbar_place(&self, position: ToolbarPosition) -> Option<(i32, i32, u32)> {
        let [_, _, width, height] = self.normal.window.as_ref()?.area;
        let bar_height = toolbar_height(&self.normal.drawing.as_ref()?.renderer);
        let (field, _) = self.normal.states.place.in_window((width, height));
        toolbar_place(position, field, (width, height), bar_height)
    }

    fn set_window(&mut self, window: Option<Window>) {
        if self.normal.window != window {
            self.normal.window = window;
            self.update_popup();
        }
    }

    pub(crate) fn request_window(&mut self) {
        if let Some(sway) = self.normal.sway.as_mut() {
            sway.request_window();
        }
    }

    /// The key for normal mode was pressed
    fn normal_mode_key(&mut self) {
        log::debug!(
            "[INPLACE] Key, states: {:?}",
            self.normal.states.is_active()
        );
        if self.model.ime.is_enabled() && self.wayland.keyboard_grab.is_some() {
            self.push_key("<Esc>"); // in the popup
        } else if self.normal.states.is_active() {
            self.push_key(CANCEL_KEY);
        } else {
            if self.normal.pause.is_some() {
                self.end_normal_mode();
            }
            self.request_window();
            if let Err(notice) = self.start_normal_mode() {
                self.show_notice(notice);
            }
        }
    }

    fn push_key(&mut self, key: &str) {
        let mode = self.model.view.mode;
        let Some(nvim) = self.nvim.as_mut() else {
            return;
        };
        let seq = self.model.sent_keys.push(SentKey {
            keycode: KEY_ESC,
            mods: Default::default(),
        });
        let events = nvim.push_key(seq, key, mode);
        for event in events {
            self.handle_nvim_message(event);
        }
    }

    fn start_normal_mode(&mut self) -> Result<(), Notice> {
        if !self.wayland.active {
            return Err(Notice::NoField);
        }
        if self.wayland.sensitive {
            return Err(Notice::Other("it's a password field".into()));
        }
        if self.nvim.is_none() && !self.start_nvim() {
            return Err(Notice::Other("Neovim doesn't start".into()));
        }
        self.normal.notice = None;
        self.normal.only_same = false;
        self.normal.states.start();
        self.model.in_place = true;
        self.model.reset();
        if let Some(nvim) = self.nvim.as_mut() {
            nvim.hold();
        }
        if self.wayland.grab_keyboard() {
            self.keyboard.pending_keymap = true;
            self.keyboard.ready_time = None;
        }
        self.request_field(Task::Enter);
        Ok(())
    }

    /// Go back to typing. The application also gets the keys that were typed
    /// meanwhile, up to one that starts normal mode again.
    fn type_in_application(&mut self) {
        let keys = self.nvim.as_mut().map(|nvim| nvim.take_keys());
        let mut keys = keys.unwrap_or_default().into_iter();
        let mut again = false;
        for (seq, key) in keys.by_ref() {
            let sent = self.model.sent_keys.get(seq).cloned();
            self.model.sent_keys.remove(seq);
            if key == CANCEL_KEY {
                again = true;
                break;
            }
            if let Some(sent) = sent {
                self.wayland.send_virtual_key(sent);
            }
        }
        self.leave_normal_mode();
        if again && self.start_normal_mode().is_ok() {
            let mode = self.model.view.mode;
            for (seq, key) in keys {
                // They're held, so there are no events
                if let Some(nvim) = self.nvim.as_mut() {
                    nvim.push_key(seq, &key, mode);
                }
            }
        }
    }

    /// Give the application the keyboard. Keys that Neovim hasn't handled are
    /// dropped: they were meant as commands.
    pub(crate) fn leave_normal_mode(&mut self) {
        self.leave_with_cursor(None);
    }

    fn leave_with_cursor(&mut self, back: Option<usize>) {
        if !self.normal.states.is_active() {
            return;
        }
        self.drop_keys();
        self.normal.states.leave();
        self.model.in_place = false;
        self.field.leave(back);
        self.reset_ime_state();
        self.update_popup();
    }

    fn drop_keys(&mut self) {
        let keys = self.nvim.as_mut().map(|nvim| nvim.end_session());
        for seq in keys.unwrap_or_default() {
            self.model.sent_keys.remove(seq);
        }
    }

    /// End normal mode for good, also if it is paused
    pub(crate) fn end_normal_mode(&mut self) {
        self.leave_normal_mode();
        self.normal.put_back = None;
        self.normal.only_same = false;
        self.normal.states.leave();
        self.normal.states.new_field();
        if self.normal.pause.take().is_some() {
            self.update_popup();
        }
    }

    /// The field lost the focus, for now without another one getting it.
    /// Sway tells whether that's because of an overlay, such as the one that
    /// selects a part of the screen: normal mode goes on afterwards.
    fn pause_normal_mode(&mut self) {
        self.drop_keys();
        self.normal.states.pause();
        self.model.in_place = false;
        self.field.leave(None);
        self.reset_ime_state();
        self.normal.pause = Some(Pause {
            since: Instant::now(),
            outdated: 0,
            overlay: false,
            back: None,
        });
        self.ask_about_pause();
        self.update_popup();
    }

    /// Ask Sway what has the focus now
    fn ask_about_pause(&mut self) {
        if let (Some(pause), Some(sway)) = (&mut self.normal.pause, &self.normal.sway) {
            pause.outdated = sway.unanswered;
        }
        self.request_window();
    }

    /// Whether to go on, to wait, or to end normal mode
    fn end_pause(&mut self, focus: Focus) {
        let Some(pause) = self.normal.pause.as_mut() else {
            return;
        };
        if pause.outdated > 0 {
            pause.outdated -= 1;
            return;
        }
        let id = self.normal.window.as_ref().map(|window| window.id);
        match focus {
            Focus::Overlay => {
                pause.overlay = true;
                pause.back = None;
            }
            Focus::Window(window) if Some(window.id) == id && pause.overlay => {
                let back = *pause.back.get_or_insert_with(Instant::now);
                self.set_window(Some(window));
                if self.wayland.active {
                    self.normal.pause = None;
                    if self.start_normal_mode().is_ok() {
                        self.normal.states.resume();
                        self.normal.only_same = true;
                    } else {
                        self.end_normal_mode();
                        self.update_popup();
                    }
                } else if back.elapsed() > REACTION {
                    self.end_normal_mode();
                }
            }
            _ => self.end_normal_mode(),
        }
    }

    /// The focus moved to another field, or out of one. Firefox also turns
    /// text input off while the cursor is on a mention: put it back then,
    /// and go on once text input is on again.
    pub(crate) fn normal_mode_focus_changed(&mut self, activated: bool) {
        if self.normal.pause.is_some() {
            self.ask_about_pause();
            return;
        }
        let recent = |at: Instant| at.elapsed() < REACTION;
        if self.normal.put_back.is_some_and(recent) {
            return; // `resume_normal_mode` follows
        }
        let moved = self.normal.moved.take().is_some_and(recent);
        let back = self.normal.states.back();
        let back = back.filter(|_| moved && !self.wayland.active);
        let can_ask = self.normal.sway.is_some() && self.normal.window.is_some();
        if back.is_none() && !activated && can_ask && self.normal.states.is_normal() {
            self.pause_normal_mode();
            return;
        }
        self.leave_with_cursor(back);
        self.normal.put_back = back.map(|_| Instant::now());
        if back.is_none() {
            self.normal.states.new_field();
            self.update_popup();
        }
    }

    /// A field got the focus
    pub(crate) fn resume_normal_mode(&mut self) {
        let put_back = self.normal.put_back.take();
        if put_back.is_none_or(|at| at.elapsed() >= REACTION) || self.start_normal_mode().is_err() {
            return;
        }
        self.normal.states.resume();
        let message = "The app doesn't allow the cursor there";
        self.model.view.set_transient_message(message.into());
    }

    pub(crate) fn show_notice(&mut self, notice: Notice) {
        log::info!("[INPLACE] {notice:?}");
        self.normal.notice = Some(notice);
        self.normal.notices += 1;
        let shown = self.normal.notices;
        self.after(NOTICE_DURATION, move |state| {
            if state.normal.notices == shown {
                state.normal.notice = None;
                state.update_popup();
            }
        });
        self.update_popup();
    }

    /// The helper's answer to one of our requests
    pub(crate) fn handle_normal_mode_reply(&mut self, task: Task, reply: Reply) {
        match (task, reply) {
            (
                Task::Enter,
                Reply::Entered {
                    text,
                    cursor,
                    place,
                    same,
                },
            ) => {
                if std::mem::take(&mut self.normal.only_same) && !same {
                    // What was typed meanwhile was meant for this field
                    self.type_in_application();
                    self.normal.states.new_field();
                    return;
                }
                let enter = self.normal.states.entered(text, cursor, place);
                self.enter_neovim(enter);
                self.check_positions();
            }
            (Task::Enter, Reply::Failed(why)) => {
                self.leave_normal_mode();
                if !std::mem::take(&mut self.normal.only_same) {
                    self.show_notice(Notice::Other(why));
                }
            }
            (Task::Sync(_), Reply::Insert(text)) => {
                self.wayland.commit_string(&text);
                self.watch_field_timeout();
            }
            (Task::Sync(_), Reply::Delete) => {
                self.press_backspace();
                self.watch_field_timeout();
            }
            (Task::Sync(_), Reply::Press(arrow)) => {
                self.press_key(match arrow {
                    Arrow::Left => KEY_LEFT,
                    Arrow::Right => KEY_RIGHT,
                });
                self.watch_field_timeout();
            }
            (Task::Sync(_), Reply::Done(place)) => {
                self.normal.moved = Some(Instant::now());
                self.normal.states.synced(place);
            }
            (Task::Sync(_), Reply::Failed(why)) => {
                log::info!("[INPLACE] Not changed: {why}");
                self.model
                    .view
                    .set_transient_message(format!("Not changed: {why}"));
                // Neither do keys typed for a text that isn't there
                self.drop_keys();
                if let Some(nvim) = self.nvim.as_mut() {
                    nvim.hold();
                }
                self.normal.states.restore();
                self.request_field(Task::Enter);
            }
            (Task::Where(_), Reply::Placed(place)) => self.normal.states.place = place,
            (Task::Row { by, .. }, reply) => {
                let to = match reply {
                    Reply::Moved { cursor, x } => match self.normal.states.moved(cursor, x) {
                        Some((row, col)) => Move::To(row, col),
                        None => return,
                    },
                    _ => Move::Lines(by),
                };
                let mode = self.model.view.mode;
                if let Some(nvim) = self.nvim.as_mut() {
                    let events = nvim.move_cursor(to, mode);
                    self.handle_nvim_messages(events);
                }
            }
            (task, reply) => log::debug!("[INPLACE] Ignored {reply:?} to {task:?}"),
        }
        self.advance_normal_mode();
        self.update_popup();
    }

    /// The application changed the field
    pub(crate) fn field_changed(&mut self, text: String, cursor: usize) {
        if let Some(enter) = self.normal.states.changed(text, cursor) {
            self.enter_neovim(enter);
        }
    }

    fn enter_neovim(&mut self, enter: crate::neovim::Enter) {
        let mode = self.model.view.mode;
        if let Some(nvim) = self.nvim.as_mut() {
            let events = nvim.enter(enter, mode);
            self.handle_nvim_messages(events);
        }
    }

    fn handle_nvim_messages(&mut self, events: Vec<FromNeovim>) {
        for event in events {
            self.handle_nvim_message(event);
        }
    }

    /// Do what comes next, if the helper has nothing to do
    pub(crate) fn advance_normal_mode(&mut self) {
        while self.field.requests.is_idle() {
            match self.normal.states.step() {
                Some(Step::Sync(content)) => {
                    self.normal.moved = Some(Instant::now());
                    self.request_field(Task::Sync(content));
                }
                Some(Step::Row { cursor, by, x }) => {
                    self.request_field(Task::Row { cursor, by, x });
                }
                Some(Step::Pass { key, leave }) => {
                    self.wayland.send_virtual_key(key);
                    if leave {
                        self.type_in_application();
                    } else {
                        self.release_keys(None);
                    }
                }
                Some(Step::Type) => self.type_in_application(),
                None => break,
            }
        }
    }

    /// Check the positions now and then while in normal mode
    fn check_positions(&mut self) {
        if std::mem::replace(&mut self.normal.checking, true) {
            return;
        }
        let mut count = 0;
        let timer = Timer::from_duration(CHECK_INTERVAL);
        let inserted = self.loop_handle.insert_source(timer, move |_, _, state| {
            let paused = state.normal.pause.as_ref().map(|pause| pause.since);
            if paused.is_some_and(|since| since.elapsed() > MAX_PAUSE) {
                state.end_normal_mode();
            } else if paused.is_some() {
                state.request_window();
                return TimeoutAction::ToDuration(CHECK_INTERVAL);
            }
            if !state.normal.states.is_active() {
                state.normal.checking = false;
                return TimeoutAction::Drop;
            }
            count += 1;
            if count % WINDOW_CHECKS == 0 {
                state.request_window();
            }
            if state.normal.states.is_normal() && state.field.requests.task().is_none() {
                state.request_field(Task::Where(state.normal.states.cursor()));
            }
            TimeoutAction::ToDuration(CHECK_INTERVAL)
        });
        if let Err(e) = inserted {
            log::error!("[INPLACE] Failed to insert a timer: {e}");
            self.normal.checking = false;
        }
    }

    /// Neovim's mode, or the last one while it doesn't have the keyboard
    fn shown_mode(&self) -> Mode {
        match self.normal.states.shown.as_ref() {
            Some(shown) if !self.normal.states.is_normal() => shown.mode,
            _ => self.model.view.mode,
        }
    }

    /// The toolbar's content, if it is shown
    fn toolbar(&self) -> Option<Toolbar> {
        let view = &self.model.view;
        let Some(shown) = self.normal.states.shown.as_ref() else {
            let xwayland = self.normal.window.as_ref().is_some_and(|w| w.xwayland);
            let why = match self.normal.notice.as_ref()? {
                Notice::NoPopup => {
                    return Some(Toolbar {
                        text: "Sway can't show the popup here now. Use normal mode instead".into(),
                        ..Toolbar::default()
                    });
                }
                Notice::NoField if xwayland => "this app uses X11, which isn't supported",
                Notice::NoField => "no text field has the focus",
                Notice::Other(why) => why,
            };
            return Some(Toolbar {
                text: format!("No normal mode: {why}"),
                ..Toolbar::default()
            });
        };
        let (text, cursor) = if shown.elsewhere && view.cmdline.is_none() {
            ("Neovim shows another window. :q closes it".into(), None)
        } else {
            self.command()
        };
        Some(Toolbar {
            mode: self.shown_mode(),
            label: match view.cmdline {
                Some(_) => "COMMAND".into(),
                None => shown.label.clone(),
            },
            recording: shown.recording.clone(),
            text,
            cursor,
            position: format!("{}:{}", shown.line, shown.column),
        })
    }

    /// The command or message to show, and the cursor in a command line
    fn command(&self) -> (String, Option<usize>) {
        let view = &self.model.view;
        match (&view.cmdline, &view.transient_message) {
            (Some(line), _) => (line.text.clone(), Some(line.cursor_byte)),
            (None, Some(message)) => (message.clone(), None),
            (None, None) => (view.showcmd.clone(), None),
        }
    }

    /// What a status bar shows: the mode that says where the next key goes,
    /// with the toolbar's content. Everything that isn't jacin's is insert
    /// mode, also without a text field. None until Neovim's mode is known.
    fn watched(&self) -> Option<Toolbar> {
        let toolbar = self.toolbar();
        if toolbar.as_ref().is_some_and(|bar| !bar.label.is_empty()) {
            return toolbar;
        }
        if self.normal.states.is_active() {
            return None;
        }
        let notice = toolbar.map(|bar| bar.text);
        if !self.model.ime.is_enabled() || self.wayland.keyboard_grab.is_none() {
            return Some(Toolbar {
                mode: Mode::Insert,
                label: Mode::Insert.label().into(),
                text: notice.unwrap_or_default(),
                ..Toolbar::default()
            });
        }
        // The popup
        let view = &self.model.view;
        let (text, cursor) = notice.map_or_else(|| self.command(), |notice| (notice, None));
        Some(Toolbar {
            mode: view.mode,
            label: view.mode.label().into(),
            recording: view.recording.clone(),
            text,
            cursor,
            ..Toolbar::default()
        })
    }

    pub(crate) fn render_normal_mode(&mut self) {
        let toolbar = self.toolbar();
        if let (Some(toolbar), Some(output)) = (&self.watched(), &self.normal.output) {
            self.watchers.send(&Watched { output, toolbar });
        }
        let mode = self.shown_mode();
        let place = self.toolbar_place(self.normal.toolbar_position);
        let Some(drawing) = self.normal.drawing.as_mut() else {
            return;
        };
        let (Some(toolbar), Some(window)) = (toolbar, &self.normal.window) else {
            drawing.hide();
            return;
        };
        let output = self
            .normal
            .outputs
            .iter()
            .find(|(_, name)| *name == window.output)
            .map(|(output, _)| output);
        let theme = Theme::from_screen(&self.model.view.screen, 1.0);
        let [left, top, width, height] = window.area;
        let (_, at) = self.normal.states.place.in_window((width, height));
        let qh = &self.wayland.qh;
        let bar = place.and_then(|(x, y, bar_width)| {
            let pixmap = draw_toolbar(&toolbar, bar_width, &theme, &mut drawing.renderer)?;
            Some(((left + x, top + y), pixmap))
        });
        match bar {
            Some((at, pixmap)) => drawing.toolbar.show(output, at, pixmap, qh),
            None => drawing.toolbar.hide(),
        }
        match at.and_then(|at| draw_block(at, mode)) {
            Some(([x, y], pixmap)) => {
                drawing.block.show(output, (left + x, top + y), pixmap, qh);
            }
            None => drawing.block.hide(),
        }
    }
}

/// Bind an output, to draw on it once its name is known
pub fn bind_output(
    registry: &wayland_client::protocol::wl_registry::WlRegistry,
    name: u32,
    version: u32,
    qh: &QueueHandle<State>,
) {
    if version >= wl_output::EVT_NAME_SINCE {
        registry.bind::<wl_output::WlOutput, _, _>(name, wl_output::EVT_NAME_SINCE, qh, ());
    } else {
        log::warn!(
            "[INPLACE] {} has no names",
            wl_output::WlOutput::interface()
        );
    }
}
