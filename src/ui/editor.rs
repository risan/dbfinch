//! The SQL editor: line numbers, current line, syntax colors from the
//! sqlparser tokenizer, run shortcuts, autocomplete and marked matches.

use std::collections::HashMap;
use std::sync::Arc;

use egui::text::{CCursor, CCursorRange, CharIndex, LayoutJob, TextFormat};
use egui::{Color32, Key, KeyboardShortcut, Modifiers, Rect, Stroke, Ui, Vec2, pos2};
use sqlparser::tokenizer::{Token, Tokenizer, Whitespace};

use crate::config::Engine;
use crate::find::Match;
use crate::guard;
use crate::sqltext::{self, char_to_byte};
use crate::theme::{self, Palette};

/// Words colored as keywords and offered by autocomplete.
pub const KEYWORDS: &[&str] = &[
    "ADD",
    "ALL",
    "ALTER",
    "ANALYZE",
    "AND",
    "AS",
    "ASC",
    "AVG",
    "BEGIN",
    "BETWEEN",
    "BIGINT",
    "BIT",
    "BOOLEAN",
    "BY",
    "CASCADE",
    "CASE",
    "CAST",
    "CHAR",
    "CHECK",
    "COALESCE",
    "COLUMN",
    "COMMIT",
    "CONSTRAINT",
    "COUNT",
    "CREATE",
    "CROSS",
    "CURRENT_DATE",
    "CURRENT_TIMESTAMP",
    "DATABASE",
    "DATE",
    "DATETIME",
    "DATETIME2",
    "DECIMAL",
    "DECLARE",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DROP",
    "ELSE",
    "END",
    "EXCEPT",
    "EXEC",
    "EXECUTE",
    "EXISTS",
    "EXPLAIN",
    "FALSE",
    "FETCH",
    "FLOAT",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "FUNCTION",
    "GO",
    "GRANT",
    "GROUP",
    "HAVING",
    "IF",
    "ILIKE",
    "IN",
    "INDEX",
    "INNER",
    "INSERT",
    "INT",
    "INTEGER",
    "INTERSECT",
    "INTERVAL",
    "INTO",
    "IS",
    "ISNULL",
    "JOIN",
    "KEY",
    "LEFT",
    "LIKE",
    "LIMIT",
    "MAX",
    "MERGE",
    "MIN",
    "NEXT",
    "NOLOCK",
    "NOT",
    "NULL",
    "NULLIF",
    "NUMERIC",
    "NVARCHAR",
    "OFFSET",
    "ON",
    "ONLY",
    "OR",
    "ORDER",
    "OUTER",
    "OUTPUT",
    "OVER",
    "PARTITION",
    "PRIMARY",
    "PROCEDURE",
    "REAL",
    "REFERENCES",
    "RETURN",
    "RETURNING",
    "RETURNS",
    "REVOKE",
    "RIGHT",
    "ROLLBACK",
    "ROW",
    "ROWS",
    "SCHEMA",
    "SELECT",
    "SET",
    "SHOW",
    "SMALLINT",
    "SUM",
    "TABLE",
    "TEXT",
    "THEN",
    "TIME",
    "TIMESTAMP",
    "TOP",
    "TRANSACTION",
    "TRIGGER",
    "TRUE",
    "TRUNCATE",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USE",
    "USING",
    "VALUES",
    "VARCHAR",
    "VIEW",
    "WHEN",
    "WHERE",
    "WHILE",
    "WITH",
];

/// Names from the schema cache, for autocomplete.
#[derive(Default, Clone)]
pub struct CompletionSource {
    pub schemas: Vec<String>,
    /// (schema, table)
    pub tables: Vec<(String, String)>,
    /// lowercased table name → columns
    pub columns: HashMap<String, Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunRequest {
    /// The selection, or the statement under the cursor.
    Current,
    /// The whole tab.
    All,
}

struct Completion {
    items: Vec<String>,
    selected: usize,
    /// Char range of the word being completed.
    start: usize,
    end: usize,
}

pub struct EditorState {
    pub text: String,
    /// 1-based line to underline (a server error).
    pub error_line: Option<u32>,
    /// Char indexes of the selection; equal when nothing is selected.
    pub cursor: (usize, usize),
    completion: Option<Completion>,
    /// The colored text of the last layout, and whether it was for a dark theme.
    layout_cache: Option<(bool, Arc<LayoutJob>)>,
    pub focus_next_frame: bool,
    /// The selection, while it is the one that the find bar made.
    found: Option<(usize, usize)>,
    /// Scroll to the selection in the next frame. egui does this only for its own moves.
    reveal: bool,
    /// Whether the number of undo steps was adjusted to the size of the text.
    undo_ready: bool,
    /// The text was replaced from outside since the last frame.
    replaced: bool,
}

/// A larger text has no colors, because typing would get slow. Every undo step is a
/// copy of the text, so it also gets fewer than egui's 100.
pub const LARGE_TEXT: usize = 500_000;
const LARGE_TEXT_UNDOS: usize = 20;
const UNDO_BYTES: usize = 40 * 1024 * 1024;

impl EditorState {
    pub fn new(text: String) -> Self {
        Self {
            text,
            error_line: None,
            cursor: (0, 0),
            completion: None,
            layout_cache: None,
            focus_next_frame: true,
            found: None,
            reveal: false,
            undo_ready: false,
            replaced: false,
        }
    }

    pub fn set_text(&mut self, text: String) {
        *self = Self {
            focus_next_frame: false,
            ..Self::new(text)
        };
    }

    /// Byte range of the selection, or `None` when nothing is selected.
    pub fn selection_bytes(&self) -> Option<std::ops::Range<usize>> {
        let (a, b) = self.cursor;

        if a == b {
            return None;
        }

        let (start, end) = (a.min(b), a.max(b));
        Some(char_to_byte(&self.text, start)..char_to_byte(&self.text, end))
    }

    pub fn cursor_byte(&self) -> usize {
        char_to_byte(&self.text, self.cursor.0)
    }

    /// Treats the selection as a match of the find bar. False if it was one already.
    pub fn mark_found(&mut self) -> bool {
        self.found.replace(self.cursor) != Some(self.cursor)
    }

    pub fn forget_found(&mut self) {
        self.found = None;
    }

    /// Byte range to run: the selection, or the statement under the cursor. A match
    /// of the find bar only marks a place, so its whole statement runs.
    pub fn run_range(&self, engine: Engine) -> Option<std::ops::Range<usize>> {
        if self.found == Some(self.cursor) {
            // Its end can touch the next statement.
            let start = char_to_byte(&self.text, self.cursor.0.min(self.cursor.1));
            return sqltext::statement_at(engine, &self.text, start);
        }

        self.selection_bytes()
            .or_else(|| sqltext::statement_at(engine, &self.text, self.cursor_byte()))
    }

    pub fn completion_open(&self) -> bool {
        self.completion.is_some()
    }
}

/// What the find bar marks in the text.
#[derive(Clone, Copy, Default)]
pub struct Marks<'a> {
    pub found: &'a [Match],
    /// Index of the match that is selected.
    pub current: Option<usize>,
}

pub struct EditorOutput {
    pub run: Option<RunRequest>,
    pub changed: bool,
}

pub fn show(
    ui: &mut Ui,
    id: egui::Id,
    state: &mut EditorState,
    palette: &Palette,
    engine: Engine,
    source: &CompletionSource,
    marks: Marks<'_>,
) -> EditorOutput {
    let mut run = None;

    if !state.undo_ready {
        limit_undo(ui.ctx(), id, state);
    }

    // Run shortcuts win over the text box's own keys.
    ui.input_mut(|i| {
        if i.consume_shortcut(&KeyboardShortcut::new(
            Modifiers::COMMAND | Modifiers::SHIFT,
            Key::Enter,
        )) {
            run = Some(RunRequest::All);
        } else if i.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::Enter)) {
            run = Some(RunRequest::Current);
        }
    });

    let has_focus = ui.memory(|m| m.has_focus(id));
    let mut accept = None;
    let mut force_complete = false;

    if has_focus {
        ui.input_mut(|i| {
            if i.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::Space)) {
                force_complete = true;
            }

            if let Some(completion) = state.completion.as_mut() {
                if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                    completion.selected = (completion.selected + 1).min(completion.items.len().saturating_sub(1));
                }

                if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                    completion.selected = completion.selected.saturating_sub(1);
                }

                if i.consume_key(Modifiers::NONE, Key::Tab) || i.consume_key(Modifiers::NONE, Key::Enter) {
                    accept = Some(completion.selected);
                }

                if i.consume_key(Modifiers::NONE, Key::Escape) {
                    state.completion = None;
                }
            }
        });
    }

    let comment =
        has_focus && ui.input_mut(|i| i.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::Slash)));

    if comment {
        let cursor = toggle_comment(&mut state.text, state.cursor);
        set_cursor(ui.ctx(), id, state, cursor);
    }

    let mut changed = comment;
    changed |= accept.is_some_and(|index| accept_completion(ui.ctx(), id, state, index));

    let gutter_width = gutter_width(&state.text);
    let font = theme::mono();
    let line_height = ui.fonts_mut(|f| f.row_height(&font)).ceil();
    let dark = palette.dark;
    let palette_copy = *palette;

    let scroll = egui::ScrollArea::both()
        .id_salt(id.with("scroll"))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let background = ui.painter().add(egui::Shape::Noop);
            let marked = ui.painter().add(egui::Shape::Noop);
            let job_cache = &mut state.layout_cache;
            let mut layouter = |ui: &Ui, text: &dyn egui::TextBuffer, _wrap: f32| {
                let text = text.as_str();
                let job = match job_cache {
                    Some((d, job)) if *d == dark && job.text == text => job.clone(),
                    _ => {
                        let job = Arc::new(highlight(text, engine, &palette_copy));
                        *job_cache = Some((dark, job.clone()));
                        job
                    }
                };
                // egui's galley cache takes the job by value.
                ui.fonts_mut(|f| f.layout_job((*job).clone()))
            };

            let output = egui::TextEdit::multiline(&mut state.text)
                .id(id)
                .code_editor()
                // Esc closes the list or the find bar, and typing goes on.
                .event_filter(egui::EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                })
                .frame(egui::Frame::NONE.inner_margin(egui::Margin {
                    left: (gutter_width + 10.0) as i8,
                    right: 8,
                    top: 6,
                    bottom: 6,
                }))
                .desired_width(f32::INFINITY)
                .min_size(ui.available_size())
                .layouter(&mut layouter)
                .show(ui);

            changed |= output.response.changed();

            if state.focus_next_frame {
                output.response.request_focus();
                state.focus_next_frame = false;
            }

            if let Some(range) = output.cursor_range {
                state.cursor = (range.primary.index.0, range.secondary.index.0);
            }

            // The same words selected by hand later are a selection like any other.
            let select_all = has_focus && ui.input(|i| i.modifiers.command && i.key_pressed(Key::A));

            if changed || select_all || state.found != Some(state.cursor) {
                state.found = None;
            }

            if std::mem::take(&mut state.reveal) {
                reveal_selection(ui, &output, state.cursor, gutter_width, line_height);
            }

            paint_marks(ui, &output, marks, palette, marked);
            paint_decorations(ui, &output, state, palette, background, gutter_width, line_height);

            if output.response.has_focus() {
                update_completion(state, source, engine, changed, force_complete);
            } else if !has_focus {
                state.completion = None;
            }

            // A click on the list lands here; it also takes focus from the text.
            let completion = state.completion.as_ref()?;
            let cursor_rect = output.galley.pos_from_cursor(CCursor::new(completion.start));
            let anchor = output.galley_pos + cursor_rect.left_bottom().to_vec2() + Vec2::new(0.0, 2.0);
            draw_completion(ui, id, completion, anchor, palette)
        });

    if let Some(index) = scroll.inner {
        changed |= accept_completion(ui.ctx(), id, state, index);
    }

    EditorOutput {
        run,
        changed: changed | std::mem::take(&mut state.replaced),
    }
}

fn limit_undo(ctx: &egui::Context, id: egui::Id, state: &mut EditorState) {
    state.undo_ready = true;

    if state.text.len() > LARGE_TEXT {
        let mut edit_state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
        edit_state.set_undoer(egui::util::undoer::Undoer::with_settings(
            egui::util::undoer::Settings {
                max_undos: (UNDO_BYTES / state.text.len()).min(LARGE_TEXT_UNDOS),
                ..Default::default()
            },
        ));
        edit_state.store(ctx, id);
    }
}

/// Scrolls to the whole selection, clear of the line numbers.
fn reveal_selection(
    ui: &Ui,
    output: &egui::text_edit::TextEditOutput,
    cursor: (usize, usize),
    gutter_width: f32,
    line_height: f32,
) {
    let at = |index| output.galley.pos_from_cursor(CCursor::new(index));
    let mut rect = at(cursor.0).union(at(cursor.1)).translate(output.galley_pos.to_vec2());
    rect.min.x -= gutter_width + 12.0;
    rect.max.x += 24.0;
    // Some lines around it, so that it does not stick to an edge.
    rect = rect.expand2(Vec2::new(0.0, line_height));
    ui.scroll_to_rect(rect, None);
}

/// Marks the matches in the visible rows, under the text.
fn paint_marks(
    ui: &Ui,
    output: &egui::text_edit::TextEditOutput,
    marks: Marks<'_>,
    palette: &Palette,
    placeholder: egui::layers::ShapeIdx,
) {
    if marks.found.is_empty() {
        return;
    }

    let clip = ui.clip_rect();
    let mut shapes = Vec::new();

    // Rows first: right after typing, a match can be past the end of the text.
    for (line, row) in output.galley.rows.iter().enumerate() {
        let area = row.rect().translate(output.galley_pos.to_vec2());

        if area.bottom() < clip.top() {
            continue;
        }

        if area.top() > clip.bottom() {
            break;
        }

        let first = marks.found.partition_point(|m| m.line < line);

        for (index, found) in marks.found.iter().enumerate().skip(first) {
            if found.line != line {
                break;
            }

            let left = area.left() + row.x_offset(CharIndex(found.column));
            let right = area.left() + row.x_offset(CharIndex(found.column + found.chars.len()));

            if right < clip.left() || left > clip.right() {
                continue;
            }

            let rect = Rect::from_min_max(pos2(left, area.top()), pos2(right, area.bottom()));
            shapes.push(egui::Shape::rect_filled(rect, 2.0, palette.find_match));

            if marks.current == Some(index) {
                shapes.push(egui::Shape::rect_stroke(
                    rect,
                    2.0,
                    Stroke::new(1.0, palette.find_current),
                    egui::StrokeKind::Outside,
                ));
            }
        }
    }

    ui.painter().set(placeholder, egui::Shape::Vec(shapes));
}

fn gutter_width(text: &str) -> f32 {
    let lines = text.bytes().filter(|b| *b == b'\n').count() + 1;
    let digits = lines.to_string().len().max(2) as f32;
    digits * 8.0 + 12.0
}

fn paint_decorations(
    ui: &mut Ui,
    output: &egui::text_edit::TextEditOutput,
    state: &EditorState,
    palette: &Palette,
    background: egui::layers::ShapeIdx,
    gutter_width: f32,
    line_height: f32,
) {
    let galley = &output.galley;
    let origin = output.galley_pos;
    let clip = ui.clip_rect();
    let full = output.response.rect;
    let cursor_line = state.text.chars().take(state.cursor.0).filter(|c| *c == '\n').count();

    // Current line, painted under the text.
    if output.response.has_focus() {
        let cursor_rect = galley.pos_from_cursor(CCursor::new(state.cursor.0));
        let y = origin.y + cursor_rect.top();
        let rect = Rect::from_min_max(
            pos2(full.left(), y),
            pos2(full.right().max(clip.right()), y + line_height),
        );
        ui.painter()
            .set(background, egui::Shape::rect_filled(rect, 0.0, palette.current_line));
    }

    // Error line: a red underline across the line.
    if let Some(line) = state.error_line
        && let Some(row) = galley.rows.get((line as usize).saturating_sub(1))
    {
        let y = origin.y + row.rect().bottom() - 1.0;
        let right = (origin.x + row.rect().right()).max(origin.x + 40.0);
        let stroke = Stroke::new(1.5, palette.error);
        let mut x = origin.x;
        let mut up = true;

        while x < right {
            let next = (x + 3.0).min(right);
            let (y0, y1) = if up { (y, y - 2.0) } else { (y - 2.0, y) };
            ui.painter().line_segment([pos2(x, y0), pos2(next, y1)], stroke);
            x = next;
            up = !up;
        }
    }

    // Sticky gutter with line numbers, on top of anything scrolled under it.
    let gutter = Rect::from_min_max(
        pos2(clip.left(), clip.top()),
        pos2(clip.left() + gutter_width, clip.bottom()),
    );
    let painter = ui.painter();
    painter.rect_filled(gutter, 0.0, palette.surface);
    painter.vline(gutter.right(), gutter.y_range(), Stroke::new(1.0, palette.border));

    let font = theme::mono();

    for (index, row) in galley.rows.iter().enumerate() {
        let y = origin.y + row.rect().top();

        if y + line_height < clip.top() || y > clip.bottom() {
            continue;
        }

        let color = if index == cursor_line {
            palette.text_muted
        } else {
            palette.text_faint
        };
        let color = if state.error_line == Some(index as u32 + 1) {
            palette.error
        } else {
            color
        };
        painter.text(
            pos2(gutter.right() - 6.0, y),
            egui::Align2::RIGHT_TOP,
            (index + 1).to_string(),
            font.clone(),
            color,
        );
    }
}

/// Colors text with the sqlparser tokenizer.
pub fn highlight(text: &str, engine: Engine, palette: &Palette) -> LayoutJob {
    if text.len() > LARGE_TEXT {
        return LayoutJob::simple(text.to_owned(), theme::mono(), palette.text, f32::INFINITY);
    }

    let mut job = LayoutJob {
        wrap: egui::text::TextWrapping::no_max_width(),
        ..Default::default()
    };
    let font = theme::mono();
    let format = |color: Color32| TextFormat::simple(font.clone(), color);
    let dialect = guard::dialect(engine);

    let (tokens, rest_from) = match Tokenizer::new(dialect.as_ref(), text).tokenize_with_location() {
        Ok(tokens) => (tokens, text.len()),
        Err(error) => {
            // Half-typed text: color up to the problem, the rest as a string.
            let cut = location_to_byte(text, error.location.line, error.location.column);
            let prefix = &text[..cut];
            match Tokenizer::new(dialect.as_ref(), prefix).tokenize_with_location() {
                Ok(tokens) => (tokens, cut),
                Err(_) => (Vec::new(), 0),
            }
        }
    };

    let mut starts = Vec::with_capacity(tokens.len() + 1);
    let mut position = Position::new(text);

    for token in &tokens {
        starts.push(position.advance_to(token.span.start.line, token.span.start.column));
    }

    starts.push(rest_from);

    let mut covered = 0;

    for (index, token) in tokens.iter().enumerate() {
        let start = starts[index].max(covered);
        let end = starts[index + 1].max(start).min(text.len());

        if start >= end {
            continue;
        }

        let color = match &token.token {
            Token::Word(word) if word.quote_style.is_none() && is_keyword(&word.value) => palette.syntax_keyword,
            Token::Word(_) => palette.syntax_name,
            Token::Number(_, _) => palette.syntax_number,
            Token::SingleQuotedString(_)
            | Token::DoubleQuotedString(_)
            | Token::NationalStringLiteral(_)
            | Token::EscapedStringLiteral(_)
            | Token::DollarQuotedString(_)
            | Token::HexStringLiteral(_)
            | Token::SingleQuotedByteStringLiteral(_)
            | Token::DoubleQuotedByteStringLiteral(_) => palette.syntax_string,
            Token::Whitespace(Whitespace::SingleLineComment { .. } | Whitespace::MultiLineComment(_)) => {
                palette.syntax_comment
            }
            // Plain space shows no color: join it to the section before.
            Token::Whitespace(_) => job.sections.last().map_or(palette.text, |s| s.format.color),
            Token::Placeholder(_) => palette.syntax_number,
            _ => palette.syntax_operator,
        };

        push_section(&mut job, &text[start..end], format(color));
        covered = end;
    }

    if covered < text.len() {
        let rest = &text[covered..];
        let color = if rest.trim_start().starts_with("/*") || rest.trim_start().starts_with("--") {
            palette.syntax_comment
        } else if rest.is_empty() || covered == 0 && tokens.is_empty() && rest_from == 0 {
            palette.text
        } else {
            palette.syntax_string
        };
        push_section(&mut job, rest, format(color));
    }

    if text.is_empty() {
        job.append("", 0.0, format(palette.text));
    }

    job
}

/// Appends text, joining it to the last section when the format matches.
fn push_section(job: &mut LayoutJob, text: &str, format: TextFormat) {
    if let Some(last) = job.sections.last_mut()
        && last.format == format
    {
        job.text.push_str(text);
        last.byte_range.end = egui::text::ByteIndex(job.text.len());
        return;
    }

    job.append(text, 0.0, format);
}

fn is_keyword(word: &str) -> bool {
    let mut buffer = [0u8; 24];

    if word.len() > buffer.len() || !word.is_ascii() {
        return false;
    }

    let upper = &mut buffer[..word.len()];
    upper.copy_from_slice(word.as_bytes());
    upper.make_ascii_uppercase();
    std::str::from_utf8(upper).is_ok_and(|upper| KEYWORDS.binary_search(&upper).is_ok())
}

/// Turns the tokenizer's (line, char column) positions into byte offsets.
/// Tokens come in order, so one forward walk covers the whole text.
struct Position<'a> {
    text: &'a str,
    byte: usize,
    line: u64,
    column: u64,
}

impl<'a> Position<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            byte: 0,
            line: 1,
            column: 1,
        }
    }

    fn advance_to(&mut self, line: u64, column: u64) -> usize {
        while self.line < line {
            match self.text[self.byte..].find('\n') {
                Some(offset) => {
                    self.byte += offset + 1;
                    self.line += 1;
                    self.column = 1;
                }
                None => {
                    self.byte = self.text.len();
                    return self.byte;
                }
            }
        }

        if self.line == line {
            for c in self.text[self.byte..].chars() {
                if self.column >= column || c == '\n' {
                    break;
                }

                self.byte += c.len_utf8();
                self.column += 1;
            }
        }

        self.byte
    }
}

fn location_to_byte(text: &str, line: u64, column: u64) -> usize {
    Position::new(text).advance_to(line, column)
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '@' || c == '#'
}

/// Finds the word before the cursor (a char index): its start as a char
/// index, the word, and the name before a `.`, if any.
fn word_before(text: &str, cursor: usize) -> (usize, String, Option<String>) {
    let head = &text[..char_to_byte(text, cursor)];
    let word_len: usize = head
        .chars()
        .rev()
        .take_while(|c| is_word_char(*c))
        .map(char::len_utf8)
        .sum();
    let word_start = head.len() - word_len;
    let prefix = head[word_start..].to_owned();
    let start = head[..word_start].chars().count();
    let mut qualifier = None;

    if let Some(before) = head[..word_start].strip_suffix('.') {
        let quoted = |c: char| is_word_char(c) || matches!(c, '[' | ']' | '"' | '`');
        let name_len: usize = before
            .chars()
            .rev()
            .take_while(|c| quoted(*c))
            .map(char::len_utf8)
            .sum();
        let name = before[before.len() - name_len..].trim_matches(|c| matches!(c, '[' | ']' | '"' | '`'));

        if !name.is_empty() {
            qualifier = Some(name.to_owned());
        }
    }

    (start, prefix, qualifier)
}

fn update_completion(state: &mut EditorState, source: &CompletionSource, engine: Engine, changed: bool, force: bool) {
    let (cursor, other) = state.cursor;

    if cursor != other {
        state.completion = None;
        return;
    }

    if !changed && !force {
        // Cursor moved without typing: close if it left the word.
        if let Some(completion) = &state.completion
            && (cursor < completion.start || cursor > completion.end + 1)
        {
            state.completion = None;
        }

        return;
    }

    if sqltext::in_quote_or_comment(engine, &state.text, char_to_byte(&state.text, cursor)) {
        state.completion = None;
        return;
    }

    let (start, prefix, qualifier) = word_before(&state.text, cursor);

    if !force && qualifier.is_none() && prefix.chars().count() < 2 {
        state.completion = None;
        return;
    }

    let items = candidates(source, &prefix, qualifier.as_deref(), &state.text);

    if items.is_empty() || (items.len() == 1 && items[0].eq_ignore_ascii_case(&prefix)) {
        state.completion = None;
        return;
    }

    let selected = state
        .completion
        .as_ref()
        .and_then(|old| old.items.get(old.selected))
        .and_then(|label| items.iter().position(|i| i == label))
        .unwrap_or(0);

    state.completion = Some(Completion {
        items,
        selected,
        start,
        end: cursor,
    });
}

/// Comments out the lines the selection touches, or brings them back when
/// all are comments. Takes and returns the selection as char indexes.
fn toggle_comment(text: &mut String, cursor: (usize, usize)) -> (usize, usize) {
    let bytes = |c: usize| char_to_byte(text, c);
    let (from, to) = (bytes(cursor.0.min(cursor.1)), bytes(cursor.0.max(cursor.1)));
    let start = text[..from].rfind('\n').map_or(0, |i| i + 1);
    // A selection that ends at the start of a line does not touch that line.
    let last = if to > from && text[..to].ends_with('\n') {
        to - 1
    } else {
        to
    };
    let end = text[last..].find('\n').map_or(text.len(), |i| last + i);

    let is_comment = |line: &str| line.trim_start().starts_with("--");
    let remove = text[start..end]
        .lines()
        .filter(|line| !line.trim().is_empty())
        .all(is_comment)
        && text[start..end].lines().any(is_comment);
    let (mut a, mut b) = cursor;
    let mut at = text[..start].chars().count();
    let mut out = String::with_capacity(end - start + 16);

    for (index, line) in text[start..end].split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }

        let indent = line.len() - line.trim_start().len();
        let mark = at + line[..indent].chars().count();
        let body = &line[indent..];
        out.push_str(&line[..indent]);

        if remove {
            let kept = body
                .strip_prefix("--")
                .map_or(body, |b| b.strip_prefix(' ').unwrap_or(b));
            let cut = body.len() - kept.len();
            out.push_str(kept);

            for c in [&mut a, &mut b] {
                *c -= c.saturating_sub(mark).min(cut);
            }

            at += line.chars().count() - cut + 1;
        } else if body.trim().is_empty() && start != end {
            out.push_str(body);
            at += line.chars().count() + 1;
        } else {
            out.push_str("-- ");
            out.push_str(body);

            for c in [&mut a, &mut b] {
                if *c >= mark {
                    *c += 3;
                }
            }

            at += line.chars().count() + 4;
        }
    }

    text.replace_range(start..end, &out);
    (a, b)
}

/// Tables named in the editor text, by their lowercased name.
fn tables_in_text<'a>(source: &'a CompletionSource, text: &str) -> Vec<&'a str> {
    let words: std::collections::HashSet<std::borrow::Cow<str>> = text
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .map(|w| {
            if w.chars().any(char::is_uppercase) {
                std::borrow::Cow::Owned(w.to_lowercase())
            } else {
                std::borrow::Cow::Borrowed(w)
            }
        })
        .collect();

    let mut tables: Vec<&str> = source
        .columns
        .keys()
        .map(String::as_str)
        .filter(|table| words.contains(*table))
        .collect();
    tables.sort_unstable();
    tables
}

/// How `item` matches a lowercase `prefix`: 0 starts with it, 1 contains it.
fn match_rank(item: &str, lower: &str) -> Option<u8> {
    if lower.is_empty() {
        return Some(0);
    }

    if lower.is_ascii() {
        let (item, needle) = (item.as_bytes(), lower.as_bytes());

        if item.len() >= needle.len() && item[..needle.len()].eq_ignore_ascii_case(needle) {
            return Some(0);
        }

        let contains = needle.len() >= 2 && item.windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle));
        return contains.then_some(1);
    }

    let item = item.to_lowercase();

    if item.starts_with(lower) {
        Some(0)
    } else if lower.chars().count() >= 2 && item.contains(lower) {
        Some(1)
    } else {
        None
    }
}

/// Completion candidates for a prefix, optionally after `qualifier.`.
/// Columns of tables named in `text` come first.
pub fn candidates(source: &CompletionSource, prefix: &str, qualifier: Option<&str>, text: &str) -> Vec<String> {
    let lower = prefix.to_lowercase();
    let in_scope = tables_in_text(source, text);
    let mut pool: Vec<&str> = Vec::new();

    match qualifier {
        Some(q) => {
            let q_lower = q.to_lowercase();

            if let Some(columns) = source.columns.get(&q_lower) {
                pool.extend(columns.iter().map(String::as_str));
            }

            pool.extend(
                source
                    .tables
                    .iter()
                    .filter(|(schema, _)| schema.eq_ignore_ascii_case(q))
                    .map(|(_, table)| table.as_str()),
            );

            if pool.is_empty() {
                // Probably an alias: offer the columns of the tables in the text,
                // or every column when none is named.
                let tables: Vec<&str> = if in_scope.is_empty() {
                    source.columns.keys().map(String::as_str).collect()
                } else {
                    in_scope.clone()
                };

                for table in tables {
                    pool.extend(source.columns[table].iter().map(String::as_str));
                }
            }
        }
        None => {
            pool.extend(KEYWORDS.iter().copied());
            pool.extend(source.schemas.iter().map(String::as_str));
            pool.extend(source.tables.iter().map(|(_, t)| t.as_str()));

            for columns in source.columns.values() {
                pool.extend(columns.iter().map(String::as_str));
            }
        }
    }

    let scoped: std::collections::HashSet<String> = in_scope
        .iter()
        .filter_map(|table| source.columns.get(*table))
        .flatten()
        .map(|column| column.to_lowercase())
        .collect();
    let mut found: Vec<(u8, &str)> = pool
        .into_iter()
        .filter_map(|item| match_rank(item, &lower).map(|rank| (rank, item)))
        .collect();

    // Starts-with before contains, then columns in scope, then shorter names.
    found.sort_by_cached_key(|(rank, item)| {
        let lower = item.to_lowercase();
        (*rank, !scoped.contains(&lower), item.len(), lower)
    });
    found.dedup_by(|a, b| a.1.eq_ignore_ascii_case(b.1));
    found.truncate(12);
    found.into_iter().map(|(_, item)| item.to_owned()).collect()
}

/// Puts the chosen item in the text. Returns whether the text changed.
fn accept_completion(ctx: &egui::Context, id: egui::Id, state: &mut EditorState, index: usize) -> bool {
    let Some(completion) = state.completion.take() else {
        return false;
    };
    let Some(item) = completion.items.get(index) else {
        return false;
    };

    let start = char_to_byte(&state.text, completion.start);
    let end = char_to_byte(&state.text, state.cursor.0.max(completion.start));
    let prefix = &state.text[start..end];
    let replacement = if prefix.chars().all(|c| !c.is_alphabetic() || c.is_lowercase())
        && KEYWORDS.contains(&item.as_str())
        && !prefix.is_empty()
    {
        item.to_lowercase()
    } else {
        item.clone()
    };

    state.text.replace_range(start..end, &replacement);
    let new_cursor = completion.start + replacement.chars().count();
    set_cursor(ctx, id, state, (new_cursor, new_cursor));

    // A mouse pick takes focus from the text box; give it back.
    ctx.memory_mut(|m| m.request_focus(id));
    true
}

/// Moves the selection, in the text box too: (cursor, other end).
fn set_cursor(ctx: &egui::Context, id: egui::Id, state: &mut EditorState, cursor: (usize, usize)) {
    state.cursor = cursor;

    if let Some(mut edit_state) = egui::TextEdit::load_state(ctx, id) {
        let mut range = CCursorRange::one(CCursor::new(cursor.0));
        range.secondary = CCursor::new(cursor.1);
        edit_state.cursor.set_char_range(Some(range));
        edit_state.store(ctx, id);
    }
}

/// Selects a match of the find bar and shows it.
pub fn select_match(ctx: &egui::Context, id: egui::Id, state: &mut EditorState, chars: std::ops::Range<usize>) {
    set_cursor(ctx, id, state, (chars.end, chars.start));
    state.found = Some(state.cursor);
    state.reveal = true;
    state.completion = None;
}

/// Gives the text box the keyboard, with its selection. Without focus egui drops
/// the selection in every frame, so call this before `show`.
pub fn focus(ctx: &egui::Context, id: egui::Id, state: &mut EditorState) {
    ctx.memory_mut(|m| m.request_focus(id));
    set_cursor(ctx, id, state, state.cursor);
}

/// Replaces the whole text as one undo step.
pub fn replace_text(ctx: &egui::Context, id: egui::Id, state: &mut EditorState, text: String, cursor: (usize, usize)) {
    let range = |cursor: (usize, usize)| {
        let mut range = CCursorRange::one(CCursor::new(cursor.0));
        range.secondary = CCursor::new(cursor.1);
        range
    };
    let mut edit_state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
    let mut undoer = edit_state.undoer();
    let old = std::mem::replace(&mut state.text, text);
    // Only the old text: the new one becomes a step when it changes.
    undoer.add_undo(&(range(state.cursor), old));
    edit_state.set_undoer(undoer);
    edit_state.cursor.set_char_range(Some(range(cursor)));
    edit_state.store(ctx, id);
    state.cursor = cursor;
    state.found = None;
    state.completion = None;
    // Its line may have moved.
    state.error_line = None;
    state.replaced = true;
}

fn draw_completion(
    ui: &Ui,
    id: egui::Id,
    completion: &Completion,
    anchor: egui::Pos2,
    palette: &Palette,
) -> Option<usize> {
    let mut clicked = None;
    egui::Area::new(id.with("completion"))
        .order(egui::Order::Foreground)
        .fixed_pos(anchor)
        .show(ui.ctx(), |ui| {
            egui::Frame::popup(ui.style())
                .inner_margin(egui::Margin::same(4))
                .show(ui, |ui| {
                    ui.set_min_width(200.0);

                    for (index, item) in completion.items.iter().enumerate() {
                        let selected = index == completion.selected;
                        let text = egui::RichText::new(item).font(theme::mono()).color(if selected {
                            palette.text
                        } else {
                            palette.text_muted
                        });
                        let response = ui.add(
                            egui::Button::selectable(selected, text)
                                .min_size(Vec2::new(200.0, 22.0))
                                .right_text(""),
                        );

                        if response.clicked() {
                            clicked = Some(index);
                        }
                    }
                });
        });
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggles_comments_on_the_selected_lines() {
        let original = "é1\n  select 2\n\nselect 3";
        let mut text = original.to_owned();
        // From inside line 2 to inside line 4.
        let cursor = toggle_comment(&mut text, (8, 20));
        assert_eq!(text, "é1\n  -- select 2\n\n-- select 3");
        assert_eq!(cursor, (11, 26));
        assert_eq!(toggle_comment(&mut text, cursor), (8, 20));
        assert_eq!(text, original);

        // A selection of whole lines leaves the next line alone.
        let mut text = "a\nb".to_owned();
        toggle_comment(&mut text, (0, 2));
        assert_eq!(text, "-- a\nb");
        // A cursor before the mark stays put.
        assert_eq!(toggle_comment(&mut text, (0, 0)), (0, 0));
        assert_eq!(text, "a\nb");
    }

    #[test]
    fn keywords_are_sorted_for_binary_search() {
        let mut sorted = KEYWORDS.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, KEYWORDS);
    }

    #[test]
    fn a_large_text_has_no_colors_and_fewer_undo_steps() {
        let palette = Palette::dark();
        let line = "SELECT 'é';\n";
        let mut text = line.repeat(LARGE_TEXT / line.len());
        assert!(highlight(&text, Engine::Postgres, &palette).sections.len() > 1);
        text.push_str(line);
        let job = highlight(&text, Engine::Postgres, &palette);
        assert_eq!((job.sections.len(), job.text == text), (1, true));

        // The largest file still has some.
        let steps = UNDO_BYTES / crate::sqlfile::MAX_BYTES as usize;
        assert!((5..LARGE_TEXT_UNDOS).contains(&steps));
    }

    #[test]
    fn highlight_covers_all_text() {
        let palette = Palette::dark();

        for text in [
            "SELECT a, 'x' FROM t -- note\nWHERE b = 1.5 /* c */",
            "SELECT 'unterminated",
            "",
            "日本語 SELECT",
        ] {
            let job = highlight(text, Engine::Postgres, &palette);
            assert_eq!(job.text, text);
        }
    }

    #[test]
    fn colors_keywords_and_strings() {
        let palette = Palette::dark();
        let job = highlight("select 'x'", Engine::Postgres, &palette);
        assert_eq!(job.sections[0].format.color, palette.syntax_keyword);
        assert_eq!(job.sections.last().unwrap().format.color, palette.syntax_string);
    }

    fn source() -> CompletionSource {
        let mut columns = HashMap::new();
        columns.insert("agreements".to_owned(), vec!["id".to_owned(), "dealer_id".to_owned()]);
        CompletionSource {
            schemas: vec!["dbo".into()],
            tables: vec![("dbo".into(), "agreements".into()), ("dbo".into(), "dealers".into())],
            columns,
        }
    }

    #[test]
    fn completes_tables_keywords_and_columns() {
        let items = candidates(&source(), "agr", None, "");
        assert_eq!(items.first().map(String::as_str), Some("agreements"));
        let items = candidates(&source(), "sel", None, "");
        assert_eq!(items.first().map(String::as_str), Some("SELECT"));
        let items = candidates(&source(), "", Some("agreements"), "");
        assert_eq!(items, vec!["id", "dealer_id"]);
        let items = candidates(&source(), "dea", Some("dbo"), "");
        assert_eq!(items, vec!["dealers"]);
    }

    #[test]
    fn puts_columns_of_named_tables_first() {
        let text = "SELECT * FROM dbo.agreements a WHERE ";
        let items = candidates(&source(), "", None, text);
        assert_eq!(&items[..2], &["id", "dealer_id"]);
        let items = candidates(&source(), "d", None, text);
        assert_eq!(items.first().map(String::as_str), Some("dealer_id"));
        let items = candidates(&source(), "", Some("a"), text);
        assert_eq!(items, vec!["id", "dealer_id"]);
    }

    #[test]
    fn highlight_maps_positions_on_later_lines_and_joins_sections() {
        let palette = Palette::dark();
        let text = "日本 select\nselect  'x' -- é\n";
        let job = highlight(text, Engine::Postgres, &palette);
        let color_at = |byte: usize| {
            job.sections
                .iter()
                .find(|s| s.byte_range.start.0 <= byte && byte < s.byte_range.end.0)
                .map(|s| s.format.color)
        };
        let quote = text.find('\'').unwrap();
        assert_eq!(color_at(quote), Some(palette.syntax_string));
        assert_eq!(color_at(text.find("--").unwrap()), Some(palette.syntax_comment));
        assert_eq!(color_at(text.rfind("select").unwrap()), Some(palette.syntax_keyword));
        // "select" plus the spaces after it make one section.
        assert!(job.sections.len() <= 6, "{} sections", job.sections.len());
    }

    #[test]
    fn highlight_is_fast_on_one_long_line() {
        let palette = Palette::dark();
        let text = format!("INSERT INTO t VALUES {}", "(1, 'abc', 2.5),".repeat(20_000));
        let started = std::time::Instant::now();
        let job = highlight(&text, Engine::Postgres, &palette);
        assert_eq!(job.text, text);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn no_completion_inside_strings_and_comments() {
        let mut state = EditorState::new("select 'agr".to_owned());
        let end = state.text.chars().count();
        state.cursor = (end, end);
        update_completion(&mut state, &source(), Engine::Postgres, true, false);
        assert!(!state.completion_open());

        state.text = "select agr".to_owned();
        update_completion(&mut state, &source(), Engine::Postgres, true, false);
        assert!(state.completion_open());
    }

    #[test]
    fn offers_names_that_contain_the_prefix() {
        let items = candidates(&source(), "ler", None, "");
        assert!(items.iter().any(|i| i == "dealers"));
        assert!(items.iter().any(|i| i == "dealer_id"));
    }

    #[test]
    fn finds_word_after_wide_chars() {
        let text = "select 日本.de";
        let cursor = text.chars().count();
        let (start, prefix, qualifier) = word_before(text, cursor);
        assert_eq!(
            (start, prefix.as_str(), qualifier.as_deref()),
            (cursor - 2, "de", Some("日本"))
        );
    }

    #[test]
    fn finds_word_and_qualifier() {
        let (start, prefix, qualifier) = word_before("select a.de", 11);
        assert_eq!((start, prefix.as_str(), qualifier.as_deref()), (9, "de", Some("a")));
        let (_, prefix, qualifier) = word_before("from [dbo].ag", 13);
        assert_eq!((prefix.as_str(), qualifier.as_deref()), ("ag", Some("dbo")));
    }
}
