//! Reading and setting Neovim's text and cursor, to edit in the text field
//! itself
//!
//! Rows are 0-based and columns are bytes, as in Neovim's API. The rest of
//! jacin uses byte offsets in the text, with lines joined by `\n`.

use rmpv::Value;

use super::mode::Mode;
use super::protocol::{Edited, Enter};

/// `last` is the length of the character at the end of a selection
const GET_STATE: &str = r#"
local buffer = ...
local lines = vim.api.nvim_buf_get_lines(buffer, 0, -1, false)
local here = vim.api.nvim_get_current_buf() == buffer
local at = here and vim.api.nvim_win_get_cursor(0) or { 1, 0 }
local row, col = at[1] - 1, at[2]
local from = vim.fn.getpos('v')
local from_row, from_col = from[2] - 1, math.min(from[3] - 1, #(lines[from[2]] or ''))
local last_row, last_col = row, col
if from_row > row or (from_row == row and from_col > col) then
  last_row, last_col = from_row, from_col
end
local last = #vim.fn.strcharpart((lines[last_row + 1] or ''):sub(last_col + 1), 0, 1, true)
return {
  lines, vim.api.nvim_get_mode().mode, row, col, from_row, from_col, last,
  vim.fn.strcharlen(lines[row + 1]:sub(1, col)) + 1,
  vim.fn.reg_recording(), here, vim.fn.undotree().seq_cur,
}
"#;

const SET_FIELD: &str = r#"
local buffer, lines, row, col, fresh, back, undo = ...
if undo then
  pcall(vim.cmd, 'silent undo ' .. undo)
end
local old = vim.api.nvim_buf_get_lines(buffer, 0, -1, false)
if fresh then
  -- A change without undo levels also removes the history
  vim.cmd('setlocal undolevels=-1')
  vim.api.nvim_buf_set_lines(buffer, 0, -1, false, lines)
  vim.cmd('setlocal undolevels=-123456')
else
  local first, last, most = 0, 0, math.min(#old, #lines)
  while first < most and old[first + 1] == lines[first + 1] do
    first = first + 1
  end
  while last < most - first and old[#old - last] == lines[#lines - last] do
    last = last + 1
  end
  if first + last < math.max(#old, #lines) then
    local new = vim.list_slice(lines, first + 1, #lines - last)
    vim.api.nvim_buf_set_lines(buffer, first, #old - last, false, new)
  end
end
if back then
  col = col - #vim.fn.matchstr(lines[row + 1]:sub(1, col), '.$')
end
vim.api.nvim_win_set_cursor(0, { row + 1, col })
"#;

pub fn get_state(buffer: Value) -> Vec<Value> {
    vec![GET_STATE.into(), Value::Array(vec![buffer])]
}

pub fn set_field(buffer: Value, enter: &Enter) -> Vec<Value> {
    let lines: Vec<Value> = enter.text.split('\n').map(Value::from).collect();
    let head = &enter.text[..enter.cursor];
    let row = head.matches('\n').count();
    let col = head.len() - head.rfind('\n').map_or(0, |i| i + 1);
    let undo = match enter.undo {
        Some(undo) => undo.into(),
        None => false.into(),
    };
    let args = vec![
        buffer,
        Value::Array(lines),
        row.into(),
        col.into(),
        enter.fresh.into(),
        enter.from_insert.into(),
        undo,
    ];
    vec![SET_FIELD.into(), Value::Array(args)]
}

pub fn parse_state(value: &Value) -> Option<Edited> {
    let [
        lines,
        mode,
        row,
        col,
        from_row,
        from_col,
        last,
        column,
        recording,
        here,
        undo,
    ] = value.as_array()?.as_slice()
    else {
        return None;
    };
    let lines: Option<Vec<&str>> = lines.as_array()?.iter().map(Value::as_str).collect();
    let lines = lines?;
    let number = |value: &Value| value.as_u64().map(|n| n as usize);
    let offset = |row: usize, col: usize| {
        let before: usize = lines.iter().take(row).map(|line| line.len() + 1).sum();
        before + col.min(lines.get(row).map_or(0, |line| line.len()))
    };
    let (row, col) = (number(row)?, number(col)?);
    let (from_row, from_col) = (number(from_row)?, number(from_col)?);
    let text = lines.join("\n");
    let short_mode = mode.as_str()?;
    let mode = Mode::from_get_mode(short_mode);
    let (cursor, from) = (offset(row, col), offset(from_row, from_col));
    let select = (mode == Mode::Visual).then(|| {
        if short_mode.starts_with(['V', 'S']) {
            let last = row.max(from_row);
            (offset(row.min(from_row), 0), offset(last, usize::MAX))
        } else {
            // An empty rest of the line: the line break is selected
            let length = number(last).unwrap_or(0).max(1);
            let end = cursor.max(from) + length;
            (cursor.min(from), end.min(text.len()))
        }
    });
    Some(Edited {
        cursor,
        select,
        mode,
        label: label(short_mode).into(),
        line: row + 1,
        column: number(column)?,
        recording: recording.as_str()?.into(),
        elsewhere: !here.as_bool()?,
        undo: undo.as_u64()?,
        entered: false,
        text,
    })
}

/// The mode as Neovim writes it below the text
fn label(mode: &str) -> &'static str {
    match mode.chars().next() {
        Some('v') => "VISUAL",
        Some('V') => "V-LINE",
        Some('\x16') => "V-BLOCK",
        Some('s') => "SELECT",
        Some('S') => "S-LINE",
        Some('\x13') => "S-BLOCK",
        Some('i') => "INSERT",
        Some('R') => "REPLACE",
        _ => "NORMAL",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(lines: &[&str], mode: &str, at: [u64; 2], from: [u64; 2], last: u64) -> Edited {
        let lines = lines.iter().map(|&line| Value::from(line)).collect();
        let value = Value::Array(vec![
            Value::Array(lines),
            mode.into(),
            at[0].into(),
            at[1].into(),
            from[0].into(),
            from[1].into(),
            last.into(),
            1.into(),
            "".into(),
            true.into(),
            4.into(),
        ]);
        parse_state(&value).unwrap()
    }

    #[test]
    fn cursor_is_an_offset_in_the_text() {
        let state = state(&["añ", "", "b"], "n", [2, 0], [2, 0], 1);
        assert_eq!((state.text.as_str(), state.cursor), ("añ\n\nb", 5));
        assert_eq!((state.select, state.undo, state.line), (None, 4, 3));
    }

    #[test]
    fn selection_includes_its_last_character() {
        // Forwards and backwards
        assert_eq!(state(&["añb"], "v", [0, 1], [0, 0], 2).select, Some((0, 3)));
        assert_eq!(state(&["añb"], "v", [0, 0], [0, 1], 2).select, Some((0, 3)));
        // The line break, and the end of the text
        assert_eq!(
            state(&["a", "b"], "v", [0, 1], [0, 0], 0).select,
            Some((0, 2))
        );
        assert_eq!(state(&[""], "v", [0, 0], [0, 0], 0).select, Some((0, 0)));
    }

    #[test]
    fn whole_lines_are_selected() {
        let state = state(&["ab", "cd", "ef"], "V", [0, 1], [1, 0], 1);
        assert_eq!(
            (state.select, state.label.as_str()),
            (Some((0, 5)), "V-LINE")
        );
    }

    #[test]
    fn field_text_is_split_into_lines() {
        let enter = Enter {
            text: "añ\nbc".into(),
            cursor: 5,
            ..Enter::default()
        };
        let args = set_field(0.into(), &enter);
        let args = args[1].as_array().unwrap();
        assert_eq!(args[1].as_array().unwrap().len(), 2);
        assert_eq!((args[2].as_u64(), args[3].as_u64()), (Some(1), Some(1)));
    }
}
