//! The result grid: virtual rows, sticky header and row numbers, selection,
//! copy, and cell editing for table views.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;

use egui::{Align2, CursorIcon, Key, Modifiers, Pos2, Rect, Sense, Stroke, Ui, Vec2, pos2, vec2};

use crate::config::Engine;
use crate::db::ForeignKey;
use crate::editsql::{EditTarget, RowEdit, TableView};
use crate::export::{self, Selection};
use crate::result::{ColumnMeta, ResultTable, is_cut};
use crate::theme::{self, Palette, ROW_HEIGHT};

const HEADER_HEIGHT: f32 = 38.0;
const MIN_WIDTH: f32 = 48.0;
const MAX_AUTO_WIDTH: f32 = 360.0;
/// Rows looked at when sizing columns to their content.
const WIDTH_SAMPLE: usize = 200;
const CELL_PAD: f32 = 8.0;
/// JetBrains Mono advance at 13 px.
const CHAR_WIDTH: f32 = 7.8;

/// Pending changes to a table view. Nothing is sent until "Apply".
#[derive(Clone, Debug)]
pub struct TableEdit {
    pub target: EditTarget,
    /// Result-column index of each key column.
    pub key_cols: Vec<usize>,
    pub editable_cols: Vec<bool>,
    pub changes: BTreeMap<(usize, usize), Option<String>>,
    pub deleted: BTreeSet<usize>,
    /// New rows: column index → value. Columns not set are left out.
    pub added: Vec<BTreeMap<usize, Option<String>>>,
}

impl TableEdit {
    pub fn pending(&self) -> usize {
        let changed_rows: BTreeSet<usize> = self
            .changes
            .keys()
            .map(|(row, _)| *row)
            .filter(|row| !self.deleted.contains(row))
            .collect();
        changed_rows.len() + self.deleted.len() + self.added.iter().filter(|values| !values.is_empty()).count()
    }

    pub fn clear(&mut self) {
        self.changes.clear();
        self.deleted.clear();
        self.added.clear();
    }

    /// Marks stored rows for deletion (or unmarks them) and drops new rows.
    pub fn toggle_delete(&mut self, rows: RangeInclusive<usize>, table_rows: usize) {
        for row in rows.rev() {
            if row >= table_rows {
                if row - table_rows < self.added.len() {
                    self.added.remove(row - table_rows);
                }
            } else if !self.deleted.remove(&row) {
                self.deleted.insert(row);
            }
        }
    }

    pub fn value<'a>(&'a self, table: &'a ResultTable, row: usize, col: usize) -> Option<&'a str> {
        if row >= table.row_count() {
            return self
                .added
                .get(row - table.row_count())
                .and_then(|values| values.get(&col))
                .and_then(|v| v.as_deref());
        }

        match self.changes.get(&(row, col)) {
            Some(value) => value.as_deref(),
            None => table.get(row, col),
        }
    }

    pub fn set(&mut self, table: &ResultTable, row: usize, col: usize, value: Option<String>) {
        if row >= table.row_count() {
            if let Some(values) = self.added.get_mut(row - table.row_count()) {
                values.insert(col, value);
            }

            return;
        }

        if table.get(row, col).map(str::to_owned) == value {
            self.changes.remove(&(row, col));
        } else {
            self.changes.insert((row, col), value);
        }
    }

    fn key_of(&self, table: &ResultTable, row: usize) -> Vec<Option<String>> {
        self.key_cols
            .iter()
            .map(|col| table.get(row, *col).map(str::to_owned))
            .collect()
    }

    /// The edits to send, in order: updates, inserts, deletes.
    pub fn row_edits(&self, table: &ResultTable) -> Vec<RowEdit> {
        let mut edits = Vec::new();
        let mut by_row: BTreeMap<usize, Vec<(String, Option<String>)>> = BTreeMap::new();

        for ((row, col), value) in &self.changes {
            if self.deleted.contains(row) {
                continue;
            }

            by_row
                .entry(*row)
                .or_default()
                .push((table.columns[*col].name.clone(), value.clone()));
        }

        for (row, changes) in by_row {
            edits.push(RowEdit::Update {
                key: self.key_of(table, row),
                changes,
            });
        }

        for values in &self.added {
            if values.is_empty() {
                continue;
            }

            edits.push(RowEdit::Insert {
                values: values
                    .iter()
                    .map(|(col, value)| (table.columns[*col].name.clone(), value.clone()))
                    .collect(),
            });
        }

        for row in &self.deleted {
            edits.push(RowEdit::Delete {
                key: self.key_of(table, *row),
            });
        }

        edits
    }
}

struct CellEdit {
    row: usize,
    col: usize,
    buffer: String,
    is_null: bool,
    focus: bool,
}

#[derive(Default)]
pub struct GridState {
    widths: Vec<f32>,
    anchor: Option<(usize, usize)>,
    cursor: Option<(usize, usize)>,
    editing: Option<CellEdit>,
    resizing: Option<(usize, f32, f32)>,
    /// A drag that started on a cell is extending the selection.
    selecting: bool,
    scroll_to_row: Option<usize>,
    /// Rows the column widths were measured on; widths follow the content
    /// until the sample is full or the user drags a column border.
    measured_rows: usize,
    user_resized: bool,
    /// Scroll just enough to show this row (keyboard moves).
    reveal_row: Option<usize>,
}

impl GridState {
    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    /// Ends the inline editor and keeps its text as a change. For when the grid
    /// is no longer drawn, because then it cannot notice that by itself.
    pub fn finish_edit(&mut self, table: &ResultTable, edit: Option<&mut TableEdit>) {
        if let (Some(cell), Some(target)) = (self.editing.take(), edit) {
            let value = (!cell.is_null || !cell.buffer.is_empty()).then_some(cell.buffer);
            let new_row = cell.row.checked_sub(table.row_count());
            let values = new_row.and_then(|row| target.added.get(row));

            // Opened and left alone: the column keeps its default.
            if value.is_none() && values.is_some_and(|values| !values.contains_key(&cell.col)) {
                return;
            }

            target.set(table, cell.row, cell.col, value);
        }
    }

    #[cfg(test)]
    pub fn select_for_test(&mut self, row: usize, col: usize) {
        self.anchor = Some((row, col));
        self.cursor = Some((row, col));
    }

    #[cfg(test)]
    pub fn edit_for_test(&mut self, row: usize, col: usize) {
        self.editing = Some(CellEdit {
            row,
            col,
            buffer: String::new(),
            is_null: false,
            focus: false,
        });
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// The selected cell (the cursor end of the selection).
    pub fn current(&self) -> Option<(usize, usize)> {
        self.cursor
    }

    fn range(&self) -> Option<((usize, usize), (usize, usize))> {
        let (a, b) = (self.anchor?, self.cursor?);
        Some(((a.0.min(b.0), a.1.min(b.1)), (a.0.max(b.0), a.1.max(b.1))))
    }

    pub fn selected_rows(&self) -> Option<RangeInclusive<usize>> {
        self.range().map(|((r0, _), (r1, _))| r0..=r1)
    }

    /// Keeps the selection and the inline editor inside the grid after rows
    /// or columns went away.
    fn clamp(&mut self, rows: usize, columns: usize) {
        if rows == 0 || columns == 0 {
            self.anchor = None;
            self.cursor = None;
            self.editing = None;
            return;
        }

        let fit = |(r, c): (usize, usize)| (r.min(rows - 1), c.min(columns - 1));
        self.anchor = self.anchor.map(fit);
        self.cursor = self.cursor.map(fit);

        if self.editing.as_ref().is_some_and(|e| e.row >= rows || e.col >= columns) {
            self.editing = None;
        }
    }

    pub fn scroll_to_row(&mut self, row: usize) {
        self.scroll_to_row = Some(row);
        self.anchor = Some((row, 0));
        self.cursor = Some((row, 0));
    }
}

pub enum GridAction {
    Toast(String),
    /// The user wants the full value of a cut cell.
    LoadFullValue(usize, usize),
    /// Double-click on a cell that cannot be edited: show its value.
    ShowValue,
    /// Order the table by a column; `true` is descending.
    Sort(Option<(String, bool)>),
    /// Show only the rows that match a condition.
    Filter(String),
    /// Show the rows of another table that match a condition.
    Follow {
        schema: String,
        table: String,
        condition: String,
    },
    /// Save the loaded rows.
    SaveCsv,
    /// Read all rows again and save them.
    ExportCsv,
}

/// A foreign key whose columns are all in the result.
pub struct Link<'a> {
    /// The result column of each key column.
    columns: Vec<usize>,
    target: &'a ForeignKey,
}

/// The foreign keys that the rows of a table view can follow.
pub fn links<'a>(columns: &[ColumnMeta], keys: &'a [ForeignKey]) -> Vec<Link<'a>> {
    keys.iter()
        .filter(|target| !target.period)
        .filter_map(|target| {
            let place = |name: &String| columns.iter().position(|c| c.name == *name);
            let columns = target.columns.iter().map(place).collect::<Option<Vec<_>>>()?;
            Some(Link { columns, target })
        })
        .collect()
}

pub struct GridInput<'a> {
    pub table: &'a ResultTable,
    pub edit: Option<&'a mut TableEdit>,
    /// New rows are on their way, so a change made now would be lost.
    pub locked: bool,
    pub engine: Engine,
    /// Name used in "Copy as INSERT".
    pub table_name: String,
    /// Set when the table can be sorted and filtered on the server.
    pub view: Option<&'a TableView>,
    /// The foreign keys that a cell can follow to another table.
    pub links: Vec<Link<'a>>,
    /// Why all rows of this result cannot be exported now.
    pub export_blocked: Option<String>,
}

fn display<'a>(input: &'a GridInput<'_>, row: usize, col: usize) -> Option<&'a str> {
    match &input.edit {
        Some(edit) => edit.value(input.table, row, col),
        None => input.table.get(row, col),
    }
}

fn row_total(input: &GridInput<'_>) -> usize {
    input.table.row_count() + input.edit.as_ref().map(|e| e.added.len()).unwrap_or(0)
}

/// Shows the grid; returns actions for the caller.
pub fn show(
    ui: &mut Ui,
    id: egui::Id,
    state: &mut GridState,
    input: &mut GridInput<'_>,
    palette: &Palette,
) -> Vec<GridAction> {
    let mut actions = Vec::new();
    let columns = &input.table.columns;
    let rows = row_total(input);
    state.clamp(rows, columns.len());

    let stored = input.table.row_count();
    let more_to_measure = !state.user_resized && stored > state.measured_rows && state.measured_rows < WIDTH_SAMPLE;

    if state.widths.len() != columns.len() || more_to_measure {
        state.widths = auto_widths(input);
        state.measured_rows = stored.min(WIDTH_SAMPLE);
    }

    let row_number_width = (rows.max(1).to_string().len() as f32) * 8.0 + 2.0 * CELL_PAD;
    let total_width = row_number_width + state.widths.iter().sum::<f32>();
    let total_height = HEADER_HEIGHT + rows as f32 * ROW_HEIGHT;

    let mut scroll = egui::ScrollArea::both().id_salt(id).auto_shrink([false, false]);

    if let Some(row) = state.scroll_to_row.take() {
        scroll = scroll.vertical_scroll_offset((row as f32 * ROW_HEIGHT - 80.0).max(0.0));
    }

    scroll.show_viewport(ui, |ui, viewport| {
        let (content, response) = ui.allocate_exact_size(
            vec2(total_width.max(viewport.width()), total_height.max(viewport.height())),
            Sense::click_and_drag(),
        );
        let origin = content.min;
        let visible = Rect::from_min_size(origin + viewport.min.to_vec2(), viewport.size());

        if let Some(row) = state.reveal_row.take() {
            let top = origin.y + HEADER_HEIGHT + row as f32 * ROW_HEIGHT;
            // The sticky header covers the first HEADER_HEIGHT of the view.
            let target = Rect::from_x_y_ranges(visible.x_range(), (top - HEADER_HEIGHT)..=(top + ROW_HEIGHT));
            ui.scroll_to_rect(target, None);
        }
        let painter = ui.painter_at(visible);

        // Column x positions (content coordinates, before the row-number column).
        let mut lefts = Vec::with_capacity(columns.len() + 1);
        let mut x = row_number_width;

        for width in &state.widths {
            lefts.push(x);
            x += width;
        }

        lefts.push(x);

        let first_row = (((viewport.min.y - HEADER_HEIGHT) / ROW_HEIGHT).floor().max(0.0)) as usize;
        let last_row = (((viewport.max.y - HEADER_HEIGHT) / ROW_HEIGHT).ceil().max(0.0) as usize).min(rows);
        let page = ((viewport.height() - HEADER_HEIGHT) / ROW_HEIGHT).floor().max(1.0) as i64;

        painter.rect_filled(visible, 0.0, palette.surface);

        let selection = state.range();
        let mono = theme::mono();
        let italic = theme::mono_italic();

        // Body.
        for row in first_row..last_row {
            let y = origin.y + HEADER_HEIGHT + row as f32 * ROW_HEIGHT;
            let row_rect = Rect::from_min_max(pos2(visible.left(), y), pos2(visible.right(), y + ROW_HEIGHT));

            if row % 2 == 1 {
                painter.rect_filled(row_rect, 0.0, palette.zebra);
            }

            let (deleted, added) = match &input.edit {
                Some(edit) => (edit.deleted.contains(&row), row >= input.table.row_count()),
                None => (false, false),
            };

            if deleted {
                painter.rect_filled(row_rect, 0.0, palette.deleted_row);
            } else if added {
                painter.rect_filled(row_rect, 0.0, palette.added_row);
            }

            for (col, meta) in columns.iter().enumerate() {
                let left = origin.x + lefts[col];
                let right = origin.x + lefts[col + 1];

                if right < visible.left() || left > visible.right() {
                    continue;
                }

                let cell = Rect::from_min_max(pos2(left, y), pos2(right, y + ROW_HEIGHT));
                let selected =
                    selection.is_some_and(|((r0, c0), (r1, c1))| row >= r0 && row <= r1 && col >= c0 && col <= c1);
                let changed = input.edit.as_ref().is_some_and(|e| e.changes.contains_key(&(row, col)));

                if changed {
                    painter.rect_filled(cell, 0.0, palette.changed_cell);
                }

                if selected {
                    painter.rect_filled(cell, 0.0, palette.accent_soft);
                }

                if state.cursor == Some((row, col)) {
                    painter.rect_stroke(
                        cell.shrink(0.5),
                        0.0,
                        Stroke::new(1.0, palette.accent),
                        egui::StrokeKind::Inside,
                    );
                }

                if state.editing.as_ref().is_some_and(|e| e.row == row && e.col == col) {
                    continue;
                }

                let text_rect = cell.shrink2(vec2(CELL_PAD, 0.0));
                let cell_painter = painter.with_clip_rect(text_rect.intersect(visible));

                // A new row's unset column gets the column default on insert.
                let unset = added
                    && input
                        .edit
                        .as_ref()
                        .and_then(|e| e.added.get(row - input.table.row_count()))
                        .is_some_and(|values| !values.contains_key(&col));

                match display(input, row, col) {
                    None => {
                        cell_painter.text(
                            pos2(text_rect.left(), cell.center().y),
                            Align2::LEFT_CENTER,
                            if unset { "DEFAULT" } else { "NULL" },
                            italic.clone(),
                            palette.text_faint,
                        );
                    }
                    Some(value) => {
                        // Only what fits is laid out: long values cost nothing extra.
                        let shown = first_line(value, (text_rect.width() / CHAR_WIDTH) as usize + 2);
                        let color = if deleted { palette.text_faint } else { palette.text };

                        if meta.kind.right_aligned() {
                            cell_painter.text(
                                pos2(text_rect.right(), cell.center().y),
                                Align2::RIGHT_CENTER,
                                shown,
                                mono.clone(),
                                color,
                            );
                        } else {
                            cell_painter.text(
                                pos2(text_rect.left(), cell.center().y),
                                Align2::LEFT_CENTER,
                                shown,
                                mono.clone(),
                                color,
                            );
                        }
                    }
                }
            }
        }

        // Column lines: one per column, not one per cell.
        let body_top = origin.y + HEADER_HEIGHT + first_row as f32 * ROW_HEIGHT;
        let body_bottom = origin.y + HEADER_HEIGHT + last_row as f32 * ROW_HEIGHT;

        for col in 0..columns.len() {
            let right = origin.x + lefts[col + 1];

            if right >= visible.left() && right <= visible.right() + 1.0 {
                painter.vline(
                    right - 0.5,
                    body_top..=body_bottom,
                    Stroke::new(1.0, palette.border.gamma_multiply(0.5)),
                );
            }
        }

        // Sticky row numbers.
        let numbers = Rect::from_min_max(visible.min, pos2(visible.left() + row_number_width, visible.bottom()));
        painter.rect_filled(numbers, 0.0, palette.panel);
        painter.vline(
            numbers.right() - 0.5,
            numbers.y_range(),
            Stroke::new(1.0, palette.border),
        );

        for row in first_row..last_row {
            let y = origin.y + HEADER_HEIGHT + row as f32 * ROW_HEIGHT;
            let label = if input
                .edit
                .as_ref()
                .is_some_and(|e| row >= input.table.row_count() && !e.added.is_empty())
            {
                "+".to_owned()
            } else {
                (row + 1).to_string()
            };
            painter.text(
                pos2(numbers.right() - CELL_PAD, y + ROW_HEIGHT / 2.0),
                Align2::RIGHT_CENTER,
                label,
                mono.clone(),
                palette.text_faint,
            );
        }

        // Sticky header.
        let header = Rect::from_min_max(visible.min, pos2(visible.right(), visible.top() + HEADER_HEIGHT));
        painter.rect_filled(header, 0.0, palette.panel);
        painter.hline(
            header.x_range(),
            header.bottom() - 0.5,
            Stroke::new(1.0, palette.border),
        );

        let key_cols: &[usize] = input.edit.as_ref().map_or(&[], |e| &e.key_cols);

        for (col, meta) in columns.iter().enumerate() {
            let left = origin.x + lefts[col];
            let right = origin.x + lefts[col + 1];

            if right < header.left() || left > header.right() {
                continue;
            }

            let cell = Rect::from_min_max(pos2(left, header.top()), pos2(right, header.bottom()));
            let header_painter = painter.with_clip_rect(cell.shrink2(vec2(CELL_PAD, 0.0)).intersect(header));
            let mut name_x = cell.left() + CELL_PAD;

            if key_cols.contains(&col) {
                header_painter.text(
                    pos2(name_x, cell.top() + 12.0),
                    Align2::LEFT_CENTER,
                    egui_phosphor::regular::KEY,
                    egui::FontId::proportional(11.0),
                    palette.env_color(crate::config::EnvTag::Staging),
                );
                name_x += 14.0;
            }

            header_painter.text(
                pos2(name_x, cell.top() + 12.0),
                Align2::LEFT_CENTER,
                &meta.name,
                theme::medium(12.5),
                palette.text,
            );
            header_painter.text(
                pos2(cell.left() + CELL_PAD, cell.top() + 27.0),
                Align2::LEFT_CENTER,
                &meta.type_name,
                egui::FontId::proportional(10.5),
                palette.text_faint,
            );
            painter.vline(right - 0.5, cell.y_range(), Stroke::new(1.0, palette.border));

            // Sorting: an arrow on the sorted column, and on the one pointed at.
            if let Some(view) = input.view {
                let button = Rect::from_center_size(pos2(right - 14.0, cell.top() + 12.0), Vec2::splat(18.0));
                let order = view
                    .sort
                    .as_ref()
                    .filter(|(name, _)| *name == meta.name)
                    .map(|(_, d)| *d);
                // Not `hover_pos` of the grid: as the button is let go, only the
                // arrow counts as hovered, and it would be gone before its click.
                let pointer = ui.input(|i| i.pointer.hover_pos());
                let pointed = response.contains_pointer() && pointer.is_some_and(|pos| cell.contains(pos));

                if (order.is_some() || pointed) && button.left() > numbers.right() {
                    let sort = ui
                        .interact(button, id.with(("sort", col)), Sense::click())
                        .on_hover_text("Sort by this column");
                    let (glyph, next) = match order {
                        None => (egui_phosphor::regular::ARROWS_DOWN_UP, Some((meta.name.clone(), false))),
                        Some(false) => (egui_phosphor::regular::ARROW_UP, Some((meta.name.clone(), true))),
                        Some(true) => (egui_phosphor::regular::ARROW_DOWN, None),
                    };
                    let fill = if sort.hovered() { palette.pressed } else { palette.panel };
                    painter.rect_filled(button, 4.0, fill);
                    painter.text(
                        button.center(),
                        Align2::CENTER_CENTER,
                        glyph,
                        egui::FontId::proportional(12.0),
                        if order.is_some() {
                            palette.accent
                        } else {
                            palette.text_muted
                        },
                    );

                    if sort.clicked() {
                        actions.push(GridAction::Sort(next));
                    }
                }
            }
        }

        // Corner.
        let corner = Rect::from_min_size(visible.min, vec2(row_number_width, HEADER_HEIGHT));
        painter.rect_filled(corner, 0.0, palette.panel);
        painter.hline(
            corner.x_range(),
            corner.bottom() - 0.5,
            Stroke::new(1.0, palette.border),
        );
        painter.vline(corner.right() - 0.5, corner.y_range(), Stroke::new(1.0, palette.border));

        // Pointer: resize handles, then cells.
        let column_at = |x: f32| {
            lefts
                .windows(2)
                .position(|w| x - origin.x >= w[0] && x - origin.x < w[1])
        };
        let hit = |pos: Pos2| -> Option<(usize, usize)> {
            if pos.y < visible.top() + HEADER_HEIGHT || pos.x < visible.left() + row_number_width {
                return None;
            }

            let row = ((pos.y - origin.y - HEADER_HEIGHT) / ROW_HEIGHT).floor() as usize;
            let col = column_at(pos.x)?;

            (row < rows).then_some((row, col))
        };
        // While dragging a selection, a pointer outside the cells means the edge cell.
        let hit_clamped = |pos: Pos2| -> Option<(usize, usize)> {
            if rows == 0 || columns.is_empty() {
                return None;
            }

            let row = ((pos.y - origin.y - HEADER_HEIGHT) / ROW_HEIGHT).floor().max(0.0) as usize;
            let x = pos.x.clamp(origin.x + lefts[0], origin.x + lefts[columns.len()] - 1.0);
            Some((row.min(rows - 1), column_at(x).unwrap_or(columns.len() - 1)))
        };

        let border_at = |pos: Pos2| -> Option<usize> {
            // The row numbers cover the borders that are scrolled under them.
            if pos.y < header.top() || pos.y > header.bottom() || pos.x < numbers.right() - 4.0 {
                return None;
            }

            (0..columns.len()).find(|col| (pos.x - (origin.x + lefts[col + 1])).abs() < 4.0)
        };

        if let Some(pos) = response.hover_pos()
            && (border_at(pos).is_some() || state.resizing.is_some())
        {
            ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
        }

        if response.double_clicked()
            && let Some(pos) = response.interact_pointer_pos()
            && let Some(col) = border_at(pos)
        {
            // Double-click a border: fit the column to its content.
            if let Some(width) = auto_widths(input).get(col) {
                state.widths[col] = *width;
            }
        }

        // A drag starts only once the pointer has moved, so where it is by then
        // can be past the border, or in the next cell.
        let pressed_at = if response.drag_started() {
            ui.input(|i| i.pointer.press_origin())
        } else {
            response.interact_pointer_pos()
        };

        if response.drag_started()
            && let Some(pos) = pressed_at
            && let Some(col) = border_at(pos)
        {
            state.resizing = Some((col, state.widths[col], pos.x));
            state.user_resized = true;
        }

        if let Some((col, start_width, start_x)) = state.resizing {
            if let Some(pos) = response.interact_pointer_pos() {
                state.widths[col] = (start_width + pos.x - start_x).max(MIN_WIDTH);
            }

            if response.drag_stopped() || !ui.input(|i| i.pointer.primary_down()) {
                state.resizing = None;
            }
        } else {
            let shift = ui.input(|i| i.modifiers.shift);

            if (response.clicked() || response.drag_started() || response.secondary_clicked())
                && let Some(pos) = pressed_at
                && let Some(cell) = hit(pos)
            {
                let inside = state
                    .range()
                    .is_some_and(|((r0, c0), (r1, c1))| cell.0 >= r0 && cell.0 <= r1 && cell.1 >= c0 && cell.1 <= c1);

                if !(response.secondary_clicked() && inside) {
                    if !(shift && state.anchor.is_some()) {
                        state.anchor = Some(cell);
                    }

                    state.cursor = Some(cell);
                }

                state.selecting = response.drag_started();
                commit_edit(state, input);
                response.request_focus();
            }

            if !ui.input(|i| i.pointer.primary_down()) {
                state.selecting = false;
            }

            // A click on a column header selects the column.
            if response.clicked()
                && rows > 0
                && let Some(pos) = response.interact_pointer_pos()
                && pos.y < visible.top() + HEADER_HEIGHT
                && pos.x >= visible.left() + row_number_width
                && border_at(pos).is_none()
                && let Some(col) = column_at(pos.x)
            {
                state.anchor = Some((0, col));
                state.cursor = Some((rows - 1, col));
                response.request_focus();
            }

            if response.dragged()
                && !response.drag_started()
                && state.selecting
                && let Some(pos) = response.interact_pointer_pos()
            {
                if let Some(cell) = hit_clamped(pos) {
                    state.cursor = Some(cell);
                }

                // Past the edge: scroll, one row or column step per frame.
                let mut delta = Vec2::ZERO;

                if pos.y > visible.bottom() - 4.0 {
                    delta.y = -ROW_HEIGHT;
                } else if pos.y < visible.top() + HEADER_HEIGHT {
                    delta.y = ROW_HEIGHT;
                }

                if pos.x > visible.right() - 4.0 {
                    delta.x = -40.0;
                } else if pos.x < visible.left() + row_number_width {
                    delta.x = 40.0;
                }

                if delta != Vec2::ZERO {
                    ui.scroll_with_delta(delta);
                    ui.ctx().request_repaint();
                }
            }

            if response.double_clicked()
                && let Some(pos) = response.interact_pointer_pos()
                && let Some((row, col)) = hit(pos)
            {
                if editable(input, row, col) {
                    start_edit(state, input, row, col);
                } else {
                    actions.push(GridAction::ShowValue);
                }
            }
        }

        // Inline editor.
        let mut finish = None;

        if let Some(edit) = state.editing.as_mut() {
            let y = origin.y + HEADER_HEIGHT + edit.row as f32 * ROW_HEIGHT;
            let rect = Rect::from_min_max(
                pos2(origin.x + lefts[edit.col], y),
                pos2(origin.x + lefts[edit.col + 1], y + ROW_HEIGHT),
            );
            let text_edit = egui::TextEdit::singleline(&mut edit.buffer)
                .font(theme::mono())
                .margin(vec2(CELL_PAD - 2.0, 2.0))
                .hint_text(egui::RichText::new("NULL").italics());
            let editor = ui.put(rect, text_edit);

            if editor.changed() {
                edit.is_null = false;
            }

            if edit.focus {
                editor.request_focus();
                edit.focus = false;
            } else if ui.input(|i| i.key_pressed(Key::Escape)) {
                finish = Some(false);
            } else if editor.lost_focus() {
                finish = Some(true);
            }
        }

        match finish {
            Some(true) => commit_edit(state, input),
            Some(false) => state.editing = None,
            None => {}
        }

        // Keyboard.
        // Keys go to the grid when it has focus, or when nothing has (a menu
        // click drops focus, and Ctrl+C should still copy the selection).
        // Under a dialog nothing has it either, but the keys are not for the grid.
        let nothing_focused =
            ui.memory(|m| m.focused().is_none() && m.top_modal_layer().is_none()) && state.cursor.is_some();

        // Not on the frame an edit ended: its Enter must not start a new one.
        if (response.has_focus() || nothing_focused) && state.editing.is_none() && finish.is_none() {
            keyboard(ui, state, input, rows, page, &mut actions);
        }

        // Context menu.
        response.context_menu(|ui| {
            context_menu(ui, state, input, &mut actions);
        });
    });

    actions
}

fn first_line(value: &str, limit: usize) -> Cow<'_, str> {
    let line = value.lines().next().unwrap_or("");
    let more_lines = line.len() < value.len();

    if line.len() > limit {
        let mut end = limit;

        while !line.is_char_boundary(end) {
            end -= 1;
        }

        return Cow::Owned(format!("{}…", &line[..end]));
    }

    if more_lines {
        Cow::Owned(format!("{line} ↵"))
    } else {
        Cow::Borrowed(line)
    }
}

fn auto_widths(input: &GridInput<'_>) -> Vec<f32> {
    let sample = input.table.row_count().min(WIDTH_SAMPLE);
    let most = (MAX_AUTO_WIDTH / CHAR_WIDTH) as usize + 1;

    input
        .table
        .columns
        .iter()
        .enumerate()
        .map(|(col, meta)| {
            let header = meta.name.chars().count().max(meta.type_name.chars().count()) as f32 * 7.2 + 18.0;
            let longest = (0..sample)
                .map(|row| {
                    input
                        .table
                        .get(row, col)
                        .map(|v| first_line(v, most).chars().count())
                        .unwrap_or(4)
                })
                .max()
                .unwrap_or(4) as f32;
            (longest * CHAR_WIDTH).max(header).clamp(MIN_WIDTH, MAX_AUTO_WIDTH) + 2.0 * CELL_PAD
        })
        .collect()
}

fn editable(input: &GridInput<'_>, row: usize, col: usize) -> bool {
    let Some(edit) = &input.edit else {
        return false;
    };

    if input.locked || edit.deleted.contains(&row) || !edit.editable_cols.get(col).copied().unwrap_or(false) {
        return false;
    }

    row >= input.table.row_count() || !input.table.get(row, col).is_some_and(is_cut)
}

fn start_edit(state: &mut GridState, input: &GridInput<'_>, row: usize, col: usize) {
    if !editable(input, row, col) {
        return;
    }

    let value = display(input, row, col);
    state.editing = Some(CellEdit {
        row,
        col,
        buffer: value.unwrap_or("").to_owned(),
        is_null: value.is_none(),
        focus: true,
    });
}

fn commit_edit(state: &mut GridState, input: &mut GridInput<'_>) {
    state.finish_edit(input.table, input.edit.as_deref_mut());
}

fn selection<'a>(state: &GridState, input: &'a GridInput<'_>) -> Option<Selection<'a>> {
    let ((r0, c0), (r1, c1)) = state.range()?;
    let columns = (c0..=c1).map(|c| &input.table.columns[c]).collect();
    let rows = (r0..=r1)
        .map(|r| (c0..=c1).map(|c| display(input, r, c)).collect())
        .collect();
    Some(Selection { columns, rows })
}

/// Every row that was read, for saving to a file.
pub fn all_rows(table: &ResultTable) -> Selection<'_> {
    let columns: Vec<&ColumnMeta> = table.columns.iter().collect();
    let rows = (0..table.row_count())
        .map(|row| (0..columns.len()).map(|col| table.get(row, col)).collect())
        .collect();
    Selection { columns, rows }
}

/// Copy as CSV/JSON/INSERT: the selected cells, or the whole row when only
/// one cell is selected (a one-column INSERT is rarely what anyone wants).
fn export_selection<'a>(state: &GridState, input: &'a GridInput<'_>) -> Option<Selection<'a>> {
    let ((r0, c0), (r1, c1)) = state.range()?;

    if (r0, c0) != (r1, c1) {
        return selection(state, input);
    }

    let columns: Vec<&ColumnMeta> = input.table.columns.iter().collect();
    let rows = vec![(0..columns.len()).map(|c| display(input, r0, c)).collect()];
    Some(Selection { columns, rows })
}

fn copy(ui: &Ui, text: String, what: &str, actions: &mut Vec<GridAction>) {
    ui.ctx().copy_text(text);
    actions.push(GridAction::Toast(format!("Copied {what}")));
}

fn keyboard(
    ui: &mut Ui,
    state: &mut GridState,
    input: &mut GridInput<'_>,
    rows: usize,
    page: i64,
    actions: &mut Vec<GridAction>,
) {
    let columns = input.table.columns.len();

    if rows == 0 || columns == 0 {
        return;
    }

    let (copy_pressed, with_names, select_all, moves, edit_key, null_key) = ui.input_mut(|i| {
        let with_names = i.modifiers.shift;
        let copy = i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::C)
            || i.consume_key(Modifiers::COMMAND, Key::C)
            || i.events.iter().any(|e| matches!(e, egui::Event::Copy));
        let all = i.consume_key(Modifiers::COMMAND, Key::A);
        let mut moves = Vec::new();

        for (key, delta) in [
            (Key::ArrowUp, (-1i64, 0i64)),
            (Key::ArrowDown, (1, 0)),
            (Key::ArrowLeft, (0, -1)),
            (Key::ArrowRight, (0, 1)),
            (Key::PageUp, (-page, 0)),
            (Key::PageDown, (page, 0)),
        ] {
            if i.consume_key(Modifiers::SHIFT, key) {
                moves.push((delta, true));
            }

            if i.consume_key(Modifiers::NONE, key) {
                moves.push((delta, false));
            }
        }

        let edit = i.consume_key(Modifiers::NONE, Key::F2) || i.consume_key(Modifiers::NONE, Key::Enter);
        let null = i.consume_key(Modifiers::COMMAND, Key::Num0);
        (copy, with_names, all, moves, edit, null)
    });

    if select_all {
        state.anchor = Some((0, 0));
        state.cursor = Some((rows - 1, columns - 1));
    }

    for ((dr, dc), extend) in moves {
        let (row, col) = state.cursor.unwrap_or((0, 0));
        let row = (row as i64 + dr).clamp(0, rows as i64 - 1) as usize;
        let col = (col as i64 + dc).clamp(0, columns as i64 - 1) as usize;
        state.cursor = Some((row, col));

        if !extend {
            state.anchor = Some((row, col));
        }

        state.reveal_row = Some(row);
        ui.ctx().request_repaint();
    }

    if copy_pressed && let Some(selected) = selection(state, input) {
        let count = selected.rows.len();
        copy(
            ui,
            export::to_tsv(&selected, with_names),
            &format!("{count} row{}", if count == 1 { "" } else { "s" }),
            actions,
        );
    }

    if edit_key && let Some((row, col)) = state.cursor {
        start_edit(state, input, row, col);
    }

    if null_key
        && let Some((row, col)) = state.cursor
        && editable(input, row, col)
    {
        let table = input.table;

        if let Some(edit) = input.edit.as_mut() {
            edit.set(table, row, col, None);
        }
    }
}

/// One line for each foreign key of the column: opens the row it points to.
fn follow_items(ui: &mut Ui, input: &GridInput<'_>, (row, col): (usize, usize), actions: &mut Vec<GridAction>) {
    use egui_phosphor::regular as icon;

    for link in input.links.iter().filter(|link| link.columns.contains(&col)) {
        let target = link.target;
        let values: Vec<_> = link
            .columns
            .iter()
            .zip(&target.ref_columns)
            .map(|(col, name)| (name.as_str(), input.table.columns[*col].kind, display(input, row, *col)))
            .collect();
        let shown: Vec<String> = values
            .iter()
            .map(|(name, _, value)| format!("{name} = {}", value.map_or("NULL".into(), |v| first_line(v, 24))))
            .collect();
        let condition = export::key_condition(input.engine, &values);
        // The values that a new row does not name come from the server.
        let reason = if row >= input.table.row_count() {
            Some("Apply the new row first")
        } else if values.iter().any(|(_, _, value)| value.is_none()) {
            Some("This row points to nothing")
        } else if condition.is_none() {
            Some("The value is not fully loaded")
        } else {
            None
        };
        let label = format!(
            "{}  Go to {} where {}",
            icon::ARROW_RIGHT,
            target.ref_table,
            shown.join(" and ")
        );
        let item = ui
            .add_enabled(reason.is_none(), egui::Button::new(label))
            .on_disabled_hover_text(reason.unwrap_or_default());

        if item.clicked() {
            actions.extend(condition.map(|condition| GridAction::Follow {
                schema: target.ref_schema.clone(),
                table: target.ref_table.clone(),
                condition,
            }));
            ui.close();
        }
    }
}

fn context_menu(ui: &mut Ui, state: &mut GridState, input: &mut GridInput<'_>, actions: &mut Vec<GridAction>) {
    use egui_phosphor::regular as icon;

    let has_selection = state.range().is_some();
    let mut item = |label: &str, keys: &str| {
        let button = egui::Button::new(label).shortcut_text(keys);
        let clicked = ui.add_enabled(has_selection, button).clicked();

        if clicked {
            ui.close();
        }

        clicked
    };
    let copied = if item(&format!("{}  Copy", icon::COPY), "Ctrl+C") {
        selection(state, input).map(|s| (export::to_tsv(&s, false), "cells"))
    } else if item("     Copy with column names", "Ctrl+Shift+C") {
        selection(state, input).map(|s| (export::to_tsv(&s, true), "with column names"))
    } else if item("     Copy as CSV", "") {
        export_selection(state, input).map(|s| (export::to_csv(&s), "as CSV"))
    } else if item("     Copy as JSON", "") {
        export_selection(state, input).map(|s| (export::to_json(&s), "as JSON"))
    } else if item("     Copy as INSERT", "") {
        export_selection(state, input).map(|s| (export::to_insert(&s, input.engine, &input.table_name), "as INSERT"))
    } else {
        None
    };

    if let Some((text, what)) = copied {
        copy(ui, text, what, actions);
    }

    if ui
        .button(format!("{}  Save loaded rows as CSV…", icon::DOWNLOAD_SIMPLE))
        .clicked()
    {
        actions.push(GridAction::SaveCsv);
        ui.close();
    }

    let export = ui
        .add_enabled(
            input.export_blocked.is_none(),
            egui::Button::new(format!("{}  Export all rows to CSV…", icon::FILE_CSV)),
        )
        .on_hover_text("Runs the query again and saves every row and every full value")
        .on_disabled_hover_text(input.export_blocked.as_deref().unwrap_or_default());

    if export.clicked() {
        actions.push(GridAction::ExportCsv);
        ui.close();
    }

    if input.view.is_some()
        && let Some((row, col)) = state.cursor
        && row < input.table.row_count()
    {
        ui.separator();
        let column = &input.table.columns[col];
        let value = input.table.get(row, col);

        for (matches, label) in [(true, "Show only rows with"), (false, "Hide rows with")] {
            let shown = value.map_or("NULL".into(), |v| first_line(v, 24));
            let glyph = if matches { icon::FUNNEL } else { "    " };
            let condition = export::cell_condition(input.engine, column, value, matches);

            if ui
                .add_enabled(
                    condition.is_some(),
                    egui::Button::new(format!("{glyph}  {label} {} = {shown}", column.name)),
                )
                .clicked()
            {
                actions.extend(condition.map(GridAction::Filter));
                ui.close();
            }
        }
    }

    if let Some(cell) = state.cursor
        && input.links.iter().any(|link| link.columns.contains(&cell.1))
    {
        ui.separator();
        follow_items(ui, input, cell, actions);
    }

    if let Some((row, col)) = state.cursor
        && input.table.get(row, col).is_some_and(is_cut)
    {
        ui.separator();

        if ui
            .button(format!("{}  Load full value", icon::ARROWS_OUT_SIMPLE))
            .clicked()
        {
            actions.push(GridAction::LoadFullValue(row, col));
            ui.close();
        }
    }

    if input.edit.is_some() {
        ui.separator();
        let current = state.cursor;
        let can_edit = current.is_some_and(|(row, col)| editable(input, row, col));

        if ui
            .add_enabled(
                can_edit,
                egui::Button::new(format!("{}  Edit cell", icon::PENCIL_SIMPLE)).shortcut_text("F2"),
            )
            .clicked()
        {
            if let Some((row, col)) = current {
                start_edit(state, input, row, col);
            }

            ui.close();
        }

        if ui
            .add_enabled(can_edit, egui::Button::new("     Set NULL").shortcut_text("Ctrl+0"))
            .clicked()
        {
            if let Some((row, col)) = current {
                let table = input.table;

                if let Some(edit) = input.edit.as_mut() {
                    edit.set(table, row, col, None);
                }
            }

            ui.close();
        }

        let rows = state.selected_rows();

        if ui
            .add_enabled(
                rows.is_some() && !input.locked,
                egui::Button::new(format!("{}  Delete row", icon::TRASH)),
            )
            .clicked()
        {
            let table_rows = input.table.row_count();

            if let (Some(edit), Some(rows)) = (input.edit.as_mut(), rows) {
                edit.toggle_delete(rows, table_rows);
            }

            ui.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::result::{ColKind, ColumnMeta};

    use crate::db::TableDetail;
    use crate::ui::app::{Detail, TabKind};
    use crate::ui::test_window::{CTRL, NONE, Window};
    use crate::worker::{Command, Event};

    /// The tab of `users (id, name)` with one row, whose names are foreign keys.
    fn users(keys: Vec<ForeignKey>) -> Window {
        let mut window = Window::new("SELECT 1");
        window.app.activate(0);
        let detail = Detail::Ready(TableDetail {
            foreign_keys: keys,
            ..Default::default()
        });
        let cache = window.app.cache_mut().unwrap();
        cache.details.insert(("public".into(), "users".into()), detail);
        window.wait();
        window
    }

    fn key(columns: &[&str], table: &str, ref_columns: &[&str]) -> ForeignKey {
        let list = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect();
        ForeignKey {
            name: format!("to_{table}"),
            columns: list(columns),
            ref_schema: "other".into(),
            ref_table: table.into(),
            ref_columns: list(ref_columns),
            ..Default::default()
        }
    }

    /// The lines of the menu of a cell that lead to other tables.
    fn follow_lines(window: &mut Window, cell: &str) -> Vec<String> {
        window.menu_at(window.place(cell).center());
        let lines = window.texts.iter().filter(|(text, _)| text.contains("Go to"));
        lines
            .map(|(text, _)| text[text.find("Go to").unwrap()..].to_owned())
            .collect()
    }

    #[test]
    fn a_cell_leads_to_the_row_of_its_foreign_key() {
        let keys = vec![
            key(&["name"], "people", &["full name"]),
            key(&["id", "name"], "pairs", &["a", "b"]),
            key(&["gone"], "missing", &["id"]),
        ];
        let mut window = users(keys);
        let lines = follow_lines(&mut window, "Zoë");
        assert_eq!(
            lines,
            [
                "Go to people where full name = Zoë",
                "Go to pairs where a = 1 and b = Zoë"
            ]
        );
        let tabs = window.app.tabs.len();
        window.click_at(window.place("a = 1 and b = Zoë").center());
        assert_eq!(window.app.tabs.len(), tabs + 1);
        let tab = window.app.active_tab().unwrap();
        assert_eq!(
            tab.kind,
            TabKind::Table {
                schema: "other".into(),
                table: "pairs".into()
            }
        );
        let limit = window.app.settings.table_rows;
        assert_eq!(
            tab.editor.text,
            format!("SELECT * FROM \"other\".\"pairs\" WHERE \"a\" = '1' AND \"b\" = 'Zoë' LIMIT {limit}")
        );

        // The row that the user came from is where it was.
        window.app.activate(0);
        window.wait();
        window.menu_at(window.place("id").center() + vec2(0.0, HEADER_HEIGHT));
        assert!(!window.texts.iter().any(|(text, _)| text.contains("Go to people")));
        assert!(window.texts.iter().any(|(text, _)| text.contains("Go to pairs")));
    }

    /// The table tab, with `Zoë!` typed into the cell that has `Zoë`.
    fn typing() -> Window {
        let mut window = users(Vec::new());
        window.click_at(window.place("Zoë").center());
        window.press(NONE, Key::F2);
        window.press(NONE, Key::End);
        window.type_text("!");
        let tab = &window.app.tabs[0];
        assert!(tab.grid.is_editing() && tab.pending_edits() == 0);
        while window.commands.try_recv().is_ok() {}
        window
    }

    fn change(window: &Window) -> Option<&str> {
        let edit = window.app.tabs[0].edit.as_ref().unwrap();
        edit.changes.get(&(0, 1)).and_then(|value| value.as_deref())
    }

    #[test]
    fn a_click_in_the_toolbar_keeps_the_open_cell() {
        let mut window = typing();
        let run = window.place("  Run").center();
        window.click_at(run);
        assert_eq!(change(&window), Some("Zoë!"));
        assert_eq!(window.app.toasts.last(), Some("Apply or revert your changes first"));
        assert!(!window.app.tabs[0].is_running() && window.commands.try_recv().is_err());

        // What Apply shows is what it sends.
        window.app.tabs[0].edit.as_mut().unwrap().clear();
        let new = BTreeMap::from([(1, Some("new".into()))]);
        window.app.tabs[0].edit.as_mut().unwrap().added.push(new);
        window.wait();
        window.click_at(window.place("Zoë").center());
        window.press(NONE, Key::F2);
        window.type_text("?");
        let apply = window.place("Apply (1)").center();
        window.click_at(apply);
        let Some(crate::ui::dialogs::Dialog::ApplyPreview { preview, count, .. }) = window.app.dialogs.last() else {
            panic!("no preview");
        };
        assert!(*count == 2 && preview.contains('?'), "{preview}");
        assert_eq!(window.app.tabs[0].pending_edits(), 2);
    }

    #[test]
    fn revert_and_delete_end_the_open_cell_first() {
        let mut window = typing();
        let new = BTreeMap::from([(1, Some("new".into()))]);
        window.app.tabs[0].edit.as_mut().unwrap().added.push(new);
        window.wait();
        let revert = window.place("Revert").center();
        window.click_at(revert);
        assert!(!window.app.tabs[0].grid.is_editing());
        assert_eq!(window.app.tabs[0].pending_edits(), 0);

        // The first of two new rows goes, and its open cell with it.
        let tab = &mut window.app.tabs[0];
        let rows = tab.results[0].table.row_count();
        let new = |name: &str| BTreeMap::from([(1, Some(name.to_owned()))]);
        tab.edit.as_mut().unwrap().added = vec![new("first"), new("second")];
        tab.grid.select_for_test(rows, 1);
        window.wait();
        window.press(NONE, Key::F2);
        window.type_text("x");
        assert!(window.app.tabs[0].grid.is_editing());
        let delete = window.place("Delete row").center();
        window.click_at(delete);
        let added = &window.app.tabs[0].edit.as_ref().unwrap().added;
        assert_eq!(added[..], [new("second")]);
    }

    #[test]
    fn a_new_view_keeps_the_open_cell() {
        let mut window = typing();
        window.app.tabs[0].view.limit = 1;
        window.app.tabs[0].view.filters.push("a = 1".into());
        window.wait();
        let more = window.place("Show 10").center();
        let filter = window.texts.iter().find(|(text, _)| text.starts_with("a = 1"));
        let filter = filter.unwrap().1.center();
        window.click_at(more);
        assert_eq!(change(&window), Some("Zoë!"));

        window.app.tabs[0].edit.as_mut().unwrap().clear();
        window.wait();
        window.click_at(window.place("Zoë").center());
        window.press(NONE, Key::F2);
        window.type_text("?");
        window.click_at(filter);
        assert!(change(&window).is_some_and(|text| text.contains('?')));
        assert_eq!(window.app.tabs[0].view.filters.len(), 1);
        assert!(!window.app.tabs[0].is_running());

        // Closing the other tabs leaves the one with the text.
        let mut window = typing();
        let other = window.app.tabs[1].id;
        window.app.close_other_tabs(other);
        assert_eq!((window.app.tabs.len(), change(&window)), (2, Some("Zoë!")));
        assert!(window.app.dialogs.is_empty(), "it stays without a question");
    }

    #[test]
    fn a_click_on_the_arrow_of_a_column_sorts() {
        use egui_phosphor::regular as icon;
        let sorted = |window: &Window| window.app.tabs[0].view.sort.clone();
        let click_arrow = |window: &mut Window| {
            let name = window.place("name");
            window.frame(vec![egui::Event::PointerMoved(name.center())], NONE);
            window.frame(Vec::new(), NONE);
            let glyphs = [icon::ARROWS_DOWN_UP, icon::ARROW_UP, icon::ARROW_DOWN];
            let mut arrows = window.texts.iter();
            let arrow = arrows.find(|(text, at)| {
                glyphs.contains(&text.as_str()) && at.left() > name.left() && at.y_range().intersects(name.y_range())
            });
            let place = arrow.expect("no arrow").1.center();
            window.click_at(place);
        };
        let mut window = users(Vec::new());
        click_arrow(&mut window);
        assert_eq!(sorted(&window), Some(("name".into(), false)));
        assert!(window.app.tabs[0].editor.text.contains("ORDER BY"));

        // With an open cell its text comes first.
        let mut window = typing();
        click_arrow(&mut window);
        assert_eq!((sorted(&window), change(&window)), (None, Some("Zoë!")));
    }

    #[test]
    fn a_drag_counts_from_where_it_was_pressed() {
        let drag = |window: &mut Window, from: Pos2, by: Vec2| {
            let button = |pos, pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: NONE,
            };
            window.frame(vec![egui::Event::PointerMoved(from)], NONE);
            window.frame(vec![button(from, true)], NONE);

            for step in 1..=4 {
                window.frame(vec![egui::Event::PointerMoved(from + by * step as f32 / 4.0)], NONE);
            }

            window.frame(vec![button(from + by, false)], NONE);
            window.wait();
        };
        let mut window = users(Vec::new());
        let widths = window.app.tabs[0].grid.widths.clone();
        let header = window.place("name");
        // The border between the two columns.
        let border = pos2(window.place("Zoë").left() - CELL_PAD, header.center().y);
        drag(&mut window, border + vec2(1.0, 0.0), vec2(40.0, 0.0));
        let wider = window.app.tabs[0].grid.widths.clone();
        assert!((wider[0] - widths[0] - 40.0).abs() < 0.5, "{widths:?} {wider:?}");
        assert_eq!(wider[1], widths[1]);

        // Pressed at the right end of a cell, and drawn into the next one.
        let border = window.place("Zoë");
        let from = pos2(border.left() - CELL_PAD - 2.0, border.center().y);
        drag(&mut window, from, vec2(40.0, 0.0));
        assert_eq!(window.app.tabs[0].grid.range(), Some(((0, 0), (0, 1))));
    }

    #[test]
    fn apply_asks_nothing_if_the_open_cell_takes_the_change_back() {
        let mut window = typing();
        window.press(NONE, Key::Enter);
        window.press(NONE, Key::F2);
        window.press(NONE, Key::End);
        window.press(NONE, Key::Backspace);
        let apply = window.place("Apply (1)").center();
        window.click_at(apply);
        assert!(window.app.dialogs.is_empty());
        assert_eq!(window.app.tabs[0].pending_edits(), 0);
    }

    /// The question before the change to `Zoë!` is sent, and the SQL it shows.
    fn previewed() -> (Window, String) {
        let mut window = typing();
        window.press(NONE, Key::Enter);
        window.click_at(window.place("Apply (1)").center());
        let Some(crate::ui::dialogs::Dialog::ApplyPreview { preview, .. }) = window.app.dialogs.last() else {
            panic!("no preview");
        };
        let shown = preview.clone();
        assert!(shown.contains("Zoë!"));
        (window, shown)
    }

    /// Presses Apply in the question. Returns the run and the SQL it sent.
    fn confirm(window: &mut Window) -> (u64, String) {
        let button = window.texts.iter().rfind(|(text, _)| text == "Apply");
        let button = button.unwrap().1.center();
        window.click_at(button);
        let sent = std::iter::from_fn(|| window.commands.try_recv().ok()).find_map(|command| match command {
            Command::Apply { run_id, statements, .. } => Some((run_id, crate::editsql::preview(&statements))),
            _ => None,
        });
        sent.expect("nothing was sent")
    }

    #[test]
    fn keys_do_not_reach_the_grid_under_a_dialog() {
        let (mut window, shown) = previewed();
        window.press(CTRL, Key::Num0);
        window.press(NONE, Key::ArrowLeft);
        window.press(NONE, Key::F2);
        window.type_text("9");
        assert!(!window.app.tabs[0].grid.is_editing());
        assert_eq!(change(&window), Some("Zoë!"));
        assert_eq!(confirm(&mut window).1, shown);

        // What the preview shows is sent, whatever happened to the rows.
        let (mut window, shown) = previewed();
        let tab = &mut window.app.tabs[0];
        let edit = tab.edit.as_mut().unwrap();
        edit.set(&tab.results[0].table, 0, 1, None);
        assert_eq!(confirm(&mut window).1, shown);

        // The same under the question before a dangerous statement.
        let mut window = users(Vec::new());
        window.click_at(window.place("Zoë").center());
        window.app.run_sql("DELETE FROM users".into(), 1, true);
        window.wait();
        assert_eq!(window.app.dialogs.len(), 1);
        window.press(CTRL, Key::Num0);
        window.press(NONE, Key::F2);
        assert!(!window.app.tabs[0].grid.is_editing());
        assert_eq!(window.app.tabs[0].pending_edits(), 0);
    }

    /// Tries to change a cell with the keyboard, the mouse and the toolbar.
    fn try_to_edit(window: &mut Window, text: &str) {
        let before = window.app.tabs[0].pending_edits();
        window.click_at(window.place(text).center());
        window.press(NONE, Key::F2);
        assert!(!window.app.tabs[0].grid.is_editing());
        window.press(CTRL, Key::Num0);
        window.click_at(window.place("Add row").center());
        window.click_at(window.place("Delete row").center());
        let edit = window.app.tabs[0].edit.as_ref().unwrap();
        assert!(edit.added.is_empty() && edit.deleted.is_empty());
        assert_eq!(window.app.tabs[0].pending_edits(), before);
    }

    #[test]
    fn nothing_can_be_typed_into_rows_that_are_about_to_go() {
        // While the changes are sent.
        let (mut window, _) = previewed();
        let (run_id, _) = confirm(&mut window);
        assert!(window.shows("Applying…"));
        try_to_edit(&mut window, "Zoë!");
        window.click_at(window.place("Revert").center());
        assert_eq!(change(&window), Some("Zoë!"));
        let session = window.app.tabs[0].session.unwrap();
        let failed = Err(crate::db::DbError::new("no"));
        window.app.handle_event(Event::Applied {
            session,
            run_id,
            result: failed,
            in_transaction: false,
        });
        window.wait();
        assert_eq!(change(&window), Some("Zoë!"));
        assert!(!window.app.edits_locked(0), "they can be changed again");

        // While a run waits for its connection, the old rows are still there.
        let mut window = users(Vec::new());
        let id = window.app.tabs[0].connection.clone();
        window.app.forget_sessions(&id);
        window.wait();
        window.click_at(window.place("  Run").center());
        assert!(window.app.tabs[0].is_connecting());
        try_to_edit(&mut window, "Zoë");
    }

    #[test]
    fn changes_are_not_sent_to_another_server() {
        let (mut window, _) = previewed();
        window.app.dialogs.clear();
        let id = window.app.tabs[0].connection.clone();
        window.app.connections[0].host = "other.example".into();
        window.app.forget_sessions(&id);
        window.wait();

        // A plan opens a session to the new server, and the old rows stay.
        window.click_at(window.place("  Plan").center());
        let session = window.app.tabs[0].session.expect("a new session");
        window.app.tabs[0].running = None;
        window.app.tabs[0].pending = None;
        window.wait();
        while window.commands.try_recv().is_ok() {}
        window.click_at(window.place("Apply (1)").center());
        assert!(window.app.dialogs.is_empty());
        assert_eq!(window.app.toasts.last(), Some(crate::ui::app::OLD_ROWS));

        // Not from an open preview either, and no full value is asked for.
        let tab = window.app.tabs[0].id;
        window.app.apply_edits(tab, Vec::new());
        window.app.request_full_value(tab, 0, 1);
        assert!(window.commands.try_recv().is_err());
        assert_eq!(window.app.tabs[0].session, Some(session));
        assert_eq!(change(&window), Some("Zoë!"));

        // Reverted and run again, the rows are from the new server.
        window.click_at(window.place("Revert").center());
        window.click_at(window.place("  Run").center());
        assert!(!window.app.tabs[0].connection_changed());
    }

    #[test]
    fn a_connection_edited_during_a_run_is_used_by_the_next_one() {
        let edit = |window: &mut Window| {
            let id = window.app.tabs[0].connection.clone();
            window.app.connections[0].host = "other.example".into();
            window.app.forget_sessions(&id);
        };
        let finished = |window: &mut Window, in_transaction: bool, lost: bool| {
            let tab = &window.app.tabs[0];
            window.app.handle_event(Event::RunFinished {
                session: tab.session.unwrap(),
                run_id: tab.running.as_ref().unwrap().run_id,
                result: if lost {
                    Err(crate::db::DbError::lost("gone"))
                } else {
                    Ok(())
                },
                elapsed: std::time::Duration::ZERO,
                in_transaction,
                connection: Some(1),
            });
            window.wait();
            while window.commands.try_recv().is_ok() {}
        };
        // The hosts that a run opens, and the sessions that it runs in.
        let run = |window: &mut Window| {
            while window.commands.try_recv().is_ok() {}
            window.click_at(window.place("  Run").center());
            let (mut hosts, mut sessions) = (Vec::new(), Vec::new());
            while let Ok(command) = window.commands.try_recv() {
                match command {
                    Command::Open { request, .. } => hosts.push(request.connection.host),
                    Command::Execute { session, .. } => sessions.push(session),
                    _ => {}
                }
            }
            (hosts, sessions)
        };
        let new_host = (vec!["other.example".to_owned()], Vec::new());

        let mut window = users(Vec::new());
        let old = window.app.tabs[0].session.unwrap();
        assert_eq!(run(&mut window), (Vec::new(), vec![old]));
        edit(&mut window);
        assert_eq!(window.app.tabs[0].session, Some(old), "the run goes on");
        finished(&mut window, false, false);
        assert!(window.app.tabs[0].connection_changed());
        assert_eq!(run(&mut window), new_host);

        // An open transaction is ended where it was begun.
        let mut window = users(Vec::new());
        let old = window.app.tabs[0].session.unwrap();
        run(&mut window);
        finished(&mut window, true, false);
        edit(&mut window);
        assert_eq!(run(&mut window), (Vec::new(), vec![old]));
        finished(&mut window, false, false);
        assert_eq!(run(&mut window), new_host);

        // Rows read in that transaction are not changed on the new server.
        let mut window = typing();
        window.press(NONE, Key::Enter);
        let tab = &mut window.app.tabs[0];
        let old = tab.session.unwrap();
        tab.in_transaction = true;
        edit(&mut window);
        // As another run in the transaction leaves it.
        let tab = &mut window.app.tabs[0];
        tab.source.as_mut().unwrap().refused = None;
        tab.edit = Some(users(Vec::new()).app.tabs[0].edit.take().unwrap());
        tab.in_transaction = false;
        let table = &tab.results[0].table;
        tab.edit.as_mut().unwrap().set(table, 0, 1, Some("new".into()));
        window.wait();
        window.click_at(window.place("  Plan").center());
        assert_ne!(window.app.tabs[0].session, Some(old));
        assert!(window.app.tabs[0].connection_changed());
        window.app.tabs[0].running = None;
        window.app.tabs[0].pending = None;
        window.wait();
        window.click_at(window.place("Apply (1)").center());
        assert_eq!(window.app.toasts.last(), Some(crate::ui::app::OLD_ROWS));

        // Reconnect does not go back to the old server.
        let mut window = users(Vec::new());
        run(&mut window);
        edit(&mut window);
        finished(&mut window, false, true);
        let tab = window.app.tabs[0].id;
        window.app.reconnect_tab(tab);
        assert!(matches!(window.commands.try_recv(), Ok(Command::Close { .. })));
        assert_eq!(run(&mut window), new_host);

        // It waits for what still runs there.
        let mut window = users(Vec::new());
        run(&mut window);
        edit(&mut window);
        let (tab, session) = (window.app.tabs[0].id, window.app.tabs[0].session);
        while window.commands.try_recv().is_ok() {}
        window.app.reconnect_tab(tab);
        assert!(window.app.tabs[0].session == session && window.app.tabs[0].is_running());
        assert!(window.commands.try_recv().is_err());

        // The button goes away, also when the edit came after the error.
        let mut window = users(Vec::new());
        run(&mut window);
        finished(&mut window, false, true);
        edit(&mut window);
        window.wait();
        assert!(window.shows("Reconnect"));
        window.click_at(window.place("Reconnect").center());
        assert!(!window.shows("Reconnect"));
        assert!(
            window
                .app
                .toasts
                .last()
                .is_some_and(|text| text.contains("opens a new connection"))
        );
        assert_eq!(run(&mut window), new_host);

        // So does the one of a plan.
        let mut window = users(Vec::new());
        window.click_at(window.place("  Plan").center());
        edit(&mut window);
        let tab = &window.app.tabs[0];
        window.app.handle_event(Event::Explained {
            session: tab.session.unwrap(),
            run_id: tab.running.as_ref().unwrap().run_id,
            result: Err(crate::db::DbError::lost("gone")),
            elapsed: std::time::Duration::ZERO,
            in_transaction: false,
            new_connection: false,
            transaction_lost: false,
        });
        window.wait();
        window.click_at(window.place("Reconnect").center());
        assert!(!window.shows("Reconnect") && window.app.tabs[0].plan.is_none());
        assert_eq!(run(&mut window), new_host);
    }

    #[test]
    fn a_full_memory_does_not_drop_the_open_cell() {
        let mut window = users(Vec::new());
        let columns = window.app.tabs[0].results[0].table.columns.clone();
        window.app.activate(1);
        window.app.run_sql("SELECT 1".into(), 1, false);
        let tab = &window.app.tabs[1];
        let session = tab.session.unwrap();
        window.app.handle_event(Event::Opened {
            session,
            result: Ok(crate::db::ServerInfo {
                product: "test".into(),
                elapsed: std::time::Duration::ZERO,
                database: "db".into(),
            }),
        });
        let run_id = window.app.tabs[1].running.as_ref().unwrap().run_id;
        let exec = |event| Event::Exec { session, run_id, event };
        let big = "x".repeat(1024 * 1024);
        let batch = || {
            let mut table = ResultTable::new(columns.clone());
            table.push_row([Some("1"), Some(big.as_str())]);
            exec(crate::db::ExecEvent::Rows(table))
        };
        window.app.handle_event(exec(crate::db::ExecEvent::ResultStarted {
            columns: columns.clone(),
        }));

        window.app.activate(0);
        window.wait();
        window.click_at(window.place("Zoë").center());
        window.press(NONE, Key::F2);
        window.press(NONE, Key::End);
        window.type_text("!");
        (0..41).for_each(|_| window.app.handle_event(batch()));

        // The rows arrive right after the user went to the other tab.
        let (events, received) = std::sync::mpsc::channel();
        window.app.worker.events = received;
        window.app.activate(1);
        events.send(batch()).unwrap();
        window.wait();
        assert!(!window.app.tabs[0].evicted);
        assert_eq!(change(&window), Some("Zoë!"));
    }

    #[test]
    fn closing_or_leaving_the_tab_keeps_the_open_cell() {
        let mut window = typing();
        window.app.close_tab(0, crate::ui::app::Answered::Nothing);
        assert!(matches!(
            window.app.dialogs.last(),
            Some(crate::ui::dialogs::Dialog::DiscardEdits { count: 1, .. })
        ));

        let mut window = typing();
        window.app.activate(1);
        window.wait();
        assert_eq!(change(&window), Some("Zoë!"));

        let mut window = typing();
        assert!(!window.close(), "it asks first");
        assert_eq!(change(&window), Some("Zoë!"));

        // One that was only opened is no change, also in a new row.
        let mut window = users(Vec::new());
        window.click_at(window.place("Zoë").center());
        let tab = &mut window.app.tabs[0];
        tab.edit.as_mut().unwrap().added.push(BTreeMap::new());
        tab.grid.select_for_test(tab.results[0].table.row_count(), 1);
        window.wait();
        window.press(NONE, Key::F2);
        assert!(window.app.tabs[0].grid.is_editing());
        window.press(NONE, Key::Enter);
        assert!(!window.app.tabs[0].grid.is_editing());
        assert_eq!(window.app.tabs[0].pending_edits(), 0);
        window.click_at(window.place("Zoë").center());
        window.press(NONE, Key::F2);
        window.app.activate(1);
        window.wait();
        assert_eq!(window.app.tabs[0].pending_edits(), 0);
    }

    #[test]
    fn an_edited_value_is_followed_as_shown() {
        let mut window = users(vec![key(&["name"], "people", &["id"])]);
        let tab = &mut window.app.tabs[0];
        let table = &tab.results[0].table;
        tab.edit.as_mut().unwrap().set(table, 0, 1, Some("Bob".into()));
        window.wait();
        assert_eq!(follow_lines(&mut window, "Bob"), ["Go to people where id = Bob"]);
        window.click_at(window.place("where id = Bob").center());
        assert!(window.app.active_tab().unwrap().editor.text.contains("\"id\" = 'Bob'"));
        assert_eq!(window.app.tabs[0].pending_edits(), 1, "the edit stays");
    }

    #[test]
    fn a_row_without_a_whole_value_leads_nowhere() {
        let keys = || vec![key(&["name"], "people", &["id"])];
        let cut = crate::result::cut_long(&"x".repeat(5000)).into_owned();

        for value in [None, Some(cut)] {
            let mut window = users(keys());
            let tab = &mut window.app.tabs[0];
            let table = &tab.results[0].table;
            tab.edit.as_mut().unwrap().set(table, 0, 1, value);
            window.wait();
            let cell = window.place("name").center() + vec2(0.0, HEADER_HEIGHT);
            window.menu_at(cell);
            let tabs = window.app.tabs.len();
            let line = window.texts.iter().find(|(text, _)| text.contains("Go to people"));
            let line = line.expect("the line shows why").1;
            window.click_at(line.center());
            assert_eq!(window.app.tabs.len(), tabs);
        }

        // The server fills in what a new row does not name.
        let mut window = users(keys());
        let edit = window.app.tabs[0].edit.as_mut().unwrap();
        edit.added.push(BTreeMap::from([(1, Some("new one".into()))]));
        window.wait();
        assert_eq!(
            follow_lines(&mut window, "new one"),
            ["Go to people where id = new one"]
        );
        let tabs = window.app.tabs.len();
        window.click_at(window.place("where id = new one").center());
        assert_eq!(window.app.tabs.len(), tabs);
    }

    #[test]
    fn only_the_unchanged_rows_of_a_table_lead_on() {
        let mut window = users(vec![key(&["name"], "people", &["id"])]);
        window.app.tabs[0]
            .editor
            .set_text("SELECT id, id AS name FROM users".into());
        window.wait();
        assert!(follow_lines(&mut window, "Zoë").is_empty());
    }

    #[test]
    fn rows_of_an_older_server_lead_nowhere() {
        let mut window = users(vec![key(&["name"], "people", &["id"])]);
        assert_eq!(follow_lines(&mut window, "Zoë").len(), 1);
        window.press(crate::ui::test_window::NONE, egui::Key::Escape);
        let connection = window.app.connections[0].id.clone();
        let cache = std::mem::take(&mut window.app.caches);
        window.app.forget_sessions(&connection);
        window.app.caches = cache;
        window.wait();
        assert!(follow_lines(&mut window, "Zoë").is_empty());
    }

    #[test]
    fn a_key_with_a_period_leads_nowhere() {
        let period = ForeignKey {
            period: true,
            ..key(&["name"], "people", &["id"])
        };
        let mut window = users(vec![period]);
        assert!(follow_lines(&mut window, "Zoë").is_empty());
    }

    #[test]
    fn a_read_only_connection_can_follow_keys() {
        let mut window = users(vec![key(&["name"], "people", &["id"])]);
        window.app.connections[0].read_only = true;
        window.app.prepare_table_edit(0);
        window.wait();
        assert!(window.app.tabs[0].edit.is_none());
        assert_eq!(follow_lines(&mut window, "Zoë"), ["Go to people where id = Zoë"]);
        window.click_at(window.place("where id = Zoë").center());
        let tab = window.app.active_tab().unwrap();
        assert!(tab.is_running() && tab.error.is_none());
    }

    fn table() -> ResultTable {
        let mut table = ResultTable::new(vec![
            ColumnMeta {
                name: "id".into(),
                type_name: "int".into(),
                kind: ColKind::Number,
            },
            ColumnMeta {
                name: "name".into(),
                type_name: "text".into(),
                kind: ColKind::Text,
            },
        ]);
        table.push_row([Some("1"), Some("a")]);
        table.push_row([Some("2"), Some("b")]);
        table
    }

    fn edit() -> TableEdit {
        TableEdit {
            target: EditTarget {
                engine: Engine::Postgres,
                schema: "s".into(),
                table: "t".into(),
                key_columns: vec!["id".into()],
                column_types: vec![],
            },
            key_cols: vec![0],
            editable_cols: vec![true, true],
            changes: BTreeMap::new(),
            deleted: BTreeSet::new(),
            added: Vec::new(),
        }
    }

    #[test]
    fn builds_row_edits_from_marks() {
        let table = table();
        let mut edit = edit();
        edit.set(&table, 0, 1, Some("A".into()));
        edit.set(&table, 1, 1, Some("b".into()));
        edit.deleted.insert(1);
        edit.added.push(BTreeMap::from([(0, Some("3".into())), (1, None)]));
        assert_eq!(edit.pending(), 3);

        let edits = edit.row_edits(&table);
        assert_eq!(
            edits,
            vec![
                RowEdit::Update {
                    key: vec![Some("1".into())],
                    changes: vec![("name".into(), Some("A".into()))],
                },
                RowEdit::Insert {
                    values: vec![("id".into(), Some("3".into())), ("name".into(), None)],
                },
                RowEdit::Delete {
                    key: vec![Some("2".into())],
                },
            ]
        );
    }

    #[test]
    fn deleting_rows_checks_bounds() {
        let table = table();
        let mut edit = edit();
        edit.added.push(BTreeMap::new());
        // Row 5 is past the one new row: nothing happens, nothing panics.
        edit.toggle_delete(1..=5, table.row_count());
        assert!(edit.added.is_empty());
        assert_eq!(edit.deleted, BTreeSet::from([1]));
        edit.toggle_delete(1..=1, table.row_count());
        assert!(edit.deleted.is_empty());
    }

    #[test]
    fn selection_stays_inside_the_grid() {
        let mut state = GridState {
            anchor: Some((0, 5)),
            cursor: Some((9, 5)),
            ..Default::default()
        };
        state.clamp(3, 2);
        assert_eq!(state.range(), Some(((0, 1), (2, 1))));
        state.clamp(0, 2);
        assert_eq!(state.range(), None);
    }

    #[test]
    fn setting_the_original_value_clears_the_change() {
        let table = table();
        let mut edit = edit();
        edit.set(&table, 0, 1, Some("x".into()));
        edit.set(&table, 0, 1, Some("a".into()));
        assert_eq!(edit.pending(), 0);
    }
}
