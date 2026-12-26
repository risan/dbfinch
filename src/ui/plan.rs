//! Shows an estimated plan: its steps as a tree, and beside it what the server
//! says about the selected one.

use std::collections::HashSet;
use std::time::Duration;

use egui::{Align2, Color32, EventFilter, Key, Modifiers, Rect, RichText, Sense, Stroke, Ui, Vec2, pos2, vec2};
use egui_phosphor::regular as icon;

use super::{connections, format_elapsed, format_number, widgets};
use crate::config::{Engine, EnvTag};
use crate::db::DbError;
use crate::plan::{Note, Plan, Step};
use crate::theme::{self, Palette};

const ROW_HEIGHT: f32 = 22.0;
const HEADER_HEIGHT: f32 = 24.0;
const PAD: f32 = 8.0;
/// The part of a row left of the name: the mark to fold it.
const CARET: f32 = 16.0;
const INDENT: f32 = 14.0;
const ROWS_WIDTH: f32 = 84.0;
const COST_WIDTH: f32 = 84.0;
const SHARE_WIDTH: f32 = 96.0;
/// The details are beside the steps from this width on, and below them if not.
const WIDE: f32 = 620.0;
/// Longer texts are cut in the details. The copied plan has all of them.
const MAX_TEXT: usize = 4_000;
const MAX_LINE: usize = 300;

/// The last plan of a tab, or why there is none.
pub struct PlanView {
    pub result: Result<Plan, DbError>,
    /// The start of the statement, on one line.
    sql: String,
    engine: Engine,
    elapsed: Duration,
    /// Shown in place of the results.
    pub shown: bool,
    folded: HashSet<(usize, usize)>,
    selected: Option<Row>,
    /// Not drawn yet: it starts at the top, wherever the last one was.
    is_new: bool,
    bytes: usize,
}

/// A line of the tree. The numbers are positions in the plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Statement(usize),
    Note(usize, usize),
    Step(usize, usize),
}

pub enum PlanAction {
    /// The text, and what to say about it.
    Copy(String, &'static str),
    Reconnect,
}

impl PlanView {
    pub fn new(engine: Engine, sql: String, result: Result<Plan, DbError>, elapsed: Duration) -> Self {
        let mut view = Self {
            bytes: result.as_ref().map_or(0, size_of_plan),
            result,
            sql: one_line(&sql),
            engine,
            elapsed,
            shown: true,
            folded: HashSet::new(),
            selected: None,
            is_new: true,
        };
        let rows = view.rows();
        let step = rows.iter().find(|row| matches!(row, Row::Step(..)));
        view.selected = step.or(rows.first()).copied();
        view
    }

    /// The memory it takes, about.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// The lines that are not folded away.
    fn rows(&self) -> Vec<Row> {
        let Ok(plan) = &self.result else {
            return Vec::new();
        };
        let mut rows = Vec::new();

        for (s, statement) in plan.statements.iter().enumerate() {
            // The user knows the text of the only one.
            if plan.statements.len() > 1 || statement.steps.is_empty() {
                rows.push(Row::Statement(s));
            }

            rows.extend((0..statement.notes.len()).map(|n| Row::Note(s, n)));
            let mut hidden_below = None;

            for (i, step) in statement.steps.iter().enumerate() {
                if hidden_below.is_some_and(|depth| step.depth > depth) {
                    continue;
                }

                hidden_below = self.folded.contains(&(s, i)).then_some(step.depth);
                rows.push(Row::Step(s, i));
            }
        }

        rows
    }

    fn step(&self, row: Row) -> Option<&Step> {
        match (row, &self.result) {
            (Row::Step(s, i), Ok(plan)) => plan.statements.get(s)?.steps.get(i),
            _ => None,
        }
    }

    fn has_children(&self, s: usize, i: usize) -> bool {
        let depth = |i| self.step(Row::Step(s, i)).map(|step| step.depth);
        depth(i + 1) > depth(i)
    }

    /// The step that reads from this one.
    fn parent(&self, s: usize, i: usize) -> Option<Row> {
        let depth = self.step(Row::Step(s, i))?.depth;
        let parent = (0..i).rev().find(|j| {
            let step = self.step(Row::Step(s, *j));
            step.is_some_and(|step| step.depth < depth)
        })?;
        Some(Row::Step(s, parent))
    }

    fn toggle(&mut self, s: usize, i: usize) {
        if !self.folded.remove(&(s, i)) {
            self.folded.insert((s, i));

            // The selected step may be one of those that are hidden now.
            if self.selected.is_some_and(|row| !self.rows().contains(&row)) {
                self.selected = Some(Row::Step(s, i));
            }
        }
    }

    /// Whether the key moved the selection.
    fn key(&mut self, key: Key, rows: &[Row]) -> bool {
        let Some(last) = rows.len().checked_sub(1) else {
            return false;
        };
        let at = self
            .selected
            .and_then(|selected| rows.iter().position(|row| *row == selected));
        let before = self.selected;

        match (key, self.selected) {
            (Key::ArrowDown, _) => self.selected = Some(rows[at.map_or(0, |at| (at + 1).min(last))]),
            (Key::ArrowUp, _) => self.selected = Some(rows[at.map_or(0, |at| at.saturating_sub(1))]),
            (Key::Home, _) => self.selected = Some(rows[0]),
            (Key::End, _) => self.selected = Some(rows[last]),
            (Key::ArrowLeft, Some(Row::Step(s, i))) => {
                if self.has_children(s, i) && !self.folded.contains(&(s, i)) {
                    self.toggle(s, i);
                } else if let Some(parent) = self.parent(s, i) {
                    self.selected = Some(parent);
                }
            }
            (Key::ArrowRight, Some(Row::Step(s, i))) if self.has_children(s, i) => {
                if self.folded.contains(&(s, i)) {
                    self.toggle(s, i);
                } else {
                    self.selected = Some(Row::Step(s, i + 1));
                }
            }
            _ => {}
        }

        self.selected != before
    }
}

fn size_of_plan(plan: &Plan) -> usize {
    let steps = plan.statements.iter().flat_map(|statement| &statement.steps);
    let size_of_step = |step: &Step| {
        let details = step.details.iter().map(|(label, text)| label.len() + text.len());
        size_of::<Step>() + step.name.len() + step.object.len() + details.sum::<usize>()
    };
    plan.raw.len() + steps.map(size_of_step).sum::<usize>()
}

/// The start of a text, on one line.
fn one_line(text: &str) -> String {
    let mut line = String::new();

    for word in text.split_whitespace() {
        if !line.is_empty() {
            line.push(' ');
        }

        line.push_str(word);

        if line.len() > MAX_LINE {
            return format!("{}…", start_of(&line, MAX_LINE));
        }
    }

    line
}

fn start_of(text: &str, bytes: usize) -> &str {
    &text[..text.floor_char_boundary(bytes)]
}

/// A number of rows or a cost, as short as it is still useful.
fn amount(number: f64) -> String {
    let digits = match number.abs() {
        n if n >= 1e15 => return format!("{number:.2e}"),
        n if n >= 100.0 => return format_number(number.round().max(0.0) as usize),
        n if n >= 1.0 => 2,
        n if n >= 1e-7 => 1 - n.log10().floor() as i32,
        _ => return "0".to_owned(),
    };
    let text = format!("{number:.*}", digits as usize);
    let text = text.trim_end_matches('0').trim_end_matches('.');
    text.to_owned()
}

fn percent(share: f64) -> String {
    match share * 100.0 {
        n if n > 0.0 && n < 0.5 => "<1%".to_owned(),
        n => format!("{n:.0}%"),
    }
}

fn warning_color(palette: &Palette) -> Color32 {
    palette.env_color(EnvTag::Staging)
}

/// `waiting` for the answer that will take its place.
pub fn show(ui: &mut Ui, tab_id: u64, view: &mut PlanView, waiting: bool, palette: &Palette) -> Option<PlanAction> {
    let mut action = None;

    if waiting {
        ui.horizontal(|ui| {
            ui.add_space(PAD);
            ui.add(egui::Spinner::new().size(14.0));
            widgets::muted(ui, palette, "Waiting for the new plan. This is the last one:");
        });
        ui.multiply_opacity(0.5);
    }

    let statement = |ui: &mut Ui| {
        let text = RichText::new(&view.sql).font(theme::mono()).color(palette.text_muted);
        ui.add(egui::Label::new(text).truncate());
    };
    let plan = match &view.result {
        Ok(plan) => plan,
        Err(error) => {
            egui::Frame::new().inner_margin(egui::Margin::same(8)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    widgets::muted(ui, palette, "No plan. The statement was not run.");
                    statement(ui);
                });
                ui.add_space(4.0);
                connections::error_box(ui, palette, &error.message);

                if error.lost && widgets::primary_button(ui, palette, "Reconnect").clicked() {
                    action = Some(PlanAction::Reconnect);
                }
            });
            return action;
        }
    };

    ui.add_space(3.0);
    ui.horizontal(|ui| {
        ui.add_space(PAD);
        widgets::muted(ui, palette, "Estimated plan. The statement was not run.");
        ui.label(RichText::new(format_elapsed(view.elapsed)).color(palette.text_faint))
            .on_hover_text("How long the server took to answer");

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add_space(6.0);
            let hint = match view.engine {
                Engine::SqlServer => {
                    "Copy the server's answer. Saved as a .sqlplan file, it opens in SQL Server Management Studio."
                }
                Engine::Postgres | Engine::MySql => "Copy the server's answer",
            };

            if widgets::tool_button(ui, icon::COPY, "Copy plan", hint).clicked() {
                action = Some(PlanAction::Copy(plan.raw.clone(), "Plan copied"));
            }

            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), statement);
        });
    });
    widgets::hairline(ui, palette);

    let nothing = plan.statements.is_empty().then_some("The server gave no steps.");

    if let Some(text) = plan.problem.as_deref().or(nothing) {
        egui::Frame::new().inner_margin(egui::Margin::same(8)).show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(text).color(palette.text_muted)).wrap());
        });
        return action;
    }

    let frame = egui::Frame::new()
        .fill(palette.panel)
        .inner_margin(egui::Margin::same(10))
        .stroke(Stroke::new(1.0, palette.border));
    let size = ui.available_size();

    if size.x >= WIDE {
        egui::Panel::right(("plan-details", tab_id))
            .resizable(true)
            .default_size(320.0)
            .size_range(200.0..=size.x * 0.6)
            .frame(frame)
            .show(ui, |ui| details(ui, view, palette, &mut action));
    } else {
        egui::Panel::bottom(("plan-details-below", tab_id))
            .resizable(true)
            .default_size(size.y * 0.4)
            .size_range(40.0..=(size.y * 0.7).max(40.0))
            .frame(frame)
            .show(ui, |ui| details(ui, view, palette, &mut action));
    }

    tree(ui, tab_id, view, palette);
    action
}

/// Where the columns are, from the left.
struct Columns {
    /// Where the name of a step and its table must end.
    text: f32,
    rows: f32,
    cost: f32,
    share: Option<f32>,
    right: f32,
    indent: f32,
}

impl Columns {
    fn new(view: &PlanView, rows: &[Row], width: f32) -> Self {
        let steps = || rows.iter().filter_map(|row| view.step(*row));
        let share = steps().any(|step| step.share.is_some());
        let right = width - PAD;
        let cost = right - if share { SHARE_WIDTH } else { 0.0 };
        let rows = cost - COST_WIDTH;
        // A number of rows is shorter than the title above it.
        let text = rows - ROWS_WIDTH;
        let deepest = steps().map(|step| step.depth).max().unwrap_or(0);
        // Every level is seen, and the deepest one still has room for its name.
        let room = (text - 200.0).max(20.0);

        Self {
            text,
            rows,
            cost,
            share: share.then_some(cost),
            right,
            indent: INDENT.min(room / deepest.max(1) as f32),
        }
    }
}

fn header(ui: &mut Ui, columns: &Columns, palette: &Palette) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), HEADER_HEIGHT), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, palette.panel);
    painter.hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0, palette.border));
    let title = |x: f32, align: Align2, text: &str| {
        let at = pos2(rect.left() + x, rect.center().y);
        painter.text(at, align, text, theme::medium(11.5), palette.text_muted)
    };
    title(PAD + CARET, Align2::LEFT_CENTER, "Step");

    let hint = |id: &str, place: Rect, text: &str| {
        ui.interact(place, ui.scope_id().with(("plan-header", id)), Sense::hover())
            .on_hover_text(text);
    };
    hint(
        "rows",
        title(columns.rows, Align2::RIGHT_CENTER, "Rows per execution"),
        "How many rows the server expects each time the step runs. A step can run many times.",
    );
    hint(
        "cost",
        title(columns.cost, Align2::RIGHT_CENTER, "Cost"),
        "What the server expects the step to cost, with those below it that it needs. It is the server's own unit, not a time.",
    );

    if columns.share.is_some() {
        hint(
            "share",
            title(columns.right, Align2::RIGHT_CENTER, "Own share"),
            "The step alone, without the steps below it, as a part of the whole statement",
        );
    }
}

fn tree(ui: &mut Ui, tab_id: u64, view: &mut PlanView, palette: &Palette) {
    ui.spacing_mut().item_spacing = Vec2::ZERO;
    let area = ui.available_rect_before_wrap();
    let id = egui::Id::unique(("plan", tab_id));
    let list = ui.interact(area, id, Sense::focusable_noninteractive());
    let mut rows = view.rows();
    let mut moved = false;

    if list.has_focus() {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                id,
                EventFilter {
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    ..EventFilter::default()
                },
            );
        });

        for key in [
            Key::ArrowDown,
            Key::ArrowUp,
            Key::ArrowLeft,
            Key::ArrowRight,
            Key::Home,
            Key::End,
        ] {
            for _ in 0..ui.input_mut(|i| i.count_and_consume_key(Modifiers::NONE, key)) {
                moved |= view.key(key, &rows);
                rows = view.rows();
            }
        }
    }

    let columns = Columns::new(view, &rows, area.width());
    header(ui, &columns, palette);
    let mut clicked = None;
    let mut toggled = None;

    let mut scroll = egui::ScrollArea::vertical()
        .id_salt(("plan-steps", tab_id))
        .auto_shrink([false, false]);

    if std::mem::take(&mut view.is_new) {
        scroll = scroll.vertical_scroll_offset(0.0);
    }

    scroll.show_rows(ui, ROW_HEIGHT, rows.len(), |ui, range| {
        let top = ui.max_rect().top();
        let left = ui.max_rect().left();
        let width = ui.available_width();
        let place = |line: f32| Rect::from_min_size(pos2(left, top + line * ROW_HEIGHT), vec2(width, ROW_HEIGHT));

        if moved && let Some(at) = rows.iter().position(|row| Some(*row) == view.selected) {
            ui.scroll_to_rect(place(at as f32 - range.start as f32), None);
        }

        for at in range {
            let row = rows[at];
            let (rect, response) = ui.allocate_exact_size(vec2(width, ROW_HEIGHT), Sense::click());
            let selected = view.selected == Some(row);
            draw_row(ui, view, row, rect, &columns, palette, (selected, list.has_focus()));
            response.widget_info(|| {
                let text = spoken(view, row);
                egui::WidgetInfo::selected(egui::Role::TreeItem, true, selected, text)
            });

            if let Row::Step(s, i) = row
                && view.has_children(s, i)
            {
                let caret = caret_place(view, row, rect, &columns);
                let at_caret = |pos: egui::Pos2| caret.expand2(vec2(0.0, 4.0)).contains(pos);
                let folds = response.clicked() && response.interact_pointer_pos().is_some_and(at_caret);

                if folds || response.double_clicked() {
                    toggled = Some((s, i));
                }
            }

            if response.clicked() {
                clicked = Some(row);
            }
        }
    });

    if let Some(row) = clicked {
        view.selected = Some(row);
        list.request_focus();
    }

    if let Some((s, i)) = toggled {
        view.toggle(s, i);
    }
}

fn caret_place(view: &PlanView, row: Row, rect: Rect, columns: &Columns) -> Rect {
    let depth = view.step(row).map_or(0, |step| step.depth);
    let left = rect.left() + PAD + depth as f32 * columns.indent;
    Rect::from_min_size(pos2(left, rect.top()), vec2(CARET, rect.height()))
}

/// What a line says to a screen reader.
fn spoken(view: &PlanView, row: Row) -> String {
    let Ok(plan) = &view.result else {
        return String::new();
    };

    match row {
        Row::Statement(s) => one_line(&plan.statements[s].text),
        Row::Note(s, n) => plan.statements[s].notes[n].text.clone(),
        Row::Step(s, i) => {
            let step = &plan.statements[s].steps[i];
            let mut text = format!("{} {}", step.name, step.object);

            for (label, number) in [("rows", step.rows), ("cost", step.cost)] {
                if let Some(number) = number {
                    text.push_str(&format!(", {label} {}", amount(number)));
                }
            }

            if !step.warnings.is_empty() {
                text.push_str(", with a warning");
            }

            text
        }
    }
}

fn draw_row(
    ui: &Ui,
    view: &PlanView,
    row: Row,
    rect: Rect,
    columns: &Columns,
    palette: &Palette,
    (selected, focused): (bool, bool),
) {
    let Ok(plan) = &view.result else {
        return;
    };
    let painter = ui.painter_at(rect);

    if selected {
        painter.rect_filled(rect, 0.0, palette.accent_soft);

        if focused {
            painter.rect_filled(
                Rect::from_min_size(rect.min, vec2(2.0, rect.height())),
                0.0,
                palette.accent,
            );
        }
    } else if ui.rect_contains_pointer(rect) {
        painter.rect_filled(rect, 0.0, palette.hover);
    }

    // A text that ends where the next column starts.
    let text = |from: f32, to: f32, text: &str, font: egui::FontId, color: Color32| {
        let width = (to - from).max(0.0);
        let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
        job.wrap = egui::text::TextWrapping::truncate_at_width(width);
        let galley = ui.fonts_mut(|f| f.layout_job(job));
        let y = rect.center().y - galley.size().y / 2.0;
        let end = from + galley.size().x;
        painter.galley(pos2(from, y), galley, color);
        end
    };
    let normal = egui::FontId::proportional(13.0);
    let left = rect.left();

    match row {
        Row::Statement(s) => {
            let statement = &plan.statements[s];
            let mut label = one_line(&statement.text);

            if let Some(function) = &statement.inside {
                label = format!("In {function}: {label}");
            }

            if label.is_empty() {
                label = format!("Statement {}", s + 1);
            }

            if statement.steps.is_empty() {
                label.push_str("  (no steps)");
            }

            text(
                left + PAD,
                rect.right() - PAD,
                &label,
                theme::medium(12.5),
                palette.text,
            );
        }
        Row::Note(s, n) => {
            let note = &plan.statements[s].notes[n];
            let (mark, color) = note_mark(note, palette);
            let mark_left = left + PAD;
            text(mark_left, mark_left + CARET + 4.0, mark, normal.clone(), color);
            let line = one_line(&match &note.sql {
                Some(sql) => format!("{} {sql}", note.text),
                None => note.text.clone(),
            });
            text(mark_left + CARET + 2.0, rect.right() - PAD, &line, normal, palette.text);
        }
        Row::Step(s, i) => {
            let step = &plan.statements[s].steps[i];
            let caret = caret_place(view, row, rect, columns);

            if view.has_children(s, i) {
                let mark = if view.folded.contains(&(s, i)) {
                    icon::CARET_RIGHT
                } else {
                    icon::CARET_DOWN
                };
                let font = egui::FontId::proportional(11.0);
                painter.text(caret.center(), Align2::CENTER_CENTER, mark, font, palette.text_muted);
            }

            let mut from = caret.right() + 2.0;
            let end = left + columns.text;

            if !step.warnings.is_empty() {
                text(from, from + 18.0, icon::WARNING, normal.clone(), warning_color(palette));
                from += 18.0;
            }

            from = text(from, end, &one_line(&step.name), normal.clone(), palette.text) + 8.0;

            if !step.object.is_empty() && from + 30.0 < end {
                text(from, end, &one_line(&step.object), normal, palette.text_muted);
            }

            let number = |right: f32, text: String, color: Color32| {
                let at = pos2(left + right, rect.center().y);
                painter.text(at, Align2::RIGHT_CENTER, text, theme::mono(), color);
            };

            if let Some(rows) = step.rows {
                number(columns.rows, amount(rows), palette.text);
            }

            if let Some(cost) = step.cost {
                number(columns.cost, amount(cost), palette.text);
            }

            if let (Some(_), Some(share)) = (columns.share, step.share) {
                let track = SHARE_WIDTH - PAD * 2.0;
                let bar = Rect::from_min_size(
                    pos2(left + columns.right - track, rect.bottom() - 4.0),
                    vec2(track * share as f32, 2.0),
                );
                painter.rect_filled(bar, 1.0, palette.accent);
                number(columns.right, percent(share), palette.text);
            }
        }
    }
}

fn note_mark(note: &Note, palette: &Palette) -> (&'static str, Color32) {
    if note.warning {
        (icon::WARNING, warning_color(palette))
    } else if note.sql.is_some() {
        (icon::LIGHTBULB, palette.accent)
    } else {
        (icon::INFO, palette.text_muted)
    }
}

/// What the server says about the selected line.
fn details(ui: &mut Ui, view: &PlanView, palette: &Palette, action: &mut Option<PlanAction>) {
    ui.set_min_size(ui.available_size());
    let (Ok(plan), Some(row)) = (&view.result, view.selected) else {
        widgets::muted(ui, palette, "Select a step to see more about it.");
        return;
    };
    let wrapped = |ui: &mut Ui, text: &str, font: egui::FontId, color: Color32| {
        let short = start_of(text, MAX_TEXT);
        let text = if short.len() < text.len() {
            format!("{short}…\n(The copied plan has the whole text.)")
        } else {
            text.to_owned()
        };
        ui.add(
            egui::Label::new(RichText::new(text).font(font).color(color))
                .selectable(true)
                .wrap(),
        );
    };
    let body = egui::FontId::proportional(13.0);

    egui::ScrollArea::vertical()
        .id_salt("plan-details-text")
        .auto_shrink([false, false])
        .show(ui, |ui| match row {
            Row::Statement(s) => {
                let statement = &plan.statements[s];

                if let Some(function) = &statement.inside {
                    widgets::muted(ui, palette, format!("In {function}"));
                }

                wrapped(ui, &statement.text, theme::mono(), palette.text);

                if statement.steps.is_empty() {
                    ui.add_space(6.0);
                    widgets::muted(ui, palette, "The server has no steps for this statement.");
                }
            }
            Row::Note(s, n) => {
                let note = &plan.statements[s].notes[n];
                wrapped(ui, &note.text, body.clone(), palette.text);

                if let Some(sql) = &note.sql {
                    ui.add_space(6.0);
                    wrapped(ui, sql, theme::mono(), palette.text);
                    ui.add_space(6.0);

                    if ui.button(format!("{}  Copy statement", icon::COPY)).clicked() {
                        *action = Some(PlanAction::Copy(sql.clone(), "Statement copied"));
                    }

                    ui.add_space(4.0);
                    let caution = "An index makes writes slower and takes space. Look at the ones the table has first.";
                    wrapped(ui, caution, body.clone(), palette.text_muted);
                }
            }
            Row::Step(s, i) => {
                let step = &plan.statements[s].steps[i];
                wrapped(ui, &step.name, theme::medium(13.0), palette.text);

                if !step.object.is_empty() {
                    wrapped(ui, &step.object, body.clone(), palette.text_muted);
                }

                for warning in &step.warnings {
                    ui.add_space(4.0);
                    let mut text = egui::text::LayoutJob::default();
                    let format = |color| egui::TextFormat::simple(body.clone(), color);
                    text.append(icon::WARNING, 0.0, format(warning_color(palette)));
                    text.append(start_of(warning, MAX_TEXT), 6.0, format(palette.text));
                    ui.add(egui::Label::new(text).wrap());
                }

                let numbers = [
                    ("Rows per execution", step.rows.map(amount)),
                    ("Cost, with the steps below", step.cost.map(amount)),
                    ("Own share of the statement", step.share.map(percent)),
                ];
                let numbers = numbers
                    .iter()
                    .filter_map(|(label, text)| Some((*label, text.as_deref()?)));
                let details = step.details.iter().map(|(label, text)| (label.as_str(), text.as_str()));

                for (label, text) in numbers.chain(details) {
                    ui.add_space(6.0);
                    widgets::section_label(ui, palette, label);
                    wrapped(ui, text, theme::mono(), palette.text);
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use egui::Event as Input;

    use super::*;
    use crate::db::ServerInfo;
    use crate::plan;
    use crate::ui::app::{APPLY_STOPPED, SessionState, Tab};
    use crate::ui::test_window::{CTRL, NONE, Window};
    use crate::worker::{Command, Event, SessionId};

    const SQL: &str = "SELECT 'é';\nDELETE FROM users";

    fn join() -> Plan {
        plan::postgres(include_str!("../../tests/plans/postgres_join.json"))
    }

    fn several() -> Plan {
        plan::sql_server(include_str!("../../tests/plans/sql_server_several.xml"))
    }

    fn missing() -> Plan {
        plan::sql_server(include_str!("../../tests/plans/sql_server_missing.xml"))
    }

    impl Window {
        /// Without the commands that made its first tab.
        fn quiet(sql: &str) -> Self {
            let mut window = Self::new(sql);
            while window.commands.try_recv().is_ok() {}
            window
        }

        fn active(&mut self) -> &mut Tab {
            self.app.active_tab_mut().unwrap()
        }

        fn view(&mut self) -> &mut PlanView {
            self.active().plan.as_mut().expect("a plan")
        }

        /// What was sent to the worker to get a plan.
        fn asked_for(&mut self) -> Option<(SessionId, u64, String, bool)> {
            let mut asked = None;

            while let Ok(command) = self.commands.try_recv() {
                match command {
                    Command::Explain {
                        session,
                        run_id,
                        sql,
                        read_only,
                    } => asked = Some((session, run_id, sql, read_only)),
                    Command::Execute { sql, .. } => panic!("ran {sql}"),
                    _ => {}
                }
            }

            asked
        }

        /// The button in the toolbar.
        fn click_plan(&mut self) {
            let button = self.place(&format!("{}  Plan", icon::TREE_STRUCTURE));
            self.click_at(button.center());
        }

        /// Where a step is in the tree. The details can have its name too.
        fn step(&self, name: &str) -> Rect {
            let places = self
                .texts
                .iter()
                .filter(|(text, _)| text == name)
                .map(|(_, rect)| *rect);
            places.min_by(|a, b| a.left().total_cmp(&b.left())).expect("a step")
        }

        fn click_step(&mut self, name: &str) {
            self.click_at(self.step(name).center());
        }

        fn connected(&mut self) {
            let session = self.active().session.unwrap();
            self.app.handle_event(Event::Opened {
                session,
                result: Ok(ServerInfo {
                    product: "Test database".into(),
                    elapsed: Duration::ZERO,
                    database: "db".into(),
                }),
            });
        }

        /// Presses Ctrl+L, and opens the connection when that waits for it.
        fn ask(&mut self) -> (SessionId, u64, String, bool) {
            self.press(CTRL, Key::L);

            if self.active().is_connecting() {
                self.connected();
            }

            self.asked_for().expect("asked for a plan")
        }

        fn answer(&mut self, session: SessionId, run_id: u64, result: Result<Plan, DbError>, in_transaction: bool) {
            self.app.handle_event(Event::Explained {
                session,
                run_id,
                result,
                elapsed: Duration::from_millis(12),
                in_transaction,
                new_connection: false,
                transaction_lost: false,
            });
            self.wait();
        }

        fn plan(&mut self, result: Result<Plan, DbError>) {
            let (session, run_id, ..) = self.ask();
            self.answer(session, run_id, result, false);
        }

        /// A tab with one loaded row.
        fn with_rows() -> Self {
            let mut window = Self::quiet(SQL);
            window.app.run_sql("SELECT 1".into(), 1, false);
            crate::ui::app::tests::finish_run(&mut window.app);
            while window.commands.try_recv().is_ok() {}
            window
        }
    }

    fn history_is_empty(window: &mut Window) -> bool {
        let connection = window.active().connection.clone();
        window.app.history.entries(&connection).is_empty()
    }

    #[test]
    fn asks_for_the_statement_under_the_cursor() {
        let mut window = Window::quiet(SQL);
        window.select(20, 20);
        window.press(CTRL, Key::L);
        let tab = window.active();
        assert!(tab.is_connecting() && tab.is_planning() && !tab.is_loading());
        // Once more does nothing.
        window.press(CTRL, Key::L);
        window.connected();
        let (session, run_id, sql, read_only) = window.asked_for().unwrap();
        assert_eq!((sql.as_str(), read_only), ("DELETE FROM users", false));
        window.wait();
        assert!(window.shows("Waiting for the plan…"), "{:?}", window.texts);

        // An answer of another run changes nothing.
        window.answer(session, run_id + 100, Ok(join()), false);
        assert!(window.active().is_planning() && window.active().plan.is_none());
        window.answer(session, run_id, Ok(join()), false);
        assert!(!window.active().is_running());
        assert!(window.shows("Estimated plan. The statement was not run."));
        assert!(window.shows("Hash Join") && window.shows("5,355") && window.shows("orders o"));
        assert!(history_is_empty(&mut window));

        // AltGr+L types a letter.
        let altgr = Modifiers { alt: true, ..CTRL };
        window.press(altgr, Key::L);
        assert!(!window.active().is_running());

        window.click_plan();
        assert!(window.active().is_planning(), "the button does the same");
        window.press(NONE, Key::Escape);
        assert!(window.cancelled());
    }

    #[test]
    fn rows_stay_and_the_next_run_drops_the_plan() {
        let mut window = Window::with_rows();
        let (session, run_id, ..) = window.ask();
        window.wait();
        assert_eq!(window.active().results.len(), 1);
        assert!(window.active().missing_from_result(0).is_empty());
        window.answer(session, run_id, Ok(join()), false);
        assert!(window.shows("Result 1 · 1") && window.shows("Plan"));
        assert!(window.shows("Hash Join"));
        assert!(window.active().result_bytes() > join().raw.len());

        window.click("Result 1 · 1");
        assert!(!window.view().shown && !window.shows("Hash Join"));
        window.click("Plan");
        assert!(window.shows("Hash Join"));
        // A cancelled one leaves the last.
        let (session, run_id, ..) = window.ask();
        window.answer(session, run_id, Err(DbError::cancelled()), false);
        assert!(window.shows("Hash Join"));
        assert_eq!(window.app.toasts.last(), Some("Cancelled. There is no new plan."));

        window.app.run_sql("SELECT 1".into(), 1, false);
        assert!(window.active().plan.is_none());
    }

    #[test]
    fn unsaved_edits_stay() {
        let mut window = Window::quiet("");
        window.app.active = 0;
        window.wait();
        let edit = window.active().edit.as_mut().expect("a table with a key");
        edit.deleted.insert(0);
        assert_eq!(window.active().pending_edits(), 1);
        window.plan(Ok(join()));
        assert!(window.shows("Hash Join"));
        assert_eq!(window.active().pending_edits(), 1);
    }

    /// The table tab, with an answer to come for its changes.
    fn applying() -> Window {
        let mut window = Window::quiet("");
        window.app.active = 0;
        window.wait();
        let tab = window.active();
        tab.edit.as_mut().expect("a table with a key").deleted.insert(0);
        let id = tab.id;
        window.app.apply_runs.insert(900, id);
        window
    }

    fn applied(window: &mut Window, result: Result<Vec<u64>, DbError>) {
        let session = window.active().session.unwrap_or_default();
        window.app.handle_event(Event::Applied {
            session,
            run_id: 900,
            result,
            in_transaction: false,
        });
        window.wait();
    }

    #[test]
    fn no_plan_while_changes_are_applied() {
        let mut window = applying();
        window.press(CTRL, Key::L);
        assert!(!window.active().is_running());
        assert_eq!(window.app.toasts.last(), Some("Wait until your changes are applied."));
        applied(&mut window, Ok(vec![1]));
        assert_eq!(window.active().pending_edits(), 0);
        assert!(window.active().is_running(), "the rows are read again");
        assert!(!window.active().is_planning());
    }

    #[test]
    fn changes_can_be_stopped_while_they_are_applied() {
        for by_key in [true, false] {
            let mut window = applying();
            window.active().in_transaction = true;
            window.wait();
            while window.commands.try_recv().is_ok() {}

            if by_key {
                window.press(NONE, Key::Escape);
            } else {
                window.click_at(window.place("  Cancel").center());
            }

            let session = window.active().session.unwrap();
            let stopped = std::iter::from_fn(|| window.commands.try_recv().ok())
                .any(|command| matches!(command, Command::Cancel { session: s } if s == session));
            assert!(stopped, "by key: {by_key}");

            // They stay, and can be applied again.
            applied(&mut window, Err(DbError::cancelled()));
            assert_eq!(window.active().pending_edits(), 1);
            assert!(window.active().error.is_none());
            assert_eq!(window.app.toasts.last(), Some(APPLY_STOPPED));
            assert!(window.shows("Apply (1)"));
            assert!(!window.active().in_transaction, "the server ended it");
            assert_eq!(
                window.active().messages.last().unwrap(),
                "The server rolled back the open transaction too."
            );
        }
    }

    #[test]
    fn changes_that_may_be_saved_are_not_called_undone() {
        let mut window = applying();
        applied(&mut window, Err(DbError::maybe_saved("Connection lost.")));
        let message = window.active().error.clone().unwrap().message;
        assert!(message.contains("did not say whether") && message.contains("Look at the table"));
        assert!(!message.contains("Nothing was changed"));
        assert_eq!(window.active().pending_edits(), 1);
    }

    #[test]
    fn changes_that_failed_are_not_hidden_by_a_plan() {
        let mut window = applying();
        window.app.apply_runs.clear();
        window.plan(Ok(join()));
        assert!(window.shows("Hash Join"));
        let id = window.active().id;
        window.app.apply_runs.insert(900, id);
        applied(&mut window, Err(DbError::new("duplicate key")));
        assert!(!window.shows("Hash Join"));
        assert!(window.active().error.is_some() && window.active().pending_edits() == 1);
        assert!(window.texts.iter().any(|(text, _)| text.contains("duplicate key")));
    }

    #[test]
    fn a_plan_does_not_hide_a_cell_that_is_edited() {
        let mut window = Window::quiet("");
        window.app.active = 0;
        window.wait();
        window.active().grid.edit_for_test(0, 1);
        let (session, run_id, ..) = window.ask();
        assert!(!window.active().grid.is_editing());
        assert_eq!(window.active().pending_edits(), 1, "its text is a change now");
        window.active().edit.as_mut().unwrap().clear();

        // One that begins while the plan is on its way.
        window.active().grid.edit_for_test(0, 1);
        window.answer(session, run_id, Ok(join()), false);
        assert!(window.active().grid.is_editing());
        assert!(!window.view().shown && !window.shows("Hash Join"));
        assert!(window.app.toasts.last().unwrap().starts_with("The plan is ready."));
        window.click("Plan");
        assert!(window.shows("Hash Join") && !window.active().grid.is_editing());
        assert_eq!(window.active().pending_edits(), 1, "its text is a change now");
        window.active().edit.as_mut().unwrap().clear();

        // Without a plan, that is what it says.
        window.view().shown = false;
        let (session, run_id, ..) = window.ask();
        window.active().grid.edit_for_test(0, 1);
        window.answer(session, run_id, Err(DbError::new("no")), false);
        assert!(window.app.toasts.last().unwrap().starts_with("There is no plan."));

        // With the plan in front, these would change rows that nobody sees.
        window.active().grid = Default::default();
        window.active().grid.select_for_test(0, 0);
        window.view().shown = true;
        window.wait();

        for label in ["Add row", "Delete row"] {
            let button = window
                .texts
                .iter()
                .find(|(text, _)| text.ends_with(label))
                .expect(label)
                .1;
            window.click_at(button.center());
            assert_eq!(window.active().pending_edits(), 0, "{label}");
        }
    }

    #[test]
    fn a_plan_tells_what_it_is_for() {
        let mut window = Window::quiet(SQL);
        window.select(20, 20);
        window.plan(Ok(join()));
        assert!(window.shows("DELETE FROM users"));
        window.select(2, 2);
        window.ask();
        window.wait();
        assert!(!window.shows("Waiting for the new plan. This is the last one:"));
        let running = window.active().running.as_mut().unwrap();
        running.started = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
        window.wait();
        assert!(window.shows("Waiting for the new plan. This is the last one:"));
        assert!(window.shows("DELETE FROM users"));
    }

    #[test]
    fn a_lost_connection_is_told_and_can_be_opened_again() {
        let mut window = Window::quiet(SQL);
        let (session, run_id, ..) = window.ask();
        let explained = |result, transaction_lost| Event::Explained {
            session,
            run_id,
            result,
            elapsed: Duration::ZERO,
            in_transaction: false,
            new_connection: true,
            transaction_lost,
        };
        window.app.handle_event(explained(Err(DbError::cancelled()), false));
        assert!(window.active().messages[0].contains("temporary tables and settings are gone"));
        assert!(window.app.toasts.last().unwrap().contains("was replaced"));

        let (_, run_id, ..) = window.ask();
        let lost = DbError {
            lost: true,
            ..DbError::new("gone")
        };
        window.answer(session, run_id, Err(lost), false);
        assert!(window.view().shown);
        let id = window.active().id;
        window.app.reconnect_tab(id);
        assert!(window.active().plan.is_none());
    }

    #[test]
    fn a_plan_goes_with_its_database() {
        let mut window = Window::quiet(SQL);
        window.plan(Ok(join()));
        let tab = window.active();
        let (connection, database) = (tab.connection.clone(), tab.database.clone());
        window.app.rebind_active_tab(connection.clone(), database);
        assert!(window.active().plan.is_some());
        window.app.rebind_active_tab(connection.clone(), "other".into());
        assert!(window.active().plan.is_none());

        window.plan(Ok(join()));
        window.app.forget_sessions(&connection);
        assert!(window.active().plan.is_none(), "the connection was edited");
    }

    #[test]
    fn plans_count_as_memory_and_can_be_dropped() {
        let steps = |plan: &Plan| plan.statements.iter().map(|s| s.steps.len()).sum::<usize>();
        let plan = join();
        assert!(size_of_plan(&plan) > plan.raw.len() + steps(&plan) * size_of::<Step>());

        let mut window = Window::quiet(SQL);
        window.plan(Ok(join()));
        window.view().bytes = crate::result::BYTE_BUDGET + 1;
        window.app.active = 0;
        window.app.enforce_budget();
        let tab = &window.app.tabs[1];
        assert!(tab.plan.is_none() && tab.messages[0].contains("Ctrl+L"));
    }

    #[test]
    fn an_error_can_be_found_behind_a_plan() {
        let mut window = Window::quiet(SQL);
        window.plan(Ok(join()));
        window.active().error = Some(DbError::new("no route"));
        window.wait();
        assert!(!window.shows("no route"));
        window.click("Error");
        assert!(window.shows("no route") && !window.shows("Hash Join"));
        window.click("Plan");
        assert!(window.shows("Hash Join"));
    }

    #[test]
    fn answers_for_a_closed_tab_or_an_old_session_are_dropped() {
        let mut window = Window::quiet(SQL);
        let (session, run_id, ..) = window.ask();
        window.active().session = Some(session + 1000);
        window.answer(session, run_id, Ok(join()), false);
        assert!(window.active().plan.is_none() && window.active().is_planning());
        window.app.tabs.pop();
        window.app.active = 0;
        window.answer(session + 1000, run_id, Ok(join()), false);
        assert!(window.app.tabs.iter().all(|tab| tab.plan.is_none()));
    }

    #[test]
    fn errors_are_shown_at_their_line_and_leave_the_rows() {
        let mut window = Window::with_rows();
        window.select(20, 20);
        let error = DbError {
            line: Some(1),
            ..DbError::new("column nope does not exist")
        };
        window.plan(Err(error));
        assert!(window.shows("column nope does not exist"));
        assert!(window.shows("No plan. The statement was not run."));
        let tab = window.active();
        assert_eq!(tab.editor.error_line, Some(2));
        assert!(tab.error.is_none() && tab.results.len() == 1);

        // A lost connection can be opened again.
        let lost = DbError {
            lost: true,
            ..DbError::new("gone")
        };
        window.plan(Err(lost));
        assert!(matches!(window.active().session_state, SessionState::Failed(_)));
        assert!(window.shows("Reconnect"));

        // The guard refuses at once, and nothing is sent.
        window.editor().text = "EXPLAIN SELECT 1".into();
        window.select(3, 3);
        window.press(CTRL, Key::L);
        assert!(!window.active().is_running() && window.asked_for().is_none());
        assert!(window.view().result.as_ref().unwrap_err().message.contains("EXPLAIN"));
    }

    #[test]
    fn a_failed_connection_is_shown_instead_of_an_old_plan() {
        let mut window = Window::quiet(SQL);
        window.plan(Ok(join()));
        window.active().session_state = SessionState::Closed;
        window.press(CTRL, Key::L);
        let session = window.active().session.unwrap();
        window.app.handle_event(Event::Opened {
            session,
            result: Err(DbError::new("no route")),
        });
        window.wait();
        assert!(!window.active().is_running());
        assert!(window.shows("no route") && !window.shows("Hash Join"));
    }

    #[test]
    fn no_plan_while_a_transaction_is_open() {
        let mut window = Window::quiet(SQL);
        let (session, run_id, ..) = window.ask();
        // Only the server knew of this one.
        window.answer(session, run_id, Err(DbError::new(crate::db::OPEN_TRANSACTION)), true);
        assert!(window.shows("UNCOMMITTED") && window.shows(crate::db::OPEN_TRANSACTION));

        window.press(CTRL, Key::L);
        assert!(window.asked_for().is_none());
        assert_eq!(window.app.toasts.last(), Some(crate::db::OPEN_TRANSACTION));
        window.click_plan();
        assert!(!window.active().is_running(), "the button is off");
    }

    #[test]
    fn a_small_window_has_room_for_commit_and_rollback() {
        for width in [430.0, 700.0, 800.0, 870.0, 1000.0] {
            let mut window = Window::quiet(SQL);
            window.active().in_transaction = true;
            window.size.x = width;
            window.wait();
            let rollback = window.place("Rollback");
            assert!(rollback.right() < width - 8.0, "{width}: {rollback}");
            assert_eq!(window.shows(icon::TREE_STRUCTURE), width < 850.0);
            assert_eq!(window.shows("Manual"), width > 850.0);
            window.active().in_transaction = false;
            window.wait();
            assert!(window.shows("Manual"));
        }
    }

    #[test]
    fn a_read_only_connection_plans_what_it_may_run() {
        let mut window = Window::quiet(SQL);
        window.app.connections[0].read_only = true;
        window.select(3, 3);
        assert!(window.ask().3);
        window.active().running = None;
        window.select(20, 20);
        window.press(CTRL, Key::L);
        assert!(window.asked_for().is_none());
        assert!(window.view().result.is_err());
    }

    #[test]
    fn steps_fold_and_follow_the_keyboard() {
        let mut window = Window::quiet(SQL);
        window.plan(Ok(join()));
        assert_eq!(window.view().selected, Some(Row::Step(0, 0)));
        window.click_step("Limit");

        window.press(NONE, Key::End);
        assert_eq!(window.view().selected, Some(Row::Step(0, 9)));
        // Hash is above it, and folds.
        window.press(NONE, Key::ArrowLeft);
        assert_eq!(window.view().selected, Some(Row::Step(0, 8)));
        window.press(NONE, Key::ArrowLeft);
        assert!(!window.shows("Index Scan") && window.shows("Hash"));
        window.press(NONE, Key::ArrowDown);
        assert_eq!(window.view().selected, Some(Row::Step(0, 8)), "the last line");
        window.press(NONE, Key::ArrowRight);
        window.press(NONE, Key::ArrowRight);
        assert_eq!(window.view().selected, Some(Row::Step(0, 9)));
        window.press(NONE, Key::Home);
        window.press(NONE, Key::ArrowLeft);
        assert_eq!(window.view().rows(), [Row::Step(0, 0)]);

        // The mark opens it, and folding takes the selection along.
        window.click(icon::CARET_RIGHT);
        assert_eq!(window.view().rows().len(), 10);
        window.view().selected = Some(Row::Step(0, 9));
        window.view().toggle(0, 6);
        assert_eq!(window.view().selected, Some(Row::Step(0, 6)));
        assert!(window.text().contains("DELETE"), "the editor got none of the keys");
        assert_eq!(window.active().editor.text, SQL);
    }

    #[test]
    fn details_belong_to_the_selected_step() {
        let mut window = Window::quiet(SQL);
        window.plan(Ok(join()));
        window.view().selected = Some(Row::Step(0, 9));
        window.wait();
        assert!(window.shows("Index Cond"), "{:?}", window.texts);
        assert!(window.shows("Rows per execution") && window.shows("8.61"));

        // In a small window they are below the steps.
        window.size = Vec2::new(480.0, 420.0);
        window.wait();
        assert!(window.shows("Limit") && window.shows("Cost"));
    }

    #[test]
    fn several_statements_and_suggested_indexes() {
        let mut window = Window::quiet(SQL);
        window.app.connections[0].engine = Engine::SqlServer;
        window.plan(Ok(several()));
        assert!(window.shows("DECLARE @a int = 1;  (no steps)"));
        assert!(window.shows("SELECT COUNT(*) FROM dbo.orders"));
        assert!(window.shows("Own share"));

        window.plan(Ok(missing()));
        let note = window.place("([total]);").center();
        window.click_at(note);
        window.click(&format!("{}  Copy statement", icon::COPY));
        let copied = window.copied.clone().unwrap();
        assert!(copied.starts_with("CREATE INDEX [IX_orders_total]"), "{copied}");
        window.click(&format!("{}  Copy plan", icon::COPY));
        assert_eq!(window.copied.as_deref(), Some(missing().raw.as_str()));
    }

    #[test]
    fn a_plan_without_steps_can_still_be_copied() {
        let mut window = Window::quiet(SQL);
        window.plan(Ok(plan::postgres("[1")));
        assert!(
            window
                .texts
                .iter()
                .any(|(text, _)| text.contains("cannot show this plan"))
        );
        window.click(&format!("{}  Copy plan", icon::COPY));
        assert_eq!(window.copied.as_deref(), Some("[1"));

        window.plan(Ok(plan::postgres("[]")));
        assert!(window.shows("The server gave no steps."));
    }

    #[test]
    fn large_and_deep_plans_stay_quick() {
        let steps = |count: usize, depth: fn(usize) -> usize| {
            let steps = (0..count).map(|i| Step {
                depth: depth(i),
                name: format!("Step {i}"),
                rows: Some(i as f64),
                details: vec![("Text".into(), "é".repeat(5_000))],
                ..Step::default()
            });
            let statement = plan::StatementPlan {
                steps: steps.collect(),
                ..Default::default()
            };
            Plan {
                statements: vec![statement],
                ..Default::default()
            }
        };
        let mut window = Window::quiet(SQL);
        window.plan(Ok(steps(5_000, |i| i % 7)));
        let drawn = window
            .texts
            .iter()
            .filter(|(text, _)| text.starts_with("Step "))
            .count();
        assert!(drawn > 3 && drawn < 40, "{drawn}");
        window.click_step("Step 0");
        let started = Instant::now();

        for _ in 0..50 {
            window.frame(Vec::new(), NONE);
        }

        // Far more than it needs, also in a debug build.
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
        window.press(NONE, Key::End);
        window.wait();
        window.wait();
        assert!(window.shows("Step 4999"), "it scrolls there");

        window.plan(Ok(steps(200, |i| i)));
        window.view().selected = Some(Row::Step(0, 199));
        window.frame(vec![Input::PointerMoved(pos2(1.0, 1.0))], NONE);
        let first = window.step("Step 0").left();
        let second = window.step("Step 1").left();
        assert!(second > first && second - first < 3.0);
    }

    #[test]
    fn both_themes_draw_a_plan() {
        for dark in [true, false] {
            let mut window = Window::quiet(SQL);
            window.app.palette = if dark { Palette::dark() } else { Palette::light() };
            window.plan(Ok(several()));
            assert!(window.shows("Own share"));
        }
    }

    #[test]
    fn numbers_are_short() {
        for (number, text) in [
            (0.0, "0"),
            (0.0032831, "0.0033"),
            (0.5, "0.5"),
            (1.0, "1"),
            (12.345, "12.35"),
            (936.86, "937"),
            (200_000.0, "200,000"),
            (1e20, "1.00e20"),
            (1e-9, "0"),
        ] {
            assert_eq!(amount(number), text);
        }

        assert_eq!([0.0, 0.001, 0.123, 1.0].map(percent), ["0%", "<1%", "12%", "100%"]);
        assert_eq!(one_line(" a\n  b\t"), "a b");
        assert!(one_line(&"é".repeat(400)).len() <= MAX_LINE + 3);
    }
}
