//! Loading and replacing the whole text of the focused field through a helper
//!
//! Applications don't all tell an input method what a field holds. The helper
//! (the command in `JACIN_FIELD_HELPER`) reads it another way, such as the
//! accessibility API, and selects the parts to replace; jacin then inserts the
//! text over the selection. Without the helper none of this happens.
//!
//! One JSON object per line. Requests: `{"id": 1, "do": "load"}` and
//! `{"id": 2, "do": "write", "text": "..."}`. Answers carry the same id, see
//! `Reply`. A request makes the ones before it void.
//!
//! To edit in the field itself (see `inplace.rs`), the helper also copies each
//! change and the cursor to the field, says where they are in the window, and
//! reports what the application changes (`Incoming::Changed`).

use std::ffi::OsString;
use std::io;
use std::os::fd::BorrowedFd;
use std::process::Command;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

use crate::neovim::{ChildPipes, ReadStatus};

/// How long to wait for each of the helper's answers. Keys are held meanwhile.
pub const TIMEOUT: Duration = Duration::from_millis(1500);

/// The same for `Task::Enter`, which takes over a second for a long text
pub const ENTER_TIMEOUT: Duration = Duration::from_millis(4000);

/// x, y, width and height in the application's window
pub type Area = [i32; 4];

/// Where things are in the window
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Place {
    /// The part of the field that isn't scrolled away
    pub field: Option<Area>,
    /// The character at the cursor, if it can be seen
    pub at: Option<Area>,
    /// The application's window, and what almost fills it
    pub around: Vec<Area>,
}

impl Place {
    /// The field and the character, relative to the window as Sway sees it.
    /// An application that draws its own shadow counts that too.
    pub fn in_window(&self, size: (i32, i32)) -> (Option<Area>, Option<Area>) {
        let is_window = |[_, _, width, height]: &&Area| {
            (width - size.0).abs() <= 1 && (height - size.1).abs() <= 1
        };
        let [left, top, ..] = self
            .around
            .iter()
            .find(is_window)
            .copied()
            .unwrap_or([0; 4]);
        let inside = |[x, y, width, height]: Area| [x - left, y - top, width, height];
        (self.field.map(inside), self.at.map(inside))
    }
}

/// What the helper sends
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Answer(Task, Reply),
    /// The application changed the text or moved the cursor
    Changed {
        text: String,
        cursor: usize,
    },
    /// The field edited in place lost the focus
    Gone,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// The field's text, and the byte offset of the text cursor
    Loaded { text: String, cursor: usize },
    /// The same for `Task::Enter`
    Entered {
        text: String,
        cursor: usize,
        place: Place,
        /// It is the field that was entered before
        same: bool,
    },
    /// The answer to `Task::Where`
    Placed(Place),
    /// The answer to `Task::Row`, with the horizontal position to keep
    Moved { cursor: usize, x: i32 },
    /// Insert this now, over the text the helper has selected
    Insert(String),
    /// Delete the text the helper has selected
    Delete,
    /// Press this arrow key, so that the application scrolls to its cursor
    Press(Arrow),
    /// Everything has been written
    Done(Place),
    /// The field can't be read or written, and why
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Arrow {
    Left,
    Right,
}

#[derive(Deserialize)]
struct Answer {
    id: Option<u64>,
    loaded: Option<String>,
    entered: Option<String>,
    changed: Option<String>,
    #[serde(default)]
    gone: bool,
    #[serde(default)]
    same: bool,
    #[serde(default)]
    hidden: bool,
    x: Option<i32>,
    #[serde(flatten)]
    place: Place,
    #[serde(default)]
    cursor: usize,
    insert: Option<String>,
    #[serde(default)]
    delete: bool,
    press: Option<Arrow>,
    #[serde(default)]
    done: bool,
    failed: Option<String>,
}

/// A parsed line: an answer with its id, or something the helper reports by
/// itself
#[derive(Debug, PartialEq)]
enum Line {
    Answer(u64, Reply),
    Event(Incoming),
}

/// Parse a line. None if it isn't valid (the text is not logged).
fn parse(line: &[u8]) -> Option<Line> {
    let answer: Answer = serde_json::from_slice(line).ok()?;
    let (cursor, place) = (answer.cursor, answer.place);
    let text = answer.loaded.as_ref().or(answer.entered.as_ref());
    if let Some(text) = text.or(answer.changed.as_ref())
        && !text.is_char_boundary(cursor)
    {
        return None;
    }
    let Some(id) = answer.id else {
        return match answer.changed {
            Some(text) => Some(Line::Event(Incoming::Changed { text, cursor })),
            None => answer.gone.then_some(Line::Event(Incoming::Gone)),
        };
    };
    let reply = if let Some(text) = answer.loaded {
        Reply::Loaded { text, cursor }
    } else if let Some(text) = answer.entered {
        Reply::Entered {
            text,
            cursor,
            place,
            same: answer.same,
        }
    } else if let Some(text) = answer.insert {
        Reply::Insert(text)
    } else if answer.delete {
        Reply::Delete
    } else if let Some(arrow) = answer.press {
        Reply::Press(arrow)
    } else if answer.done {
        Reply::Done(place)
    } else if let Some(x) = answer.x {
        Reply::Moved { cursor, x }
    } else if place.field.is_some() || answer.hidden {
        Reply::Placed(place)
    } else {
        Reply::Failed(answer.failed?)
    };
    Some(Line::Answer(id, reply))
}

/// What the helper is doing
#[derive(Debug, Clone, PartialEq)]
pub enum Task {
    Load,
    /// Write `text`, then turn the IME off if `close`
    Write {
        text: String,
        close: bool,
    },
    /// Start editing in the field itself
    Enter,
    /// Give the field this text, cursor and selection (byte offsets)
    Sync(Content),
    /// Where the field and the character at this offset are
    Where(usize),
    /// The offset `by` rows on screen further, closest to `x`
    Row {
        cursor: usize,
        by: i32,
        x: Option<i32>,
    },
}

/// What a field holds, in byte offsets
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Content {
    pub text: String,
    pub cursor: usize,
    pub select: Option<(usize, usize)>,
}

/// The request in progress and the ones that failed (no I/O)
#[derive(Debug, Default)]
pub struct Requests {
    last_id: u64,
    /// Counts requests and answers, to tell whether a timer is outdated
    step: u64,
    task: Option<Task>,
    /// The last text that couldn't be written
    failed: Option<String>,
}

impl Requests {
    /// Start a task, giving its request
    fn start(&mut self, task: Task) -> String {
        self.last_id += 1;
        self.step += 1;
        let request = match &task {
            Task::Load => json!({"id": self.last_id, "do": "load"}),
            Task::Write { text, .. } => json!({"id": self.last_id, "do": "write", "text": text}),
            Task::Enter => json!({"id": self.last_id, "do": "enter"}),
            Task::Sync(Content {
                text,
                cursor,
                select,
            }) => {
                json!({"id": self.last_id, "do": "sync", "text": text, "cursor": cursor, "select": select})
            }
            Task::Where(cursor) => json!({"id": self.last_id, "do": "where", "cursor": cursor}),
            Task::Row { cursor, by, x } => {
                json!({"id": self.last_id, "do": "row", "cursor": cursor, "by": by, "x": x})
            }
        };
        self.task = Some(task);
        format!("{request}\n")
    }

    /// Accept an answer to the task in progress. The task ends with the
    /// last answer and is returned with it.
    fn accept(&mut self, id: u64, reply: &Reply) -> Option<Task> {
        if id != self.last_id {
            return None;
        }
        self.step += 1;
        match (reply, &self.task) {
            (Reply::Insert(_) | Reply::Delete | Reply::Press(_), task) => task.clone(),
            (Reply::Loaded { .. }, Some(Task::Write { .. })) => None,
            (Reply::Failed(_), Some(Task::Write { text, .. })) => {
                self.failed = Some(text.clone());
                self.task.take()
            }
            _ => self.task.take(),
        }
    }

    /// Whether a request can be made without dropping one that matters
    pub fn is_idle(&self) -> bool {
        matches!(self.task, None | Some(Task::Where(_)))
    }

    pub fn task(&self) -> Option<&Task> {
        self.task.as_ref()
    }

    /// Whether writing exactly this text has just failed
    pub fn has_failed(&self, text: &str) -> bool {
        self.failed.as_deref() == Some(text)
    }

    pub fn step(&self) -> u64 {
        self.step
    }

    /// Turn the IME off after the write in progress, if there is one
    pub fn close_after_write(&mut self) -> bool {
        match &mut self.task {
            Some(Task::Write { close, .. }) => {
                *close = true;
                true
            }
            _ => false,
        }
    }

    /// Forget the field: focus moved or the IME is off. Returns the task
    /// that was in progress.
    pub fn cancel(&mut self) -> Option<Task> {
        self.failed = None;
        self.last_id += 1;
        self.step += 1;
        self.task.take()
    }
}

pub struct FieldHelper {
    /// None: no helper configured
    command: Option<OsString>,
    process: Option<ChildPipes>,
    /// Counts the helpers started, to tell whether an event source is
    /// still the running one's
    generation: u64,
    received: Vec<u8>,
    pub requests: Requests,
    /// The IME was turned off while keys were waiting: that follows them
    pub closing: bool,
}

impl FieldHelper {
    pub fn new(command: Option<OsString>) -> Self {
        Self {
            command: command.filter(|command| !command.is_empty()),
            process: None,
            generation: 0,
            received: Vec::new(),
            requests: Requests::default(),
            closing: false,
        }
    }

    pub fn is_configured(&self) -> bool {
        self.command.is_some()
    }

    pub fn is_running(&self) -> bool {
        self.process.is_some()
    }

    /// Start the helper. The command is split at spaces.
    pub fn spawn(&mut self) -> io::Result<()> {
        let command = self.command.clone().unwrap_or_default();
        let command = command.to_string_lossy();
        let mut words = command.split_whitespace();
        let mut child = Command::new(words.next().unwrap_or_default());
        child.args(words);
        self.received.clear();
        self.process = Some(ChildPipes::spawn_command(child)?);
        self.generation += 1;
        Ok(())
    }

    /// Whether the helper started as number `generation` still runs
    pub fn is_current(&self, generation: u64) -> bool {
        self.is_running() && self.generation == generation
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn read_fd(&self) -> Option<BorrowedFd<'_>> {
        self.process.as_ref().map(ChildPipes::stdout_fd)
    }

    /// Send a request. What the pipe can't take is left for `flush`.
    pub fn request(&mut self, task: Task) -> io::Result<()> {
        let request = self.requests.start(task);
        let Some(process) = self.process.as_mut() else {
            return Err(io::ErrorKind::NotConnected.into());
        };
        process.write(request.as_bytes())
    }

    /// End editing in the field itself, with the cursor put `back` there. The
    /// answer isn't waited for.
    pub fn leave(&mut self, back: Option<usize>) {
        self.requests.cancel();
        let request = json!({"id": self.requests.last_id, "do": "leave", "back": back});
        if let Some(process) = self.process.as_mut()
            && let Err(e) = process.write(format!("{request}\n").as_bytes())
        {
            log::warn!("[FIELD] Write failed: {e}");
        }
    }

    pub fn flush(&mut self) {
        if let Some(process) = self.process.as_mut()
            && process.wants_write()
            && let Err(e) = process.flush()
        {
            log::warn!("[FIELD] Write failed: {e}");
        }
    }

    /// The pipe was full, and the rest of a request is waiting
    pub fn wants_write(&self) -> bool {
        self.process.as_ref().is_some_and(ChildPipes::wants_write)
    }

    /// Read what the helper has sent: answers with the task they belong to
    pub fn read(&mut self) -> (Vec<Incoming>, ReadStatus) {
        let Some(process) = self.process.as_mut() else {
            return (Vec::new(), ReadStatus::Eof);
        };
        let status = process
            .read_available(&mut self.received)
            .unwrap_or_else(|e| {
                log::error!("[FIELD] Read failed: {e}");
                ReadStatus::Eof
            });
        let mut answers = Vec::new();
        while let Some(end) = self.received.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = self.received.drain(..=end).collect();
            match parse(&line) {
                Some(Line::Answer(id, reply)) => {
                    if let Some(task) = self.requests.accept(id, &reply) {
                        answers.push(Incoming::Answer(task, reply));
                    }
                }
                Some(Line::Event(event)) => answers.push(event),
                None => log::warn!("[FIELD] Unreadable answer ({} bytes)", line.len()),
            }
        }
        (answers, status)
    }

    /// Stop the helper: it exited, or it doesn't answer
    pub fn stop(&mut self) {
        self.process = None;
    }

    /// End the task in progress because no answer will come
    pub fn fail(&mut self, why: &str) -> Option<(Task, Reply)> {
        let reply = Reply::Failed(why.into());
        let task = self.requests.accept(self.requests.last_id, &reply)?;
        Some((task, reply))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(text: &str) -> Task {
        Task::Write {
            text: text.into(),
            close: true,
        }
    }

    #[test]
    fn answers_are_parsed() {
        let loaded = r#"{"id": 3, "loaded": "añb", "cursor": 3}"#;
        assert_eq!(
            parse(loaded.as_bytes()),
            Some(Line::Answer(
                3,
                Reply::Loaded {
                    text: "añb".into(),
                    cursor: 3
                }
            ))
        );
        for (line, reply) in [
            (
                r#"{"id": 3, "insert": "x\ny"}"#,
                Reply::Insert("x\ny".into()),
            ),
            (r#"{"id": 3, "delete": true}"#, Reply::Delete),
            (r#"{"id": 3, "press": "left"}"#, Reply::Press(Arrow::Left)),
            (r#"{"id": 3, "done": true}"#, Reply::Done(Place::default())),
            (r#"{"id": 3, "failed": "no"}"#, Reply::Failed("no".into())),
        ] {
            assert_eq!(parse(line.as_bytes()), Some(Line::Answer(3, reply)));
        }
    }

    #[test]
    fn in_place_answers_are_parsed() {
        let place = Place {
            field: Some([1, 2, 3, 4]),
            ..Place::default()
        };
        for (line, reply) in [
            (
                r#"{"id": 3, "entered": "a", "cursor": 1, "same": true, "field": [1, 2, 3, 4]}"#,
                Reply::Entered {
                    text: "a".into(),
                    cursor: 1,
                    place: place.clone(),
                    same: true,
                },
            ),
            (
                r#"{"id": 3, "done": true, "caret": true, "field": [1, 2, 3, 4], "at": null}"#,
                Reply::Done(place.clone()),
            ),
            (
                r#"{"id": 3, "field": [1, 2, 3, 4], "at": null}"#,
                Reply::Placed(place),
            ),
            (
                r#"{"id": 3, "field": null, "at": null, "hidden": true}"#,
                Reply::Placed(Place::default()),
            ),
            (
                r#"{"id": 3, "cursor": 4, "x": 120}"#,
                Reply::Moved { cursor: 4, x: 120 },
            ),
        ] {
            assert_eq!(parse(line.as_bytes()), Some(Line::Answer(3, reply)));
        }
    }

    #[test]
    fn places_are_relative_to_the_window_without_its_shadow() {
        let place = Place {
            field: Some([110, 210, 50, 20]),
            at: Some([115, 212, 8, 16]),
            around: vec![[0, 0, 820, 620], [10, 12, 800, 600], [10, 40, 800, 572]],
        };
        assert_eq!(
            place.in_window((800, 600)),
            (Some([100, 198, 50, 20]), Some([105, 200, 8, 16]))
        );
        let as_is = (place.field, place.at);
        assert_eq!(place.in_window((820, 620)), as_is);
        // Such as while the window changes its size
        assert_eq!(place.in_window((500, 500)), as_is);
    }

    #[test]
    fn events_have_no_id() {
        let changed = Incoming::Changed {
            text: "añ".into(),
            cursor: 3,
        };
        assert_eq!(
            parse(r#"{"changed": "añ", "cursor": 3}"#.as_bytes()),
            Some(Line::Event(changed))
        );
        assert_eq!(
            parse(br#"{"gone": true}"#),
            Some(Line::Event(Incoming::Gone))
        );
        assert_eq!(parse(r#"{"changed": "añ", "cursor": 2}"#.as_bytes()), None);
    }

    #[test]
    fn asking_for_the_place_can_be_interrupted() {
        let mut requests = Requests::default();
        requests.start(Task::Where(0));
        assert!(requests.is_idle());
        let request = requests.start(Task::Sync(Content {
            text: "a".into(),
            cursor: 0,
            select: Some((0, 1)),
        }));
        assert!(!requests.is_idle());
        let request: serde_json::Value = serde_json::from_str(&request).unwrap();
        assert_eq!(
            request,
            json!({"id": 2, "do": "sync", "text": "a", "cursor": 0, "select": [0, 1]})
        );
        assert_eq!(requests.accept(1, &Reply::Placed(Place::default())), None);
    }

    #[test]
    fn bad_answers_are_ignored() {
        for line in [
            "",
            "Traceback",
            r#"{"id": 3}"#,
            r#"{"done": true}"#,
            // Inside a character, and past the end
            r#"{"id": 3, "loaded": "añb", "cursor": 2}"#,
            r#"{"id": 3, "loaded": "a", "cursor": 9}"#,
        ] {
            assert_eq!(parse(line.as_bytes()), None, "{line}");
        }
    }

    #[test]
    fn a_task_ends_with_its_last_answer() {
        let mut requests = Requests::default();
        assert_eq!(requests.start(Task::Load), "{\"do\":\"load\",\"id\":1}\n");
        let loaded = Reply::Loaded {
            text: String::new(),
            cursor: 0,
        };
        assert_eq!(requests.accept(1, &loaded), Some(Task::Load));
        assert_eq!(requests.accept(1, &loaded), None);

        requests.start(write("x"));
        assert_eq!(requests.accept(2, &Reply::Delete), Some(write("x")));
        assert_eq!(
            requests.accept(2, &Reply::Done(Place::default())),
            Some(write("x"))
        );
        assert_eq!(requests.task(), None);
        assert_eq!(requests.accept(2, &Reply::Delete), None);
    }

    #[test]
    fn answers_to_earlier_requests_are_ignored() {
        let mut requests = Requests::default();
        requests.start(Task::Load);
        requests.start(write("x"));
        assert_eq!(requests.accept(1, &Reply::Failed("late".into())), None);
        assert_eq!(requests.task(), Some(&write("x")));
        assert_eq!(requests.cancel(), Some(write("x")));
        assert_eq!(requests.accept(2, &Reply::Insert("x".into())), None);
    }

    #[test]
    fn a_write_can_be_told_to_close() {
        let mut requests = Requests::default();
        assert!(!requests.close_after_write());
        requests.start(Task::Load);
        assert!(!requests.close_after_write());
        requests.start(Task::Write {
            text: "x".into(),
            close: false,
        });
        assert!(requests.close_after_write());
        assert_eq!(
            requests.accept(2, &Reply::Done(Place::default())),
            Some(write("x"))
        );
    }

    #[test]
    fn a_failed_write_is_remembered_until_the_field_is_left() {
        let mut requests = Requests::default();
        requests.start(write("x"));
        requests.accept(1, &Reply::Failed("no".into()));
        assert!(requests.has_failed("x"));
        assert!(!requests.has_failed("y"));
        requests.cancel();
        assert!(!requests.has_failed("x"));
    }

    fn read_all(helper: &mut FieldHelper) -> Vec<Incoming> {
        let mut answers = Vec::new();
        for _ in 0..200 {
            let (new, status) = helper.read();
            answers.extend(new);
            if status == ReadStatus::Eof {
                return answers;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the helper didn't exit");
    }

    #[test]
    fn helper_answers_and_exits() {
        // Answers the first request, then crashes
        let mut helper = FieldHelper::new(Some("head -n1".into()));
        assert!(helper.is_configured() && !helper.is_running());
        helper.spawn().unwrap();
        helper.request(Task::Load).unwrap();
        // An echoed request is no answer
        assert_eq!(read_all(&mut helper), vec![]);
        assert!(helper.is_current(1));
        helper.stop();
        assert!(!helper.is_running() && !helper.is_current(1));
        assert_eq!(
            helper.fail("gone"),
            Some((Task::Load, Reply::Failed("gone".into())))
        );
        assert_eq!(helper.fail("gone"), None);
        assert!(helper.request(Task::Load).is_err());
    }

    #[test]
    fn long_requests_wait_for_the_pipe() {
        let mut helper = FieldHelper::new(Some("wc -c".into()));
        helper.spawn().unwrap();
        let text = "x".repeat(300_000);
        helper.request(Task::Write { text, close: false }).unwrap();
        for _ in 0..200 {
            if !helper.wants_write() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
            helper.flush();
        }
        panic!("the request was not written");
    }

    #[test]
    fn missing_helper_is_an_error() {
        assert!(!FieldHelper::new(None).is_configured());
        assert!(!FieldHelper::new(Some("".into())).is_configured());
        let mut helper = FieldHelper::new(Some("/does/not/exist".into()));
        assert!(helper.spawn().is_err());
    }
}
