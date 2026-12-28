//! Sway's IPC: the key for normal mode, and where the focused window is
//!
//! Sway reports the bindings it runs, so `bindcode 66 nop jacin normal` is
//! enough to hear about a key, without starting a program for each press.
//! `nop jacin toolbar` moves the toolbar.

use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;

use serde_json::Value;

/// The bindings' commands, which do nothing in Sway
const NORMAL_MODE: &str = "nop jacin normal";
const MOVE_TOOLBAR: &str = "nop jacin toolbar";

const MAGIC: &[u8] = b"i3-ipc";
const HEADER: usize = MAGIC.len() + 8;
const SUBSCRIBE: u32 = 2;
const GET_TREE: u32 = 4;
const WORKSPACE_EVENT: u32 = 0x8000_0000;
const WINDOW_EVENT: u32 = 0x8000_0003;
const BINDING_EVENT: u32 = 0x8000_0005;

#[derive(Debug, Clone, PartialEq)]
pub enum FromSway {
    /// The key for normal mode was pressed
    NormalMode,
    /// The key that moves the toolbar was pressed
    MoveToolbar,
    /// A window or workspace was focused, moved, opened, ...
    WindowChanged,
    /// What has the focus (`request_window`)
    Focus(Focus),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Focus {
    Window(Window),
    /// An empty workspace, on the output with this name, or something else
    /// without a place
    Nothing(String),
    /// Something that isn't a window, such as a launcher or what selects a
    /// part of the screen
    Overlay,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Window {
    pub id: i64,
    /// Name of the output it is on, with its size
    pub output: String,
    pub output_size: (i32, i32),
    /// The application's part of the window, without title bar and borders:
    /// x, y, width and height on the output
    pub area: [i32; 4],
    pub xwayland: bool,
}

pub struct Sway {
    stream: UnixStream,
    received: Vec<u8>,
    /// Requests that Sway hasn't answered yet
    pub unanswered: u32,
}

impl Sway {
    pub fn connect() -> io::Result<Self> {
        let path = std::env::var_os("SWAYSOCK")
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "SWAYSOCK is not set"))?;
        let mut sway = Self {
            stream: UnixStream::connect(path)?,
            received: Vec::new(),
            unanswered: 0,
        };
        sway.send(SUBSCRIBE, r#"["binding", "window", "workspace"]"#)?;
        sway.stream.set_nonblocking(true)?;
        Ok(sway)
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }

    /// Ask where the focused window is, answered with `FromSway::Focus`
    pub fn request_window(&mut self) {
        match self.send(GET_TREE, "") {
            Ok(()) => self.unanswered += 1,
            Err(e) => log::warn!("[SWAY] Request failed: {e}"),
        }
    }

    fn send(&mut self, kind: u32, payload: &str) -> io::Result<()> {
        self.stream.write_all(&message(kind, payload))
    }

    /// Read what Sway has sent. An error means that the connection is gone.
    pub fn read(&mut self) -> io::Result<Vec<FromSway>> {
        let mut chunk = [0u8; 64 * 1024];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(n) => self.received.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        let mut messages = Vec::new();
        while let Some((kind, payload)) = take_message(&mut self.received)? {
            if kind == GET_TREE {
                self.unanswered = self.unanswered.saturating_sub(1);
            }
            messages.extend(parse(kind, &payload));
        }
        Ok(messages)
    }
}

fn message(kind: u32, payload: &str) -> Vec<u8> {
    let mut message = MAGIC.to_vec();
    message.extend((payload.len() as u32).to_ne_bytes());
    message.extend(kind.to_ne_bytes());
    message.extend(payload.as_bytes());
    message
}

/// Take the first message, if all of it is there
fn take_message(received: &mut Vec<u8>) -> io::Result<Option<(u32, Vec<u8>)>> {
    if received.len() < HEADER {
        return Ok(None);
    }
    if !received.starts_with(MAGIC) {
        return Err(ErrorKind::InvalidData.into());
    }
    let number = |at: usize| {
        let bytes = [0, 1, 2, 3].map(|i| received[MAGIC.len() + at + i]);
        u32::from_ne_bytes(bytes)
    };
    let (length, kind) = (number(0) as usize, number(4));
    if received.len() < HEADER + length {
        return Ok(None);
    }
    let message: Vec<u8> = received.drain(..HEADER + length).collect();
    Ok(Some((kind, message[HEADER..].to_vec())))
}

fn parse(kind: u32, payload: &[u8]) -> Option<FromSway> {
    match kind {
        WORKSPACE_EVENT => Some(FromSway::WindowChanged),
        WINDOW_EVENT => {
            let event: Value = serde_json::from_slice(payload).ok()?;
            // Some programs change their title all the time
            (event["change"].as_str() != Some("title")).then_some(FromSway::WindowChanged)
        }
        BINDING_EVENT => {
            let event: Value = serde_json::from_slice(payload).ok()?;
            let command = event["binding"]["command"].as_str()?;
            match command.trim() {
                NORMAL_MODE => Some(FromSway::NormalMode),
                MOVE_TOOLBAR => Some(FromSway::MoveToolbar),
                _ => None,
            }
        }
        GET_TREE => {
            let tree: Value = serde_json::from_slice(payload).ok()?;
            Some(FromSway::Focus(focus(&tree)))
        }
        _ => None,
    }
}

fn focused_window(tree: &Value) -> Option<Window> {
    tree["nodes"].as_array()?.iter().find_map(|output| {
        let node = focused(output)?;
        // An empty workspace can have the focus too
        node["pid"].as_i64()?;
        let [x, y, ..] = rect(&node["rect"])?;
        let [inner_x, inner_y, width, height] = rect(&node["window_rect"])?;
        let [output_x, output_y, output_width, output_height] = rect(&output["rect"])?;
        Some(Window {
            id: node["id"].as_i64()?,
            output: output["name"].as_str()?.into(),
            output_size: (output_width, output_height),
            area: [
                x + inner_x - output_x,
                y + inner_y - output_y,
                width,
                height,
            ],
            xwayland: node["shell"].as_str() == Some("xwayland"),
        })
    })
}

fn focus(tree: &Value) -> Focus {
    if let Some(window) = focused_window(tree) {
        return Focus::Window(window);
    }
    let outputs = tree["nodes"].as_array().into_iter().flatten();
    match outputs.into_iter().find(|output| focused(output).is_some()) {
        Some(output) => Focus::Nothing(output["name"].as_str().unwrap_or_default().into()),
        None => Focus::Overlay,
    }
}

fn focused(node: &Value) -> Option<&Value> {
    if node["focused"].as_bool() == Some(true) {
        return Some(node);
    }
    ["nodes", "floating_nodes"]
        .iter()
        .filter_map(|children| node[children].as_array())
        .flatten()
        .find_map(focused)
}

fn rect(value: &Value) -> Option<[i32; 4]> {
    let number = |key: &str| value[key].as_i64().map(|n| n as i32);
    Some([
        number("x")?,
        number("y")?,
        number("width")?,
        number("height")?,
    ])
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn messages_arrive_in_pieces() {
        let whole = [message(3, "ab"), message(4, "")].concat();
        let mut received = whole[..HEADER + 1].to_vec();
        assert_eq!(take_message(&mut received).unwrap(), None);
        received.extend(&whole[HEADER + 1..]);
        assert_eq!(
            take_message(&mut received).unwrap(),
            Some((3, b"ab".to_vec()))
        );
        assert_eq!(take_message(&mut received).unwrap(), Some((4, vec![])));
        assert_eq!(take_message(&mut received).unwrap(), None);
        assert!(take_message(&mut b"something else".to_vec()).is_err());
    }

    #[test]
    fn only_our_binding_counts() {
        let event = |command: &str| {
            let event = json!({"change": "run", "binding": {"command": command}});
            parse(BINDING_EVENT, event.to_string().as_bytes())
        };
        assert_eq!(event("nop jacin normal"), Some(FromSway::NormalMode));
        assert_eq!(event("nop jacin toolbar"), Some(FromSway::MoveToolbar));
        assert_eq!(event("exec foot"), None);
    }

    #[test]
    fn a_new_title_doesnt_count() {
        let event = |change: &str| {
            let event = json!({"change": change, "container": {}});
            parse(WINDOW_EVENT, event.to_string().as_bytes())
        };
        assert_eq!(event("focus"), Some(FromSway::WindowChanged));
        assert_eq!(event("title"), None);
    }

    fn tree(focused: Value) -> Value {
        json!({"nodes": [
            {"name": "A", "rect": {"x": 0, "y": 0, "width": 800, "height": 600}, "nodes": []},
            {
                "name": "B",
                "rect": {"x": 800, "y": 0, "width": 1920, "height": 1080},
                "nodes": [{"nodes": [], "floating_nodes": [focused]}],
            },
        ]})
    }

    #[test]
    fn focused_window_is_placed_on_its_output() {
        let window = json!({
            "id": 5, "pid": 9, "focused": true, "shell": "xdg_shell",
            "rect": {"x": 900, "y": 50, "width": 500, "height": 400},
            "window_rect": {"x": 2, "y": 27, "width": 496, "height": 371},
        });
        let expected = Window {
            id: 5,
            output: "B".into(),
            output_size: (1920, 1080),
            area: [102, 77, 496, 371],
            xwayland: false,
        };
        assert_eq!(focused_window(&tree(window)), Some(expected));
    }

    #[test]
    fn an_empty_workspace_isnt_a_window() {
        let focus = |focused: bool| focus(&tree(json!({"id": 5, "focused": focused})));
        assert_eq!(focus(true), Focus::Nothing("B".into()));
        // Sway shows no focus at all while an overlay has the keyboard
        assert_eq!(focus(false), Focus::Overlay);
    }
}
