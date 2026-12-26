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

#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// The field's text, and the byte offset of the text cursor
    Loaded { text: String, cursor: usize },
    /// Insert this now, over the text the helper has selected
    Insert(String),
    /// Delete the text the helper has selected
    Delete,
    /// Everything has been written
    Done,
    /// The field can't be read or written, and why
    Failed(String),
}

#[derive(Deserialize)]
struct Answer {
    id: u64,
    loaded: Option<String>,
    #[serde(default)]
    cursor: usize,
    insert: Option<String>,
    #[serde(default)]
    delete: bool,
    #[serde(default)]
    done: bool,
    failed: Option<String>,
}

/// Parse a line. None if it isn't an answer (the text is not logged).
fn parse(line: &[u8]) -> Option<(u64, Reply)> {
    let answer: Answer = serde_json::from_slice(line).ok()?;
    let reply = if let Some(text) = answer.loaded {
        if !text.is_char_boundary(answer.cursor) {
            return None;
        }
        Reply::Loaded {
            text,
            cursor: answer.cursor,
        }
    } else if let Some(text) = answer.insert {
        Reply::Insert(text)
    } else if answer.delete {
        Reply::Delete
    } else if answer.done {
        Reply::Done
    } else {
        Reply::Failed(answer.failed?)
    };
    Some((answer.id, reply))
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
            (Reply::Insert(_) | Reply::Delete, task) => task.clone(),
            (Reply::Loaded { .. }, Some(Task::Write { .. })) => None,
            (Reply::Failed(_), Some(Task::Write { text, .. })) => {
                self.failed = Some(text.clone());
                self.task.take()
            }
            _ => self.task.take(),
        }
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
    pub fn read(&mut self) -> (Vec<(Task, Reply)>, ReadStatus) {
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
                Some((id, reply)) => {
                    if let Some(task) = self.requests.accept(id, &reply) {
                        answers.push((task, reply));
                    }
                }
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
            Some((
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
            (r#"{"id": 3, "done": true}"#, Reply::Done),
            (r#"{"id": 3, "failed": "no"}"#, Reply::Failed("no".into())),
        ] {
            assert_eq!(parse(line.as_bytes()), Some((3, reply)));
        }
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
        assert_eq!(requests.accept(2, &Reply::Done), Some(write("x")));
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
        assert_eq!(requests.accept(2, &Reply::Done), Some(write("x")));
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

    fn read_all(helper: &mut FieldHelper) -> Vec<(Task, Reply)> {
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
